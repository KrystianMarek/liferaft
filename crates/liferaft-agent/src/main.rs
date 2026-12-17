#[macro_use]
mod console;
mod boot;
mod crash;
mod http;
mod installer;
mod network;
mod orchestrator;
mod state;
mod time;
mod tls;
mod uki_upgrade;

#[cfg(test)]
mod tests;

use boot::{BootRuntimeConfig, BootStatus};
use console::{print_console_banner, render_hardware_discovery_summary, write_console};
use crash::{
    spawn_crash_upload_and_autoreboot, spawn_normal_pstore_harvest, CrashUploadController,
};
use http::auth::{resolve_api_auth_mode, ApiAuthMode};
use http::start_status_server;
use installer::{log_preflight_blocked, run_usb_installer, UsbInstallerGuard};
use liferaft_core::boot_config::BootTargetMode;
use liferaft_core::bootstrap::DEFAULT_ESP_SIZE_MIB;
use liferaft_core::crash::CrashCollectorConfig;
use liferaft_core::esp::{
    detect_boot_media_status_with_retry, detect_booted_esp_with_retry, read_esp_bootstrap_config,
    BootMediaStatus, EspBootstrapConfig,
};
use liferaft_core::preflight::{
    collect_hardware_inventory, evaluate_preflight, probe_url_reachability, PreflightConfig,
    PreflightReport, UsbBootMode,
};
use liferaft_core::storage::inspect_storage;
use network::{
    configure_network, detect_primary_mac, parse_proc_cmdline, prepare_wifi_config,
    resolve_readonly_config_esp, spawn_background_network_retry, start_dropbear_if_present,
};
use orchestrator::spawn_startup_boot_sequence;
use state::{
    build_storage_policy, collect_crash_report, synthesize_initial_boot_config, AgentContext,
    AgentStatus, BootController,
};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

fn run_contract_check() -> String {
    serde_json::json!({
        "project": "liferaft",
        "status": "ok",
        "component": "liferaft-agent",
        "version": env!("CARGO_PKG_VERSION"),
        "apiVersion": "v1",
        "arch": std::env::consts::ARCH,
        "os": std::env::consts::OS,
    })
    .to_string()
}

fn load_esp_bootstrap_config(crash_mode: bool, boot_media: &BootMediaStatus) -> EspBootstrapConfig {
    let config_esp = resolve_readonly_config_esp(crash_mode, boot_media, || {
        detect_booted_esp_with_retry(20, 250)
    });
    config_esp
        .as_ref()
        .and_then(|esp| {
            match read_esp_bootstrap_config(&esp.part_path, Path::new("/run/liferaft-esp")) {
                Ok(cfg) => {
                    let wifi_label = cfg
                        .wifi
                        .as_ref()
                        .map(|w| w.ssid.as_str())
                        .or_else(|| cfg.raw_wpa_supplicant_conf.as_ref().map(|_| "custom-wpa"));
                    println!(
                        "[LIFERAFT] ESP_CONFIG_LOADED part={} matched_by={} transport={} sector_size={} usb={} ipxe_override={} wait_override={} keys={} wifi_ssid={} crash_collector_configured={}",
                        esp.part_path.display(),
                        esp.matched_by,
                        esp.transport.as_str(),
                        esp.sector_size,
                        esp.is_usb_bootstrap,
                        cfg.ipxe_url.as_deref().unwrap_or("none"),
                        cfg.wait.map(|w| if w { "1" } else { "0" }).unwrap_or("none"),
                        cfg.authorized_keys.is_some(),
                        wifi_label.unwrap_or("none"),
                        cfg.crash_collector_url.is_some(),
                    );
                    Some(cfg)
                }
                Err(e) => {
                    eprintln!(
                        "[LIFERAFT] WARN could not read ESP config from {}: {e}",
                        esp.part_path.display()
                    );
                    None
                }
            }
        })
        .unwrap_or_default()
}

fn main() {
    if std::env::args().any(|arg| arg == "--contract-check") {
        println!("{}", run_contract_check());
        return;
    }

    init_early_linux();

    let params = parse_proc_cmdline();
    let profile = params
        .get("liferaft.profile")
        .cloned()
        .unwrap_or_else(|| "dev".to_string());

    let crash_mode = Path::new("/proc/vmcore").exists()
        || params
            .get("liferaft.mode")
            .map(|v| v == "crash")
            .unwrap_or(false);

    let mut boot_media: BootMediaStatus = if crash_mode {
        BootMediaStatus::CrashRecovery {
            reason: "node booted into crash-recovery kernel".to_string(),
        }
    } else {
        detect_boot_media_status_with_retry(40, 250)
    };

    // In crash mode, keep boot_media=CrashRecovery so every storage/ESP write
    // remains hard-blocked, while still locating the ESP read-only to load
    // network/Wi-Fi, authorized_keys, PKI, and config.env.
    let esp_cfg = load_esp_bootstrap_config(crash_mode, &boot_media);

    let mmc_bootstrap = esp_cfg.mmc_bootstrap.unwrap_or_else(|| {
        params
            .get("liferaft.mmc_bootstrap")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    });
    if !crash_mode {
        boot_media.apply_mmc_bootstrap_opt_in(mmc_bootstrap);
    }

    let proven_esp = boot_media.proven_esp();
    let is_usb_bootstrap = proven_esp.map(|e| e.is_usb_bootstrap).unwrap_or(false);
    let booted_disk = proven_esp.map(|e| e.disk_path.to_string_lossy().into_owned());
    let booted_esp_part = proven_esp.map(|e| e.part_path.to_string_lossy().into_owned());

    let ipxe_url = esp_cfg
        .ipxe_url
        .clone()
        .or_else(|| params.get("liferaft.ipxe_url").cloned());
    let ip_cfg = esp_cfg
        .static_ip
        .clone()
        .or_else(|| params.get("liferaft.ip").cloned());
    let gw_cfg = esp_cfg
        .gateway
        .clone()
        .or_else(|| params.get("liferaft.gw").cloned());
    let dns_cfg = esp_cfg
        .dns
        .clone()
        .or_else(|| params.get("liferaft.dns").cloned());
    let net_mac_cfg = esp_cfg
        .net_mac
        .clone()
        .or_else(|| params.get("liferaft.net_mac").cloned());

    let storage_policy = build_storage_policy(&boot_media, &esp_cfg, &params);

    // Establish networking BEFORE USB pre-flight & installer so link/IPv4/probe
    // checks run against real network state before any disk mutation.
    let prepared_wifi = prepare_wifi_config(&esp_cfg);
    let net_status = configure_network(
        ip_cfg.as_deref(),
        gw_cfg.as_deref(),
        dns_cfg.as_deref(),
        net_mac_cfg.as_deref(),
        is_usb_bootstrap,
        crash_mode,
        prepared_wifi.as_ref(),
    );

    if net_status.ipv4.is_some() {
        time::sync_clock_with_background_retry(esp_cfg.ntp_servers.clone());
    }

    let usb_mode = esp_cfg
        .usb_mode
        .or_else(|| {
            params
                .get("liferaft.usb_mode")
                .and_then(|v| UsbBootMode::parse(v))
        })
        .unwrap_or(UsbBootMode::Install);
    let preflight_require_net = esp_cfg.usb_preflight_net.unwrap_or_else(|| {
        params
            .get("liferaft.usb_preflight_net")
            .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
            .unwrap_or(true)
    });
    let preflight_probe_url = esp_cfg
        .preflight_probe_url
        .clone()
        .or_else(|| params.get("liferaft.preflight_probe_url").cloned());
    let preflight_cfg = PreflightConfig {
        mode: usb_mode,
        require_network: preflight_require_net,
        probe_url: preflight_probe_url,
        esp_size_mib: esp_cfg.usb_install_esp_mib.unwrap_or(DEFAULT_ESP_SIZE_MIB),
        target_disk_override: esp_cfg.usb_install_disk.clone(),
    };

    let mut live_ips = std::collections::HashMap::new();
    if let (Some(ref iface), Some(ref ip)) = (&net_status.iface, &net_status.ipv4) {
        live_ips.insert(iface.clone(), ip.clone());
    }
    let initial_storage = inspect_storage().ok();
    let initial_hw_inventory =
        collect_hardware_inventory(initial_storage.as_ref(), &boot_media, &live_ips);

    let mut initial_preflight: Option<PreflightReport> = None;
    if is_usb_bootstrap && !crash_mode {
        let live_net_summary = net_status.to_live_summary();
        let probe_res = if preflight_cfg.require_network && net_status.ipv4.is_some() {
            preflight_cfg
                .probe_url
                .as_deref()
                .map(|url| probe_url_reachability(url, Duration::from_secs(5)))
        } else {
            None
        };
        let report = evaluate_preflight(
            &preflight_cfg,
            &initial_hw_inventory,
            initial_storage.as_ref(),
            &boot_media,
            &live_net_summary,
            probe_res,
        );
        let summary = report.summary();
        println!(
            "[LIFERAFT] USB_PREFLIGHT mode={} passed={} network_ready={} required={}/{} warnings={} failures={}",
            report.mode.as_str(),
            report.passed,
            report.network_ready,
            summary.required_passed,
            summary.required_total,
            summary.warnings,
            report.failure_reasons.len(),
        );

        match usb_mode {
            UsbBootMode::Discover => {
                println!(
                    "[LIFERAFT] USB_DISCOVERY_MODE active (non-destructive; internal disks untouched)"
                );
            }
            UsbBootMode::Install => {
                if report.passed {
                    let guard_enabled = esp_cfg.usb_install_guard.unwrap_or_else(|| {
                        params
                            .get("liferaft.usb_install_guard")
                            .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
                            .unwrap_or(true)
                    });
                    let countdown_secs = esp_cfg.usb_install_countdown_secs.unwrap_or(5);
                    run_usb_installer(
                        &profile,
                        &boot_media,
                        &esp_cfg,
                        &storage_policy,
                        &live_net_summary,
                        &report,
                        UsbInstallerGuard {
                            enabled: guard_enabled,
                            countdown_secs,
                        },
                    );
                } else {
                    log_preflight_blocked(&report);
                }
            }
        }
        initial_preflight = Some(report);
    }

    let boot_mode = if crash_mode {
        "crash"
    } else if is_usb_bootstrap && usb_mode == UsbBootMode::Discover {
        "usb-discovery"
    } else if is_usb_bootstrap {
        "usb-installer-fallback"
    } else {
        "normal"
    }
    .to_string();

    let wait_only = crash_mode
        || is_usb_bootstrap
        || esp_cfg.wait.unwrap_or_else(|| {
            params
                .get("liferaft.wait")
                .map(|v| v == "1")
                .unwrap_or(false)
        });

    println!(
        "[LIFERAFT] READY arch={} profile={} mode={} booted_disk={} ipxe_url={}",
        std::env::consts::ARCH,
        profile,
        boot_mode,
        booted_disk.as_deref().unwrap_or("unknown"),
        ipxe_url.as_deref().unwrap_or("none")
    );

    let ssh_mode = if profile == "dev" {
        start_dropbear_if_present(esp_cfg.authorized_keys.as_deref())
    } else {
        "disabled".to_string()
    };

    let crash_collector_cfg = CrashCollectorConfig::from_esp_and_cmdline(&esp_cfg, &params);
    let crash_ctrl = Arc::new(CrashUploadController::new(crash_collector_cfg));

    let crash_report = if crash_mode {
        let report = collect_crash_report();
        println!(
            "[LIFERAFT] CRASH_MODE_DETECTED vmcore_present={} vmcore_bytes={} vmcore_elf_valid={} vmcoreinfo_present={} vmcore_dmesg_bytes={} pstore_count={} context_present={} collector_configured={}",
            report.vmcore_present,
            report.vmcore_bytes,
            report.vmcore_elf_valid,
            report.vmcoreinfo.is_some(),
            report.vmcore_dmesg.as_ref().map_or(0, String::len),
            report.pstore_files.len(),
            report.crash_context.is_some(),
            crash_ctrl.config.is_configured(),
        );
        Some(report)
    } else {
        None
    };

    let api_auth =
        resolve_api_auth_mode(&profile, &esp_cfg, &params, Path::new("/etc/liferaft/pki"));
    let api_mode = api_auth.mode_label().to_string();
    let initial_state = if let ApiAuthMode::DisabledMissingPki { ref reason } = api_auth {
        eprintln!("[LIFERAFT] ERROR {reason}");
        "error:missing-pki".to_string()
    } else if crash_mode {
        "crash-recovery".to_string()
    } else {
        "ready".to_string()
    };

    let status = Arc::new(Mutex::new(AgentStatus {
        name: "liferaft-agent",
        version: env!("CARGO_PKG_VERSION"),
        arch: std::env::consts::ARCH,
        profile: profile.clone(),
        boot_mode: boot_mode.clone(),
        booted_disk: booted_disk.clone(),
        booted_esp: booted_esp_part,
        boot_media: boot_media.clone(),
        api_mode,
        ssh_mode: ssh_mode.clone(),
        network: net_status.clone(),
        ipxe_url: ipxe_url.clone(),
        state: initial_state,
        boot: BootStatus::default(),
        crash_report,
        crash_upload: if crash_mode {
            Some(crash_ctrl.snapshot())
        } else {
            None
        },
        preflight: initial_preflight.as_ref().map(PreflightReport::summary),
    }));

    let boot_cfg =
        BootRuntimeConfig::from_env(&profile, &esp_cfg, &params, Path::new("/etc/liferaft/pki"));
    let (initial_boot_config, boot_config_persisted) =
        synthesize_initial_boot_config(&esp_cfg, ipxe_url.as_deref(), wait_only, &boot_cfg);
    if initial_boot_config.default_target.mode == BootTargetMode::Ipxe {
        if let Some(ref u) = initial_boot_config.default_target.ipxe_url {
            crate::state::lock_or_recover(&status).ipxe_url = Some(u.clone());
        }
    }
    let ctx = AgentContext {
        status: Arc::clone(&status),
        boot_media,
        storage_policy,
        storage_lock: Arc::new(Mutex::new(())),
        boot_cfg,
        boot_ctrl: Arc::new(BootController::new(
            initial_boot_config,
            boot_config_persisted,
        )),
        boot_in_flight: Arc::new(AtomicBool::new(false)),
        preflight_cfg,
        preflight_report: Arc::new(Mutex::new(initial_preflight.clone())),
        crash_ctrl,
    };

    print_console_banner(&ctx.status);
    if boot_mode == "usb-discovery" || boot_mode == "usb-installer-fallback" {
        let discovery_text =
            render_hardware_discovery_summary(&initial_hw_inventory, initial_preflight.as_ref());
        write_console(&discovery_text);
    }

    start_status_server(ctx.clone(), api_auth);

    if (is_usb_bootstrap || crash_mode || net_mac_cfg.is_some())
        && net_status.ipv4.is_none()
        && net_status.mode != "mac-pin-invalid"
    {
        let retry_secs = if crash_mode { 5 } else { 15 };
        spawn_background_network_retry(
            Arc::clone(&ctx.status),
            ip_cfg,
            gw_cfg,
            dns_cfg,
            net_mac_cfg.clone(),
            prepared_wifi,
            retry_secs,
        );
    }

    if crash_mode {
        println!("[LIFERAFT] CRASH_RECOVERY_READY addr=0.0.0.0:8443");
        spawn_crash_upload_and_autoreboot(ctx);
    } else {
        spawn_normal_pstore_harvest(ctx.clone());
        if !is_usb_bootstrap {
            let mac = net_status
                .mac
                .clone()
                .or_else(detect_primary_mac)
                .unwrap_or_else(|| "52:54:00:12:34:56".to_string());
            spawn_startup_boot_sequence(mac, ctx);
        }
    }

    println!("[LIFERAFT] CONTROL_LOOP_ACTIVE (awaiting SSH/HTTP)");
    loop {
        thread::sleep(Duration::from_secs(60));
    }
}

fn init_early_linux() {
    #[cfg(target_os = "linux")]
    {
        use liferaft_core::sys::{mount_flags, mount_fs};
        use std::process::Command;

        if std::env::var_os("PATH").is_none() {
            // Linux kernel envp_init does not set PATH for PID 1.
            std::env::set_var("PATH", "/sbin:/usr/sbin:/bin:/usr/bin");
        }

        let dirs = ["/proc", "/sys", "/dev", "/run", "/mnt", "/tmp", "/etc"];
        for d in dirs {
            let _ = std::fs::create_dir_all(d);
        }

        // Create each mountpoint immediately before mounting so nested mountpoints
        // (e.g. /dev/pts inside devtmpfs, /sys/fs/pstore inside sysfs) are not
        // hidden by mounting their parent virtual filesystem.
        let mounts = [
            ("proc", "/proc", "proc"),
            ("sysfs", "/sys", "sysfs"),
            ("devtmpfs", "/dev", "devtmpfs"),
            ("devpts", "/dev/pts", "devpts"),
            ("tmpfs", "/run", "tmpfs"),
            ("tmpfs", "/tmp", "tmpfs"),
            ("pstore", "/sys/fs/pstore", "pstore"),
        ];
        for (src, dst, fstype) in mounts {
            let _ = std::fs::create_dir_all(dst);
            let _ = mount_fs(src, Path::new(dst), fstype, mount_flags::NONE);
        }
        for d in ["/run/lvm", "/run/lock/lvm"] {
            let _ = std::fs::create_dir_all(d);
        }

        // Harden PID 1 stdout/stderr immediately after mounting devtmpfs so a
        // missing/phantom serial UART (e.g. uart:unknown ttyS0 returning EIO)
        // never triggers a fatal Rust println! panic (exitcode=0x00006500).
        let stdio_recovery = liferaft_core::sys::ensure_safe_pid1_stdio();
        console::init_console_mirror();
        if stdio_recovery.stdout_rebound.is_some() || stdio_recovery.stderr_rebound.is_some() {
            println!(
                "[LIFERAFT] PID1_STDIO_REBOUND stdout={} stderr={}",
                stdio_recovery.stdout_rebound.unwrap_or("unchanged"),
                stdio_recovery.stderr_rebound.unwrap_or("unchanged"),
            );
        }

        if Path::new("/sbin/init-modules.sh").exists() {
            let _ = Command::new("/bin/busybox")
                .args(["sh", "/sbin/init-modules.sh"])
                .status();
        }

        // Mount efivarfs after loading modules so LoaderDevicePartUUID is readable
        let efivars = Path::new("/sys/firmware/efi/efivars");
        if efivars.exists() {
            let _ = mount_fs("efivarfs", efivars, "efivarfs", mount_flags::NONE);
        }
    }
}
