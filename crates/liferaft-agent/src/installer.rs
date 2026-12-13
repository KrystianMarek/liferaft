use crate::console::{render_usb_installer_screen, write_console, UsbInstallerScreenInfo};
use liferaft_core::bootstrap::{
    collect_source_assets_from_dir, execute_bootstrap_install_live, plan_bootstrap_install,
    probe_raw_disk_signature, select_install_target_disk, BootstrapConfigOverrides,
    BootstrapInstallError, BootstrapInstallRequest, CollectedBootstrapAssets, DEFAULT_ESP_SIZE_MIB,
};
use liferaft_core::esp::{BootMediaStatus, EspBootstrapConfig};
use liferaft_core::preflight::{CheckStatus, LiveNetworkSummary, PreflightReport};
use liferaft_core::storage::{inspect_storage, DiskInfo, StoragePolicy, StorageState};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// Wait for an Enter keypress (`\n` or `\r`) from either the local virtual
/// terminal keyboard (`/dev/tty0`) or the kernel serial console (`stdin`).
fn wait_for_enter_keypress() {
    let triggered = Arc::new(AtomicBool::new(false));

    let spawn_reader = |mut reader: Box<dyn Read + Send>, flag: Arc<AtomicBool>| {
        thread::spawn(move || {
            let mut buf = [0u8; 1];
            while !flag.load(Ordering::SeqCst) {
                match reader.read(&mut buf) {
                    Ok(1) => {
                        if buf[0] == b'\n' || buf[0] == b'\r' {
                            flag.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                    Ok(0) => {
                        thread::sleep(Duration::from_millis(100));
                    }
                    Err(_) => break,
                    Ok(_) => {}
                }
            }
        });
    };

    if let Ok(tty0) = std::fs::OpenOptions::new().read(true).open("/dev/tty0") {
        spawn_reader(Box::new(tty0), Arc::clone(&triggered));
    }
    if let Some(serial_path) = crate::console::healthy_serial_path() {
        if let Ok(serial) = std::fs::OpenOptions::new().read(true).open(serial_path) {
            spawn_reader(Box::new(serial), Arc::clone(&triggered));
        }
    }
    spawn_reader(Box::new(std::io::stdin()), Arc::clone(&triggered));

    while !triggered.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(100));
    }
}

fn reboot_system_now() {
    #[cfg(target_os = "linux")]
    {
        let _ = liferaft_core::sys::sync_and_reboot(liferaft_core::sys::RebootCommand::Restart);
    }
}

pub(crate) fn describe_existing_disk_contents(state: &StorageState, disk: &DiskInfo) -> String {
    let mut parts: Vec<String> = Vec::new();
    for p in &disk.partitions {
        let label = if p.name.is_empty() {
            format!("p{}", p.number)
        } else {
            p.name.clone()
        };
        let fs = p.detected_fs.as_deref().unwrap_or("raw");
        parts.push(format!("{label}({fs})"));
    }
    let disk_prefix = if disk.path.chars().last().is_some_and(|c| c.is_ascii_digit()) {
        format!("{}p", disk.path)
    } else {
        disk.path.clone()
    };
    let mut vgs: Vec<String> = state
        .pvs
        .iter()
        .filter(|pv| pv.pv_name.starts_with(&disk_prefix) && !pv.vg_name.is_empty())
        .map(|pv| pv.vg_name.clone())
        .collect();
    vgs.sort();
    vgs.dedup();
    for vg in vgs {
        parts.push(format!("VG:{vg}"));
    }
    if parts.is_empty() {
        "blank disk (no existing partitions)".to_string()
    } else {
        parts.join(", ")
    }
}

pub(crate) fn collect_live_usb_bootstrap_assets(
    boot_media: &BootMediaStatus,
    req: &BootstrapInstallRequest,
) -> Result<CollectedBootstrapAssets, BootstrapInstallError> {
    let esp = match boot_media {
        BootMediaStatus::Proven { esp } if esp.is_usb_bootstrap => esp,
        BootMediaStatus::Proven { esp } => {
            return Err(BootstrapInstallError::BootMediaNotUsb(format!(
                "USB installer requires booting from a proven USB bootstrap ESP (current boot ESP {} on {} is not USB bootstrap)",
                esp.part_path.display(),
                esp.disk_path.display()
            )));
        }
        other => {
            return Err(BootstrapInstallError::BootMediaNotUsb(
                other
                    .mutation_refusal_reason()
                    .unwrap_or_else(|| "boot media identity is not proven".to_string()),
            ));
        }
    };

    let mnt_dir = PathBuf::from("/run/liferaft-usb-src");
    liferaft_core::boot_target::mount_boot_source(&esp.part_path, &mnt_dir, true)
        .map_err(|e| BootstrapInstallError::ExecutionFailed(e.to_string()))?;
    let res = collect_source_assets_from_dir(&mnt_dir, req);
    let _ = liferaft_core::boot_target::unmount_boot_source(&mnt_dir);
    let _ = std::fs::remove_dir(&mnt_dir);
    res
}

fn log_installer_failure(reason: &str) {
    eprintln!("[LIFERAFT] USB_INSTALL_FAILED reason={reason}");
    write_console(&format!(
        concat!(
            "\n",
            "############################################################\n",
            "#         LIFERAFT USB INSTALLER  [FAILED / BLOCKED]       #\n",
            "############################################################\n",
            "  Error : {reason}\n",
            "  Action: Staying online for diagnostics (not rebooting)\n",
            "############################################################\n",
        ),
        reason = reason
    ));
}

pub(crate) fn log_preflight_blocked(report: &PreflightReport) {
    let joined = if report.failure_reasons.is_empty() {
        "unknown pre-flight failure".to_string()
    } else {
        report.failure_reasons.join("; ")
    };
    eprintln!("[LIFERAFT] USB_PREFLIGHT_BLOCKED reasons={joined}");

    let mut lines = String::new();
    for c in &report.checks {
        if matches!(c.status, CheckStatus::Fail | CheckStatus::Warn) {
            lines.push_str(&format!(
                "  [{}] {}: {}\n",
                c.status.as_str(),
                c.id,
                c.summary
            ));
        }
    }
    write_console(&format!(
        concat!(
            "\n",
            "############################################################\n",
            "#     LIFERAFT USB INSTALLER  [BLOCKED BY PRE-FLIGHT]      #\n",
            "#      Internal storage was NOT modified (fail-closed)     #\n",
            "############################################################\n",
            "{lines}",
            "  Action: Staying online for diagnostics (API/SSH + DHCP retry)\n",
            "############################################################\n",
        ),
        lines = lines
    ));
}

fn build_install_request(
    profile: &str,
    esp_cfg: &EspBootstrapConfig,
    target_disk_path: String,
    esp_size_mib: u64,
) -> BootstrapInstallRequest {
    let allow_insecure_dev_api = if profile == "dev" {
        esp_cfg.allow_insecure_dev_api
    } else {
        None
    };
    BootstrapInstallRequest {
        target_disk: target_disk_path,
        esp_size_mib,
        wipe_existing: true,
        copy_pki: true,
        copy_wifi: true,
        copy_authorized_keys: true,
        config_overrides: BootstrapConfigOverrides {
            wait: esp_cfg.wait,
            ipxe_url: esp_cfg.ipxe_url.clone(),
            static_ip: esp_cfg.static_ip.clone(),
            gateway: esp_cfg.gateway.clone(),
            dns: esp_cfg.dns.clone(),
            download_timeout_secs: esp_cfg.download_timeout_secs,
            local_boot_fallback: esp_cfg.local_boot_fallback,
            local_boot_part_label: esp_cfg.local_boot_part_label.clone(),
            local_boot_lv: esp_cfg.local_boot_lv.clone(),
            local_boot_manifest_sha256: esp_cfg.local_boot_manifest_sha256.clone(),
            allow_insecure_dev_api,
        },
        protected_vgs: vec![],
        protected_part_labels: vec![],
    }
}

fn await_installer_confirmation(target_disk: &str, guard_enabled: bool, countdown_secs: u64) {
    if guard_enabled {
        write_console(&format!(
            "\n>>> WARNING: ALL DATA ON {target_disk} WILL BE ERASED. Press ENTER to proceed... "
        ));
        wait_for_enter_keypress();
        write_console("\n[LIFERAFT] USB_INSTALL_CONFIRMED proceeding...\n");
    } else if countdown_secs > 0 {
        for remaining in (1..=countdown_secs).rev() {
            write_console(&format!(
                "[LIFERAFT] AUTO-FLASH erasing {target_disk} in {remaining}s...\n"
            ));
            thread::sleep(Duration::from_secs(1));
        }
    }
}

pub(crate) struct UsbInstallerGuard {
    pub(crate) enabled: bool,
    pub(crate) countdown_secs: u64,
}

pub(crate) fn run_usb_installer(
    profile: &str,
    boot_media: &BootMediaStatus,
    esp_cfg: &EspBootstrapConfig,
    storage_policy: &StoragePolicy,
    live_net: &LiveNetworkSummary,
    preflight: &PreflightReport,
    guard: UsbInstallerGuard,
) {
    let guard_enabled = guard.enabled;
    let countdown_secs = guard.countdown_secs;
    let Some(source_esp) = boot_media.proven_esp() else {
        return;
    };
    if !preflight.passed {
        log_preflight_blocked(preflight);
        return;
    }

    let state = match inspect_storage() {
        Ok(s) => s,
        Err(e) => {
            log_installer_failure(&format!("storage inspection failed: {e}"));
            return;
        }
    };

    let target_disk =
        match select_install_target_disk(&state, boot_media, esp_cfg.usb_install_disk.as_deref()) {
            Ok(d) => d.clone(),
            Err(e) => {
                log_installer_failure(&e.to_string());
                return;
            }
        };

    let esp_size_mib = esp_cfg.usb_install_esp_mib.unwrap_or(DEFAULT_ESP_SIZE_MIB);
    let install_req =
        build_install_request(profile, esp_cfg, target_disk.path.clone(), esp_size_mib);

    let assets = match collect_live_usb_bootstrap_assets(boot_media, &install_req) {
        Ok(a) => a,
        Err(e) => {
            log_installer_failure(&format!("failed to read USB installer assets: {e}"));
            return;
        }
    };

    let raw_sig = probe_raw_disk_signature(Path::new(&target_disk.path));
    let plan = match plan_bootstrap_install(
        &install_req,
        &state,
        boot_media,
        storage_policy,
        &assets,
        raw_sig.as_deref(),
    ) {
        Ok(p) => p,
        Err(e) => {
            log_installer_failure(&e.to_string());
            return;
        }
    };

    let existing_summary = describe_existing_disk_contents(&state, &target_disk);
    let assets_summary = format!(
        "{} files (pki={}, wifi={}, ssh-keys={}, board-fw={})",
        assets.digests.len(),
        if assets.pki_present { "yes" } else { "no" },
        if assets.wifi_present { "yes" } else { "no" },
        if assets.authorized_keys_present {
            "yes"
        } else {
            "no"
        },
        if assets.board_firmware_present {
            "yes"
        } else {
            "no"
        },
    );

    let net_summary = match (&live_net.iface, &live_net.ipv4) {
        (Some(iface), Some(ip)) => format!("{ip} on {iface} ({})", live_net.mode),
        _ => format!("none ({})", live_net.mode),
    };
    let pf_summary_obj = preflight.summary();
    let preflight_summary = format!(
        "PASS ({}/{} required, {} warning(s))",
        pf_summary_obj.required_passed, pf_summary_obj.required_total, pf_summary_obj.warnings
    );

    let source_esp_str = source_esp.part_path.to_string_lossy();
    let screen = render_usb_installer_screen(&UsbInstallerScreenInfo {
        version: env!("CARGO_PKG_VERSION"),
        arch: std::env::consts::ARCH,
        profile,
        source_esp: &source_esp_str,
        source_label: &source_esp.part_name,
        target_disk: &target_disk.path,
        target_transport: target_disk.transport.as_str(),
        target_size_bytes: target_disk.size_bytes,
        esp_size_mib,
        existing_summary: &existing_summary,
        assets_summary: &assets_summary,
        network_summary: &net_summary,
        preflight_summary: &preflight_summary,
        guard_enabled,
        countdown_secs,
    });
    write_console(&screen);

    let mode_label = if guard_enabled { "guarded" } else { "auto" };
    println!(
        "[LIFERAFT] USB_INSTALL_PROMPT target={} mode={mode_label} esp_mib={esp_size_mib}",
        target_disk.path
    );
    let _ = std::io::stdout().flush();

    await_installer_confirmation(&target_disk.path, guard_enabled, countdown_secs);

    write_console(&format!(
        "[LIFERAFT] USB_INSTALL_START target={} mode={mode_label}\n",
        target_disk.path
    ));
    write_console(&format!(
        "[1/3] Wiping {} and creating {} MiB Partition 1 FAT32 ESP...\n",
        target_disk.path, esp_size_mib
    ));
    write_console(&format!(
        "[2/3] Copying & SHA-256 verifying {} files onto {}...\n",
        assets.digests.len(),
        plan.target_esp_part_path
    ));

    match execute_bootstrap_install_live(&plan, &assets) {
        Ok(report) => {
            let esp_sha = report
                .esp_attestation
                .raw_sha256
                .as_deref()
                .unwrap_or("unavailable");
            let remove_media_hint =
                if source_esp.transport == liferaft_core::esp::DiskTransport::Mmc {
                    "(Remove microSD card so firmware boots directly from NVMe)"
                } else {
                    "(Unplug USB stick if UEFI boots USB before NVMe)"
                };
            write_console(&format!(
                concat!(
                    "[3/3] Install VERIFIED!\n\n",
                    "############################################################\n",
                    "#       LIFERAFT BOOTSTRAP INSTALL COMPLETE [VERIFIED]     #\n",
                    "############################################################\n",
                    "  Installed : {esp} on {disk}\n",
                    "  ESP SHA256: {sha}\n",
                    "  Files     : {count} verified (SHA-256 match)\n",
                    "  Next      : Auto-rebooting into {disk} in 5s...\n",
                    "              {hint}\n",
                    "############################################################\n",
                ),
                esp = report.target_esp_part_path,
                disk = report.target_disk,
                sha = esp_sha,
                count = report.verified_files.len(),
                hint = remove_media_hint,
            ));
            println!(
                "[LIFERAFT] USB_INSTALL_COMPLETE target={} esp={} esp_sha256={} files={}",
                report.target_disk,
                report.target_esp_part_path,
                esp_sha,
                report.verified_files.len()
            );
            let _ = std::io::stdout().flush();

            for remaining in (1..=5).rev() {
                write_console(&format!("[LIFERAFT] Rebooting in {remaining}s...\n"));
                thread::sleep(Duration::from_secs(1));
            }
            println!(
                "[LIFERAFT] USB_INSTALL_REBOOTING target={}",
                report.target_disk
            );
            let _ = std::io::stdout().flush();
            reboot_system_now();
            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
        Err(e) => {
            log_installer_failure(&format!("installation failed: {e}"));
        }
    }
}
