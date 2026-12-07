use crate::esp::unmount_path;
use crate::storage::plan::{StorageAction, StoragePlan};
use crate::storage::schema::FsType;
use crate::storage::MIB;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyReport {
    pub template_name: String,
    pub target_disk: String,
    pub esp_partition: String,
    pub dry_run: bool,
    pub actions_executed: usize,
    pub log: Vec<String>,
}

/// Activate any existing LVM volume groups and materialize `/dev/<vg>/<lv>`
/// device nodes (critical inside minimal non-udev initramfs environments).
pub fn activate_all_vgs() {
    let lvm = crate::storage::resolve_bin("lvm");
    let _ = Command::new(&lvm).args(["vgscan", "--mknodes"]).output();
    let _ = Command::new(&lvm).args(["vgchange", "-ay"]).output();
    let _ = Command::new(&lvm).args(["vgmknodes"]).output();
}

/// Execute a validated `StoragePlan` against live block devices (or return a
/// dry-run transcript without mutating disk state).
pub fn apply_plan(plan: &StoragePlan, dry_run: bool) -> Result<ApplyReport, String> {
    let mut log = Vec::new();
    if dry_run {
        for action in &plan.actions {
            log.push(format!("DRY-RUN: {action:?}"));
        }
        return Ok(ApplyReport {
            template_name: plan.template_name.clone(),
            target_disk: plan.target_disk.clone(),
            esp_partition: plan.esp_partition.clone(),
            dry_run: true,
            actions_executed: 0,
            log,
        });
    }

    for action in &plan.actions {
        let msg = execute_action(action)?;
        println!("[SOFT-BMC-STORAGE] {msg}");
        log.push(msg);
    }

    activate_all_vgs();

    Ok(ApplyReport {
        template_name: plan.template_name.clone(),
        target_disk: plan.target_disk.clone(),
        esp_partition: plan.esp_partition.clone(),
        dry_run: false,
        actions_executed: plan.actions.len(),
        log,
    })
}

fn execute_action(action: &StorageAction) -> Result<String, String> {
    match action {
        StorageAction::CreateGptPartition {
            disk,
            part_num,
            part_path,
            name,
            type_guid,
            size_mib,
        } => {
            if *part_num == 1 {
                return Err(
                    "refusing to create/overwrite partition 1 (reserved for UEFI ESP)".to_string(),
                );
            }
            let new_spec = match size_mib {
                Some(m) => format!("{part_num}:0:+{m}M"),
                None => format!("{part_num}:0:0"),
            };
            // Ensure backup GPT header sits at the true end of disk if image/drive grew.
            run_cmd("sgdisk", &["-e", disk])?;
            run_cmd(
                "sgdisk",
                &[
                    "--new",
                    &new_spec,
                    &format!("--typecode={part_num}:{type_guid}"),
                    &format!("--change-name={part_num}:{name}"),
                    disk,
                ],
            )?;
            reread_partitions(disk)?;
            wait_for_device(part_path)?;
            Ok(format!(
                "CREATED_GPT part={part_path} name={name} size_mib={size_mib:?}"
            ))
        }

        StorageAction::ExpandGptPartition {
            disk,
            part_num,
            part_path,
            name,
            type_guid,
            start_lba,
        } => {
            if *part_num == 1 {
                return Err("refusing to modify partition 1 (reserved for UEFI ESP)".to_string());
            }
            // Deactivate VGs temporarily so kernel accepts partition table reread.
            let _ = Command::new(crate::storage::resolve_bin("lvm"))
                .args(["vgchange", "-an"])
                .output();
            run_cmd("sgdisk", &["-e", disk])?;
            run_cmd(
                "sgdisk",
                &[
                    &format!("--delete={part_num}"),
                    &format!("--new={part_num}:{start_lba}:0"),
                    &format!("--typecode={part_num}:{type_guid}"),
                    &format!("--change-name={part_num}:{name}"),
                    disk,
                ],
            )?;
            reread_partitions(disk)?;
            wait_for_device(part_path)?;
            activate_all_vgs();
            Ok(format!(
                "EXPANDED_GPT part={part_path} start_lba={start_lba}"
            ))
        }

        StorageAction::CreatePv { device } => {
            run_cmd("lvm", &["pvcreate", "-ff", "-y", device])?;
            Ok(format!("CREATED_PV device={device}"))
        }

        StorageAction::ResizePv { device } => {
            run_cmd("lvm", &["pvresize", device])?;
            Ok(format!("RESIZED_PV device={device}"))
        }

        StorageAction::CreateVg { vg_name, pv_device } => {
            run_cmd("lvm", &["vgcreate", "-y", vg_name, pv_device])?;
            Ok(format!("CREATED_VG vg={vg_name} pv={pv_device}"))
        }

        StorageAction::CreateLv {
            vg_name,
            lv_name,
            lv_path,
            size_mib,
            percent_free,
        } => {
            let mut args = vec!["lvcreate", "-y", "-W", "y", "-Z", "y"];
            let size_arg;
            if let Some(m) = size_mib {
                size_arg = format!("{m}M");
                args.push("-L");
                args.push(&size_arg);
            } else {
                let pct = percent_free.unwrap_or(100);
                size_arg = format!("{pct}%FREE");
                args.push("-l");
                args.push(&size_arg);
            }
            args.push("-n");
            args.push(lv_name);
            args.push(vg_name);
            run_cmd("lvm", &args)?;
            let _ = Command::new(crate::storage::resolve_bin("lvm"))
                .args(["vgmknodes"])
                .output();
            wait_for_device(lv_path)?;
            Ok(format!("CREATED_LV path={lv_path} size={size_arg}"))
        }

        StorageAction::ExtendLv {
            vg_name,
            lv_name,
            lv_path,
            target_mib,
            fill_free,
        } => {
            if *fill_free {
                run_cmd("lvm", &["lvextend", "-y", "-l", "+100%FREE", lv_path])?;
            } else if let Some(m) = target_mib {
                let sz = format!("{m}M");
                run_cmd("lvm", &["lvextend", "-y", "-L", &sz, lv_path])?;
            }
            let _ = Command::new(crate::storage::resolve_bin("lvm"))
                .args(["vgmknodes"])
                .output();
            Ok(format!(
                "EXTENDED_LV vg={vg_name} lv={lv_name} target_mib={target_mib:?} fill_free={fill_free}"
            ))
        }

        StorageAction::ShrinkFs {
            device,
            filesystem,
            target_mib,
        } => {
            if *filesystem != FsType::Ext4 {
                return Err(format!(
                    "refusing to shrink non-ext4 filesystem ({filesystem:?}) on {device}"
                ));
            }
            run_e2fsck(device)?;
            verify_ext4_shrink_headroom(device, *target_mib)?;
            let sz = format!("{target_mib}M");
            run_cmd("resize2fs", &[device, &sz])?;
            Ok(format!(
                "SHRUNK_FS device={device} ext4 target_mib={target_mib}"
            ))
        }

        StorageAction::ShrinkLv {
            vg_name,
            lv_name,
            lv_path,
            target_mib,
        } => {
            let sz = format!("{target_mib}M");
            run_cmd("lvm", &["lvreduce", "-y", "-f", "-L", &sz, lv_path])?;
            let _ = Command::new(crate::storage::resolve_bin("lvm"))
                .args(["vgmknodes"])
                .output();
            Ok(format!(
                "SHRUNK_LV vg={vg_name} lv={lv_name} target_mib={target_mib}"
            ))
        }

        StorageAction::FormatFs {
            device,
            filesystem,
            label,
        } => {
            match filesystem {
                FsType::Ext4 => {
                    let mut args = vec!["-t", "ext4", "-F"];
                    if let Some(lbl) = label {
                        args.push("-L");
                        args.push(lbl);
                    }
                    args.push(device);
                    run_cmd("mke2fs", &args)?;
                }
                FsType::Xfs => {
                    let mut args = vec!["-f"];
                    if let Some(lbl) = label {
                        // XFS volume labels are capped at 12 characters.
                        args.push("-L");
                        args.push(&lbl[..lbl.len().min(12)]);
                    }
                    args.push(device);
                    run_cmd("mkfs.xfs", &args)?;
                }
                FsType::Raw => {}
            }
            Ok(format!(
                "FORMATTED_FS device={device} fs={}",
                filesystem.as_str()
            ))
        }

        StorageAction::GrowFs { device, filesystem } => {
            match filesystem {
                FsType::Ext4 => {
                    run_e2fsck(device)?;
                    run_cmd("resize2fs", &[device])?;
                }
                FsType::Xfs => {
                    let mp = Path::new("/run/soft-bmc-xfs-grow");
                    mount_rw(device, mp, "xfs")?;
                    let res = run_cmd("xfs_growfs", &[mp.to_string_lossy().as_ref()]);
                    let _ = unmount_path(mp);
                    res?;
                }
                FsType::Raw => {}
            }
            Ok(format!(
                "GREW_FS device={device} fs={}",
                filesystem.as_str()
            ))
        }

        StorageAction::PositionOsFiles { lv_path, files } => {
            let mp = Path::new("/run/soft-bmc-os-root");
            mount_rw(lv_path, mp, "ext4")?;
            let write_res: Result<(), String> = (|| {
                for (rel_path, content) in files {
                    let clean = rel_path.trim_start_matches('/');
                    let full = mp.join(clean);
                    if let Some(parent) = full.parent() {
                        std::fs::create_dir_all(parent)
                            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
                    }
                    std::fs::write(&full, content.as_bytes())
                        .map_err(|e| format!("failed to write {}: {e}", full.display()))?;
                }
                Ok(())
            })();
            #[cfg(target_os = "linux")]
            unsafe {
                libc::sync();
            }
            let _ = unmount_path(mp);
            write_res?;
            Ok(format!(
                "POSITIONED_OS_FILES lv={lv_path} count={}",
                files.len()
            ))
        }
    }
}

fn run_cmd(bin: &str, args: &[&str]) -> Result<String, String> {
    let resolved = crate::storage::resolve_bin(bin);
    let out = Command::new(&resolved)
        .args(args)
        .output()
        .map_err(|e| format!("failed to invoke {bin} {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(format!(
            "{bin} {} exited with {}: stdout={} stderr={}",
            args.join(" "),
            out.status,
            stdout.trim(),
            stderr.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn run_e2fsck(device: &str) -> Result<(), String> {
    let out = Command::new(crate::storage::resolve_bin("e2fsck"))
        .args(["-f", "-p", device])
        .output()
        .map_err(|e| format!("failed to run e2fsck on {device}: {e}"))?;
    // e2fsck exit codes 0 (clean) and 1 (errors corrected) are both safe.
    let code = out.status.code().unwrap_or(-1);
    if code == 0 || code == 1 {
        Ok(())
    } else {
        Err(format!(
            "e2fsck -f -p {device} failed with code {code}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn verify_ext4_shrink_headroom(device: &str, target_mib: u64) -> Result<(), String> {
    let out = run_cmd("resize2fs", &["-P", device])?;
    let min_blocks = out
        .lines()
        .find_map(|line| {
            line.rsplit(':')
                .next()
                .and_then(|v| v.trim().parse::<u64>().ok())
        })
        .unwrap_or(0);
    // Default ext4 block size is 4096 bytes; query dumpe2fs if available.
    let block_size = run_cmd("dumpe2fs", &["-h", device])
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Block size:"))
                .and_then(|l| l.split(':').nth(1))
                .and_then(|v| v.trim().parse::<u64>().ok())
        })
        .unwrap_or(4096);

    let min_bytes = min_blocks.saturating_mul(block_size);
    let target_bytes = target_mib.saturating_mul(MIB);
    let headroom = 16 * MIB;
    if min_bytes > 0 && target_bytes < min_bytes.saturating_add(headroom) {
        return Err(format!(
            "refusing to shrink {device} to {target_mib} MiB: minimum ext4 size is {} MiB (+16 MiB headroom required)",
            min_bytes / MIB
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn reread_partitions(disk: &str) -> Result<(), String> {
    use std::os::fd::AsRawFd;
    const BLKRRPART: libc::Ioctl = 0x125f;

    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(disk)
        .map_err(|e| format!("failed to open {disk} for BLKRRPART: {e}"))?;
    let rc = unsafe { libc::ioctl(f.as_raw_fd(), BLKRRPART) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("ioctl(BLKRRPART) on {disk} failed: {err}"));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn reread_partitions(_disk: &str) -> Result<(), String> {
    Ok(())
}

fn wait_for_device(path: &str) -> Result<(), String> {
    for _ in 0..40 {
        if Path::new(path).exists() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(format!("timed out waiting for block device {path}"))
}

#[cfg(target_os = "linux")]
fn mount_rw(dev: &str, target: &Path, fstype: &str) -> Result<(), String> {
    use std::ffi::CString;

    std::fs::create_dir_all(target)
        .map_err(|e| format!("failed to create {}: {e}", target.display()))?;
    let c_dev = CString::new(dev).map_err(|e| e.to_string())?;
    let c_target = CString::new(target.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    let c_fs = CString::new(fstype).map_err(|e| e.to_string())?;
    let rc = unsafe {
        libc::mount(
            c_dev.as_ptr(),
            c_target.as_ptr(),
            c_fs.as_ptr(),
            0,
            std::ptr::null(),
        )
    };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!(
            "mount({dev}, {}, {fstype}) failed: {err}",
            target.display()
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn mount_rw(_dev: &str, _target: &Path, _fstype: &str) -> Result<(), String> {
    Err("mounting filesystems is only supported on Linux".to_string())
}
