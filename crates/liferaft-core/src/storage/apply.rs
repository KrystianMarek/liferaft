use crate::esp::unmount_path;
use crate::gpt::{
    device_or_file_size_bytes, format_gpt_guid_lower, format_gpt_guid_upper,
    parse_gpt_with_sector_size,
};
use crate::storage::inspect::{
    attest_disk_esp, detect_fs_signature, partition_sysfs_name, EspAttestation,
};
use crate::storage::plan::{PartitionIdentitySnapshot, StorageAction, StoragePlan};
use crate::storage::schema::{validate_marker_rel_path, FsType};
use crate::storage::MIB;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApplyOutcome {
    Preview,
    Committed,
    PartialFailure,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyReport {
    pub outcome: ApplyOutcome,
    pub template_name: String,
    pub target_disk: String,
    pub esp_partition: String,
    pub esp_before: EspAttestation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub esp_after: Option<EspAttestation>,
    pub esp_verified_unchanged: bool,
    pub dry_run: bool,
    pub actions_planned: usize,
    pub actions_executed: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_action_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_action: Option<StorageAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub log: Vec<String>,
}

/// Activate only a specific owned volume group and materialize its `/dev/<vg>/*`
/// device nodes. Never touches foreign volume groups.
pub fn activate_scoped_vg(vg_name: &str) -> Result<(), String> {
    run_cmd("lvm", &["vgchange", "-ay", vg_name])?;
    let _ = Command::new(crate::storage::resolve_bin("lvm"))
        .args(["vgmknodes", vg_name])
        .output();
    Ok(())
}

/// Deactivate only a specific owned volume group (e.g. before expanding its PV
/// partition and rereading the partition table).
pub fn deactivate_scoped_vg(vg_name: &str) -> Result<(), String> {
    run_cmd("lvm", &["vgchange", "-an", vg_name])?;
    Ok(())
}

/// Execute a validated `StoragePlan` against live block devices (or return a
/// dry-run preview without mutating disk state). Returns `Err(msg)` on failure;
/// use `apply_plan_detailed` to preserve partial-failure execution state.
pub fn apply_plan(plan: &StoragePlan, dry_run: bool) -> Result<ApplyReport, String> {
    let report = apply_plan_detailed(plan, dry_run);
    if report.outcome == ApplyOutcome::PartialFailure {
        Err(report
            .error
            .unwrap_or_else(|| "storage apply failed".to_string()))
    } else {
        Ok(report)
    }
}

/// Execute a validated `StoragePlan` and always return a structured
/// `ApplyReport` with explicit `outcome` (`preview`, `committed`, or
/// `partial-failure`), executed action count, failing step, and best-effort
/// post-failure ESP attestation.
pub fn apply_plan_detailed(plan: &StoragePlan, dry_run: bool) -> ApplyReport {
    let actions_planned = plan.actions.len();
    if !plan.esp_preserved || !plan.esp_before.is_attested() {
        return ApplyReport {
            outcome: ApplyOutcome::PartialFailure,
            template_name: plan.template_name.clone(),
            target_disk: plan.target_disk.clone(),
            esp_partition: plan.esp_partition.clone(),
            esp_before: plan.esp_before.clone(),
            esp_after: None,
            esp_verified_unchanged: false,
            dry_run,
            actions_planned,
            actions_executed: 0,
            failed_action_index: None,
            failed_action: None,
            error: Some("refusing to apply plan without verified ESP attestation".to_string()),
            log: Vec::new(),
        };
    }

    let mut log = Vec::new();
    if dry_run {
        for action in &plan.actions {
            log.push(format!("DRY-RUN: {action:?}"));
        }
        return ApplyReport {
            outcome: ApplyOutcome::Preview,
            template_name: plan.template_name.clone(),
            target_disk: plan.target_disk.clone(),
            esp_partition: plan.esp_partition.clone(),
            esp_before: plan.esp_before.clone(),
            esp_after: None,
            esp_verified_unchanged: true,
            dry_run: true,
            actions_planned,
            actions_executed: 0,
            failed_action_index: None,
            failed_action: None,
            error: None,
            log,
        };
    }

    let mut shrunk_fs_devices = BTreeSet::new();
    let mut actions_executed = 0usize;

    for (idx, action) in plan.actions.iter().enumerate() {
        match execute_action(plan, action, &mut shrunk_fs_devices) {
            Ok(msg) => {
                println!("[LIFERAFT-STORAGE] {msg}");
                log.push(msg);
                actions_executed += 1;
            }
            Err(err) => {
                let esp_after = attest_disk_esp(
                    Path::new(&plan.target_disk),
                    &plan.target_disk_name,
                    plan.sector_size,
                )
                .ok()
                .map(|(_, att)| att);
                let esp_verified_unchanged = esp_after
                    .as_ref()
                    .map(|a| plan.esp_before.matches_identity(a))
                    .unwrap_or(false);
                return ApplyReport {
                    outcome: ApplyOutcome::PartialFailure,
                    template_name: plan.template_name.clone(),
                    target_disk: plan.target_disk.clone(),
                    esp_partition: plan.esp_partition.clone(),
                    esp_before: plan.esp_before.clone(),
                    esp_after,
                    esp_verified_unchanged,
                    dry_run: false,
                    actions_planned,
                    actions_executed,
                    failed_action_index: Some(idx),
                    failed_action: Some(action.clone()),
                    error: Some(err),
                    log,
                };
            }
        }
    }

    if let Some(vg_name) = &plan.target_vg {
        if !plan.actions.is_empty() {
            if let Err(err) = activate_scoped_vg(vg_name) {
                return build_post_step_failure(plan, actions_executed, log, err);
            }
        }
    }

    let (post_gpt, esp_after) = match attest_disk_esp(
        Path::new(&plan.target_disk),
        &plan.target_disk_name,
        plan.sector_size,
    ) {
        Ok(v) => v,
        Err(err) => return build_post_step_failure(plan, actions_executed, log, err),
    };

    if !post_gpt.primary.header_crc32_valid
        || !post_gpt.primary.entries_crc32_valid
        || !post_gpt.backup_valid
    {
        let err = format!(
            "post-apply GPT verification failed on {}: {:?}",
            plan.target_disk, post_gpt.errors
        );
        return ApplyReport {
            outcome: ApplyOutcome::PartialFailure,
            template_name: plan.template_name.clone(),
            target_disk: plan.target_disk.clone(),
            esp_partition: plan.esp_partition.clone(),
            esp_before: plan.esp_before.clone(),
            esp_after: Some(esp_after.clone()),
            esp_verified_unchanged: plan.esp_before.matches_identity(&esp_after),
            dry_run: false,
            actions_planned,
            actions_executed,
            failed_action_index: None,
            failed_action: None,
            error: Some(err),
            log,
        };
    }

    if let Err(err) = verify_untouched_partitions(&post_gpt.entries, &plan.untouched_partitions) {
        return ApplyReport {
            outcome: ApplyOutcome::PartialFailure,
            template_name: plan.template_name.clone(),
            target_disk: plan.target_disk.clone(),
            esp_partition: plan.esp_partition.clone(),
            esp_before: plan.esp_before.clone(),
            esp_after: Some(esp_after.clone()),
            esp_verified_unchanged: plan.esp_before.matches_identity(&esp_after),
            dry_run: false,
            actions_planned,
            actions_executed,
            failed_action_index: None,
            failed_action: None,
            error: Some(err),
            log,
        };
    }

    let esp_verified_unchanged = plan.esp_before.matches_identity(&esp_after);
    if !esp_verified_unchanged {
        let err = format!(
            "post-apply ESP attestation mismatch on {}: before={:?} after={:?}",
            plan.esp_partition, plan.esp_before, esp_after
        );
        return ApplyReport {
            outcome: ApplyOutcome::PartialFailure,
            template_name: plan.template_name.clone(),
            target_disk: plan.target_disk.clone(),
            esp_partition: plan.esp_partition.clone(),
            esp_before: plan.esp_before.clone(),
            esp_after: Some(esp_after),
            esp_verified_unchanged: false,
            dry_run: false,
            actions_planned,
            actions_executed,
            failed_action_index: None,
            failed_action: None,
            error: Some(err),
            log,
        };
    }

    ApplyReport {
        outcome: ApplyOutcome::Committed,
        template_name: plan.template_name.clone(),
        target_disk: plan.target_disk.clone(),
        esp_partition: plan.esp_partition.clone(),
        esp_before: plan.esp_before.clone(),
        esp_after: Some(esp_after),
        esp_verified_unchanged,
        dry_run: false,
        actions_planned,
        actions_executed,
        failed_action_index: None,
        failed_action: None,
        error: None,
        log,
    }
}

fn build_post_step_failure(
    plan: &StoragePlan,
    actions_executed: usize,
    log: Vec<String>,
    err: String,
) -> ApplyReport {
    let esp_after = attest_disk_esp(
        Path::new(&plan.target_disk),
        &plan.target_disk_name,
        plan.sector_size,
    )
    .ok()
    .map(|(_, att)| att);
    let esp_verified_unchanged = esp_after
        .as_ref()
        .map(|a| plan.esp_before.matches_identity(a))
        .unwrap_or(false);
    ApplyReport {
        outcome: ApplyOutcome::PartialFailure,
        template_name: plan.template_name.clone(),
        target_disk: plan.target_disk.clone(),
        esp_partition: plan.esp_partition.clone(),
        esp_before: plan.esp_before.clone(),
        esp_after,
        esp_verified_unchanged,
        dry_run: false,
        actions_planned: plan.actions.len(),
        actions_executed,
        failed_action_index: None,
        failed_action: None,
        error: Some(err),
        log,
    }
}

fn exec_create_gpt_partition(plan: &StoragePlan, action: &StorageAction) -> Result<String, String> {
    let StorageAction::CreateGptPartition {
        disk,
        part_num,
        part_path,
        name,
        type_guid,
        size_mib,
    } = action
    else {
        unreachable!()
    };
    if *part_num == 1 {
        return Err("refusing to create/overwrite partition 1 (reserved for UEFI ESP)".to_string());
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
    verify_gpt_and_kernel_geometry(plan, *part_num, part_path, None, None)?;
    Ok(format!(
        "CREATED_GPT part={part_path} name={name} size_mib={size_mib:?}"
    ))
}

fn exec_expand_gpt_partition(plan: &StoragePlan, action: &StorageAction) -> Result<String, String> {
    let StorageAction::ExpandGptPartition {
        disk,
        part_num,
        part_path,
        part_uuid,
        name,
        type_guid,
        start_lba,
        vg_name,
    } = action
    else {
        unreachable!()
    };
    if *part_num == 1 {
        return Err("refusing to modify partition 1 (reserved for UEFI ESP)".to_string());
    }
    if part_uuid.is_empty() {
        return Err(format!(
            "refusing to expand partition {part_path} without known PARTUUID to preserve"
        ));
    }
    // Deactivate ONLY the owned target VG so kernel accepts partition table reread.
    if let Some(vg) = vg_name {
        deactivate_scoped_vg(vg)?;
    }
    run_cmd("sgdisk", &["-e", disk])?;
    run_cmd(
        "sgdisk",
        &[
            &format!("--delete={part_num}"),
            &format!("--new={part_num}:{start_lba}:0"),
            &format!("--partition-guid={part_num}:{part_uuid}"),
            &format!("--typecode={part_num}:{type_guid}"),
            &format!("--change-name={part_num}:{name}"),
            disk,
        ],
    )?;
    reread_partitions(disk)?;
    verify_gpt_and_kernel_geometry(
        plan,
        *part_num,
        part_path,
        Some(*start_lba),
        Some(part_uuid.as_str()),
    )?;
    if let Some(vg) = vg_name {
        activate_scoped_vg(vg)?;
    }
    Ok(format!(
        "EXPANDED_GPT part={part_path} start_lba={start_lba} part_uuid={part_uuid}"
    ))
}

fn exec_create_lv(
    vg_name: &str,
    lv_name: &str,
    lv_path: &str,
    size_mib: Option<u64>,
    percent_free: Option<u8>,
) -> Result<String, String> {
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
        .args(["vgmknodes", vg_name])
        .output();
    wait_for_device(lv_path)?;
    Ok(format!("CREATED_LV path={lv_path} size={size_arg}"))
}

fn exec_extend_lv(
    vg_name: &str,
    lv_name: &str,
    lv_path: &str,
    target_mib: Option<u64>,
    fill_free: bool,
) -> Result<String, String> {
    activate_scoped_vg(vg_name)?;
    if fill_free {
        run_cmd("lvm", &["lvextend", "-y", "-l", "+100%FREE", lv_path])?;
    } else if let Some(m) = target_mib {
        let sz = format!("{m}M");
        run_cmd("lvm", &["lvextend", "-y", "-L", &sz, lv_path])?;
    }
    let _ = Command::new(crate::storage::resolve_bin("lvm"))
        .args(["vgmknodes", vg_name])
        .output();
    wait_for_device(lv_path)?;
    Ok(format!(
        "EXTENDED_LV vg={vg_name} lv={lv_name} target_mib={target_mib:?} fill_free={fill_free}"
    ))
}

fn exec_shrink_fs(
    plan: &StoragePlan,
    device: &str,
    filesystem: FsType,
    target_mib: u64,
    shrunk_fs_devices: &mut BTreeSet<String>,
) -> Result<String, String> {
    if filesystem != FsType::Ext4 {
        return Err(format!(
            "refusing to shrink non-ext4 filesystem ({filesystem:?}) on {device}"
        ));
    }
    if let Some(vg) = &plan.target_vg {
        activate_scoped_vg(vg)?;
    }
    wait_for_device(device)?;
    run_e2fsck(device)?;
    verify_ext4_shrink_headroom(device, target_mib)?;
    let sz = format!("{target_mib}M");
    run_cmd("resize2fs", &[device, &sz])?;
    shrunk_fs_devices.insert(device.to_string());
    Ok(format!(
        "SHRUNK_FS device={device} ext4 target_mib={target_mib}"
    ))
}

fn exec_shrink_lv(
    vg_name: &str,
    lv_name: &str,
    lv_path: &str,
    target_mib: u64,
    allow_raw_shrink: bool,
    shrunk_fs_devices: &BTreeSet<String>,
) -> Result<String, String> {
    if !allow_raw_shrink && !shrunk_fs_devices.contains(lv_path) {
        return Err(format!(
            "refusing to run lvreduce on {lv_path} without a preceding verified ShrinkFs"
        ));
    }
    activate_scoped_vg(vg_name)?;
    let sz = format!("{target_mib}M");
    run_cmd("lvm", &["lvreduce", "-y", "-f", "-L", &sz, lv_path])?;
    let _ = Command::new(crate::storage::resolve_bin("lvm"))
        .args(["vgmknodes", vg_name])
        .output();
    Ok(format!(
        "SHRUNK_LV vg={vg_name} lv={lv_name} target_mib={target_mib}"
    ))
}

fn exec_format_fs(
    plan: &StoragePlan,
    device: &str,
    filesystem: FsType,
    label: Option<&str>,
) -> Result<String, String> {
    if let Some(vg) = &plan.target_vg {
        if device.starts_with(&format!("/dev/{vg}/")) {
            activate_scoped_vg(vg)?;
        }
    }
    wait_for_device(device)?;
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

fn exec_grow_fs(plan: &StoragePlan, device: &str, filesystem: FsType) -> Result<String, String> {
    if let Some(vg) = &plan.target_vg {
        if device.starts_with(&format!("/dev/{vg}/")) {
            activate_scoped_vg(vg)?;
        }
    }
    wait_for_device(device)?;
    if filesystem != FsType::Raw {
        let actual = detect_fs_signature(Path::new(device));
        if actual.as_deref() != Some(filesystem.as_str()) {
            return Err(format!(
                "refusing GrowFs on {device}: expected '{}' signature, found {:?}",
                filesystem.as_str(),
                actual
            ));
        }
    }
    match filesystem {
        FsType::Ext4 => {
            run_e2fsck(device)?;
            run_cmd("resize2fs", &[device])?;
        }
        FsType::Xfs => {
            let mp = Path::new("/run/liferaft-xfs-grow");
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

fn exec_position_os_files(
    plan: &StoragePlan,
    lv_path: &str,
    filesystem: FsType,
    files: &std::collections::BTreeMap<String, String>,
) -> Result<String, String> {
    if let Some(vg) = &plan.target_vg {
        let expected_prefix = format!("/dev/{vg}/");
        if !lv_path.starts_with(&expected_prefix) {
            return Err(format!(
                "refusing PositionOsFiles on unowned LV {lv_path} (expected prefix {expected_prefix})"
            ));
        }
        activate_scoped_vg(vg)?;
    } else {
        return Err(format!(
            "refusing PositionOsFiles on {lv_path}: plan has no owned target VG"
        ));
    }
    wait_for_device(lv_path)?;
    let mp = Path::new("/run/liferaft-os-root");
    mount_rw(lv_path, mp, filesystem.as_str())?;
    let write_res = write_confined_marker_files(mp, files);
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

fn execute_action(
    plan: &StoragePlan,
    action: &StorageAction,
    shrunk_fs_devices: &mut BTreeSet<String>,
) -> Result<String, String> {
    match action {
        StorageAction::CreateGptPartition { .. } => exec_create_gpt_partition(plan, action),
        StorageAction::ExpandGptPartition { .. } => exec_expand_gpt_partition(plan, action),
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
        } => exec_create_lv(vg_name, lv_name, lv_path, *size_mib, *percent_free),
        StorageAction::ExtendLv {
            vg_name,
            lv_name,
            lv_path,
            target_mib,
            fill_free,
        } => exec_extend_lv(vg_name, lv_name, lv_path, *target_mib, *fill_free),
        StorageAction::ShrinkFs {
            device,
            filesystem,
            target_mib,
        } => exec_shrink_fs(plan, device, *filesystem, *target_mib, shrunk_fs_devices),
        StorageAction::ShrinkLv {
            vg_name,
            lv_name,
            lv_path,
            target_mib,
            allow_raw_shrink,
        } => exec_shrink_lv(
            vg_name,
            lv_name,
            lv_path,
            *target_mib,
            *allow_raw_shrink,
            shrunk_fs_devices,
        ),
        StorageAction::FormatFs {
            device,
            filesystem,
            label,
        } => exec_format_fs(plan, device, *filesystem, label.as_deref()),
        StorageAction::GrowFs { device, filesystem } => exec_grow_fs(plan, device, *filesystem),
        StorageAction::PositionOsFiles {
            lv_path,
            filesystem,
            files,
        } => exec_position_os_files(plan, lv_path, *filesystem, files),
    }
}

/// Verify that primary + backup GPT are valid after a GPT write, untouched
/// partitions preserved their exact PARTUUIDs and LBA spans, and the Linux
/// kernel's sysfs + `BLKGETSIZE64` geometry for the target partition node
/// matches the written GPT before any `mkfs` or `pvcreate`/`pvresize` runs.
fn verify_gpt_and_kernel_geometry(
    plan: &StoragePlan,
    part_num: u32,
    part_path: &str,
    expected_start_lba: Option<u64>,
    expected_part_uuid: Option<&str>,
) -> Result<(), String> {
    let table = parse_gpt_with_sector_size(Path::new(&plan.target_disk), plan.sector_size)?
        .ok_or_else(|| format!("GPT disappeared on {} after sgdisk", plan.target_disk))?;

    if !table.primary.header_crc32_valid
        || !table.primary.entries_crc32_valid
        || !table.backup_valid
        || !table.backup_at_disk_end
    {
        return Err(format!(
            "post-write GPT validation failed on {} (backup_valid={}, backup_at_end={}): {:?}",
            plan.target_disk, table.backup_valid, table.backup_at_disk_end, table.errors
        ));
    }

    verify_untouched_partitions(&table.entries, &plan.untouched_partitions)?;

    let written = table
        .entries
        .iter()
        .find(|e| e.number == part_num)
        .ok_or_else(|| {
            format!(
                "written partition {part_num} not found in GPT on {}",
                plan.target_disk
            )
        })?;

    if let Some(exp_start) = expected_start_lba {
        if written.start_lba != exp_start {
            return Err(format!(
                "partition {part_path} start_lba changed unexpectedly: expected {exp_start}, got {}",
                written.start_lba
            ));
        }
    }
    if let Some(exp_uuid) = expected_part_uuid {
        let actual_uuid = format_gpt_guid_lower(&written.unique_guid);
        if !actual_uuid.eq_ignore_ascii_case(exp_uuid) {
            return Err(format!(
                "partition {part_path} PARTUUID was not preserved: expected {exp_uuid}, got {actual_uuid}"
            ));
        }
    }

    let expected_start_byte = written.start_lba.saturating_mul(plan.sector_size);
    let expected_size_bytes = written
        .end_lba
        .saturating_sub(written.start_lba)
        .saturating_add(1)
        .saturating_mul(plan.sector_size);

    verify_kernel_partition_geometry(
        &plan.target_disk_name,
        part_num,
        part_path,
        expected_start_byte,
        expected_size_bytes,
    )
}

pub fn verify_untouched_partitions(
    current: &[crate::gpt::RawGptEntry],
    expected_untouched: &[PartitionIdentitySnapshot],
) -> Result<(), String> {
    for snap in expected_untouched {
        let Some(found) = current.iter().find(|e| e.number == snap.number) else {
            return Err(format!(
                "untouched partition {} (PARTUUID {}) disappeared after GPT write",
                snap.number, snap.part_uuid
            ));
        };
        let actual_uuid = format_gpt_guid_lower(&found.unique_guid);
        let actual_type = format_gpt_guid_upper(&found.type_guid);
        if !actual_uuid.eq_ignore_ascii_case(&snap.part_uuid)
            || !actual_type.eq_ignore_ascii_case(&snap.type_guid)
            || found.start_lba != snap.start_lba
            || found.end_lba != snap.end_lba
        {
            return Err(format!(
                "untouched partition {} mutated unexpectedly: expected uuid={} type={} lba={}..={}, got uuid={} type={} lba={}..={}",
                snap.number,
                snap.part_uuid,
                snap.type_guid,
                snap.start_lba,
                snap.end_lba,
                actual_uuid,
                actual_type,
                found.start_lba,
                found.end_lba
            ));
        }
    }
    Ok(())
}

/// Confirm that kernel sysfs partition geometry (`/sys/block/<disk>/<part>/{start,size}`)
/// and `BLKGETSIZE64` ioctl on `part_path` match the written GPT byte bounds before
/// any filesystem or PV creation runs on the partition node.
pub fn verify_kernel_partition_geometry(
    disk_name: &str,
    part_num: u32,
    part_path: &str,
    expected_start_byte: u64,
    expected_size_bytes: u64,
) -> Result<(), String> {
    let part_sys = partition_sysfs_name(disk_name, part_num);
    let start_file = format!("/sys/block/{disk_name}/{part_sys}/start");
    let size_file = format!("/sys/block/{disk_name}/{part_sys}/size");
    let mut last_err = String::from("partition node did not appear");

    for _ in 0..40 {
        if Path::new(part_path).exists() {
            let sys_start = std::fs::read_to_string(&start_file)
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(|sectors_512| sectors_512.saturating_mul(512));
            let sys_size = std::fs::read_to_string(&size_file)
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(|sectors_512| sectors_512.saturating_mul(512));
            let ioctl_size = std::fs::File::open(part_path)
                .ok()
                .and_then(|mut f| device_or_file_size_bytes(&mut f).ok());

            if sys_start == Some(expected_start_byte)
                && sys_size == Some(expected_size_bytes)
                && ioctl_size == Some(expected_size_bytes)
            {
                return Ok(());
            }

            last_err = format!(
                "stale/mismatched kernel geometry for {part_path}: expected start={expected_start_byte} size={expected_size_bytes}, observed sysfs_start={sys_start:?} sysfs_size={sys_size:?} ioctl_size={ioctl_size:?}"
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    Err(format!("refusing to write to {part_path}: {last_err}"))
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
pub(crate) fn reread_partitions(disk: &str) -> Result<(), String> {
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
        return Err(format!(
            "ioctl(BLKRRPART) on {disk} failed (busy or stale partition table): {err}"
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn reread_partitions(_disk: &str) -> Result<(), String> {
    Ok(())
}

pub(crate) fn wait_for_device(path: &str) -> Result<(), String> {
    for _ in 0..40 {
        if Path::new(path).exists() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(format!("timed out waiting for block device {path}"))
}

#[cfg(target_os = "linux")]
pub(crate) fn mount_rw(dev: &str, target: &Path, fstype: &str) -> Result<(), String> {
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
pub(crate) fn mount_rw(_dev: &str, _target: &Path, _fstype: &str) -> Result<(), String> {
    Err("mounting filesystems is only supported on Linux".to_string())
}

/// Write marker files strictly inside `root_dir`, refusing path traversal,
/// existing symlinks on any directory component or target file, and any path
/// that resolves outside the canonical root directory.
pub fn write_confined_marker_files(
    root_dir: &Path,
    files: &BTreeMap<String, String>,
) -> Result<(), String> {
    let canonical_root = std::fs::canonicalize(root_dir)
        .map_err(|e| format!("failed to canonicalize root {}: {e}", root_dir.display()))?;

    for (rel_path, content) in files {
        let segments = validate_marker_rel_path(rel_path)?;
        let mut cursor: PathBuf = canonical_root.clone();

        for dir_seg in &segments[..segments.len() - 1] {
            cursor.push(dir_seg);
            match std::fs::symlink_metadata(&cursor) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(format!(
                            "refusing to traverse symlink '{}' while writing marker '{}'",
                            cursor.display(),
                            rel_path
                        ));
                    }
                    if !meta.is_dir() {
                        return Err(format!(
                            "path component '{}' is not a directory",
                            cursor.display()
                        ));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir(&cursor)
                        .map_err(|err| format!("failed to create {}: {err}", cursor.display()))?;
                }
                Err(e) => {
                    return Err(format!("failed to inspect {}: {e}", cursor.display()));
                }
            }
            let canonical_dir = std::fs::canonicalize(&cursor)
                .map_err(|e| format!("failed to canonicalize {}: {e}", cursor.display()))?;
            if !canonical_dir.starts_with(&canonical_root) {
                return Err(format!(
                    "resolved directory '{}' escapes mount root '{}'",
                    canonical_dir.display(),
                    canonical_root.display()
                ));
            }
        }

        let file_seg = segments[segments.len() - 1];
        cursor.push(file_seg);
        if let Ok(meta) = std::fs::symlink_metadata(&cursor) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to overwrite symlink '{}' for marker '{}'",
                    cursor.display(),
                    rel_path
                ));
            }
            if meta.is_dir() {
                return Err(format!(
                    "marker target '{}' is an existing directory",
                    cursor.display()
                ));
            }
        }
        std::fs::write(&cursor, content.as_bytes())
            .map_err(|e| format!("failed to write {}: {e}", cursor.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpt::{RawGptEntry, GPT_ESP_TYPE_GUID_RAW};
    use crate::storage::GPT_ESP_TYPE_GUID_STR;

    #[test]
    fn untouched_partition_verification_catches_partuuid_or_lba_drift() {
        let entry = RawGptEntry {
            number: 1,
            type_guid: GPT_ESP_TYPE_GUID_RAW,
            unique_guid: [0x11; 16],
            start_lba: 2048,
            end_lba: 526335,
            attributes: 0,
            name: "EFI System Partition".to_string(),
        };
        let snap = PartitionIdentitySnapshot {
            number: 1,
            part_uuid: format_gpt_guid_lower(&[0x11; 16]),
            type_guid: GPT_ESP_TYPE_GUID_STR.to_string(),
            start_lba: 2048,
            end_lba: 526335,
        };
        assert!(verify_untouched_partitions(
            std::slice::from_ref(&entry),
            std::slice::from_ref(&snap)
        )
        .is_ok());

        // Mutated PARTUUID must fail.
        let mut drifted = entry.clone();
        drifted.unique_guid = [0x22; 16];
        assert!(verify_untouched_partitions(&[drifted], std::slice::from_ref(&snap)).is_err());

        // Shifted end LBA must fail.
        let mut shifted = entry;
        shifted.end_lba = 526336;
        assert!(verify_untouched_partitions(&[shifted], &[snap]).is_err());
    }

    #[test]
    fn confined_marker_writer_blocks_symlink_and_traversal_escape() {
        let base =
            std::env::temp_dir().join(format!("liferaft-confined-test-{}", std::process::id()));
        let root = base.join("root");
        let outside = base.join("outside");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        // Valid write succeeds inside root.
        let mut ok_files = BTreeMap::new();
        ok_files.insert(
            "/etc/liferaft/marker".to_string(),
            "ok
"
            .to_string(),
        );
        write_confined_marker_files(&root, &ok_files).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("etc/liferaft/marker")).unwrap(),
            "ok
"
        );

        // Traversal path is rejected.
        let mut bad_trav = BTreeMap::new();
        bad_trav.insert("../outside/pwn".to_string(), "bad".to_string());
        assert!(write_confined_marker_files(&root, &bad_trav).is_err());
        assert!(!outside.join("pwn").exists());

        // Symlinked parent directory escape is rejected.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("linkdir")).unwrap();
            let mut bad_sym = BTreeMap::new();
            bad_sym.insert("/linkdir/escape".to_string(), "bad".to_string());
            assert!(write_confined_marker_files(&root, &bad_sym).is_err());
            assert!(!outside.join("escape").exists());
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
