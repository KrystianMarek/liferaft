mod boot;
mod tls;

use boot::{
    execute_ipxe_kexec, execute_ipxe_kexec_with_spec, execute_local_kexec,
    list_staged_local_targets, probe_ipxe_script, resolve_ipxe_chain_from_initial,
    resolve_kexec_request, resolve_local_from_boot_entry, stage_boot_target_live,
    BootInFlightGuard, BootRuntimeConfig, BootStatus, CountdownControl, IpxeProbeOutcome,
    IpxeRunOutcome, ResolvedKexecPlan, ResolvedLocalKexec, StageBootTargetRequest,
};
use liferaft_core::boot_config::{
    expand_boot_url, BootConfig, BootTargetEntry, BootTargetMode, DEFAULT_AUTO_BOOT_TIMEOUT_SECS,
};
use liferaft_core::bootstrap::{
    collect_source_assets_from_dir, execute_bootstrap_install_live, plan_bootstrap_install,
    probe_raw_disk_signature, select_install_target_disk, BootstrapConfigOverrides,
    BootstrapInstallError, BootstrapInstallRequest, CollectedBootstrapAssets, DEFAULT_ESP_SIZE_MIB,
};
use liferaft_core::esp::{
    detect_boot_media_status_with_retry, detect_booted_esp_with_retry, esp_for_readonly_config,
    read_esp_bootstrap_config, render_wpa_supplicant_conf, write_esp_boot_config, BootMediaStatus,
    BootedEsp, EspBootstrapConfig,
};
use liferaft_core::storage::{
    apply_plan_detailed, inspect_storage, plan_storage_with_policy, ApplyOutcome, ApplyReport,
    StoragePlan, StoragePolicy, StorageState, StorageTemplate,
};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tls::{
    build_mtls_server_config, discover_tls_bundle, extract_client_identity, ApiRole, ClientIdentity,
};

#[derive(Debug, Clone, Serialize)]
struct CrashReport {
    vmcore_present: bool,
    vmcore_bytes: u64,
    vmcore_elf_valid: bool,
    pstore_files: Vec<String>,
    crash_context: Option<serde_json::Value>,
    cmdline: String,
    dmesg_tail: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct NetworkStatus {
    iface: Option<String>,
    mac: Option<String>,
    ipv4: Option<String>,
    mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    wifi_ssid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wifi_detail: Option<String>,
}

#[derive(Debug, Clone)]
struct PreparedWifi {
    conf_path: String,
    ssid_label: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct AgentStatus {
    name: &'static str,
    version: &'static str,
    arch: &'static str,
    profile: String,
    boot_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    booted_disk: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    booted_esp: Option<String>,
    boot_media: BootMediaStatus,
    api_mode: String,
    ssh_mode: String,
    network: NetworkStatus,
    ipxe_url: Option<String>,
    state: String,
    boot: BootStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    crash_report: Option<CrashReport>,
}

struct BootController {
    config: Mutex<BootConfig>,
    persisted: AtomicBool,
    countdown: CountdownControl,
}

impl BootController {
    fn new(cfg: BootConfig, persisted: bool) -> Self {
        Self {
            config: Mutex::new(cfg),
            persisted: AtomicBool::new(persisted),
            countdown: CountdownControl::new(),
        }
    }
}

fn synthesize_initial_boot_config(
    esp_cfg: &EspBootstrapConfig,
    ipxe_url: Option<&str>,
    wait_only: bool,
    boot_cfg: &BootRuntimeConfig,
) -> (BootConfig, bool) {
    if let Some(ref persisted) = esp_cfg.boot_config {
        return (persisted.clone(), true);
    }
    if wait_only {
        return (BootConfig::default(), false);
    }
    if let Some(url) = ipxe_url {
        let cfg = BootConfig {
            default_target: BootTargetEntry {
                mode: BootTargetMode::Ipxe,
                ipxe_url: Some(url.to_string()),
                fallback_to_local: Some(boot_cfg.local_boot_fallback),
                source: if boot_cfg.local_boot_fallback {
                    boot_cfg.default_local_source.clone()
                } else {
                    None
                },
                expected_manifest_sha256: if boot_cfg.local_boot_fallback {
                    boot_cfg.default_local_manifest_sha256.clone()
                } else {
                    None
                },
            },
            next_boot: None,
            auto_boot_timeout_secs: Some(0),
        };
        return (cfg, false);
    }
    if boot_cfg.local_boot_fallback {
        let cfg = BootConfig {
            default_target: BootTargetEntry {
                mode: BootTargetMode::Local,
                source: boot_cfg.default_local_source.clone(),
                ipxe_url: None,
                fallback_to_local: None,
                expected_manifest_sha256: boot_cfg.default_local_manifest_sha256.clone(),
            },
            next_boot: None,
            auto_boot_timeout_secs: Some(0),
        };
        return (cfg, false);
    }
    (
        BootConfig {
            default_target: BootTargetEntry::default(),
            next_boot: None,
            auto_boot_timeout_secs: Some(DEFAULT_AUTO_BOOT_TIMEOUT_SECS),
        },
        false,
    )
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PowerResetRequest {
    #[serde(default)]
    action: Option<String>,
}

fn parse_power_reset_action(body: &str) -> Result<&'static str, String> {
    if body.trim().is_empty() {
        return Ok("reboot");
    }
    let req: PowerResetRequest = serde_json::from_str(body)
        .map_err(|e| format!("invalid POST /v1/power/reset JSON: {e}"))?;
    match req.action.as_deref().unwrap_or("reboot") {
        "reboot" => Ok("reboot"),
        "poweroff" => Ok("poweroff"),
        other => Err(format!(
            "unsupported power reset action '{other}' (expected 'reboot' or 'poweroff')"
        )),
    }
}

#[cfg(target_os = "linux")]
fn trigger_power_reset(action: &str) {
    unsafe {
        libc::sync();
        let cmd = if action == "poweroff" {
            libc::LINUX_REBOOT_CMD_POWER_OFF
        } else {
            libc::LINUX_REBOOT_CMD_RESTART
        };
        libc::reboot(cmd);
    }
}

#[cfg(not(target_os = "linux"))]
fn trigger_power_reset(action: &str) {
    println!("[LIFERAFT] POWER_RESET_SIMULATED action={action}");
}

fn persist_boot_config_live(
    boot_media: &BootMediaStatus,
    cfg: &BootConfig,
) -> Result<(), (&'static str, &'static str, String)> {
    if let Some(reason) = boot_media.mutation_refusal_reason() {
        return Err((
            "HTTP/1.1 422 Unprocessable Entity",
            "boot_media_unproven",
            reason,
        ));
    }
    let Some(esp) = boot_media.proven_esp() else {
        return Err((
            "HTTP/1.1 422 Unprocessable Entity",
            "boot_media_unproven",
            "booted ESP identity is not proven".to_string(),
        ));
    };
    if esp.is_usb_bootstrap {
        return Err((
            "HTTP/1.1 422 Unprocessable Entity",
            "booted_usb_protected",
            format!(
                "refusing to write boot-config.json onto USB bootstrap disk {}",
                esp.disk_path.display()
            ),
        ));
    }
    write_esp_boot_config(&esp.part_path, Path::new("/run/liferaft-esp-rw"), cfg).map_err(|e| {
        (
            "HTTP/1.1 500 Internal Server Error",
            "internal_error",
            format!("failed to persist /liferaft/boot-config.json to ESP: {e}"),
        )
    })
}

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
    let config_esp = resolve_readonly_config_esp(crash_mode, &boot_media, || {
        detect_booted_esp_with_retry(20, 250)
    });
    let esp_cfg: EspBootstrapConfig = config_esp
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
                        "[LIFERAFT] ESP_CONFIG_LOADED part={} matched_by={} transport={} sector_size={} usb={} ipxe_override={} wait_override={} keys={} wifi_ssid={}",
                        esp.part_path.display(),
                        esp.matched_by,
                        esp.transport.as_str(),
                        esp.sector_size,
                        esp.is_usb_bootstrap,
                        cfg.ipxe_url.as_deref().unwrap_or("none"),
                        cfg.wait.map(|w| if w { "1" } else { "0" }).unwrap_or("none"),
                        cfg.authorized_keys.is_some(),
                        wifi_label.unwrap_or("none"),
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
        .unwrap_or_default();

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

    let storage_policy = build_storage_policy(&boot_media, &esp_cfg, &params);
    if is_usb_bootstrap && !crash_mode {
        let guard_enabled = esp_cfg.usb_install_guard.unwrap_or_else(|| {
            params
                .get("liferaft.usb_install_guard")
                .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
                .unwrap_or(true)
        });
        let countdown_secs = esp_cfg.usb_install_countdown_secs.unwrap_or(5);
        // Destructive USB installer: flushes the internal drive, installs liferaft to
        // Partition 1 ESP, verifies SHA-256, and auto-reboots into the internal drive.
        // Only returns if installation could not proceed (e.g. 0 or >1 ambiguous disks).
        run_usb_installer(
            &profile,
            &boot_media,
            &esp_cfg,
            &storage_policy,
            guard_enabled,
            countdown_secs,
        );
    }

    let boot_mode = if crash_mode {
        "crash"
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

    let prepared_wifi = prepare_wifi_config(&esp_cfg);
    let net_status = configure_network(
        ip_cfg.as_deref(),
        gw_cfg.as_deref(),
        dns_cfg.as_deref(),
        is_usb_bootstrap,
        crash_mode,
        prepared_wifi.as_ref(),
    );

    let ssh_mode = if profile == "dev" {
        start_dropbear_if_present(esp_cfg.authorized_keys.as_deref())
    } else {
        "disabled".to_string()
    };

    let crash_report = if crash_mode {
        let report = collect_crash_report();
        println!(
            "[LIFERAFT] CRASH_MODE_DETECTED vmcore_present={} vmcore_bytes={} vmcore_elf_valid={} pstore_count={} context_present={}",
            report.vmcore_present,
            report.vmcore_bytes,
            report.vmcore_elf_valid,
            report.pstore_files.len(),
            report.crash_context.is_some()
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
    }));

    let boot_cfg =
        BootRuntimeConfig::from_env(&profile, &esp_cfg, &params, Path::new("/etc/liferaft/pki"));
    let (initial_boot_config, boot_config_persisted) =
        synthesize_initial_boot_config(&esp_cfg, ipxe_url.as_deref(), wait_only, &boot_cfg);
    if initial_boot_config.default_target.mode == BootTargetMode::Ipxe {
        if let Some(ref u) = initial_boot_config.default_target.ipxe_url {
            status.lock().unwrap().ipxe_url = Some(u.clone());
        }
    }
    let boot_ctrl = Arc::new(BootController::new(
        initial_boot_config,
        boot_config_persisted,
    ));
    let boot_in_flight = Arc::new(AtomicBool::new(false));

    print_console_banner(&status);

    start_status_server(
        Arc::clone(&status),
        boot_media.clone(),
        storage_policy.clone(),
        boot_cfg.clone(),
        Arc::clone(&boot_ctrl),
        Arc::clone(&boot_in_flight),
        api_auth,
    );

    if (is_usb_bootstrap || crash_mode) && net_status.ipv4.is_none() {
        let retry_secs = if crash_mode { 5 } else { 15 };
        spawn_background_network_retry(
            Arc::clone(&status),
            ip_cfg.clone(),
            gw_cfg.clone(),
            dns_cfg.clone(),
            prepared_wifi.clone(),
            retry_secs,
        );
    }

    if crash_mode {
        println!("[LIFERAFT] CRASH_RECOVERY_READY addr=0.0.0.0:8443");
    } else if !is_usb_bootstrap {
        let mac = detect_primary_mac().unwrap_or_else(|| "52:54:00:12:34:56".to_string());
        spawn_startup_boot_sequence(
            mac,
            Arc::clone(&status),
            boot_media.clone(),
            storage_policy.clone(),
            boot_cfg.clone(),
            Arc::clone(&boot_ctrl),
            Arc::clone(&boot_in_flight),
        );
    }

    println!("[LIFERAFT] CONTROL_LOOP_ACTIVE (awaiting SSH/HTTP)");
    loop {
        thread::sleep(Duration::from_secs(60));
    }
}

fn write_console(msg: &str) {
    print!("{msg}");
    let _ = std::io::stdout().flush();
    if let Ok(mut tty0) = std::fs::OpenOptions::new().write(true).open("/dev/tty0") {
        let _ = tty0.write_all(msg.as_bytes());
        let _ = tty0.flush();
    }
}

fn format_gib_mib(bytes: u64) -> String {
    let mib = bytes / (1024 * 1024);
    if mib >= 1024 {
        format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else {
        format!("{mib} MiB")
    }
}

#[allow(clippy::too_many_arguments)]
fn render_usb_installer_screen(
    version: &str,
    arch: &str,
    profile: &str,
    source_esp: &str,
    source_label: &str,
    target_disk: &str,
    target_transport: &str,
    target_size_bytes: u64,
    esp_size_mib: u64,
    existing_summary: &str,
    assets_summary: &str,
    guard_enabled: bool,
    countdown_secs: u64,
) -> String {
    let mode_line = if guard_enabled {
        format!("GUARDED — Press ENTER to ERASE {target_disk} and install liferaft")
    } else {
        format!("AUTO-FLASH — Erasing {target_disk} in {countdown_secs}s (unattended)")
    };
    format!(
        concat!(
            "\n",
            "############################################################\n",
            "#         LIFERAFT USB INSTALLER  [DESTRUCTIVE]            #\n",
            "#    Flushes internal drive & installs liferaft to ESP     #\n",
            "############################################################\n",
            "  Version : {version} ({arch}, profile={profile})\n",
            "  Source  : {source_esp} ({source_label})\n",
            "  Target  : {target_disk} ({target_transport}, {target_size}) -> {esp_size_mib} MiB FAT32 ESP\n",
            "  Erase   : {existing_summary}\n",
            "  Assets  : {assets_summary}\n",
            "  Mode    : {mode_line}\n",
            "############################################################\n",
        ),
        version = version,
        arch = arch,
        profile = profile,
        source_esp = source_esp,
        source_label = source_label,
        target_disk = target_disk,
        target_transport = target_transport,
        target_size = format_gib_mib(target_size_bytes),
        esp_size_mib = esp_size_mib,
        existing_summary = existing_summary,
        assets_summary = assets_summary,
        mode_line = mode_line,
    )
}

fn render_console_banner(s: &AgentStatus, disks_summary: &str) -> String {
    let header = match s.boot_mode.as_str() {
        "crash" => "  LIFERAFT CRASH RECOVERY  [DIAGNOSTICS ACTIVE]",
        "usb-installer-fallback" => "  LIFERAFT USB INSTALLER   [BLOCKED / DIAGNOSTICS]",
        _ => "  LIFERAFT READY  [INTERNAL ESP — PROTECTED]",
    };
    let booted_note = if s.boot_mode == "normal" {
        " (PROTECTED — ESP immutable)"
    } else {
        ""
    };
    let net_mode_display = match &s.network.wifi_ssid {
        Some(ssid) => format!("{}, ssid={ssid}", s.network.mode),
        None => s.network.mode.clone(),
    };
    let api_display = match s.api_mode.as_str() {
        "https-mtls" => format!(
            "https://{}:8443 (mTLS)",
            s.network.ipv4.as_deref().unwrap_or("0.0.0.0")
        ),
        "disabled-missing-pki" => "DISABLED (missing/invalid mTLS PKI)".to_string(),
        other => format!(
            "http://{}:8443 ({other})",
            s.network.ipv4.as_deref().unwrap_or("0.0.0.0")
        ),
    };
    let wifi_diag_line = s
        .network
        .wifi_detail
        .as_deref()
        .map(|d| format!("  WiFiDiag: {d}\n"))
        .unwrap_or_default();
    let ipxe_display = s
        .ipxe_url
        .as_deref()
        .unwrap_or("none (awaiting remote orchestration / iPXE / CAPI)");
    format!(
        concat!(
            "\n",
            "============================================================\n",
            "{header}\n",
            "============================================================\n",
            "  Version : {version} ({arch}, profile={profile}, mode={mode})\n",
            "  Booted  : disk={disk} esp={esp}{booted_note}\n",
            "  Network : iface={iface} mac={mac} ip={ip} ({net_mode})\n",
            "{wifi_diag_line}",
            "  API/SSH : {api}  |  ssh={ssh} (port 22)\n",
            "  Storage : {disks}\n",
            "  iPXE    : {ipxe}\n",
            "============================================================\n",
        ),
        header = header,
        version = s.version,
        arch = s.arch,
        profile = s.profile,
        mode = s.boot_mode,
        disk = s.booted_disk.as_deref().unwrap_or("unknown"),
        esp = s.booted_esp.as_deref().unwrap_or("unknown"),
        booted_note = booted_note,
        iface = s.network.iface.as_deref().unwrap_or("none"),
        mac = s.network.mac.as_deref().unwrap_or("unknown"),
        ip = s.network.ipv4.as_deref().unwrap_or("pending"),
        net_mode = net_mode_display,
        wifi_diag_line = wifi_diag_line,
        api = api_display,
        ssh = s.ssh_mode,
        disks = disks_summary,
        ipxe = ipxe_display,
    )
}

fn summarize_disks_fast() -> String {
    let Ok(entries) = std::fs::read_dir("/sys/block") else {
        return "unknown".to_string();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| {
            !n.starts_with("loop")
                && !n.starts_with("ram")
                && !n.starts_with("dm-")
                && !n.starts_with("zram")
                && !n.starts_with("sr")
        })
        .collect();
    names.sort();
    let mut items = Vec::new();
    for name in names {
        let sectors: u64 = std::fs::read_to_string(format!("/sys/block/{name}/size"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        if sectors == 0 {
            continue;
        }
        let kind = liferaft_core::esp::detect_disk_transport(&name).as_str();
        items.push(format!(
            "/dev/{name}({kind},{})",
            format_gib_mib(sectors * 512)
        ));
    }
    if items.is_empty() {
        "none".to_string()
    } else {
        items.join(", ")
    }
}

fn print_console_banner(status: &Arc<Mutex<AgentStatus>>) {
    let s = status.lock().unwrap().clone();
    let disks_summary = summarize_disks_fast();
    let banner = render_console_banner(&s, &disks_summary);
    write_console(&banner);
}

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
    spawn_reader(Box::new(std::io::stdin()), Arc::clone(&triggered));

    while !triggered.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(100));
    }
}

fn reboot_system_now() {
    #[cfg(target_os = "linux")]
    {
        unsafe {
            libc::sync();
            libc::reboot(libc::LINUX_REBOOT_CMD_RESTART);
        }
    }
}

fn describe_existing_disk_contents(
    state: &StorageState,
    disk: &liferaft_core::storage::DiskInfo,
) -> String {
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

fn run_usb_installer(
    profile: &str,
    boot_media: &BootMediaStatus,
    esp_cfg: &EspBootstrapConfig,
    storage_policy: &StoragePolicy,
    guard_enabled: bool,
    countdown_secs: u64,
) {
    let Some(source_esp) = boot_media.proven_esp() else {
        return;
    };

    let fail_installer = |reason: &str| {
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
    };

    let state = match inspect_storage() {
        Ok(s) => s,
        Err(e) => {
            fail_installer(&format!("storage inspection failed: {e}"));
            return;
        }
    };

    let target_disk =
        match select_install_target_disk(&state, boot_media, esp_cfg.usb_install_disk.as_deref()) {
            Ok(d) => d.clone(),
            Err(e) => {
                fail_installer(&e.to_string());
                return;
            }
        };

    let esp_size_mib = esp_cfg.usb_install_esp_mib.unwrap_or(DEFAULT_ESP_SIZE_MIB);
    let allow_insecure_dev_api = if profile == "dev" {
        esp_cfg.allow_insecure_dev_api
    } else {
        None
    };

    let install_req = BootstrapInstallRequest {
        target_disk: target_disk.path.clone(),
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
    };

    let assets = match collect_live_usb_bootstrap_assets(boot_media, &install_req) {
        Ok(a) => a,
        Err(e) => {
            fail_installer(&format!("failed to read USB installer assets: {e}"));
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
            fail_installer(&e.to_string());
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

    let screen = render_usb_installer_screen(
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH,
        profile,
        &source_esp.part_path.to_string_lossy(),
        &source_esp.part_name,
        &target_disk.path,
        target_disk.transport.as_str(),
        target_disk.size_bytes,
        esp_size_mib,
        &existing_summary,
        &assets_summary,
        guard_enabled,
        countdown_secs,
    );
    write_console(&screen);

    let mode_label = if guard_enabled { "guarded" } else { "auto" };
    println!(
        "[LIFERAFT] USB_INSTALL_PROMPT target={} mode={mode_label} esp_mib={esp_size_mib}",
        target_disk.path
    );
    let _ = std::io::stdout().flush();

    if guard_enabled {
        write_console(&format!(
            "\n>>> WARNING: ALL DATA ON {} WILL BE ERASED. Press ENTER to proceed... ",
            target_disk.path
        ));
        wait_for_enter_keypress();
        write_console("\n[LIFERAFT] USB_INSTALL_CONFIRMED proceeding...\n");
    } else if countdown_secs > 0 {
        for remaining in (1..=countdown_secs).rev() {
            write_console(&format!(
                "[LIFERAFT] AUTO-FLASH erasing {} in {remaining}s...\n",
                target_disk.path
            ));
            thread::sleep(Duration::from_secs(1));
        }
    }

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
            fail_installer(&format!("installation failed: {e}"));
        }
    }
}

fn collect_crash_report() -> CrashReport {
    let vmcore_path = Path::new("/proc/vmcore");
    let vmcore_present = vmcore_path.exists();
    let vmcore_bytes = std::fs::metadata(vmcore_path).map(|m| m.len()).unwrap_or(0);
    let vmcore_elf_valid = if vmcore_present {
        std::fs::File::open(vmcore_path)
            .and_then(|mut f| {
                let mut magic = [0u8; 4];
                f.read_exact(&mut magic)?;
                Ok(magic == [0x7f, b'E', b'L', b'F'])
            })
            .unwrap_or(false)
    } else {
        false
    };

    let mut pstore_files = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/sys/fs/pstore") {
        for entry in entries.flatten() {
            if let Ok(name) = entry.file_name().into_string() {
                pstore_files.push(name);
            }
        }
        pstore_files.sort();
    }

    let crash_context = std::fs::read_to_string("/etc/liferaft/crash-context.json")
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());

    let cmdline = std::fs::read_to_string("/proc/cmdline")
        .unwrap_or_default()
        .trim()
        .to_string();

    let dmesg_tail = Command::new("/bin/busybox")
        .arg("dmesg")
        .output()
        .ok()
        .map(|o| {
            let text = String::from_utf8_lossy(&o.stdout);
            let lines: Vec<String> = text.lines().map(ToString::to_string).collect();
            let start = lines.len().saturating_sub(30);
            lines[start..].to_vec()
        })
        .unwrap_or_default();

    CrashReport {
        vmcore_present,
        vmcore_bytes,
        vmcore_elf_valid,
        pstore_files,
        crash_context,
        cmdline,
        dmesg_tail,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_local_with_countdown(
    local_spec: ResolvedLocalKexec,
    timeout_secs: Option<u64>,
    gen: u64,
    mac: &str,
    status: &Arc<Mutex<AgentStatus>>,
    boot_media: &BootMediaStatus,
    storage_policy: &StoragePolicy,
    boot_cfg: &BootRuntimeConfig,
    boot_ctrl: &Arc<BootController>,
    boot_in_flight: &Arc<AtomicBool>,
) {
    let target_desc = format!("local:{}", local_spec.source.describe());
    let Some(secs) = timeout_secs else {
        println!("[LIFERAFT] AUTO_BOOT_HOLD target={target_desc} reason=timeout-null");
        let mut s = status.lock().unwrap();
        s.state = "held".to_string();
        s.boot.mark_held();
        boot_ctrl.countdown.finish(gen);
        return;
    };

    if secs > 0 {
        {
            let mut s = status.lock().unwrap();
            s.state = format!("countdown:{target_desc}");
            s.boot.mark_countdown("local", &target_desc, secs);
        }
        write_console(&format!(
            "\n[LIFERAFT] AUTO_BOOT_COUNTDOWN remaining={secs}s target={target_desc} (POST /v1/boot/hold to pause)\n"
        ));
        for rem in (1..=secs).rev() {
            if boot_ctrl.countdown.is_cancelled(gen) {
                println!("[LIFERAFT] AUTO_BOOT_CANCELLED remaining={rem}s target={target_desc}");
                return;
            }
            {
                let mut s = status.lock().unwrap();
                s.boot.update_countdown(rem);
            }
            if rem != secs && (rem % 5 == 0 || rem <= 5) {
                write_console(&format!(
                    "[LIFERAFT] AUTO_BOOT_COUNTDOWN remaining={rem}s target={target_desc}\n"
                ));
            }
            for _ in 0..10 {
                if boot_ctrl.countdown.is_cancelled(gen) {
                    println!(
                        "[LIFERAFT] AUTO_BOOT_CANCELLED remaining={rem}s target={target_desc}"
                    );
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
        if boot_ctrl.countdown.is_cancelled(gen) {
            println!("[LIFERAFT] AUTO_BOOT_CANCELLED remaining=0s target={target_desc}");
            return;
        }
    }

    boot_ctrl.countdown.finish(gen);
    let Some(_guard) = BootInFlightGuard::try_acquire(boot_in_flight) else {
        println!("[LIFERAFT] AUTO_BOOT_SKIPPED reason=boot-already-in-flight");
        return;
    };
    run_boot_plan(
        ResolvedKexecPlan::Local(local_spec),
        mac,
        status,
        boot_media,
        storage_policy,
        boot_cfg,
    );
}

fn spawn_startup_boot_sequence(
    mac: String,
    status: Arc<Mutex<AgentStatus>>,
    boot_media: BootMediaStatus,
    storage_policy: StoragePolicy,
    boot_cfg: BootRuntimeConfig,
    boot_ctrl: Arc<BootController>,
    boot_in_flight: Arc<AtomicBool>,
) {
    let (entry, timeout_secs, was_next_boot) = {
        let mut cfg = boot_ctrl.config.lock().unwrap();
        let timeout = cfg.auto_boot_timeout_secs;
        if let Some(next) = cfg.next_boot.take() {
            let updated = cfg.clone();
            drop(cfg);
            println!(
                "[LIFERAFT] NEXT_BOOT_CONSUMED target={}",
                next.describe(&mac, std::env::consts::ARCH)
            );
            if let Err((_, _, e)) = persist_boot_config_live(&boot_media, &updated) {
                eprintln!("[LIFERAFT] WARN failed to clear nextBoot on ESP: {e}");
            }
            (next, timeout, true)
        } else {
            (cfg.default_target.clone(), timeout, false)
        }
    };

    if entry.mode == BootTargetMode::None {
        return;
    }

    let gen = boot_ctrl.countdown.begin();
    let _ = thread::Builder::new()
        .name("startup-boot".to_string())
        .spawn(move || {
            // Give the HTTP listener a tiny window to bind so /v1/boot/status is immediately reachable.
            thread::sleep(Duration::from_millis(150));
            if boot_ctrl.countdown.is_cancelled(gen) {
                return;
            }
            println!(
                "[LIFERAFT] STARTUP_BOOT_BEGIN source={} target={} timeout={:?}",
                if was_next_boot { "nextBoot" } else { "defaultTarget" },
                entry.describe(&mac, std::env::consts::ARCH),
                timeout_secs
            );

            match entry.mode {
                BootTargetMode::None => {
                    boot_ctrl.countdown.finish(gen);
                }
                BootTargetMode::Local => match resolve_local_from_boot_entry(&entry, &boot_cfg) {
                    Ok(local_spec) => {
                        run_local_with_countdown(
                            local_spec,
                            timeout_secs,
                            gen,
                            &mac,
                            &status,
                            &boot_media,
                            &storage_policy,
                            &boot_cfg,
                            &boot_ctrl,
                            &boot_in_flight,
                        );
                    }
                    Err(err) => {
                        boot_ctrl.countdown.finish(gen);
                        eprintln!("[LIFERAFT] ERROR local boot target unavailable: {err}");
                        let mut s = status.lock().unwrap();
                        s.boot.mark_failed(&err);
                        s.state = format!("error:{err}");
                    }
                },
                BootTargetMode::Ipxe => {
                    let raw_url = entry.ipxe_url.clone().unwrap_or_default();
                    let expanded = expand_boot_url(&raw_url, &mac, std::env::consts::ARCH);
                    {
                        let mut s = status.lock().unwrap();
                        s.state = format!("probing-ipxe:{expanded}");
                        s.boot.mark_probing(&expanded);
                    }
                    println!("[LIFERAFT] SMEE_PROBE_START url={expanded} mac={mac}");
                    let outcome = probe_ipxe_script(&raw_url, &mac);
                    if boot_ctrl.countdown.is_cancelled(gen) {
                        println!("[LIFERAFT] SMEE_PROBE_CANCELLED_BY_HOLD");
                        return;
                    }

                    let fallback_enabled = entry.fallback_to_local.unwrap_or(false);
                    match outcome {
                        IpxeProbeOutcome::Script { url, body } => {
                            println!("[LIFERAFT] SMEE_PROBE_OK status=200 url={url}");
                            {
                                let mut s = status.lock().unwrap();
                                s.boot.set_probe_result("http-200");
                            }
                            match resolve_ipxe_chain_from_initial(
                                &url,
                                &body,
                                &mac,
                                boot_cfg.download_timeout,
                            ) {
                                Ok(Some(boot_spec)) => {
                                    boot_ctrl.countdown.finish(gen);
                                    let Some(_guard) =
                                        BootInFlightGuard::try_acquire(&boot_in_flight)
                                    else {
                                        return;
                                    };
                                    {
                                        let mut s = status.lock().unwrap();
                                        s.state = format!("fetching-ipxe:{url}");
                                        s.boot.mark_fetching(&url);
                                    }
                                    let mut on_progress = |phase: &str, bytes: u64| {
                                        let mut s = status.lock().unwrap();
                                        match phase {
                                            "fetching" => {
                                                if bytes > 0 {
                                                    s.boot.add_bytes(bytes);
                                                } else {
                                                    s.boot.mark_fetching(&url);
                                                }
                                            }
                                            "loading" => {
                                                s.state = format!("kexec-loading:{url}");
                                                s.boot.mark_loading(None);
                                            }
                                            "booting" => {
                                                s.state = format!("kexec-booting:{url}");
                                                s.boot.mark_booting();
                                            }
                                            _ => {}
                                        }
                                    };
                                    if let Err(err) = execute_ipxe_kexec_with_spec(
                                        &boot_spec,
                                        &boot_cfg,
                                        &mut on_progress,
                                    ) {
                                        eprintln!("[LIFERAFT] ERROR ipxe/kexec failed: {err}");
                                        drop(_guard);
                                        if fallback_enabled {
                                            if let Ok(local_spec) =
                                                resolve_local_from_boot_entry(&entry, &boot_cfg)
                                            {
                                                let gen2 = boot_ctrl.countdown.begin();
                                                run_local_with_countdown(
                                                    local_spec,
                                                    timeout_secs,
                                                    gen2,
                                                    &mac,
                                                    &status,
                                                    &boot_media,
                                                    &storage_policy,
                                                    &boot_cfg,
                                                    &boot_ctrl,
                                                    &boot_in_flight,
                                                );
                                                return;
                                            }
                                        }
                                        let mut s = status.lock().unwrap();
                                        s.state = format!("error:{err}");
                                        s.boot.mark_failed(err);
                                    }
                                }
                                Ok(None) => {
                                    println!("[LIFERAFT] SMEE_PROBE_EXIT url={url}");
                                    {
                                        let mut s = status.lock().unwrap();
                                        s.boot.set_probe_result("ipxe-exit");
                                    }
                                    if fallback_enabled {
                                        match resolve_local_from_boot_entry(&entry, &boot_cfg) {
                                            Ok(local_spec) => {
                                                println!(
                                                    "[LIFERAFT] IPXE_IMMEDIATE_LOCAL_FALLBACK reason=ipxe-exit source={}",
                                                    local_spec.source.describe()
                                                );
                                                // Immediate 0s kexec into verified local target.
                                                run_local_with_countdown(
                                                    local_spec,
                                                    Some(0),
                                                    gen,
                                                    &mac,
                                                    &status,
                                                    &boot_media,
                                                    &storage_policy,
                                                    &boot_cfg,
                                                    &boot_ctrl,
                                                    &boot_in_flight,
                                                );
                                            }
                                            Err(err) => {
                                                boot_ctrl.countdown.finish(gen);
                                                let mut s = status.lock().unwrap();
                                                s.state = format!("error:{err}");
                                                s.boot.mark_failed(err);
                                            }
                                        }
                                    } else {
                                        boot_ctrl.countdown.finish(gen);
                                        let mut s = status.lock().unwrap();
                                        s.state = "ready".to_string();
                                        s.boot.mark_held();
                                    }
                                }
                                Err(err) => {
                                    eprintln!("[LIFERAFT] ERROR ipxe eval/chain failed: {err}");
                                    if fallback_enabled {
                                        if let Ok(local_spec) =
                                            resolve_local_from_boot_entry(&entry, &boot_cfg)
                                        {
                                            run_local_with_countdown(
                                                local_spec,
                                                timeout_secs,
                                                gen,
                                                &mac,
                                                &status,
                                                &boot_media,
                                                &storage_policy,
                                                &boot_cfg,
                                                &boot_ctrl,
                                                &boot_in_flight,
                                            );
                                            return;
                                        }
                                    }
                                    boot_ctrl.countdown.finish(gen);
                                    let mut s = status.lock().unwrap();
                                    s.state = format!("error:{err}");
                                    s.boot.mark_failed(err);
                                }
                            }
                        }
                        IpxeProbeOutcome::NotAllowed { url, status: code } => {
                            println!(
                                "[LIFERAFT] SMEE_PROBE_DENIED status={code} url={url} fallback_local={fallback_enabled}"
                            );
                            {
                                let mut s = status.lock().unwrap();
                                s.boot.set_probe_result(format!("http-{code}"));
                            }
                            if fallback_enabled {
                                match resolve_local_from_boot_entry(&entry, &boot_cfg) {
                                    Ok(local_spec) => {
                                        println!(
                                            "[LIFERAFT] IPXE_IMMEDIATE_LOCAL_FALLBACK reason=http-{code} source={}",
                                            local_spec.source.describe()
                                        );
                                        // Smee explicitly answered 403/404 -> 0s wait, immediate verified local kexec!
                                        run_local_with_countdown(
                                            local_spec,
                                            Some(0),
                                            gen,
                                            &mac,
                                            &status,
                                            &boot_media,
                                            &storage_policy,
                                            &boot_cfg,
                                            &boot_ctrl,
                                            &boot_in_flight,
                                        );
                                    }
                                    Err(err) => {
                                        boot_ctrl.countdown.finish(gen);
                                        eprintln!(
                                            "[LIFERAFT] ERROR local fallback unavailable: {err}"
                                        );
                                        let mut s = status.lock().unwrap();
                                        s.state = format!("error:{err}");
                                        s.boot.mark_failed(err);
                                    }
                                }
                            } else {
                                boot_ctrl.countdown.finish(gen);
                                let mut s = status.lock().unwrap();
                                s.state = "ready".to_string();
                                s.boot.mark_held();
                            }
                        }
                        IpxeProbeOutcome::Unreachable { url, reason } => {
                            println!(
                                "[LIFERAFT] SMEE_PROBE_UNREACHABLE url={url} reason={reason} fallback_local={fallback_enabled}"
                            );
                            {
                                let mut s = status.lock().unwrap();
                                s.boot.set_probe_result("unreachable");
                            }
                            if fallback_enabled {
                                match resolve_local_from_boot_entry(&entry, &boot_cfg) {
                                    Ok(local_spec) => {
                                        // Smee unreachable -> start non-blocking autoBootTimeoutSecs countdown (default 30s)!
                                        run_local_with_countdown(
                                            local_spec,
                                            timeout_secs,
                                            gen,
                                            &mac,
                                            &status,
                                            &boot_media,
                                            &storage_policy,
                                            &boot_cfg,
                                            &boot_ctrl,
                                            &boot_in_flight,
                                        );
                                    }
                                    Err(err) => {
                                        boot_ctrl.countdown.finish(gen);
                                        eprintln!(
                                            "[LIFERAFT] ERROR local fallback unavailable: {err}"
                                        );
                                        let mut s = status.lock().unwrap();
                                        s.state = format!("error:{err}");
                                        s.boot.mark_failed(err);
                                    }
                                }
                            } else {
                                boot_ctrl.countdown.finish(gen);
                                let mut s = status.lock().unwrap();
                                s.state = format!("error:smee-unreachable:{reason}");
                                s.boot.mark_failed(format!("Smee unreachable: {reason}"));
                            }
                        }
                    }
                }
            }
        });
}

fn run_boot_plan(
    plan: ResolvedKexecPlan,
    mac: &str,
    status: &Arc<Mutex<AgentStatus>>,
    boot_media: &BootMediaStatus,
    storage_policy: &StoragePolicy,
    boot_cfg: &BootRuntimeConfig,
) {
    match plan {
        ResolvedKexecPlan::Ipxe {
            url,
            dtb_url,
            fallback_local,
        } => {
            {
                let mut s = status.lock().unwrap();
                s.state = format!("fetching-ipxe:{url}");
                s.boot.mark_fetching(&url);
            }
            let mut on_progress = |phase: &str, bytes: u64| {
                let mut s = status.lock().unwrap();
                match phase {
                    "fetching" => {
                        if bytes > 0 {
                            s.boot.add_bytes(bytes);
                        } else {
                            s.boot.mark_fetching(&url);
                        }
                    }
                    "loading" => {
                        s.state = format!("kexec-loading:{url}");
                        s.boot.mark_loading(None);
                    }
                    "booting" => {
                        s.state = format!("kexec-booting:{url}");
                        s.boot.mark_booting();
                    }
                    _ => {}
                }
            };
            match execute_ipxe_kexec(&url, dtb_url.as_deref(), mac, boot_cfg, &mut on_progress) {
                Ok(IpxeRunOutcome::Booted) => {}
                Ok(IpxeRunOutcome::Held) => {
                    if let Some(local_spec) = fallback_local {
                        println!(
                            "[LIFERAFT] IPXE_FALLBACK_LOCAL reason=ipxe-exit source={}",
                            local_spec.source.describe()
                        );
                        run_boot_plan(
                            ResolvedKexecPlan::Local(local_spec),
                            mac,
                            status,
                            boot_media,
                            storage_policy,
                            boot_cfg,
                        );
                    } else {
                        let mut s = status.lock().unwrap();
                        s.state = "ready".to_string();
                        s.boot.mark_held();
                    }
                }
                Err(err) => {
                    eprintln!("[LIFERAFT] ERROR ipxe/kexec failed: {err}");
                    if let Some(local_spec) = fallback_local {
                        println!(
                            "[LIFERAFT] IPXE_FALLBACK_LOCAL reason=ipxe-error source={}",
                            local_spec.source.describe()
                        );
                        run_boot_plan(
                            ResolvedKexecPlan::Local(local_spec),
                            mac,
                            status,
                            boot_media,
                            storage_policy,
                            boot_cfg,
                        );
                    } else {
                        let mut s = status.lock().unwrap();
                        s.state = format!("error:{err}");
                        s.boot.mark_failed(err);
                    }
                }
            }
        }
        ResolvedKexecPlan::Local(local_spec) => {
            let desc = local_spec.source.describe();
            {
                let mut s = status.lock().unwrap();
                s.state = format!("verifying-local-boot:{desc}");
                s.boot.mark_verifying(&desc);
            }
            let mut on_phase = |phase: &str, sha: Option<String>| {
                let mut s = status.lock().unwrap();
                match phase {
                    "verifying" => {
                        s.state = format!("verifying-local-boot:{desc}");
                        s.boot.mark_verifying(&desc);
                    }
                    "loading" => {
                        s.state = format!("kexec-loading-local:{desc}");
                        s.boot.mark_loading(sha);
                    }
                    "booting" => {
                        s.state = format!("kexec-booting-local:{desc}");
                        s.boot.mark_booting();
                    }
                    _ => {}
                }
            };
            if let Err(err) = execute_local_kexec(
                &local_spec,
                boot_media,
                storage_policy,
                boot_cfg,
                &mut on_phase,
            ) {
                eprintln!("[LIFERAFT] ERROR local/kexec failed: {err}");
                let mut s = status.lock().unwrap();
                s.state = format!("error:{err}");
                s.boot.mark_failed(err);
            }
        }
    }
}

#[derive(Debug, Default)]
struct HttpRequest {
    method: String,
    path: String,
    query: String,
    headers: HashMap<String, String>,
    body: String,
}

const MAX_CONCURRENT_API_CONNS: usize = 16;
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 256 * 1024;

const API_ERROR_CODES: &[&str] = &[
    "invalid_request",
    "schema_error",
    "payload_too_large",
    "headers_too_large",
    "method_not_allowed",
    "not_found",
    "unauthorized",
    "forbidden",
    "booted_usb_protected",
    "boot_media_unproven",
    "policy_violation",
    "planner_error",
    "verification_failed",
    "conflict",
    "mutation_in_progress",
    "state_drift",
    "boot_in_progress",
    "overloaded",
    "internal_error",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReadRequestError {
    Closed,
    HeadersTooLarge,
    PayloadTooLarge {
        content_length: usize,
        max_bytes: usize,
    },
    InvalidRequest(String),
}

impl ReadRequestError {
    fn to_http_response(&self) -> Option<(&'static str, String)> {
        match self {
            ReadRequestError::Closed => None,
            ReadRequestError::HeadersTooLarge => Some((
                "HTTP/1.1 431 Request Header Fields Too Large",
                api_error_details(
                    "headers_too_large",
                    format!("HTTP request headers exceed maximum size of {MAX_HTTP_HEADER_BYTES} bytes"),
                    serde_json::json!({ "maxHeaderBytes": MAX_HTTP_HEADER_BYTES }),
                ),
            )),
            ReadRequestError::PayloadTooLarge {
                content_length,
                max_bytes,
            } => Some((
                "HTTP/1.1 413 Payload Too Large",
                api_error_details(
                    "payload_too_large",
                    format!(
                        "request body Content-Length ({content_length} bytes) exceeds maximum allowed size ({max_bytes} bytes)"
                    ),
                    serde_json::json!({
                        "contentLength": content_length,
                        "maxBytes": max_bytes,
                    }),
                ),
            )),
            ReadRequestError::InvalidRequest(msg) => Some((
                "HTTP/1.1 400 Bad Request",
                api_error("invalid_request", msg.clone()),
            )),
        }
    }
}

fn read_http_request<R: Read>(stream: &mut R) -> Result<HttpRequest, ReadRequestError> {
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut header_end = None;

    while header_end.is_none() {
        let n = stream.read(&mut chunk).map_err(|e| {
            if raw.is_empty() {
                ReadRequestError::Closed
            } else {
                ReadRequestError::InvalidRequest(format!("I/O error reading HTTP headers: {e}"))
            }
        })?;
        if n == 0 {
            if raw.is_empty() {
                return Err(ReadRequestError::Closed);
            }
            return Err(ReadRequestError::InvalidRequest(
                "truncated HTTP request before end of headers".to_string(),
            ));
        }
        raw.extend_from_slice(&chunk[..n]);
        header_end = raw.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4);
        if let Some(end) = header_end {
            if end > MAX_HTTP_HEADER_BYTES {
                return Err(ReadRequestError::HeadersTooLarge);
            }
        } else if raw.len() > MAX_HTTP_HEADER_BYTES {
            return Err(ReadRequestError::HeadersTooLarge);
        }
    }

    let header_end = header_end.unwrap();
    let header_str = std::str::from_utf8(&raw[..header_end]).map_err(|_| {
        ReadRequestError::InvalidRequest("HTTP headers are not valid UTF-8".to_string())
    })?;
    let mut lines = header_str.lines();
    let req_line = lines
        .next()
        .ok_or_else(|| ReadRequestError::InvalidRequest("missing HTTP request line".to_string()))?;
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .filter(|m| !m.is_empty())
        .ok_or_else(|| ReadRequestError::InvalidRequest("missing HTTP method".to_string()))?
        .to_string();
    let full_target = parts.next().ok_or_else(|| {
        ReadRequestError::InvalidRequest("missing HTTP request target".to_string())
    })?;
    let _version = parts
        .next()
        .filter(|v| v.starts_with("HTTP/1."))
        .ok_or_else(|| {
            ReadRequestError::InvalidRequest("unsupported or missing HTTP version".to_string())
        })?;
    let (path, query) = match full_target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (full_target.to_string(), String::new()),
    };

    let mut content_len: Option<usize> = None;
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            return Err(ReadRequestError::InvalidRequest(
                "malformed HTTP header line".to_string(),
            ));
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().to_string();
        if key == "transfer-encoding" && !val.eq_ignore_ascii_case("identity") {
            return Err(ReadRequestError::InvalidRequest(format!(
                "unsupported Transfer-Encoding '{val}'; send an explicit Content-Length"
            )));
        }
        if key == "content-length" {
            let parsed = val.parse::<usize>().map_err(|_| {
                ReadRequestError::InvalidRequest(format!("invalid Content-Length header '{val}'"))
            })?;
            if let Some(prev) = content_len {
                if prev != parsed {
                    return Err(ReadRequestError::InvalidRequest(
                        "conflicting duplicate Content-Length headers".to_string(),
                    ));
                }
            }
            content_len = Some(parsed);
        }
        headers.insert(key, val);
    }

    let content_len = content_len.unwrap_or(0);
    if content_len > MAX_HTTP_BODY_BYTES {
        return Err(ReadRequestError::PayloadTooLarge {
            content_length: content_len,
            max_bytes: MAX_HTTP_BODY_BYTES,
        });
    }

    let mut body_bytes = raw[header_end..].to_vec();
    while body_bytes.len() < content_len {
        let remaining = content_len - body_bytes.len();
        let to_read = remaining.min(chunk.len());
        let n = stream.read(&mut chunk[..to_read]).map_err(|e| {
            ReadRequestError::InvalidRequest(format!("I/O error reading HTTP body: {e}"))
        })?;
        if n == 0 {
            return Err(ReadRequestError::InvalidRequest(format!(
                "truncated HTTP request body: expected {content_len} bytes, got {}",
                body_bytes.len()
            )));
        }
        body_bytes.extend_from_slice(&chunk[..n]);
    }
    body_bytes.truncate(content_len);

    Ok(HttpRequest {
        method,
        path,
        query,
        headers,
        body: String::from_utf8_lossy(&body_bytes).into_owned(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StorageApplyIntent {
    commit: bool,
    plan_digest: Option<String>,
    state_digest: Option<String>,
}

fn parse_strict_bool(raw: &str, key: &str) -> Result<bool, String> {
    match raw.to_ascii_lowercase().as_str() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err(format!(
            "invalid boolean value '{raw}' for query parameter '{key}' (expected true/false or 1/0)"
        )),
    }
}

fn validate_sha256_hex(raw: &str, name: &str) -> Result<String, String> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.len() != 64 || !normalized.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid {name} '{raw}' (expected 64-character SHA-256 hex digest)"
        ));
    }
    Ok(normalized)
}

fn parse_storage_apply_intent(
    query: &str,
    headers: &HashMap<String, String>,
) -> Result<StorageApplyIntent, String> {
    let mut confirm: Option<bool> = None;
    let mut dry_run: Option<bool> = None;
    let mut q_plan_digest: Option<String> = None;
    let mut q_state_digest: Option<String> = None;

    if !query.is_empty() {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair
                .split_once('=')
                .ok_or_else(|| format!("malformed query parameter '{pair}': expected key=value"))?;
            match k {
                "confirm" => {
                    if confirm.is_some() {
                        return Err("duplicate query parameter 'confirm'".to_string());
                    }
                    confirm = Some(parse_strict_bool(v, "confirm")?);
                }
                "dry_run" => {
                    if dry_run.is_some() {
                        return Err("duplicate query parameter 'dry_run'".to_string());
                    }
                    dry_run = Some(parse_strict_bool(v, "dry_run")?);
                }
                "plan_digest" => {
                    if q_plan_digest.is_some() {
                        return Err("duplicate query parameter 'plan_digest'".to_string());
                    }
                    q_plan_digest = Some(validate_sha256_hex(v, "plan_digest")?);
                }
                "state_digest" => {
                    if q_state_digest.is_some() {
                        return Err("duplicate query parameter 'state_digest'".to_string());
                    }
                    q_state_digest = Some(validate_sha256_hex(v, "state_digest")?);
                }
                other => {
                    return Err(format!(
                        "unsupported query parameter '{other}' on POST /v1/storage/apply"
                    ));
                }
            }
        }
    }

    let h_plan_digest = match headers.get("x-liferaft-plan-digest") {
        Some(v) => Some(validate_sha256_hex(v, "X-Liferaft-Plan-Digest")?),
        None => None,
    };
    let h_state_digest = match headers.get("x-liferaft-state-digest") {
        Some(v) => Some(validate_sha256_hex(v, "X-Liferaft-State-Digest")?),
        None => None,
    };

    let plan_digest = match (q_plan_digest, h_plan_digest) {
        (Some(q), Some(h)) if q != h => {
            return Err(
                "conflicting plan_digest query parameter and X-Liferaft-Plan-Digest header"
                    .to_string(),
            );
        }
        (Some(q), _) => Some(q),
        (None, Some(h)) => Some(h),
        (None, None) => None,
    };
    let state_digest = match (q_state_digest, h_state_digest) {
        (Some(q), Some(h)) if q != h => {
            return Err(
                "conflicting state_digest query parameter and X-Liferaft-State-Digest header"
                    .to_string(),
            );
        }
        (Some(q), _) => Some(q),
        (None, Some(h)) => Some(h),
        (None, None) => None,
    };

    if confirm == Some(true) && dry_run == Some(true) {
        return Err(
            "conflicting parameters: confirm=true cannot be combined with dry_run=true".to_string(),
        );
    }

    let commit = confirm == Some(true);
    if commit && plan_digest.is_none() && state_digest.is_none() {
        return Err(
            "confirm=true requires plan_digest (or X-Liferaft-Plan-Digest) or state_digest (or X-Liferaft-State-Digest)"
                .to_string(),
        );
    }

    Ok(StorageApplyIntent {
        commit,
        plan_digest,
        state_digest,
    })
}

fn api_error(code: &str, msg: impl Into<String>) -> String {
    serde_json::json!({
        "code": code,
        "error": msg.into(),
        "details": {},
    })
    .to_string()
}

fn api_error_details(code: &str, msg: impl Into<String>, details: serde_json::Value) -> String {
    serde_json::json!({
        "code": code,
        "error": msg.into(),
        "details": details,
    })
    .to_string()
}

fn build_storage_policy(
    boot_media: &BootMediaStatus,
    esp_cfg: &liferaft_core::esp::EspBootstrapConfig,
    params: &HashMap<String, String>,
) -> StoragePolicy {
    let mut policy = StoragePolicy::default();
    if let Some(esp) = boot_media.proven_esp() {
        if esp.is_usb_bootstrap {
            policy
                .protected_disks
                .insert(esp.disk_path.to_string_lossy().into_owned());
        }
    }
    for vg in &esp_cfg.protected_vgs {
        policy.protected_vgs.insert(vg.clone());
    }
    for lbl in &esp_cfg.protected_part_labels {
        policy.protected_part_labels.insert(lbl.clone());
    }
    if let Some(csv) = params.get("liferaft.protected_vgs") {
        for item in csv.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            policy.protected_vgs.insert(item.to_string());
        }
    }
    if let Some(csv) = params.get("liferaft.protected_part_labels") {
        for item in csv.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            policy.protected_part_labels.insert(item.to_string());
        }
    }
    policy
}

#[derive(Clone)]
enum ApiAuthMode {
    Mtls {
        source: String,
        config: Arc<ServerConfig>,
    },
    DevHttp {
        allow_insecure_writes: bool,
    },
    DisabledMissingPki {
        reason: String,
    },
}

impl ApiAuthMode {
    fn mode_label(&self) -> &'static str {
        match self {
            ApiAuthMode::Mtls { .. } => "https-mtls",
            ApiAuthMode::DevHttp {
                allow_insecure_writes: false,
            } => "dev-http-readonly",
            ApiAuthMode::DevHttp {
                allow_insecure_writes: true,
            } => "dev-http-insecure",
            ApiAuthMode::DisabledMissingPki { .. } => "disabled-missing-pki",
        }
    }
}

#[derive(Debug, Clone)]
enum RequestAuth {
    Mtls(Result<ClientIdentity, String>),
    DevHttp { allow_insecure_writes: bool },
}

fn resolve_api_auth_mode(
    profile: &str,
    esp_cfg: &EspBootstrapConfig,
    params: &HashMap<String, String>,
    initramfs_pki_dir: &Path,
) -> ApiAuthMode {
    match discover_tls_bundle(&esp_cfg.tls, initramfs_pki_dir) {
        Ok(Some(bundle)) => {
            match build_mtls_server_config(
                &bundle.ca_pem,
                &bundle.node_cert_pem,
                &bundle.node_key_pem,
            ) {
                Ok(config) => ApiAuthMode::Mtls {
                    source: bundle.source,
                    config,
                },
                Err(err) => ApiAuthMode::DisabledMissingPki {
                    reason: format!(
                        "invalid mTLS PKI bundle from {}: {err}; refusing plaintext HTTP fallback",
                        bundle.source
                    ),
                },
            }
        }
        Ok(None) => {
            if profile == "prod" {
                ApiAuthMode::DisabledMissingPki {
                    reason: "prod profile requires complete mTLS PKI bundle (ca.crt, node.crt, node.key); refusing plaintext HTTP listener on :8443".to_string(),
                }
            } else {
                let allow_insecure_writes = esp_cfg.allow_insecure_dev_api.unwrap_or_else(|| {
                    params
                        .get("liferaft.allow_insecure_dev_api")
                        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                        .unwrap_or(false)
                });
                ApiAuthMode::DevHttp {
                    allow_insecure_writes,
                }
            }
        }
        Err(err) => ApiAuthMode::DisabledMissingPki {
            reason: format!(
                "incomplete/unreadable mTLS PKI bundle ({err}); refusing plaintext HTTP fallback"
            ),
        },
    }
}

fn start_status_server(
    status: Arc<Mutex<AgentStatus>>,
    boot_media: BootMediaStatus,
    storage_policy: StoragePolicy,
    boot_cfg: BootRuntimeConfig,
    boot_ctrl: Arc<BootController>,
    boot_in_flight: Arc<AtomicBool>,
    api_auth: ApiAuthMode,
) {
    if let ApiAuthMode::DisabledMissingPki { ref reason } = api_auth {
        println!("[LIFERAFT] API_LISTENER_DISABLED reason={reason}");
        return;
    }

    let storage_lock = Arc::new(Mutex::new(()));
    thread::spawn(move || {
        let Ok(listener) = TcpListener::bind("0.0.0.0:8443") else {
            eprintln!("[LIFERAFT] WARN could not bind API listener on :8443");
            return;
        };
        match &api_auth {
            ApiAuthMode::Mtls { source, .. } => {
                println!("[LIFERAFT] HTTPS_MTLS_LISTENING addr=0.0.0.0:8443 pki_source={source}");
            }
            ApiAuthMode::DevHttp {
                allow_insecure_writes,
            } => {
                println!(
                    "[LIFERAFT] HTTP_STATUS_LISTENING addr=0.0.0.0:8443 mode={} insecure_writes={allow_insecure_writes}",
                    api_auth.mode_label()
                );
            }
            ApiAuthMode::DisabledMissingPki { .. } => return,
        }
        serve_api_listener(
            listener,
            status,
            boot_media,
            storage_policy,
            storage_lock,
            boot_cfg,
            boot_ctrl,
            boot_in_flight,
            api_auth,
        );
    });
}

struct ConnSlotGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for ConnSlotGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_conn_slot(active: &Arc<AtomicUsize>, max: usize) -> Option<ConnSlotGuard> {
    let mut cur = active.load(Ordering::Acquire);
    loop {
        if cur >= max {
            return None;
        }
        match active.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                return Some(ConnSlotGuard {
                    active: Arc::clone(active),
                });
            }
            Err(next) => cur = next,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn serve_api_listener(
    listener: TcpListener,
    status: Arc<Mutex<AgentStatus>>,
    boot_media: BootMediaStatus,
    storage_policy: StoragePolicy,
    storage_lock: Arc<Mutex<()>>,
    boot_cfg: BootRuntimeConfig,
    boot_ctrl: Arc<BootController>,
    boot_in_flight: Arc<AtomicBool>,
    api_auth: ApiAuthMode,
) {
    serve_api_listener_with_limit(
        listener,
        status,
        boot_media,
        storage_policy,
        storage_lock,
        boot_cfg,
        boot_ctrl,
        boot_in_flight,
        api_auth,
        MAX_CONCURRENT_API_CONNS,
    );
}

#[allow(clippy::too_many_arguments)]
fn serve_api_listener_with_limit(
    listener: TcpListener,
    status: Arc<Mutex<AgentStatus>>,
    boot_media: BootMediaStatus,
    storage_policy: StoragePolicy,
    storage_lock: Arc<Mutex<()>>,
    boot_cfg: BootRuntimeConfig,
    boot_ctrl: Arc<BootController>,
    boot_in_flight: Arc<AtomicBool>,
    api_auth: ApiAuthMode,
    max_conns: usize,
) {
    let active_conns = Arc::new(AtomicUsize::new(0));
    for mut stream in listener.incoming().flatten() {
        let Some(slot) = try_acquire_conn_slot(&active_conns, max_conns) else {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let body = api_error_details(
                "overloaded",
                "API concurrency limit reached; retry shortly",
                serde_json::json!({ "maxConcurrentConnections": max_conns }),
            );
            match &api_auth {
                ApiAuthMode::DevHttp { .. } => {
                    let _ = stream.set_nonblocking(true);
                    let mut drain = [0u8; 512];
                    let _ = stream.read(&mut drain);
                    let _ = stream.set_nonblocking(false);
                    write_http_json_response(
                        &mut stream,
                        "HTTP/1.1 503 Service Unavailable",
                        &body,
                    );
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                }
                ApiAuthMode::Mtls { config, .. } => {
                    if let Ok(mut conn) = ServerConnection::new(Arc::clone(config)) {
                        if conn.complete_io(&mut stream).is_ok() {
                            let mut tls_stream = StreamOwned::new(conn, stream);
                            write_http_json_response(
                                &mut tls_stream,
                                "HTTP/1.1 503 Service Unavailable",
                                &body,
                            );
                            tls_stream.conn.send_close_notify();
                            let _ = tls_stream.conn.complete_io(&mut tls_stream.sock);
                        }
                    }
                }
                ApiAuthMode::DisabledMissingPki { .. } => {}
            }
            continue;
        };

        let status_c = Arc::clone(&status);
        let bm_c = boot_media.clone();
        let pol_c = storage_policy.clone();
        let lock_c = Arc::clone(&storage_lock);
        let bcfg_c = boot_cfg.clone();
        let bctrl_c = Arc::clone(&boot_ctrl);
        let bif_c = Arc::clone(&boot_in_flight);
        let auth_c = api_auth.clone();
        let spawn_res = thread::Builder::new()
            .name("api-worker".to_string())
            .spawn(move || {
                let _slot = slot;
                let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
                handle_api_connection(
                    stream, &status_c, &bm_c, &pol_c, &lock_c, &bcfg_c, &bctrl_c, &bif_c, &auth_c,
                );
            });
        if spawn_res.is_err() {
            eprintln!("[LIFERAFT] WARN failed to spawn api-worker thread");
        }
    }
}

fn write_http_json_response<W: Write>(stream: &mut W, status_line: &str, body: &str) {
    let resp = format!(
        "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

#[allow(clippy::too_many_arguments)]
fn handle_api_connection(
    mut stream: TcpStream,
    status: &Arc<Mutex<AgentStatus>>,
    boot_media: &BootMediaStatus,
    storage_policy: &StoragePolicy,
    storage_lock: &Arc<Mutex<()>>,
    boot_cfg: &BootRuntimeConfig,
    boot_ctrl: &Arc<BootController>,
    boot_in_flight: &Arc<AtomicBool>,
    api_auth: &ApiAuthMode,
) {
    match api_auth {
        ApiAuthMode::Mtls { config, .. } => {
            let Ok(mut conn) = ServerConnection::new(Arc::clone(config)) else {
                return;
            };
            if conn.complete_io(&mut stream).is_err() {
                return;
            }
            let auth = match conn.peer_certificates().and_then(|certs| certs.first()) {
                Some(leaf) => RequestAuth::Mtls(extract_client_identity(leaf.as_ref())),
                None => RequestAuth::Mtls(Err("missing verified client certificate".to_string())),
            };
            let mut tls_stream = StreamOwned::new(conn, stream);
            let (status_line, body) = match read_http_request(&mut tls_stream) {
                Ok(req) => handle_http_request(
                    &req,
                    status,
                    boot_media,
                    storage_policy,
                    storage_lock,
                    boot_cfg,
                    boot_ctrl,
                    boot_in_flight,
                    &auth,
                ),
                Err(err) => match err.to_http_response() {
                    Some(resp) => resp,
                    None => return,
                },
            };
            write_http_json_response(&mut tls_stream, status_line, &body);
            tls_stream.conn.send_close_notify();
            let _ = tls_stream.conn.complete_io(&mut tls_stream.sock);
        }
        ApiAuthMode::DevHttp {
            allow_insecure_writes,
        } => {
            let (status_line, body) = match read_http_request(&mut stream) {
                Ok(req) => {
                    let auth = RequestAuth::DevHttp {
                        allow_insecure_writes: *allow_insecure_writes,
                    };
                    handle_http_request(
                        &req,
                        status,
                        boot_media,
                        storage_policy,
                        storage_lock,
                        boot_cfg,
                        boot_ctrl,
                        boot_in_flight,
                        &auth,
                    )
                }
                Err(err) => match err.to_http_response() {
                    Some(resp) => resp,
                    None => return,
                },
            };
            write_http_json_response(&mut stream, status_line, &body);
        }
        ApiAuthMode::DisabledMissingPki { .. } => {}
    }
}

fn build_capabilities_response(status: &AgentStatus) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "v1",
        "contractVersion": "1.0.0",
        "agent": {
            "name": status.name,
            "version": status.version,
            "arch": status.arch,
            "profile": status.profile,
        },
        "schemaVersions": {
            "storageTemplate": "liferaft.io/v1alpha1",
            "bootTarget": "liferaft.io/v1alpha1",
        },
        "limits": {
            "maxHeaderBytes": MAX_HTTP_HEADER_BYTES,
            "maxBodyBytes": MAX_HTTP_BODY_BYTES,
            "maxConcurrentConnections": MAX_CONCURRENT_API_CONNS,
        },
        "auth": {
            "mode": status.api_mode,
            "roles": ["readonly", "bmc-automation", "admin"],
        },
        "features": {
            "storageInspectPassive": true,
            "storageApplyWriteIntent": true,
            "bootTargetLocalVerified": true,
            "bootTargetStage": true,
            "bootConfigPersistent": true,
            "smeeDirectPull": true,
            "autoBootCountdown": true,
            "typedErrors": true,
        },
        "endpoints": [
            { "method": "GET", "path": "/v1/healthz", "role": "readonly" },
            { "method": "GET", "path": "/v1/capabilities", "role": "readonly" },
            { "method": "GET", "path": "/v1/status", "role": "readonly" },
            { "method": "GET", "path": "/v1/boot/status", "role": "readonly" },
            { "method": "GET", "path": "/v1/boot/config", "role": "readonly" },
            { "method": "PUT", "path": "/v1/boot/config", "role": "admin" },
            { "method": "GET", "path": "/v1/boot/targets", "role": "readonly" },
            { "method": "POST", "path": "/v1/boot/hold", "role": "bmc-automation" },
            { "method": "GET", "path": "/v1/diagnostics/crash", "role": "readonly" },
            { "method": "GET", "path": "/v1/storage/inspect", "role": "readonly" },
            { "method": "POST", "path": "/v1/storage/plan", "role": "readonly" },
            { "method": "POST", "path": "/v1/storage/apply", "role": "readonly (preview) / admin (confirm=true)" },
            { "method": "POST", "path": "/v1/boot/target/stage", "role": "readonly (preview) / admin (confirm=true)" },
            { "method": "POST", "path": "/v1/boot/kexec", "role": "bmc-automation" },
            { "method": "POST", "path": "/v1/power/reset", "role": "bmc-automation" },
        ],
        "errorCodes": API_ERROR_CODES,
    })
}

fn check_boot_media_allows_target(
    boot_media: &BootMediaStatus,
    target_disk: Option<&str>,
) -> Result<(), (&'static str, String)> {
    if let Some(reason) = boot_media.mutation_refusal_reason() {
        return Err(("boot_media_unproven", reason));
    }
    if let Some(esp) = boot_media.proven_esp() {
        if esp.is_usb_bootstrap {
            let usb_disk = esp.disk_path.to_string_lossy();
            if target_disk == Some(usb_disk.as_ref()) {
                return Err((
                    "booted_usb_protected",
                    format!("refusing to modify booted USB bootstrap disk {usb_disk}"),
                ));
            }
        }
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StorageInspectResponse {
    state_digest: String,
    #[serde(flatten)]
    state: StorageState,
}

fn request_wants_storage_commit(req: &HttpRequest) -> bool {
    let query_confirm = req.query.split('&').any(|pair| {
        pair.split_once('=')
            .is_some_and(|(k, v)| k == "confirm" && (v == "1" || v.eq_ignore_ascii_case("true")))
    });
    let header_confirm = req
        .headers
        .get("x-liferaft-confirm")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    query_confirm || header_confirm
}

fn required_role_for_route(req: &HttpRequest) -> Result<ApiRole, (&'static str, String)> {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/")
        | ("GET", "/v1/healthz")
        | ("GET", "/v1/capabilities")
        | ("GET", "/v1/status")
        | ("GET", "/v1/boot/status")
        | ("GET", "/v1/boot/config")
        | ("GET", "/v1/boot/targets")
        | ("GET", "/v1/diagnostics/crash")
        | ("GET", "/v1/storage/inspect")
        | ("POST", "/v1/storage/plan") => Ok(ApiRole::ReadOnly),
        ("PUT", "/v1/boot/config") => Ok(ApiRole::Admin),
        ("POST", "/v1/storage/apply") | ("POST", "/v1/boot/target/stage") => {
            if request_wants_storage_commit(req) {
                Ok(ApiRole::Admin)
            } else {
                Ok(ApiRole::ReadOnly)
            }
        }
        ("POST", "/v1/boot/kexec") | ("POST", "/v1/boot/hold") | ("POST", "/v1/power/reset") => {
            Ok(ApiRole::BmcAutomation)
        }
        (
            _,
            "/"
            | "/v1/healthz"
            | "/v1/capabilities"
            | "/v1/status"
            | "/v1/boot/status"
            | "/v1/boot/config"
            | "/v1/boot/targets"
            | "/v1/boot/hold"
            | "/v1/diagnostics/crash"
            | "/v1/storage/inspect"
            | "/v1/storage/plan"
            | "/v1/storage/apply"
            | "/v1/boot/target/stage"
            | "/v1/boot/kexec"
            | "/v1/power/reset",
        ) => Err((
            "HTTP/1.1 405 Method Not Allowed",
            api_error(
                "method_not_allowed",
                format!("method {} not allowed for {}", req.method, req.path),
            ),
        )),
        _ => Err((
            "HTTP/1.1 404 Not Found",
            api_error(
                "not_found",
                format!("unknown endpoint: {} {}", req.method, req.path),
            ),
        )),
    }
}

fn authorize_request(
    req: &HttpRequest,
    auth: &RequestAuth,
) -> Result<ApiRole, (&'static str, String)> {
    let required = required_role_for_route(req)?;
    match auth {
        RequestAuth::Mtls(Ok(identity)) => {
            if identity.role >= required {
                Ok(identity.role)
            } else {
                Err((
                    "HTTP/1.1 403 Forbidden",
                    api_error_details(
                        "forbidden",
                        format!(
                            "client role '{}' is not permitted for {} {} (requires '{}')",
                            identity.role.as_str(),
                            req.method,
                            req.path,
                            required.as_str()
                        ),
                        serde_json::json!({
                            "actualRole": identity.role.as_str(),
                            "requiredRole": required.as_str(),
                        }),
                    ),
                ))
            }
        }
        RequestAuth::Mtls(Err(reason)) => Err((
            "HTTP/1.1 403 Forbidden",
            api_error("forbidden", reason.clone()),
        )),
        RequestAuth::DevHttp {
            allow_insecure_writes,
        } => {
            if required == ApiRole::ReadOnly || *allow_insecure_writes {
                Ok(if *allow_insecure_writes {
                    ApiRole::Admin
                } else {
                    ApiRole::ReadOnly
                })
            } else {
                Err((
                    "HTTP/1.1 403 Forbidden",
                    api_error(
                        "forbidden",
                        "unauthenticated management writes are disabled on plaintext HTTP; configure mTLS PKI or set LIFERAFT_ALLOW_INSECURE_DEV_API=1 / liferaft.allow_insecure_dev_api=1 in dev mode",
                    ),
                ))
            }
        }
    }
}

fn handle_put_boot_config_with_writer<W>(
    body: &str,
    boot_media: &BootMediaStatus,
    storage_lock: &Arc<Mutex<()>>,
    boot_ctrl: &Arc<BootController>,
    status: &Arc<Mutex<AgentStatus>>,
    persist_fn: W,
) -> (&'static str, String)
where
    W: FnOnce(&BootMediaStatus, &BootConfig) -> Result<(), (&'static str, &'static str, String)>,
{
    let new_cfg = match BootConfig::parse_json(body) {
        Ok(c) => c,
        Err(e) => return ("HTTP/1.1 400 Bad Request", api_error("invalid_request", e)),
    };
    let Ok(_guard) = storage_lock.try_lock() else {
        return (
            "HTTP/1.1 409 Conflict",
            api_error(
                "mutation_in_progress",
                "another storage or ESP mutation is already in progress",
            ),
        );
    };
    if let Err((status_line, code, msg)) = persist_fn(boot_media, &new_cfg) {
        return (status_line, api_error(code, msg));
    }

    let cancelled_countdown = boot_ctrl.countdown.cancel();
    {
        let mut cfg = boot_ctrl.config.lock().unwrap();
        *cfg = new_cfg.clone();
    }
    boot_ctrl.persisted.store(true, Ordering::Release);
    {
        let mut s = status.lock().unwrap();
        s.ipxe_url = if new_cfg.default_target.mode == BootTargetMode::Ipxe {
            new_cfg.default_target.ipxe_url.clone()
        } else {
            None
        };
        if cancelled_countdown {
            s.boot.mark_held();
            s.state = "ready".to_string();
        }
    }

    let resp = serde_json::json!({
        "persisted": true,
        "persistedTo": "/liferaft/boot-config.json",
        "cancelledCountdown": cancelled_countdown,
        "bootConfig": new_cfg,
    });
    (
        "HTTP/1.1 200 OK",
        serde_json::to_string_pretty(&resp).unwrap_or_else(|_| "{}".to_string()),
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_http_request(
    req: &HttpRequest,
    status: &Arc<Mutex<AgentStatus>>,
    boot_media: &BootMediaStatus,
    storage_policy: &StoragePolicy,
    storage_lock: &Arc<Mutex<()>>,
    boot_cfg: &BootRuntimeConfig,
    boot_ctrl: &Arc<BootController>,
    boot_in_flight: &Arc<AtomicBool>,
    auth: &RequestAuth,
) -> (&'static str, String) {
    if let Err(resp) = authorize_request(req, auth) {
        return resp;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/healthz") => {
            let s = status.lock().unwrap();
            let body = serde_json::json!({
                "status": "ok",
                "name": s.name,
                "version": s.version,
                "arch": s.arch,
                "profile": s.profile,
                "apiVersion": "v1",
            });
            ("HTTP/1.1 200 OK", body.to_string())
        }
        ("GET", "/v1/capabilities") => {
            let s = status.lock().unwrap();
            let body = build_capabilities_response(&s);
            (
                "HTTP/1.1 200 OK",
                serde_json::to_string_pretty(&body).unwrap_or_else(|_| "{}".to_string()),
            )
        }
        ("GET", "/") | ("GET", "/v1/status") => {
            let s = status.lock().unwrap();
            (
                "HTTP/1.1 200 OK",
                serde_json::to_string_pretty(&*s).unwrap_or_else(|_| "{}".to_string()),
            )
        }
        ("GET", "/v1/diagnostics/crash") => {
            let s = status.lock().unwrap();
            match &s.crash_report {
                Some(report) => (
                    "HTTP/1.1 200 OK",
                    serde_json::to_string_pretty(report).unwrap_or_else(|_| "{}".to_string()),
                ),
                None => (
                    "HTTP/1.1 404 Not Found",
                    api_error("not_found", "node is not in crash recovery mode"),
                ),
            }
        }
        ("GET", "/v1/storage/inspect") => match inspect_storage() {
            Ok(state) => {
                let resp = StorageInspectResponse {
                    state_digest: state.state_digest(),
                    state,
                };
                (
                    "HTTP/1.1 200 OK",
                    serde_json::to_string_pretty(&resp).unwrap_or_else(|_| "{}".to_string()),
                )
            }
            Err(e) => (
                "HTTP/1.1 500 Internal Server Error",
                api_error("internal_error", e),
            ),
        },
        ("POST", "/v1/storage/plan") => {
            let tpl = match StorageTemplate::parse_str(&req.body) {
                Ok(t) => t,
                Err(e) => {
                    return (
                        "HTTP/1.1 400 Bad Request",
                        api_error("schema_error", e.to_string()),
                    );
                }
            };
            if let Err((code, reason)) =
                check_boot_media_allows_target(boot_media, tpl.spec.disk.by_path.as_deref())
            {
                return ("HTTP/1.1 422 Unprocessable Entity", api_error(code, reason));
            }
            let state = match inspect_storage() {
                Ok(s) => s,
                Err(e) => {
                    return (
                        "HTTP/1.1 500 Internal Server Error",
                        api_error("internal_error", e),
                    );
                }
            };
            match plan_storage_with_policy(&tpl, &state, storage_policy) {
                Ok(plan) => {
                    if let Err((code, reason)) =
                        check_boot_media_allows_target(boot_media, Some(&plan.target_disk))
                    {
                        return ("HTTP/1.1 422 Unprocessable Entity", api_error(code, reason));
                    }
                    (
                        "HTTP/1.1 200 OK",
                        serde_json::to_string_pretty(&plan).unwrap_or_else(|_| "{}".to_string()),
                    )
                }
                Err(e) => (
                    "HTTP/1.1 422 Unprocessable Entity",
                    api_error(e.error_code(), e.to_string()),
                ),
            }
        }
        ("POST", "/v1/storage/apply") => handle_storage_apply(
            req,
            boot_media,
            storage_policy,
            storage_lock,
            inspect_storage,
            apply_plan_detailed,
        ),
        ("GET", "/v1/boot/status") => {
            let s = status.lock().unwrap();
            (
                "HTTP/1.1 200 OK",
                serde_json::to_string_pretty(&s.boot).unwrap_or_else(|_| "{}".to_string()),
            )
        }
        ("GET", "/v1/boot/config") => {
            let cfg = boot_ctrl.config.lock().unwrap().clone();
            let resp = serde_json::json!({
                "persisted": boot_ctrl.persisted.load(Ordering::Acquire),
                "bootConfig": cfg,
            });
            (
                "HTTP/1.1 200 OK",
                serde_json::to_string_pretty(&resp).unwrap_or_else(|_| "{}".to_string()),
            )
        }
        ("PUT", "/v1/boot/config") => handle_put_boot_config_with_writer(
            &req.body,
            boot_media,
            storage_lock,
            boot_ctrl,
            status,
            persist_boot_config_live,
        ),
        ("GET", "/v1/boot/targets") => {
            let expected_sha = boot_ctrl
                .config
                .lock()
                .unwrap()
                .default_target
                .expected_manifest_sha256
                .clone();
            match list_staged_local_targets(
                boot_media,
                storage_policy,
                boot_cfg,
                expected_sha.as_deref(),
            ) {
                Ok(targets) => {
                    let resp = serde_json::json!({ "targets": targets });
                    (
                        "HTTP/1.1 200 OK",
                        serde_json::to_string_pretty(&resp).unwrap_or_else(|_| "{}".to_string()),
                    )
                }
                Err(e) => (
                    "HTTP/1.1 500 Internal Server Error",
                    api_error("internal_error", e),
                ),
            }
        }
        ("POST", "/v1/boot/hold") => {
            let cancelled = boot_ctrl.countdown.cancel();
            let boot_snapshot = {
                let mut s = status.lock().unwrap();
                s.state = "held".to_string();
                s.boot.mark_held();
                s.boot.clone()
            };
            println!("[LIFERAFT] BOOT_HELD cancelled_countdown={cancelled}");
            let resp = serde_json::json!({
                "status": "held",
                "cancelledCountdown": cancelled,
                "boot": boot_snapshot,
            });
            (
                "HTTP/1.1 200 OK",
                serde_json::to_string_pretty(&resp).unwrap_or_else(|_| "{}".to_string()),
            )
        }
        ("POST", "/v1/boot/target/stage") => {
            let intent = match parse_storage_apply_intent(&req.query, &req.headers) {
                Ok(i) => i,
                Err(e) => return ("HTTP/1.1 400 Bad Request", api_error("invalid_request", e)),
            };
            let stage_req: StageBootTargetRequest = match serde_json::from_str(&req.body) {
                Ok(r) => r,
                Err(e) => {
                    return (
                        "HTTP/1.1 400 Bad Request",
                        api_error(
                            "invalid_request",
                            format!("invalid POST /v1/boot/target/stage JSON: {e}"),
                        ),
                    );
                }
            };
            let mac = detect_primary_mac().unwrap_or_else(|| "52:54:00:12:34:56".to_string());
            match stage_boot_target_live(
                &stage_req,
                &mac,
                boot_media,
                storage_policy,
                storage_lock,
                intent.state_digest.as_deref(),
                intent.commit,
                boot_cfg,
            ) {
                Ok((mut val, status_line)) => {
                    if intent.commit && stage_req.update_boot_config {
                        if let Some(sha) = val.get("manifestSha256").and_then(|v| v.as_str()) {
                            let updated_cfg = {
                                let mut cfg = boot_ctrl.config.lock().unwrap();
                                match cfg.default_target.mode {
                                    BootTargetMode::Local => {
                                        cfg.default_target.expected_manifest_sha256 =
                                            Some(sha.to_string());
                                        Some(cfg.clone())
                                    }
                                    BootTargetMode::Ipxe
                                        if cfg.default_target.fallback_to_local == Some(true) =>
                                    {
                                        cfg.default_target.expected_manifest_sha256 =
                                            Some(sha.to_string());
                                        Some(cfg.clone())
                                    }
                                    _ => None,
                                }
                            };
                            if let Some(cfg) = updated_cfg {
                                match persist_boot_config_live(boot_media, &cfg) {
                                    Ok(()) => {
                                        boot_ctrl.persisted.store(true, Ordering::Release);
                                        if let Some(obj) = val.as_object_mut() {
                                            obj.insert(
                                                "bootConfigUpdated".to_string(),
                                                serde_json::Value::Bool(true),
                                            );
                                        }
                                    }
                                    Err((st, code, msg)) => {
                                        return (st, api_error(code, msg));
                                    }
                                }
                            }
                        }
                    }
                    (
                        status_line,
                        serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".to_string()),
                    )
                }
                Err((status_line, err_code, msg)) => (status_line, api_error(err_code, msg)),
            }
        }
        ("POST", "/v1/boot/kexec") => {
            let default_ipxe = status.lock().unwrap().ipxe_url.clone();
            let plan = match resolve_kexec_request(&req.body, default_ipxe.as_deref(), boot_cfg) {
                Ok(p) => p,
                Err(e) => return ("HTTP/1.1 400 Bad Request", api_error("invalid_request", e)),
            };
            let _ = boot_ctrl.countdown.cancel();
            let Some(guard) = BootInFlightGuard::try_acquire(boot_in_flight) else {
                return (
                    "HTTP/1.1 409 Conflict",
                    api_error(
                        "boot_in_progress",
                        "a boot/kexec transition is already in progress",
                    ),
                );
            };
            let (mode_str, target_str, resp_payload) = match &plan {
                ResolvedKexecPlan::Ipxe {
                    url,
                    dtb_url: _,
                    fallback_local,
                } => (
                    "ipxe",
                    url.clone(),
                    serde_json::json!({
                        "status": "kexec-scheduled",
                        "mode": "ipxe",
                        "ipxeUrl": url,
                        "fallbackToLocal": fallback_local.is_some(),
                    }),
                ),
                ResolvedKexecPlan::Local(local) => (
                    "local",
                    local.source.describe(),
                    serde_json::json!({
                        "status": "kexec-scheduled",
                        "mode": "local",
                        "source": local.source,
                    }),
                ),
            };
            {
                let mut s = status.lock().unwrap();
                s.state = format!("kexec-scheduled:{target_str}");
                s.boot.mark_scheduled(mode_str, &target_str);
            }
            let status_clone = Arc::clone(status);
            let bm_clone = boot_media.clone();
            let pol_clone = storage_policy.clone();
            let cfg_clone = boot_cfg.clone();
            let mac = detect_primary_mac().unwrap_or_else(|| "52:54:00:12:34:56".to_string());
            thread::spawn(move || {
                let _guard = guard;
                thread::sleep(Duration::from_millis(250));
                run_boot_plan(plan, &mac, &status_clone, &bm_clone, &pol_clone, &cfg_clone);
            });
            ("HTTP/1.1 202 Accepted", resp_payload.to_string())
        }
        ("POST", "/v1/power/reset") => {
            let action = match parse_power_reset_action(&req.body) {
                Ok(a) => a,
                Err(e) => return ("HTTP/1.1 400 Bad Request", api_error("invalid_request", e)),
            };
            let _ = boot_ctrl.countdown.cancel();
            let Some(guard) = BootInFlightGuard::try_acquire(boot_in_flight) else {
                return (
                    "HTTP/1.1 409 Conflict",
                    api_error(
                        "boot_in_progress",
                        "a boot or power transition is already in progress",
                    ),
                );
            };
            let state_label = if action == "poweroff" {
                "poweroff-scheduled"
            } else {
                "reboot-scheduled"
            };
            {
                let mut s = status.lock().unwrap();
                s.state = state_label.to_string();
                s.boot.mark_held();
            }
            thread::spawn(move || {
                let _guard = guard;
                thread::sleep(Duration::from_millis(250));
                write_console(&format!("\n[LIFERAFT] POWER_RESET action={action}\n"));
                trigger_power_reset(action);
            });
            let resp = serde_json::json!({
                "status": state_label,
                "action": action,
            });
            ("HTTP/1.1 202 Accepted", resp.to_string())
        }
        _ => (
            "HTTP/1.1 404 Not Found",
            api_error(
                "not_found",
                format!("unknown endpoint: {} {}", req.method, req.path),
            ),
        ),
    }
}

fn collect_live_usb_bootstrap_assets(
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

fn handle_storage_apply<FInspect, FApply>(
    req: &HttpRequest,
    boot_media: &BootMediaStatus,
    storage_policy: &StoragePolicy,
    storage_lock: &Arc<Mutex<()>>,
    mut inspect_fn: FInspect,
    mut apply_fn: FApply,
) -> (&'static str, String)
where
    FInspect: FnMut() -> Result<StorageState, String>,
    FApply: FnMut(&StoragePlan, bool) -> ApplyReport,
{
    let intent = match parse_storage_apply_intent(&req.query, &req.headers) {
        Ok(i) => i,
        Err(e) => return ("HTTP/1.1 400 Bad Request", api_error("invalid_request", e)),
    };
    let tpl = match StorageTemplate::parse_str(&req.body) {
        Ok(t) => t,
        Err(e) => {
            return (
                "HTTP/1.1 400 Bad Request",
                api_error("schema_error", e.to_string()),
            );
        }
    };
    if let Err((code, reason)) =
        check_boot_media_allows_target(boot_media, tpl.spec.disk.by_path.as_deref())
    {
        return ("HTTP/1.1 422 Unprocessable Entity", api_error(code, reason));
    }

    if !intent.commit {
        let state = match inspect_fn() {
            Ok(s) => s,
            Err(e) => {
                return (
                    "HTTP/1.1 500 Internal Server Error",
                    api_error("internal_error", e),
                );
            }
        };
        let plan = match plan_storage_with_policy(&tpl, &state, storage_policy) {
            Ok(p) => p,
            Err(e) => {
                return (
                    "HTTP/1.1 422 Unprocessable Entity",
                    api_error(e.error_code(), e.to_string()),
                );
            }
        };
        if let Err((code, reason)) =
            check_boot_media_allows_target(boot_media, Some(&plan.target_disk))
        {
            return ("HTTP/1.1 422 Unprocessable Entity", api_error(code, reason));
        }
        let report = apply_fn(&plan, true);
        let payload = serde_json::json!({
            "outcome": report.outcome,
            "stateDigest": plan.state_digest,
            "planDigest": plan.plan_digest,
            "plan": plan,
            "report": report,
            "state": state,
        });
        return (
            "HTTP/1.1 200 OK",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string()),
        );
    }

    // Serialize live storage mutations; fail fast with 409 Conflict if another
    // storage apply is already in flight.
    let _guard = match storage_lock.try_lock() {
        Ok(g) => g,
        Err(_) => {
            return (
                "HTTP/1.1 409 Conflict",
                api_error(
                    "mutation_in_progress",
                    "another storage apply mutation is already in progress",
                ),
            );
        }
    };

    let live_state = match inspect_fn() {
        Ok(s) => s,
        Err(e) => {
            return (
                "HTTP/1.1 500 Internal Server Error",
                api_error("internal_error", e),
            );
        }
    };
    let live_state_digest = live_state.state_digest();
    let live_plan = match plan_storage_with_policy(&tpl, &live_state, storage_policy) {
        Ok(p) => p,
        Err(e) => {
            return (
                "HTTP/1.1 422 Unprocessable Entity",
                api_error(e.error_code(), e.to_string()),
            );
        }
    };
    if let Err((code, reason)) =
        check_boot_media_allows_target(boot_media, Some(&live_plan.target_disk))
    {
        return ("HTTP/1.1 422 Unprocessable Entity", api_error(code, reason));
    }

    let state_mismatch = intent
        .state_digest
        .as_deref()
        .is_some_and(|expected| expected != live_state_digest);
    let plan_mismatch = intent
        .plan_digest
        .as_deref()
        .is_some_and(|expected| expected != live_plan.plan_digest);

    if state_mismatch || plan_mismatch {
        let payload = serde_json::json!({
            "code": "state_drift",
            "error": "storage state or plan drifted since inspection; re-inspect and re-plan before applying",
            "details": {
                "expectedStateDigest": intent.state_digest,
                "actualStateDigest": live_state_digest,
                "expectedPlanDigest": intent.plan_digest,
                "actualPlanDigest": live_plan.plan_digest,
            },
            "expectedStateDigest": intent.state_digest,
            "actualStateDigest": live_state_digest,
            "expectedPlanDigest": intent.plan_digest,
            "actualPlanDigest": live_plan.plan_digest,
        });
        return (
            "HTTP/1.1 409 Conflict",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string()),
        );
    }

    let report = apply_fn(&live_plan, false);
    let post_state = inspect_fn().ok();
    let post_state_digest = post_state.as_ref().map(StorageState::state_digest);
    let payload = serde_json::json!({
        "outcome": report.outcome,
        "stateDigest": post_state_digest.unwrap_or_else(|| live_plan.state_digest.clone()),
        "planDigest": live_plan.plan_digest,
        "plan": live_plan,
        "report": report,
        "state": post_state,
        "error": report.error,
    });
    let status_line = match report.outcome {
        ApplyOutcome::Committed | ApplyOutcome::Preview => "HTTP/1.1 200 OK",
        ApplyOutcome::PartialFailure => "HTTP/1.1 500 Internal Server Error",
    };
    (
        status_line,
        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string()),
    )
}

fn parse_proc_cmdline() -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(raw) = std::fs::read_to_string("/proc/cmdline") else {
        return map;
    };
    for tok in raw.split_whitespace() {
        if let Some((k, v)) = tok.split_once('=') {
            map.insert(k.to_string(), v.to_string());
        } else {
            map.insert(tok.to_string(), "1".to_string());
        }
    }
    map
}

fn list_wired_ifaces() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| {
            n != "lo"
                && Path::new(&format!("/sys/class/net/{n}/device")).exists()
                && !Path::new(&format!("/sys/class/net/{n}/wireless")).exists()
        })
        .collect();
    names.sort();
    names
}

fn list_wireless_ifaces() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n != "lo" && Path::new(&format!("/sys/class/net/{n}/wireless")).exists())
        .collect();
    names.sort();
    names
}

fn prepare_wifi_config(esp_cfg: &EspBootstrapConfig) -> Option<PreparedWifi> {
    let (content, ssid_label) = if let Some(ref raw) = esp_cfg.raw_wpa_supplicant_conf {
        (raw.clone(), esp_cfg.wifi.as_ref().map(|w| w.ssid.clone()))
    } else {
        let wifi = esp_cfg.wifi.as_ref()?;
        (render_wpa_supplicant_conf(wifi), Some(wifi.ssid.clone()))
    };

    let _ = std::fs::create_dir_all("/run/wpa_supplicant");
    let conf_path = "/run/wpa_supplicant.conf";
    if let Err(e) = std::fs::write(conf_path, content) {
        eprintln!("[LIFERAFT] WARN failed to write {conf_path}: {e}");
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(conf_path, std::fs::Permissions::from_mode(0o600));
    }
    Some(PreparedWifi {
        conf_path: conf_path.to_string(),
        ssid_label,
    })
}

fn iface_has_carrier(iface: &str) -> bool {
    if let Ok(c) = std::fs::read_to_string(format!("/sys/class/net/{iface}/carrier")) {
        if c.trim() == "1" {
            return true;
        }
    }
    if let Ok(op) = std::fs::read_to_string(format!("/sys/class/net/{iface}/operstate")) {
        if op.trim() == "up" {
            return true;
        }
    }
    false
}

fn read_iface_mac(iface: &str) -> Option<String> {
    let addr = std::fs::read_to_string(format!("/sys/class/net/{iface}/address")).ok()?;
    let mac = addr.trim().to_string();
    if !mac.is_empty() && mac != "00:00:00:00:00:00" {
        Some(mac)
    } else {
        None
    }
}

fn read_iface_ipv4(iface: &str) -> Option<String> {
    let out = Command::new("/bin/busybox")
        .args(["ip", "-o", "-4", "addr", "show", "dev", iface])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        while let Some(tok) = parts.next() {
            if tok == "inet" {
                if let Some(cidr) = parts.next() {
                    return Some(cidr.split('/').next().unwrap_or(cidr).to_string());
                }
            }
        }
    }
    None
}

fn detect_primary_mac() -> Option<String> {
    let mut wired = list_wired_ifaces();
    wired.sort_by_key(|i| {
        (
            read_iface_ipv4(i).is_none(),
            !iface_has_carrier(i),
            i.clone(),
        )
    });
    for iface in &wired {
        if read_iface_ipv4(iface).is_some() || iface_has_carrier(iface) {
            if let Some(mac) = read_iface_mac(iface) {
                return Some(mac);
            }
        }
    }
    let mut wireless = list_wireless_ifaces();
    wireless.sort_by_key(|i| {
        (
            read_iface_ipv4(i).is_none(),
            !iface_has_carrier(i),
            i.clone(),
        )
    });
    for iface in &wireless {
        if read_iface_ipv4(iface).is_some() || iface_has_carrier(iface) {
            if let Some(mac) = read_iface_mac(iface) {
                return Some(mac);
            }
        }
    }
    for iface in wired.into_iter().chain(wireless) {
        if let Some(mac) = read_iface_mac(&iface) {
            return Some(mac);
        }
    }
    None
}

fn apply_static_ipv4(
    iface: &str,
    ip_cidr: &str,
    gateway: Option<&str>,
    dns: Option<&str>,
    mode: &str,
    wifi_ssid: Option<String>,
) -> NetworkStatus {
    let _ = Command::new("/bin/busybox")
        .args(["ip", "addr", "flush", "dev", iface])
        .status();
    let _ = Command::new("/bin/busybox")
        .args(["ip", "addr", "add", ip_cidr, "dev", iface])
        .status();
    let gw = gateway.or_else(|| {
        if ip_cidr.starts_with("10.0.2.") {
            Some("10.0.2.2")
        } else {
            None
        }
    });
    if let Some(gw_ip) = gw {
        let _ = Command::new("/bin/busybox")
            .args([
                "ip", "route", "replace", "default", "via", gw_ip, "dev", iface,
            ])
            .status();
    }
    if let Some(dns_ip) = dns {
        let _ = std::fs::write("/etc/resolv.conf", format!("nameserver {dns_ip}\n"));
    }
    let mac = read_iface_mac(iface);
    let ipv4 = Some(ip_cidr.split('/').next().unwrap_or(ip_cidr).to_string());
    println!(
        "[LIFERAFT] NET_UP iface={iface} mac={} mode={mode} ip={ip_cidr}",
        mac.as_deref().unwrap_or("unknown")
    );
    NetworkStatus {
        iface: Some(iface.to_string()),
        mac,
        ipv4,
        mode: mode.to_string(),
        wifi_ssid,
        wifi_detail: None,
    }
}

fn run_udhcpc(iface: &str, tries: &str, interval: &str) -> bool {
    Command::new("/bin/busybox")
        .args([
            "udhcpc",
            "-i",
            iface,
            "-n",
            "-q",
            "-t",
            tries,
            "-T",
            interval,
            "-s",
            "/etc/udhcpc.script",
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn process_is_alive(pid: &str) -> bool {
    let trimmed = pid.trim();
    !trimmed.is_empty()
        && trimmed.bytes().all(|b| b.is_ascii_digit())
        && Path::new(&format!("/proc/{trimmed}")).exists()
}

/// Extract a concise, non-secret summary line from `wpa_supplicant` logs or stderr.
/// Never returns any line that mentions credential fields (`psk`, `passphrase`, `password`, etc.).
fn sanitize_wifi_log_summary(raw: &str) -> Option<String> {
    let mut fallback: Option<String> = None;
    let is_sensitive = |lower: &str| {
        lower.contains("psk")
            || lower.contains("passphrase")
            || lower.contains("password")
            || lower.contains("sae_password")
            || lower.contains("network_key")
            || lower.contains("netowrk_key")
    };
    let truncate_line = |s: &str| -> String {
        let compact = s.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut out = String::new();
        for ch in compact.chars() {
            if out.len() + ch.len_utf8() > 96 {
                out.push_str("...");
                break;
            }
            out.push(ch);
        }
        out
    };
    for line in raw.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if is_sensitive(&lower) {
            continue;
        }
        if fallback.is_none() {
            fallback = Some(truncate_line(trimmed));
        }
        if trimmed.contains("CTRL-EVENT-")
            || trimmed.contains("nl80211:")
            || trimmed.contains("Failed")
            || trimmed.contains("Trying to associate")
            || trimmed.contains("Associated with")
            || trimmed.contains("Authentication with")
            || trimmed.contains("WPA:")
            || trimmed.contains("No network")
            || trimmed.contains("Could not")
            || trimmed.contains("ioctl")
        {
            return Some(truncate_line(trimmed));
        }
    }
    fallback
}

fn read_wpa_log_summary(log_path: &str) -> Option<String> {
    std::fs::read_to_string(log_path)
        .ok()
        .and_then(|s| sanitize_wifi_log_summary(&s))
}

fn connect_wifi(
    wifi: &PreparedWifi,
    static_ip: Option<&str>,
    gateway: Option<&str>,
    dns: Option<&str>,
) -> Result<NetworkStatus, (Option<String>, String)> {
    if !Path::new("/usr/sbin/wpa_supplicant").exists() {
        eprintln!("[LIFERAFT] WARN Wi-Fi configured but /usr/sbin/wpa_supplicant is not present");
        return Err((None, "wpa-binary-missing".to_string()));
    }

    if Path::new("/usr/sbin/rfkill").exists() {
        let _ = Command::new("/usr/sbin/rfkill")
            .args(["unblock", "all"])
            .status();
    }

    // Wait briefly for async firmware load (e.g. iwlwifi + iwlmvm) to register wlan*
    let mut wlans = Vec::new();
    for _ in 0..32 {
        wlans = list_wireless_ifaces();
        if !wlans.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(250));
    }
    if wlans.is_empty() {
        eprintln!("[LIFERAFT] WARN Wi-Fi configured but no wireless interface appeared");
        return Err((None, "no-wlan-iface".to_string()));
    }

    let iface = wlans[0].clone();
    let pid_file = "/run/wpa_supplicant.pid";
    let log_file = "/run/wpa_supplicant.log";

    let existing_pid = std::fs::read_to_string(pid_file)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|p| process_is_alive(p));

    if !(existing_pid.is_some() && iface_has_carrier(&iface)) {
        println!(
            "[LIFERAFT] WIFI_CONNECTING iface={iface} ssid={}",
            wifi.ssid_label.as_deref().unwrap_or("custom-wpa")
        );
        let _ = Command::new("/bin/busybox")
            .args(["ip", "link", "set", &iface, "up"])
            .status();

        if let Some(old_pid) = existing_pid {
            let _ = Command::new("/bin/busybox")
                .args(["kill", &old_pid])
                .status();
            thread::sleep(Duration::from_millis(200));
        }
        let _ = std::fs::remove_file(format!("/run/wpa_supplicant/{iface}"));
        let _ = std::fs::remove_file(log_file);

        let launch = Command::new("/usr/sbin/wpa_supplicant")
            .args([
                "-B",
                "-i",
                &iface,
                "-c",
                &wifi.conf_path,
                "-D",
                "nl80211",
                "-P",
                pid_file,
                "-f",
                log_file,
            ])
            .output();
        match launch {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let stdout = String::from_utf8_lossy(&out.stdout);
                let summary = sanitize_wifi_log_summary(&format!("{stdout}\n{stderr}"))
                    .or_else(|| read_wpa_log_summary(log_file))
                    .unwrap_or_else(|| format!("exit={}", out.status));
                let detail = format!("wpa-start-failed: {summary}");
                eprintln!("[LIFERAFT] WARN wpa_supplicant failed to start on {iface}: {summary}");
                return Err((Some(iface), detail));
            }
            Err(e) => {
                let detail = format!("wpa-exec-failed: {e}");
                eprintln!("[LIFERAFT] WARN wpa_supplicant exec failed on {iface}: {e}");
                return Err((Some(iface), detail));
            }
        }

        let mut associated = false;
        let mut exited_early = false;
        for step in 0..50 {
            if iface_has_carrier(&iface) {
                associated = true;
                break;
            }
            if step >= 4 {
                let alive = std::fs::read_to_string(pid_file)
                    .ok()
                    .is_some_and(|p| process_is_alive(&p));
                if !alive {
                    exited_early = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(500));
        }
        if !associated {
            let reason = read_wpa_log_summary(log_file);
            let prefix = if exited_early {
                "wpa-exited"
            } else {
                "assoc-timeout"
            };
            let detail = match reason {
                Some(r) => format!("{prefix}: {r}"),
                None => prefix.to_string(),
            };
            eprintln!("[LIFERAFT] WARN Wi-Fi did not associate on {iface} ({detail})");
            return Err((Some(iface), detail));
        }
        println!(
            "[LIFERAFT] WIFI_ASSOCIATED iface={iface} ssid={}",
            wifi.ssid_label.as_deref().unwrap_or("custom-wpa")
        );
    }

    if let Some(ip_cidr) = static_ip {
        return Ok(apply_static_ipv4(
            &iface,
            ip_cidr,
            gateway,
            dns,
            "wifi-static",
            wifi.ssid_label.clone(),
        ));
    }

    if run_udhcpc(&iface, "6", "2") {
        let mac = read_iface_mac(&iface);
        let ipv4 = read_iface_ipv4(&iface);
        println!(
            "[LIFERAFT] NET_UP iface={iface} mac={} mode=wifi-dhcp ssid={} ip={}",
            mac.as_deref().unwrap_or("unknown"),
            wifi.ssid_label.as_deref().unwrap_or("custom-wpa"),
            ipv4.as_deref().unwrap_or("unknown")
        );
        return Ok(NetworkStatus {
            iface: Some(iface),
            mac,
            ipv4,
            mode: "wifi-dhcp".to_string(),
            wifi_ssid: wifi.ssid_label.clone(),
            wifi_detail: None,
        });
    }

    eprintln!("[LIFERAFT] WARN Wi-Fi associated on {iface} but DHCP did not obtain a lease");
    Err((Some(iface), "associated-no-dhcp".to_string()))
}

fn resolve_readonly_config_esp<F>(
    crash_mode: bool,
    boot_media: &BootMediaStatus,
    crash_esp_probe: F,
) -> Option<BootedEsp>
where
    F: FnOnce() -> Option<BootedEsp>,
{
    if crash_mode {
        crash_esp_probe()
    } else {
        esp_for_readonly_config(boot_media).cloned()
    }
}

/// Discover wired NICs, bring newly appearing interfaces up, and keep
/// re-scanning on every carrier-wait tick so late-arriving USB Ethernet
/// adapters (e.g. RTL8153 after crash-kernel `reset_devices`) are not
/// masked by an already-present unplugged onboard PCI NIC.
fn discover_wired_ifaces_with_carrier<FL, FU, FC, FS>(
    probe_steps: usize,
    carrier_steps: usize,
    mut list_ifaces: FL,
    mut bring_up: FU,
    mut has_carrier: FC,
    mut sleep_ms: FS,
) -> Vec<String>
where
    FL: FnMut() -> Vec<String>,
    FU: FnMut(&str),
    FC: FnMut(&str) -> bool,
    FS: FnMut(u64),
{
    let mut wired = Vec::new();
    for _ in 0..probe_steps {
        wired = list_ifaces();
        if !wired.is_empty() {
            break;
        }
        sleep_ms(200);
    }

    let mut brought_up = std::collections::BTreeSet::new();
    for iface in &wired {
        if brought_up.insert(iface.clone()) {
            bring_up(iface);
        }
    }

    for step in 0..carrier_steps {
        let latest = list_ifaces();
        for iface in &latest {
            if brought_up.insert(iface.clone()) {
                bring_up(iface);
            }
        }
        if !latest.is_empty() {
            wired = latest;
        }
        if wired.iter().any(|i| has_carrier(i)) {
            break;
        }
        if step + 1 < carrier_steps {
            sleep_ms(250);
        }
    }

    wired
}

fn configure_network(
    static_ip: Option<&str>,
    gateway: Option<&str>,
    dns: Option<&str>,
    is_usb_bootstrap: bool,
    crash_mode: bool,
    wifi: Option<&PreparedWifi>,
) -> NetworkStatus {
    let _ = Command::new("/bin/busybox")
        .args(["ip", "link", "set", "lo", "up"])
        .status();

    let probe_steps = if crash_mode {
        25
    } else if wifi.is_some() {
        10
    } else {
        25
    };
    let carrier_steps = if crash_mode {
        if wifi.is_some() {
            24
        } else {
            32
        }
    } else if is_usb_bootstrap {
        20
    } else if wifi.is_some() {
        16
    } else {
        12
    };

    let mut wired = discover_wired_ifaces_with_carrier(
        probe_steps,
        carrier_steps,
        list_wired_ifaces,
        |iface| {
            let _ = Command::new("/bin/busybox")
                .args(["ip", "link", "set", iface, "up"])
                .status();
        },
        iface_has_carrier,
        |ms| thread::sleep(Duration::from_millis(ms)),
    );

    wired.sort_by_key(|i| (!iface_has_carrier(i), i.clone()));
    let wired_has_carrier = wired.iter().any(|i| iface_has_carrier(i));

    if let Some(ip_cidr) = static_ip {
        if wired_has_carrier || (wifi.is_none() && !wired.is_empty()) {
            return apply_static_ipv4(&wired[0], ip_cidr, gateway, dns, "static", None);
        }
    }

    if !wired.is_empty() && (wired_has_carrier || wifi.is_none()) {
        let dhcp_tries = if is_usb_bootstrap { "6" } else { "5" };
        let dhcp_interval = if is_usb_bootstrap { "2" } else { "1" };
        for iface in &wired {
            if wifi.is_some() && !iface_has_carrier(iface) {
                continue;
            }
            if run_udhcpc(iface, dhcp_tries, dhcp_interval) {
                let mac = read_iface_mac(iface);
                let ipv4 = read_iface_ipv4(iface);
                println!(
                    "[LIFERAFT] NET_UP iface={iface} mac={} mode=dhcp ip={}",
                    mac.as_deref().unwrap_or("unknown"),
                    ipv4.as_deref().unwrap_or("unknown")
                );
                return NetworkStatus {
                    iface: Some(iface.clone()),
                    mac,
                    ipv4,
                    mode: "dhcp".to_string(),
                    wifi_ssid: None,
                    wifi_detail: None,
                };
            }
        }
    }

    let mut wifi_err_iface: Option<String> = None;
    let mut wifi_err_detail: Option<String> = None;
    if let Some(wifi_cfg) = wifi {
        match connect_wifi(wifi_cfg, static_ip, gateway, dns) {
            Ok(net) => return net,
            Err((iface, detail)) => {
                wifi_err_iface = iface;
                wifi_err_detail = Some(detail);
            }
        }
    }

    let primary = if wifi.is_some() && !wired_has_carrier {
        wifi_err_iface
            .or_else(|| list_wireless_ifaces().into_iter().next())
            .or_else(|| wired.first().cloned())
    } else {
        wired
            .first()
            .cloned()
            .or_else(|| list_wireless_ifaces().into_iter().next())
    };
    let Some(primary) = primary else {
        eprintln!("[LIFERAFT] WARN no physical wired or wireless network interface found");
        return NetworkStatus {
            mode: "no-nic".to_string(),
            wifi_ssid: wifi.and_then(|w| w.ssid_label.clone()),
            wifi_detail: wifi_err_detail,
            ..Default::default()
        };
    };

    let mac = read_iface_mac(&primary);
    if is_usb_bootstrap || (crash_mode && !wired_has_carrier) {
        let pending_mode = if wifi.is_some() {
            "wifi-pending"
        } else {
            "dhcp-pending"
        };
        eprintln!(
            "[LIFERAFT] WARN network not yet ready (mode={pending_mode}); retrying in background"
        );
        NetworkStatus {
            iface: Some(primary),
            mac,
            ipv4: None,
            mode: pending_mode.to_string(),
            wifi_ssid: wifi.and_then(|w| w.ssid_label.clone()),
            wifi_detail: wifi_err_detail,
        }
    } else {
        let _ = Command::new("/bin/busybox")
            .args(["ip", "addr", "add", "10.0.2.15/24", "dev", &primary])
            .status();
        let _ = Command::new("/bin/busybox")
            .args(["ip", "route", "add", "default", "via", "10.0.2.2"])
            .status();
        println!("[LIFERAFT] NET_UP iface={primary} mode=fallback-slirp ip=10.0.2.15/24");
        NetworkStatus {
            iface: Some(primary),
            mac,
            ipv4: Some("10.0.2.15".to_string()),
            mode: "fallback-slirp".to_string(),
            wifi_ssid: None,
            wifi_detail: None,
        }
    }
}

fn spawn_background_network_retry(
    status: Arc<Mutex<AgentStatus>>,
    static_ip: Option<String>,
    gateway: Option<String>,
    dns: Option<String>,
    wifi: Option<PreparedWifi>,
    retry_interval_secs: u64,
) {
    thread::spawn(move || loop {
        thread::sleep(Duration::from_secs(retry_interval_secs.max(1)));
        let mut wired = list_wired_ifaces();
        for iface in &wired {
            let _ = Command::new("/bin/busybox")
                .args(["ip", "link", "set", iface, "up"])
                .status();
        }
        wired.sort_by_key(|i| (!iface_has_carrier(i), i.clone()));
        for iface in &wired {
            if !iface_has_carrier(iface) {
                continue;
            }
            if let Some(ref ip_cidr) = static_ip {
                let net = apply_static_ipv4(
                    iface,
                    ip_cidr,
                    gateway.as_deref(),
                    dns.as_deref(),
                    "static",
                    None,
                );
                status.lock().unwrap().network = net;
                print_console_banner(&status);
                return;
            }
            if run_udhcpc(iface, "3", "2") {
                let mac = read_iface_mac(iface);
                let ipv4 = read_iface_ipv4(iface);
                println!(
                    "[LIFERAFT] NET_UP iface={iface} mac={} mode=dhcp ip={}",
                    mac.as_deref().unwrap_or("unknown"),
                    ipv4.as_deref().unwrap_or("unknown")
                );
                status.lock().unwrap().network = NetworkStatus {
                    iface: Some(iface.clone()),
                    mac,
                    ipv4,
                    mode: "dhcp".to_string(),
                    wifi_ssid: None,
                    wifi_detail: None,
                };
                print_console_banner(&status);
                return;
            }
        }
        if let Some(ref wifi_cfg) = wifi {
            match connect_wifi(
                wifi_cfg,
                static_ip.as_deref(),
                gateway.as_deref(),
                dns.as_deref(),
            ) {
                Ok(net) => {
                    status.lock().unwrap().network = net;
                    print_console_banner(&status);
                    return;
                }
                Err((wlan_iface, detail)) => {
                    let changed = {
                        let mut guard = status.lock().unwrap();
                        let prev = guard.network.clone();
                        if let Some(iface) = wlan_iface {
                            guard.network.mac = read_iface_mac(&iface);
                            guard.network.iface = Some(iface);
                        }
                        guard.network.wifi_detail = Some(detail);
                        guard.network != prev
                    };
                    if changed {
                        print_console_banner(&status);
                    }
                }
            }
        }
    });
}

fn start_dropbear_if_present(authorized_keys: Option<&str>) -> String {
    if !Path::new("/usr/sbin/dropbear").exists() {
        return "absent".to_string();
    }
    let _ = std::fs::create_dir_all("/etc/dropbear");

    let key_only = if let Some(keys) = authorized_keys {
        install_authorized_keys(keys).is_ok()
    } else {
        false
    };

    let args: &[&str] = if key_only {
        &["-R", "-E", "-s", "-g", "-p", "22"]
    } else {
        &["-R", "-E", "-B", "-p", "22"]
    };
    let mode = if key_only { "key-only" } else { "dev-open" };

    match Command::new("/usr/sbin/dropbear").args(args).spawn() {
        Ok(_) => {
            println!("[LIFERAFT] DEV_SSH_STARTED port=22 mode={mode}");
            mode.to_string()
        }
        Err(e) => {
            eprintln!("[LIFERAFT] WARN dropbear launch failed: {e}");
            "failed".to_string()
        }
    }
}

fn install_authorized_keys(keys: &str) -> Result<(), String> {
    let ssh_dir = Path::new("/root/.ssh");
    let keys_file = ssh_dir.join("authorized_keys");
    std::fs::create_dir_all(ssh_dir).map_err(|e| e.to_string())?;
    std::fs::write(&keys_file, keys).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(ssh_dir, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::set_permissions(&keys_file, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn init_early_linux() {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;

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
            let c_src = CString::new(src).unwrap();
            let c_dst = CString::new(dst).unwrap();
            let c_fs = CString::new(fstype).unwrap();
            unsafe {
                let _ = libc::mount(
                    c_src.as_ptr(),
                    c_dst.as_ptr(),
                    c_fs.as_ptr(),
                    0,
                    std::ptr::null(),
                );
            }
        }
        for d in ["/run/lvm", "/run/lock/lvm"] {
            let _ = std::fs::create_dir_all(d);
        }

        if Path::new("/sbin/init-modules.sh").exists() {
            let _ = Command::new("/bin/busybox")
                .args(["sh", "/sbin/init-modules.sh"])
                .status();
        }

        // Mount efivarfs after loading modules so LoaderDevicePartUUID is readable
        let efivars = Path::new("/sys/firmware/efi/efivars");
        if efivars.exists() {
            let c_src = CString::new("efivarfs").unwrap();
            let c_dst = CString::new("/sys/firmware/efi/efivars").unwrap();
            let c_fs = CString::new("efivarfs").unwrap();
            unsafe {
                let _ = libc::mount(
                    c_src.as_ptr(),
                    c_dst.as_ptr(),
                    c_fs.as_ptr(),
                    0,
                    std::ptr::null(),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use liferaft_core::esp::{BootedEsp, DiskTransport};
    use std::path::PathBuf;

    fn sample_esp(disk: &str, transport: DiskTransport) -> BootedEsp {
        BootedEsp {
            disk_name: disk.trim_start_matches("/dev/").to_string(),
            disk_path: PathBuf::from(disk),
            disk_guid: "11111111-1111-1111-1111-111111111111".to_string(),
            part_path: PathBuf::from(format!("{disk}1")),
            part_name: "EFI System Partition".to_string(),
            part_uuid: "22222222-2222-2222-2222-222222222222".to_string(),
            sector_size: 512,
            removable: transport == DiskTransport::Usb,
            transport,
            is_usb_bootstrap: transport == DiskTransport::Usb,
            matched_by: "LoaderDevicePartUUID".to_string(),
        }
    }

    #[test]
    fn boot_media_fails_closed_on_unknown_ambiguous_crash_and_usb_target() {
        let unknown = BootMediaStatus::Unknown {
            reason: "no efivar".to_string(),
        };
        assert!(check_boot_media_allows_target(&unknown, Some("/dev/nvme0n1")).is_err());

        let ambig = BootMediaStatus::Ambiguous {
            reason: "2 esps".to_string(),
            candidates: vec![],
        };
        assert!(check_boot_media_allows_target(&ambig, Some("/dev/nvme0n1")).is_err());

        let crash = BootMediaStatus::CrashRecovery {
            reason: "crash kernel".to_string(),
        };
        assert!(check_boot_media_allows_target(&crash, Some("/dev/nvme0n1")).is_err());

        let usb = BootMediaStatus::Proven {
            esp: sample_esp("/dev/sda", DiskTransport::Usb),
        };
        assert!(check_boot_media_allows_target(&usb, Some("/dev/sda")).is_err());
        assert!(check_boot_media_allows_target(&usb, Some("/dev/nvme0n1")).is_ok());

        let nvme = BootMediaStatus::Proven {
            esp: sample_esp("/dev/nvme0n1", DiskTransport::Nvme),
        };
        assert!(check_boot_media_allows_target(&nvme, Some("/dev/nvme0n1")).is_ok());
    }

    #[test]
    fn storage_apply_defaults_to_preview_enforces_digests_400_409_and_partial_failure() {
        use liferaft_core::storage::{
            DiskInfo, EspAttestation, EspObservationStatus, FsProbeStatus, GptPartInfo,
            StorageProbes, GPT_ESP_TYPE_GUID_STR, MIB,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        let sample_state = |disk_gib: u64| StorageState {
            probe_complete: true,
            probes: StorageProbes::default(),
            disks: vec![DiskInfo {
                path: "/dev/vda".to_string(),
                name: "vda".to_string(),
                size_bytes: disk_gib * 1024 * MIB,
                sector_size: 512,
                removable: false,
                transport: DiskTransport::Virtio,
                has_gpt: true,
                disk_guid: Some("11111111-1111-1111-1111-111111111111".to_string()),
                gpt_header_valid: true,
                backup_gpt_valid: true,
                backup_at_disk_end: true,
                gpt_errors: vec![],
                esp_attestation: Some(EspAttestation {
                    part_number: 1,
                    part_path: "/dev/vda1".to_string(),
                    part_uuid: "22222222-2222-2222-2222-222222222222".to_string(),
                    start_lba: 2048,
                    end_lba: 526335,
                    start_byte: 2048 * 512,
                    end_byte: 526336 * 512 - 1,
                    size_bytes: 256 * MIB,
                    raw_sha256: Some("a".repeat(64)),
                    observation_status: EspObservationStatus::Observed,
                    observation_error: None,
                }),
                last_usable_lba: (disk_gib * 1024 * MIB / 512) - 34,
                partitions: vec![GptPartInfo {
                    number: 1,
                    path: "/dev/vda1".to_string(),
                    name: "EFI System Partition".to_string(),
                    type_guid: GPT_ESP_TYPE_GUID_STR.to_string(),
                    part_uuid: "22222222-2222-2222-2222-222222222222".to_string(),
                    start_lba: 2048,
                    end_lba: 526335,
                    start_byte: 2048 * 512,
                    end_byte: 526336 * 512 - 1,
                    size_bytes: 256 * MIB,
                    is_esp: true,
                    detected_fs: Some("vfat".to_string()),
                    fs_probe_status: FsProbeStatus::Probed,
                }],
            }],
            pvs: vec![],
            vgs: vec![],
            lvs: vec![],
        };

        let tpl_yaml = r#"
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: test-apply
spec:
  disk:
    byPath: /dev/vda
  esp:
    preserve: true
    minSizeMiB: 256
  lvm:
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: 512MiB
        filesystem: ext4
"#;
        let boot_media = BootMediaStatus::Proven {
            esp: sample_esp("/dev/vda", DiskTransport::Virtio),
        };
        let policy = StoragePolicy::default();
        let lock = Arc::new(Mutex::new(()));
        let writes = AtomicUsize::new(0);

        // 1) Default POST /v1/storage/apply (no confirm) returns preview and executes 0 writes.
        let req_default = HttpRequest {
            method: "POST".to_string(),
            path: "/v1/storage/apply".to_string(),
            body: tpl_yaml.to_string(),
            ..Default::default()
        };
        let (code, body) = handle_storage_apply(
            &req_default,
            &boot_media,
            &policy,
            &lock,
            || Ok(sample_state(2)),
            |plan, dry| {
                assert!(dry);
                apply_plan_detailed(plan, true)
            },
        );
        assert_eq!(code, "HTTP/1.1 200 OK");
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["outcome"], "preview");
        let plan_digest = parsed["planDigest"].as_str().unwrap().to_string();
        assert_eq!(plan_digest.len(), 64);

        // 2) Malformed query or confirm=true without digest returns 400 Bad Request.
        for bad_q in [
            "confirm=maybe",
            "confirm=true",
            "confirm=true&dry_run=true",
            "unknown=1",
            "confirm=true&plan_digest=not-a-sha",
        ] {
            let req = HttpRequest {
                method: "POST".to_string(),
                path: "/v1/storage/apply".to_string(),
                query: bad_q.to_string(),
                body: tpl_yaml.to_string(),
                ..Default::default()
            };
            let (code, _) = handle_storage_apply(
                &req,
                &boot_media,
                &policy,
                &lock,
                || Ok(sample_state(2)),
                |_, _| panic!("apply must not run on 400"),
            );
            assert_eq!(code, "HTTP/1.1 400 Bad Request", "query={bad_q}");
        }

        // 3) Stale digest (disk grew from 2 GiB to 4 GiB) returns 409 Conflict and 0 writes.
        let req_stale = HttpRequest {
            method: "POST".to_string(),
            path: "/v1/storage/apply".to_string(),
            query: format!("confirm=true&plan_digest={plan_digest}"),
            body: tpl_yaml.to_string(),
            ..Default::default()
        };
        let (code, body) = handle_storage_apply(
            &req_stale,
            &boot_media,
            &policy,
            &lock,
            || Ok(sample_state(4)),
            |_, _| panic!("apply must not run on drift"),
        );
        assert_eq!(code, "HTTP/1.1 409 Conflict");
        let conflict: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(conflict["expectedPlanDigest"], plan_digest);
        assert_ne!(conflict["actualPlanDigest"], plan_digest);

        // 4) Matching digest via header commits and returns 200 with outcome=committed.
        let mut hdrs = HashMap::new();
        hdrs.insert("x-liferaft-plan-digest".to_string(), plan_digest.clone());
        let req_commit = HttpRequest {
            method: "POST".to_string(),
            path: "/v1/storage/apply".to_string(),
            query: "confirm=true".to_string(),
            headers: hdrs,
            body: tpl_yaml.to_string(),
        };
        let (code, body) = handle_storage_apply(
            &req_commit,
            &boot_media,
            &policy,
            &lock,
            || Ok(sample_state(2)),
            |plan, dry| {
                assert!(!dry);
                writes.fetch_add(1, Ordering::SeqCst);
                ApplyReport {
                    outcome: ApplyOutcome::Committed,
                    template_name: plan.template_name.clone(),
                    target_disk: plan.target_disk.clone(),
                    esp_partition: plan.esp_partition.clone(),
                    esp_before: plan.esp_before.clone(),
                    esp_after: Some(plan.esp_before.clone()),
                    esp_verified_unchanged: true,
                    dry_run: false,
                    actions_planned: plan.actions.len(),
                    actions_executed: plan.actions.len(),
                    failed_action_index: None,
                    failed_action: None,
                    error: None,
                    log: vec!["OK".to_string()],
                }
            },
        );
        assert_eq!(code, "HTTP/1.1 200 OK");
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        let ok_json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(ok_json["outcome"], "committed");

        // 5) Concurrent mutation lock held -> 409 Conflict.
        let _held = lock.lock().unwrap();
        let (code, _) = handle_storage_apply(
            &req_commit,
            &boot_media,
            &policy,
            &lock,
            || Ok(sample_state(2)),
            |_, _| panic!("apply must not run while locked"),
        );
        assert_eq!(code, "HTTP/1.1 409 Conflict");
        drop(_held);

        // 6) Partial failure returns 500 with structured outcome=partial-failure.
        let (code, body) = handle_storage_apply(
            &req_commit,
            &boot_media,
            &policy,
            &lock,
            || Ok(sample_state(2)),
            |plan, _| ApplyReport {
                outcome: ApplyOutcome::PartialFailure,
                template_name: plan.template_name.clone(),
                target_disk: plan.target_disk.clone(),
                esp_partition: plan.esp_partition.clone(),
                esp_before: plan.esp_before.clone(),
                esp_after: Some(plan.esp_before.clone()),
                esp_verified_unchanged: true,
                dry_run: false,
                actions_planned: plan.actions.len(),
                actions_executed: 1,
                failed_action_index: Some(1),
                failed_action: plan.actions.get(1).cloned(),
                error: Some("simulated pvcreate failure".to_string()),
                log: vec!["CREATED_GPT_PART".to_string()],
            },
        );
        assert_eq!(code, "HTTP/1.1 500 Internal Server Error");
        let pf: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(pf["outcome"], "partial-failure");
        assert_eq!(pf["report"]["actionsExecuted"], 1);
        assert_eq!(pf["report"]["failedActionIndex"], 1);
    }

    #[test]
    fn prod_fails_closed_without_pki_and_mtls_enforces_rbac_and_strict_routes() {
        use liferaft_core::esp::EspTlsMaterials;
        use rustls::{ClientConfig, ClientConnection, RootCertStore};
        use rustls_pki_types::pem::PemObject;
        use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
        use std::net::SocketAddr;

        // 1) prod profile with missing PKI must fail closed (never plaintext HTTP).
        let empty_cfg = EspBootstrapConfig::default();
        let params = HashMap::new();
        let nonexistent_dir = PathBuf::from("/nonexistent-liferaft-pki-dir");
        let prod_missing = resolve_api_auth_mode("prod", &empty_cfg, &params, &nonexistent_dir);
        assert!(matches!(
            prod_missing,
            ApiAuthMode::DisabledMissingPki { .. }
        ));

        // Even with allow_insecure_dev_api=1, prod NEVER allows plaintext HTTP.
        let mut prod_insecure_params = HashMap::new();
        prod_insecure_params.insert(
            "liferaft.allow_insecure_dev_api".to_string(),
            "1".to_string(),
        );
        let prod_still_closed =
            resolve_api_auth_mode("prod", &empty_cfg, &prod_insecure_params, &nonexistent_dir);
        assert!(matches!(
            prod_still_closed,
            ApiAuthMode::DisabledMissingPki { .. }
        ));

        // 2) dev profile without PKI defaults to read-only plaintext HTTP.
        let dev_default = resolve_api_auth_mode("dev", &empty_cfg, &params, &nonexistent_dir);
        assert!(matches!(
            dev_default,
            ApiAuthMode::DevHttp {
                allow_insecure_writes: false
            }
        ));

        // Verify dev plaintext blocks mutating routes with 403 and rejects unknown routes with 404.
        let dummy_status = Arc::new(Mutex::new(AgentStatus {
            name: "liferaft-agent",
            version: "0.1.0",
            arch: "test",
            profile: "dev".to_string(),
            boot_mode: "normal".to_string(),
            booted_disk: None,
            booted_esp: None,
            boot_media: BootMediaStatus::Unknown {
                reason: "test".to_string(),
            },
            api_mode: "dev-http-readonly".to_string(),
            ssh_mode: "disabled".to_string(),
            network: NetworkStatus::default(),
            ipxe_url: None,
            state: "ready".to_string(),
            boot: BootStatus::default(),
            crash_report: None,
        }));
        let boot_media = BootMediaStatus::Unknown {
            reason: "test".to_string(),
        };
        let policy = StoragePolicy::default();
        let lock = Arc::new(Mutex::new(()));
        let boot_cfg = BootRuntimeConfig::from_env("dev", &empty_cfg, &params, &nonexistent_dir);
        let boot_ctrl = Arc::new(BootController::new(BootConfig::default(), false));
        let boot_in_flight = Arc::new(AtomicBool::new(false));
        let dev_ro_auth = RequestAuth::DevHttp {
            allow_insecure_writes: false,
        };
        assert_eq!(
            handle_http_request(
                &HttpRequest {
                    method: "GET".to_string(),
                    path: "/v1/status".to_string(),
                    ..Default::default()
                },
                &dummy_status,
                &boot_media,
                &policy,
                &lock,
                &boot_cfg,
                &boot_ctrl,
                &boot_in_flight,
                &dev_ro_auth,
            )
            .0,
            "HTTP/1.1 200 OK"
        );
        assert_eq!(
            handle_http_request(
                &HttpRequest {
                    method: "POST".to_string(),
                    path: "/v1/boot/kexec".to_string(),
                    ..Default::default()
                },
                &dummy_status,
                &boot_media,
                &policy,
                &lock,
                &boot_cfg,
                &boot_ctrl,
                &boot_in_flight,
                &dev_ro_auth,
            )
            .0,
            "HTTP/1.1 403 Forbidden"
        );
        assert_eq!(
            handle_http_request(
                &HttpRequest {
                    method: "GET".to_string(),
                    path: "/nonexistent".to_string(),
                    ..Default::default()
                },
                &dummy_status,
                &boot_media,
                &policy,
                &lock,
                &boot_cfg,
                &boot_ctrl,
                &boot_in_flight,
                &dev_ro_auth,
            )
            .0,
            "HTTP/1.1 404 Not Found"
        );
        assert_eq!(
            handle_http_request(
                &HttpRequest {
                    method: "GET".to_string(),
                    path: "/v1/boot/kexec".to_string(),
                    ..Default::default()
                },
                &dummy_status,
                &boot_media,
                &policy,
                &lock,
                &boot_cfg,
                &boot_ctrl,
                &boot_in_flight,
                &dev_ro_auth,
            )
            .0,
            "HTTP/1.1 405 Method Not Allowed"
        );

        // 3) Full loopback HTTPS + mTLS server with ephemeral OpenSSL PKI.
        let pki = tls::test_pki::generate_ephemeral_pki("loopback-mtls");
        let esp_with_pki = EspBootstrapConfig {
            tls: EspTlsMaterials {
                ca_pem: Some(pki.ca_pem.clone()),
                node_cert_pem: Some(pki.server_cert_pem.clone()),
                node_key_pem: Some(pki.server_key_pem.clone()),
            },
            ..Default::default()
        };
        let mtls_auth = resolve_api_auth_mode("prod", &esp_with_pki, &params, &nonexistent_dir);
        assert!(
            matches!(mtls_auth, ApiAuthMode::Mtls { .. }),
            "expected Mtls, got: {}",
            match &mtls_auth {
                ApiAuthMode::Mtls { source, .. } => format!("Mtls({source})"),
                ApiAuthMode::DevHttp {
                    allow_insecure_writes,
                } => format!("DevHttp({allow_insecure_writes})"),
                ApiAuthMode::DisabledMissingPki { reason } =>
                    format!("DisabledMissingPki({reason})"),
            }
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        let srv_status = Arc::clone(&dummy_status);
        let srv_bm = boot_media.clone();
        let srv_pol = policy.clone();
        let srv_lock = Arc::clone(&lock);
        let srv_bcfg = boot_cfg.clone();
        let srv_bctrl = Arc::clone(&boot_ctrl);
        let srv_bif = Arc::clone(&boot_in_flight);
        thread::spawn(move || {
            serve_api_listener(
                listener, srv_status, srv_bm, srv_pol, srv_lock, srv_bcfg, srv_bctrl, srv_bif,
                mtls_auth,
            );
        });

        let provider = tls::ring_crypto_provider();
        let make_roots = |ca_pem: &str| {
            let mut roots = RootCertStore::empty();
            let ca = CertificateDer::pem_slice_iter(ca_pem.as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            roots.add_parsable_certificates(ca);
            Arc::new(roots)
        };

        let send_mtls = |cert_pem: Option<(&str, &str)>, raw_req: &str| -> Result<String, String> {
            let roots = make_roots(&pki.ca_pem);
            let builder = ClientConfig::builder_with_provider(provider.clone())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots);
            let cfg = match cert_pem {
                Some((c, k)) => {
                    let certs = CertificateDer::pem_slice_iter(c.as_bytes())
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap();
                    let key = PrivateKeyDer::from_pem_slice(k.as_bytes()).unwrap();
                    builder.with_client_auth_cert(certs, key).unwrap()
                }
                None => builder.with_no_client_auth(),
            };
            let tcp = TcpStream::connect(addr).map_err(|e| e.to_string())?;
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
            let server_name = ServerName::try_from("localhost").unwrap();
            let conn = ClientConnection::new(Arc::new(cfg), server_name).unwrap();
            let mut tls_stream = StreamOwned::new(conn, tcp);
            tls_stream
                .write_all(raw_req.as_bytes())
                .map_err(|e| e.to_string())?;
            tls_stream.flush().map_err(|e| e.to_string())?;
            let mut resp = String::new();
            tls_stream
                .read_to_string(&mut resp)
                .map_err(|e| e.to_string())?;
            if resp.is_empty() {
                return Err("empty response (peer closed)".to_string());
            }
            Ok(resp)
        };

        // 3a) Plaintext HTTP client to mTLS listener must fail / receive no HTTP 200.
        {
            let mut tcp = TcpStream::connect(addr).unwrap();
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = tcp.write_all(b"GET /v1/status HTTP/1.1\r\nHost: localhost\r\n\r\n");
            let mut buf = Vec::new();
            let _ = tcp.read_to_end(&mut buf);
            assert!(
                !String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 200"),
                "plaintext HTTP must never succeed on mTLS listener"
            );
        }

        let get_status = "GET /v1/status HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let get_404 = "GET /does-not-exist HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let post_kexec =
            "POST /v1/boot/kexec HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n";
        let post_apply_commit = "POST /v1/storage/apply?confirm=true HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n";

        // 3b) TLS without client cert must fail handshake.
        assert!(send_mtls(None, get_status).is_err());

        // 3c) TLS with untrusted CA client cert must fail handshake.
        assert!(send_mtls(
            Some((&pki.untrusted_cert_pem, &pki.untrusted_key_pem)),
            get_status,
        )
        .is_err());

        // 3d) Valid CA cert with unknown OU gets 403 Forbidden.
        let guest_resp = send_mtls(
            Some((&pki.unknown_ou_cert_pem, &pki.unknown_ou_key_pem)),
            get_status,
        )
        .unwrap();
        assert!(
            guest_resp.starts_with("HTTP/1.1 403 Forbidden"),
            "{guest_resp}"
        );

        // 3e) OU=readonly: allowed GET /v1/status, 404 unknown, 403 on kexec & storage apply commit.
        let ro_status = send_mtls(
            Some((&pki.readonly_cert_pem, &pki.readonly_key_pem)),
            get_status,
        )
        .unwrap();
        assert!(ro_status.starts_with("HTTP/1.1 200 OK"), "{ro_status}");

        let ro_404 = send_mtls(
            Some((&pki.readonly_cert_pem, &pki.readonly_key_pem)),
            get_404,
        )
        .unwrap();
        assert!(ro_404.starts_with("HTTP/1.1 404 Not Found"), "{ro_404}");

        let ro_kexec = send_mtls(
            Some((&pki.readonly_cert_pem, &pki.readonly_key_pem)),
            post_kexec,
        )
        .unwrap();
        assert!(ro_kexec.starts_with("HTTP/1.1 403 Forbidden"), "{ro_kexec}");

        let ro_apply = send_mtls(
            Some((&pki.readonly_cert_pem, &pki.readonly_key_pem)),
            post_apply_commit,
        )
        .unwrap();
        assert!(ro_apply.starts_with("HTTP/1.1 403 Forbidden"), "{ro_apply}");

        // 3f) OU=bmc-automation: denied 403 on storage apply commit, passes auth on kexec (gets 400 missing ipxeUrl).
        let auto_apply = send_mtls(
            Some((&pki.automation_cert_pem, &pki.automation_key_pem)),
            post_apply_commit,
        )
        .unwrap();
        assert!(
            auto_apply.starts_with("HTTP/1.1 403 Forbidden"),
            "{auto_apply}"
        );

        let auto_kexec = send_mtls(
            Some((&pki.automation_cert_pem, &pki.automation_key_pem)),
            post_kexec,
        )
        .unwrap();
        assert!(
            auto_kexec.starts_with("HTTP/1.1 400 Bad Request"),
            "{auto_kexec}"
        );

        // 3g) OU=admin: passes auth on storage apply commit (gets 400 missing digest, not 403).
        let admin_apply = send_mtls(
            Some((&pki.admin_cert_pem, &pki.admin_key_pem)),
            post_apply_commit,
        )
        .unwrap();
        assert!(
            admin_apply.starts_with("HTTP/1.1 400 Bad Request"),
            "{admin_apply}"
        );
    }

    #[test]
    fn usb_installer_and_internal_esp_console_screens_are_distinct() {
        let guarded = render_usb_installer_screen(
            "0.1.0",
            "x86_64",
            "dev",
            "/dev/sda1",
            "LIFERAFT-USB",
            "/dev/nvme0n1",
            "nvme",
            256 * 1024 * 1024 * 1024,
            512,
            "ESP(vfat), VG:old",
            "6 files (pki=no, wifi=yes, ssh-keys=yes)",
            true,
            5,
        );
        assert!(guarded.contains("LIFERAFT USB INSTALLER  [DESTRUCTIVE]"));
        assert!(guarded.contains("Press ENTER to ERASE /dev/nvme0n1"));
        assert!(guarded.contains("VG:old"));

        let auto = render_usb_installer_screen(
            "0.1.0",
            "x86_64",
            "prod",
            "/dev/sda1",
            "LIFERAFT-USB",
            "/dev/nvme0n1",
            "nvme",
            256 * 1024 * 1024 * 1024,
            512,
            "blank disk",
            "9 files (pki=yes, wifi=no, ssh-keys=no)",
            false,
            5,
        );
        assert!(auto.contains("LIFERAFT USB INSTALLER  [DESTRUCTIVE]"));
        assert!(auto.contains("AUTO-FLASH — Erasing /dev/nvme0n1 in 5s"));

        let internal_status = AgentStatus {
            name: "liferaft-agent",
            version: "0.1.0",
            arch: "x86_64",
            profile: "prod".to_string(),
            boot_mode: "normal".to_string(),
            booted_disk: Some("/dev/nvme0n1".to_string()),
            booted_esp: Some("/dev/nvme0n1p1".to_string()),
            boot_media: BootMediaStatus::Unknown {
                reason: "test".to_string(),
            },
            api_mode: "https-mtls".to_string(),
            ssh_mode: "disabled".to_string(),
            network: NetworkStatus {
                iface: Some("eth0".to_string()),
                mac: Some("52:54:00:12:34:56".to_string()),
                ipv4: Some("192.0.2.50".to_string()),
                mode: "dhcp".to_string(),
                wifi_ssid: None,
                wifi_detail: None,
            },
            ipxe_url: None,
            state: "ready".to_string(),
            boot: BootStatus::default(),
            crash_report: None,
        };
        let internal_banner =
            render_console_banner(&internal_status, "/dev/nvme0n1(nvme,238.5 GiB)");
        assert!(internal_banner.contains("LIFERAFT READY  [INTERNAL ESP — PROTECTED]"));
        assert!(internal_banner.contains("PROTECTED — ESP immutable"));
        assert!(!internal_banner.contains("USB INSTALLER"));

        let mut crash_status = internal_status;
        crash_status.boot_mode = "crash".to_string();
        let crash_banner = render_console_banner(&crash_status, "/dev/nvme0n1(nvme,238.5 GiB)");
        assert!(crash_banner.contains("LIFERAFT CRASH RECOVERY"));

        // Confirm /v1/bootstrap/install is no longer exposed on the HTTP router.
        let removed_req = HttpRequest {
            method: "POST".to_string(),
            path: "/v1/bootstrap/install".to_string(),
            ..Default::default()
        };
        let (status_line, err_body) = required_role_for_route(&removed_req).unwrap_err();
        assert_eq!(status_line, "HTTP/1.1 404 Not Found");
        assert!(err_body.contains("\"not_found\""));
    }

    #[test]
    fn healthz_capabilities_and_typed_error_envelopes() {
        let dummy_status = Arc::new(Mutex::new(AgentStatus {
            name: "liferaft-agent",
            version: "0.1.0",
            arch: "test",
            profile: "prod".to_string(),
            boot_mode: "normal".to_string(),
            booted_disk: None,
            booted_esp: None,
            boot_media: BootMediaStatus::Unknown {
                reason: "test".to_string(),
            },
            api_mode: "https-mtls".to_string(),
            ssh_mode: "disabled".to_string(),
            network: NetworkStatus::default(),
            ipxe_url: None,
            state: "ready".to_string(),
            boot: BootStatus::default(),
            crash_report: None,
        }));
        let boot_media = BootMediaStatus::Proven {
            esp: liferaft_core::esp::BootedEsp {
                disk_name: "sda".to_string(),
                disk_path: PathBuf::from("/dev/sda"),
                disk_guid: "11111111-1111-1111-1111-111111111111".to_string(),
                part_path: PathBuf::from("/dev/sda1"),
                part_name: "LIFERAFT-USB".to_string(),
                part_uuid: "22222222-2222-2222-2222-222222222222".to_string(),
                sector_size: 512,
                removable: true,
                transport: liferaft_core::esp::DiskTransport::Usb,
                is_usb_bootstrap: true,
                matched_by: "LoaderDevicePartUUID".to_string(),
            },
        };
        let policy = StoragePolicy::default();
        let lock = Arc::new(Mutex::new(()));
        let empty_cfg = EspBootstrapConfig::default();
        let params = HashMap::new();
        let boot_cfg = BootRuntimeConfig::from_env("prod", &empty_cfg, &params, Path::new("/none"));
        let boot_ctrl = Arc::new(BootController::new(BootConfig::default(), false));
        let boot_in_flight = Arc::new(AtomicBool::new(false));
        let admin_auth = RequestAuth::DevHttp {
            allow_insecure_writes: true,
        };
        let ro_auth = RequestAuth::DevHttp {
            allow_insecure_writes: false,
        };

        // GET /v1/healthz
        let (code, body) = handle_http_request(
            &HttpRequest {
                method: "GET".to_string(),
                path: "/v1/healthz".to_string(),
                ..Default::default()
            },
            &dummy_status,
            &boot_media,
            &policy,
            &lock,
            &boot_cfg,
            &boot_ctrl,
            &boot_in_flight,
            &ro_auth,
        );
        assert_eq!(code, "HTTP/1.1 200 OK");
        let hz: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(hz["status"], "ok");
        assert_eq!(hz["apiVersion"], "v1");

        // GET /v1/capabilities
        let (code, body) = handle_http_request(
            &HttpRequest {
                method: "GET".to_string(),
                path: "/v1/capabilities".to_string(),
                ..Default::default()
            },
            &dummy_status,
            &boot_media,
            &policy,
            &lock,
            &boot_cfg,
            &boot_ctrl,
            &boot_in_flight,
            &ro_auth,
        );
        assert_eq!(code, "HTTP/1.1 200 OK");
        let cap: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(cap["apiVersion"], "v1");
        assert_eq!(cap["limits"]["maxHeaderBytes"], MAX_HTTP_HEADER_BYTES);
        assert_eq!(cap["limits"]["maxBodyBytes"], MAX_HTTP_BODY_BYTES);
        assert_eq!(
            cap["limits"]["maxConcurrentConnections"],
            MAX_CONCURRENT_API_CONNS
        );
        assert_eq!(cap["features"]["typedErrors"], true);

        // Typed error envelopes across routes
        let cases = [
            (
                HttpRequest {
                    method: "GET".to_string(),
                    path: "/v1/does-not-exist".to_string(),
                    ..Default::default()
                },
                &ro_auth,
                "HTTP/1.1 404 Not Found",
                "not_found",
            ),
            (
                HttpRequest {
                    method: "DELETE".to_string(),
                    path: "/v1/healthz".to_string(),
                    ..Default::default()
                },
                &ro_auth,
                "HTTP/1.1 405 Method Not Allowed",
                "method_not_allowed",
            ),
            (
                HttpRequest {
                    method: "POST".to_string(),
                    path: "/v1/boot/kexec".to_string(),
                    ..Default::default()
                },
                &ro_auth,
                "HTTP/1.1 403 Forbidden",
                "forbidden",
            ),
            (
                HttpRequest {
                    method: "POST".to_string(),
                    path: "/v1/storage/plan".to_string(),
                    body: "{not valid json or yaml".to_string(),
                    ..Default::default()
                },
                &admin_auth,
                "HTTP/1.1 400 Bad Request",
                "schema_error",
            ),
            (
                HttpRequest {
                    method: "POST".to_string(),
                    path: "/v1/storage/plan".to_string(),
                    body: r#"{"apiVersion":"liferaft.io/v1alpha1","kind":"StorageTemplate","metadata":{"name":"t"},"spec":{"disk":{"byPath":"/dev/sda"},"esp":{"preserve":true}}}"#.to_string(),
                    ..Default::default()
                },
                &admin_auth,
                "HTTP/1.1 422 Unprocessable Entity",
                "booted_usb_protected",
            ),
        ];

        for (req, auth, expected_status, expected_code) in cases {
            let (status_line, body) = handle_http_request(
                &req,
                &dummy_status,
                &boot_media,
                &policy,
                &lock,
                &boot_cfg,
                &boot_ctrl,
                &boot_in_flight,
                auth,
            );
            assert_eq!(status_line, expected_status, "path={}", req.path);
            let err: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(err["code"], expected_code, "body={body}");
            assert!(err["error"].is_string(), "body={body}");
            assert!(err["details"].is_object(), "body={body}");
        }
    }

    #[test]
    fn strict_http_request_limits_and_malformed_framing() {
        use std::io::Cursor;

        // 1) Content-Length > MAX_HTTP_BODY_BYTES -> 413 payload_too_large
        let raw_413 = format!(
            "POST /v1/storage/plan HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            MAX_HTTP_BODY_BYTES + 1
        );
        let err = read_http_request(&mut Cursor::new(raw_413.as_bytes())).unwrap_err();
        let (status, body) = err.to_http_response().unwrap();
        assert_eq!(status, "HTTP/1.1 413 Payload Too Large");
        let j: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(j["code"], "payload_too_large");

        // 2) Oversized headers (> MAX_HTTP_HEADER_BYTES) -> 431 headers_too_large
        let big_val = "x".repeat(MAX_HTTP_HEADER_BYTES + 64);
        let raw_431 = format!("GET /v1/healthz HTTP/1.1\r\nX-Big: {big_val}\r\n\r\n");
        let err = read_http_request(&mut Cursor::new(raw_431.as_bytes())).unwrap_err();
        let (status, body) = err.to_http_response().unwrap();
        assert_eq!(status, "HTTP/1.1 431 Request Header Fields Too Large");
        let j: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(j["code"], "headers_too_large");

        // 3) Transfer-Encoding: chunked -> 400 invalid_request
        let raw_chunked =
            "POST /v1/boot/kexec HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
        let err = read_http_request(&mut Cursor::new(raw_chunked.as_bytes())).unwrap_err();
        let (status, body) = err.to_http_response().unwrap();
        assert_eq!(status, "HTTP/1.1 400 Bad Request");
        let j: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(j["code"], "invalid_request");

        // 4) Duplicate conflicting Content-Length -> 400 invalid_request
        let raw_dup =
            "POST /v1/boot/kexec HTTP/1.1\r\nContent-Length: 2\r\nContent-Length: 4\r\n\r\n{}";
        let err = read_http_request(&mut Cursor::new(raw_dup.as_bytes())).unwrap_err();
        let (status, body) = err.to_http_response().unwrap();
        assert_eq!(status, "HTTP/1.1 400 Bad Request");
        let j: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(j["code"], "invalid_request");

        // 5) Non-numeric Content-Length -> 400 invalid_request
        let raw_bad_cl = "POST /v1/boot/kexec HTTP/1.1\r\nContent-Length: abc\r\n\r\n";
        let err = read_http_request(&mut Cursor::new(raw_bad_cl.as_bytes())).unwrap_err();
        let (status, body) = err.to_http_response().unwrap();
        assert_eq!(status, "HTTP/1.1 400 Bad Request");
        let j: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(j["code"], "invalid_request");

        // 6) Truncated body -> 400 invalid_request
        let raw_trunc = "POST /v1/boot/kexec HTTP/1.1\r\nContent-Length: 20\r\n\r\n{}";
        let err = read_http_request(&mut Cursor::new(raw_trunc.as_bytes())).unwrap_err();
        let (status, body) = err.to_http_response().unwrap();
        assert_eq!(status, "HTTP/1.1 400 Bad Request");
        let j: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(j["code"], "invalid_request");
    }

    #[test]
    fn concurrent_listener_non_blocking_healthz_and_503_overloaded() {
        let dummy_status = Arc::new(Mutex::new(AgentStatus {
            name: "liferaft-agent",
            version: "0.1.0",
            arch: "test",
            profile: "dev".to_string(),
            boot_mode: "normal".to_string(),
            booted_disk: None,
            booted_esp: None,
            boot_media: BootMediaStatus::Unknown {
                reason: "test".to_string(),
            },
            api_mode: "dev-http-readonly".to_string(),
            ssh_mode: "disabled".to_string(),
            network: NetworkStatus::default(),
            ipxe_url: None,
            state: "ready".to_string(),
            boot: BootStatus::default(),
            crash_report: None,
        }));
        let boot_media = BootMediaStatus::Unknown {
            reason: "test".to_string(),
        };
        let policy = StoragePolicy::default();
        let lock = Arc::new(Mutex::new(()));
        let empty_cfg = EspBootstrapConfig::default();
        let params = HashMap::new();
        let boot_cfg = BootRuntimeConfig::from_env("dev", &empty_cfg, &params, Path::new("/none"));
        let boot_ctrl = Arc::new(BootController::new(BootConfig::default(), false));
        let boot_in_flight = Arc::new(AtomicBool::new(false));
        let api_auth = ApiAuthMode::DevHttp {
            allow_insecure_writes: false,
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            serve_api_listener_with_limit(
                listener,
                dummy_status,
                boot_media,
                policy,
                lock,
                boot_cfg,
                boot_ctrl,
                boot_in_flight,
                api_auth,
                2,
            );
        });

        // Hold 1 slow/stalled connection open without sending anything.
        let stall1 = TcpStream::connect(addr).unwrap();
        thread::sleep(Duration::from_millis(40));

        // Connection 2: GET /v1/healthz MUST succeed immediately despite stall1.
        {
            let mut fast = TcpStream::connect(addr).unwrap();
            fast.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            fast.write_all(b"GET /v1/healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let mut resp = String::new();
            fast.read_to_string(&mut resp).unwrap();
            assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
            assert!(resp.contains(r#""status":"ok""#), "{resp}");
        }

        // Hold a 2nd slow connection so both slots (max_conns = 2) are saturated.
        let stall2 = TcpStream::connect(addr).unwrap();
        thread::sleep(Duration::from_millis(60));

        // Connection 3: MUST receive HTTP 503 Service Unavailable with code="overloaded".
        {
            let mut over = TcpStream::connect(addr).unwrap();
            over.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let _ = over.write_all(b"GET /v1/healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
            let mut resp = String::new();
            over.read_to_string(&mut resp).unwrap();
            assert!(
                resp.starts_with("HTTP/1.1 503 Service Unavailable"),
                "{resp}"
            );
            let (_, body) = resp.split_once("\r\n\r\n").unwrap();
            let j: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(j["code"], "overloaded");
            assert_eq!(j["details"]["maxConcurrentConnections"], 2);
        }

        drop(stall1);
        drop(stall2);
    }

    #[test]
    fn boot_config_hold_and_power_reset_endpoints_enforce_rbac_and_state() {
        let empty_cfg = EspBootstrapConfig::default();
        let params = HashMap::new();
        let boot_cfg = BootRuntimeConfig::from_env("dev", &empty_cfg, &params, Path::new("/none"));
        let boot_ctrl = Arc::new(BootController::new(BootConfig::default(), false));
        let boot_in_flight = Arc::new(AtomicBool::new(false));
        let lock = Arc::new(Mutex::new(()));
        let policy = StoragePolicy::default();
        let boot_media = BootMediaStatus::Unknown {
            reason: "test".to_string(),
        };
        let status = Arc::new(Mutex::new(AgentStatus {
            name: "liferaft-agent",
            version: "0.1.0",
            arch: "test",
            profile: "dev".to_string(),
            boot_mode: "normal".to_string(),
            booted_disk: None,
            booted_esp: None,
            boot_media: boot_media.clone(),
            api_mode: "dev-http-insecure".to_string(),
            ssh_mode: "enabled".to_string(),
            network: NetworkStatus::default(),
            ipxe_url: None,
            state: "ready".to_string(),
            boot: BootStatus::default(),
            crash_report: None,
        }));

        let ro_auth = RequestAuth::DevHttp {
            allow_insecure_writes: false,
        };
        let admin_auth = RequestAuth::DevHttp {
            allow_insecure_writes: true,
        };
        let bmc_mtls_auth = RequestAuth::Mtls(Ok(ClientIdentity {
            cn: Some("automation".to_string()),
            ous: vec!["bmc-automation".to_string()],
            role: ApiRole::BmcAutomation,
        }));

        // GET /v1/boot/config succeeds for readonly
        let (st, body) = handle_http_request(
            &HttpRequest {
                method: "GET".to_string(),
                path: "/v1/boot/config".to_string(),
                ..Default::default()
            },
            &status,
            &boot_media,
            &policy,
            &lock,
            &boot_cfg,
            &boot_ctrl,
            &boot_in_flight,
            &ro_auth,
        );
        assert_eq!(st, "HTTP/1.1 200 OK");
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["persisted"], false);
        assert_eq!(parsed["bootConfig"]["autoBootTimeoutSecs"], 30);

        // PUT /v1/boot/config requires admin (bmc-automation gets 403)
        let (st, _) = handle_http_request(
            &HttpRequest {
                method: "PUT".to_string(),
                path: "/v1/boot/config".to_string(),
                body: r#"{"defaultTarget":{"mode":"local"}}"#.to_string(),
                ..Default::default()
            },
            &status,
            &boot_media,
            &policy,
            &lock,
            &boot_cfg,
            &boot_ctrl,
            &boot_in_flight,
            &bmc_mtls_auth,
        );
        assert_eq!(st, "HTTP/1.1 403 Forbidden");

        // Start a simulated countdown and verify PUT /v1/boot/config persists and cancels countdown
        let g1 = boot_ctrl.countdown.begin();
        status
            .lock()
            .unwrap()
            .boot
            .mark_countdown("local", "local:partLabel:LIFERAFT-BOOT", 30);
        let (st, body) = handle_put_boot_config_with_writer(
            r#"{
              "defaultTarget": {
                "mode": "ipxe",
                "ipxeUrl": "http://192.0.2.10:7080/ipxe/script/${mac}/auto.ipxe",
                "fallbackToLocal": true
              },
              "autoBootTimeoutSecs": 15
            }"#,
            &boot_media,
            &lock,
            &boot_ctrl,
            &status,
            |_, _| Ok(()),
        );
        assert_eq!(st, "HTTP/1.1 200 OK", "body={body}");
        assert!(boot_ctrl.countdown.is_cancelled(g1));
        assert!(boot_ctrl.persisted.load(Ordering::Acquire));
        assert_eq!(
            status.lock().unwrap().ipxe_url.as_deref(),
            Some("http://192.0.2.10:7080/ipxe/script/${mac}/auto.ipxe")
        );

        // POST /v1/boot/hold cancels active countdown for bmc-automation
        let g2 = boot_ctrl.countdown.begin();
        status
            .lock()
            .unwrap()
            .boot
            .mark_countdown("local", "local:partLabel:LIFERAFT-BOOT", 25);
        let (st, body) = handle_http_request(
            &HttpRequest {
                method: "POST".to_string(),
                path: "/v1/boot/hold".to_string(),
                ..Default::default()
            },
            &status,
            &boot_media,
            &policy,
            &lock,
            &boot_cfg,
            &boot_ctrl,
            &boot_in_flight,
            &bmc_mtls_auth,
        );
        assert_eq!(st, "HTTP/1.1 200 OK");
        assert!(boot_ctrl.countdown.is_cancelled(g2));
        let hold_json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(hold_json["status"], "held");
        assert_eq!(hold_json["cancelledCountdown"], true);
        assert_eq!(hold_json["boot"]["phase"], "held");

        // POST /v1/power/reset rejects invalid action and returns 409 when boot in flight
        assert_eq!(parse_power_reset_action("").unwrap(), "reboot");
        assert_eq!(parse_power_reset_action("{}").unwrap(), "reboot");
        assert_eq!(
            parse_power_reset_action(r#"{"action":"poweroff"}"#).unwrap(),
            "poweroff"
        );
        assert!(parse_power_reset_action(r#"{"action":"halt"}"#).is_err());

        boot_in_flight.store(true, Ordering::Release);
        let (st, body) = handle_http_request(
            &HttpRequest {
                method: "POST".to_string(),
                path: "/v1/power/reset".to_string(),
                ..Default::default()
            },
            &status,
            &boot_media,
            &policy,
            &lock,
            &boot_cfg,
            &boot_ctrl,
            &boot_in_flight,
            &admin_auth,
        );
        assert_eq!(st, "HTTP/1.1 409 Conflict");
        assert!(body.contains("boot_in_progress"));
        boot_in_flight.store(false, Ordering::Release);
    }

    #[test]
    fn persisted_boot_config_overrides_legacy_wait_only() {
        let mut esp_cfg = EspBootstrapConfig {
            wait: Some(true),
            ..Default::default()
        };
        let params = HashMap::new();
        let boot_cfg = BootRuntimeConfig::from_env("dev", &esp_cfg, &params, Path::new("/none"));

        // Without boot-config.json, wait_only -> mode=none
        let (legacy, persisted) =
            synthesize_initial_boot_config(&esp_cfg, Some("http://x/a.ipxe"), true, &boot_cfg);
        assert!(!persisted);
        assert_eq!(legacy.default_target.mode, BootTargetMode::None);

        // With boot-config.json on ESP, persisted config wins even if config.env has LIFERAFT_WAIT=1
        esp_cfg.boot_config = Some(BootConfig {
            default_target: BootTargetEntry {
                mode: BootTargetMode::Ipxe,
                ipxe_url: Some("http://smee:7080/ipxe/script/${mac}/auto.ipxe".to_string()),
                fallback_to_local: Some(true),
                source: None,
                expected_manifest_sha256: None,
            },
            next_boot: None,
            auto_boot_timeout_secs: Some(30),
        });
        let (effective, persisted) =
            synthesize_initial_boot_config(&esp_cfg, Some("http://x/a.ipxe"), true, &boot_cfg);
        assert!(persisted);
        assert_eq!(effective.default_target.mode, BootTargetMode::Ipxe);
        assert_eq!(effective.auto_boot_timeout_secs, Some(30));
    }

    #[test]
    fn discover_wired_ifaces_rescans_for_late_usb_nic_and_brings_it_up() {
        let scan_calls = AtomicUsize::new(0);
        let mut brought_up = Vec::new();
        let mut sleeps = Vec::new();

        let wired = discover_wired_ifaces_with_carrier(
            10,
            24,
            || {
                let n = scan_calls.fetch_add(1, Ordering::SeqCst) + 1;
                // First 3 scans only see unplugged onboard PCI NIC; USB-C r8152
                // arrives on scan 4 (during carrier-wait loop).
                if n < 4 {
                    vec!["enp0s31f6".to_string()]
                } else {
                    vec!["enp0s31f6".to_string(), "enxe4c32a8f8d2b".to_string()]
                }
            },
            |iface| brought_up.push(iface.to_string()),
            |iface| iface == "enxe4c32a8f8d2b" && scan_calls.load(Ordering::SeqCst) >= 5,
            |ms| sleeps.push(ms),
        );

        assert_eq!(wired, vec!["enp0s31f6", "enxe4c32a8f8d2b"]);
        assert_eq!(brought_up, vec!["enp0s31f6", "enxe4c32a8f8d2b"]);
        // Stopped early as soon as late USB NIC reported carrier (did not burn all 24 ticks).
        assert!(sleeps.len() < 10, "unexpected sleep count: {:?}", sleeps);
    }

    #[test]
    fn crash_mode_loads_readonly_esp_config_while_keeping_write_guards_blocked() {
        let crash_media = BootMediaStatus::CrashRecovery {
            reason: "node booted into crash-recovery kernel".to_string(),
        };
        let nvme_esp = sample_esp("/dev/nvme0n1", DiskTransport::Nvme);

        // Crash mode still discovers the ESP read-only for Wi-Fi/SSH/PKI/config.env...
        let resolved = resolve_readonly_config_esp(true, &crash_media, || Some(nvme_esp.clone()));
        assert_eq!(
            resolved.as_ref().map(|e| e.part_path.as_path()),
            Some(Path::new("/dev/nvme0n11"))
        );

        // ...while boot_media stays CrashRecovery so every storage mutation remains blocked.
        assert!(check_boot_media_allows_target(&crash_media, Some("/dev/nvme0n1")).is_err());

        // Normal mode uses boot_media directly without calling the crash probe.
        let proven_media = BootMediaStatus::Proven {
            esp: nvme_esp.clone(),
        };
        let mut crash_probe_called = false;
        let normal_resolved = resolve_readonly_config_esp(false, &proven_media, || {
            crash_probe_called = true;
            None
        });
        assert!(!crash_probe_called);
        assert!(normal_resolved.is_some());
    }

    #[test]
    fn api_v1_contract_openapi_schemas_and_fixtures_match_rust_parsers() {
        use liferaft_core::boot_target::BootTargetManifest;
        use std::collections::BTreeSet;

        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let api_dir = repo_root.join("api/v1");

        // 1) Parse openapi.yaml and verify every endpoint & every API_ERROR_CODES entry is documented.
        let openapi_raw = std::fs::read_to_string(api_dir.join("openapi.yaml"))
            .expect("api/v1/openapi.yaml must exist");
        let openapi: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&openapi_raw).expect("openapi.yaml must be valid YAML");
        assert_eq!(openapi["openapi"].as_str(), Some("3.1.0"));

        let dummy_status = AgentStatus {
            name: "liferaft-agent",
            version: "0.1.0",
            arch: "test",
            profile: "prod".to_string(),
            boot_mode: "normal".to_string(),
            booted_disk: None,
            booted_esp: None,
            boot_media: BootMediaStatus::Unknown {
                reason: "test".to_string(),
            },
            api_mode: "https-mtls".to_string(),
            ssh_mode: "disabled".to_string(),
            network: NetworkStatus::default(),
            ipxe_url: None,
            state: "ready".to_string(),
            boot: BootStatus::default(),
            crash_report: None,
        };
        let caps = build_capabilities_response(&dummy_status);
        let openapi_paths = openapi["paths"].as_mapping().expect("paths mapping");
        for ep in caps["endpoints"].as_array().unwrap() {
            let path = ep["path"].as_str().unwrap();
            let method = ep["method"].as_str().unwrap().to_ascii_lowercase();
            let path_obj = openapi_paths
                .get(serde_yaml_ng::Value::String(path.to_string()))
                .unwrap_or_else(|| panic!("openapi.yaml missing path {path}"));
            assert!(
                path_obj
                    .as_mapping()
                    .and_then(|m| m.get(serde_yaml_ng::Value::String(method.clone())))
                    .is_some(),
                "openapi.yaml missing method {method} on {path}"
            );
        }

        let openapi_codes: BTreeSet<String> = openapi["components"]["schemas"]["ApiErrorCode"]
            ["enum"]
            .as_sequence()
            .expect("ApiErrorCode enum")
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        let rust_codes: BTreeSet<String> =
            API_ERROR_CODES.iter().map(|s| (*s).to_string()).collect();
        assert_eq!(
            openapi_codes, rust_codes,
            "openapi.yaml ApiErrorCode enum must match Rust API_ERROR_CODES"
        );

        // 2) Both JSON Schema files parse cleanly as JSON.
        for schema_name in [
            "storage-template.v1alpha1.schema.json",
            "boot-target.v1alpha1.schema.json",
        ] {
            let raw = std::fs::read_to_string(api_dir.join("schemas").join(schema_name))
                .unwrap_or_else(|e| panic!("missing schema {schema_name}: {e}"));
            let parsed: serde_json::Value = serde_json::from_str(&raw)
                .unwrap_or_else(|e| panic!("invalid JSON in {schema_name}: {e}"));
            assert_eq!(
                parsed["properties"]["apiVersion"]["const"].as_str(),
                Some("liferaft.io/v1alpha1")
            );
        }

        // 3) Validate every positive & negative fixture against the actual Rust parsers.
        let fixtures = api_dir.join("fixtures");
        for valid_st in ["storage-template.valid.json", "storage-template.valid.yaml"] {
            let raw = std::fs::read_to_string(fixtures.join(valid_st)).unwrap();
            StorageTemplate::parse_str(&raw)
                .unwrap_or_else(|e| panic!("valid fixture {valid_st} failed: {e}"));
        }
        let invalid_st =
            std::fs::read_to_string(fixtures.join("storage-template.invalid-unknown-field.json"))
                .unwrap();
        assert!(
            StorageTemplate::parse_str(&invalid_st).is_err(),
            "unknown-field storage-template fixture must fail parsing"
        );

        let valid_bt = std::fs::read_to_string(fixtures.join("boot-target.valid.json")).unwrap();
        let parsed_bt: BootTargetManifest =
            serde_json::from_str(&valid_bt).expect("valid boot-target fixture must parse");
        parsed_bt
            .validate("x86_64")
            .expect("valid boot-target fixture must pass schema validation");

        let valid_dtb_bt =
            std::fs::read_to_string(fixtures.join("boot-target.valid-dtb.json")).unwrap();
        let parsed_dtb_bt: BootTargetManifest =
            serde_json::from_str(&valid_dtb_bt).expect("valid DTB boot-target fixture must parse");
        parsed_dtb_bt
            .validate("aarch64")
            .expect("valid DTB boot-target fixture must pass schema validation");
        assert!(parsed_dtb_bt.dtb.is_some(), "DTB fixture must populate dtb");

        // Lockstep check: DTB fields exist in JSON Schema and OpenAPI schemas.
        let bt_schema: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(api_dir.join("schemas/boot-target.v1alpha1.schema.json"))
                .unwrap(),
        )
        .unwrap();
        assert!(
            bt_schema["properties"]["dtb"].is_object(),
            "boot-target.v1alpha1.schema.json must document dtb"
        );
        let kexec_props = openapi["components"]["schemas"]["KexecRequest"]["properties"]
            .as_mapping()
            .expect("KexecRequest properties");
        assert!(
            kexec_props.contains_key(serde_yaml_ng::Value::String("dtbUrl".to_string())),
            "openapi.yaml KexecRequest must document dtbUrl"
        );
        let stage_props = openapi["components"]["schemas"]["StageBootTargetRequest"]["properties"]
            .as_mapping()
            .expect("StageBootTargetRequest properties");
        for field in ["dtbUrl", "expectedDtbSha256"] {
            assert!(
                stage_props.contains_key(serde_yaml_ng::Value::String(field.to_string())),
                "openapi.yaml StageBootTargetRequest must document {field}"
            );
        }
        let invalid_bt =
            std::fs::read_to_string(fixtures.join("boot-target.invalid-unknown-field.json"))
                .unwrap();
        assert!(
            serde_json::from_str::<BootTargetManifest>(&invalid_bt).is_err(),
            "unknown-field boot-target fixture must fail parsing"
        );

        let empty_cfg = EspBootstrapConfig::default();
        let params = HashMap::new();
        let boot_cfg = BootRuntimeConfig::from_env("prod", &empty_cfg, &params, Path::new("/none"));
        for valid_kexec in [
            "kexec-request.valid-ipxe.json",
            "kexec-request.valid-local.json",
            "kexec-request.valid-default.json",
        ] {
            let raw = std::fs::read_to_string(fixtures.join(valid_kexec)).unwrap();
            resolve_kexec_request(&raw, Some("http://192.0.2.10:8080/default.ipxe"), &boot_cfg)
                .unwrap_or_else(|e| panic!("valid fixture {valid_kexec} failed: {e}"));
        }
        for invalid_kexec in [
            "kexec-request.invalid-empty.json",
            "kexec-request.invalid-unknown-field.json",
        ] {
            let raw = std::fs::read_to_string(fixtures.join(invalid_kexec)).unwrap();
            assert!(
                resolve_kexec_request(&raw, Some("http://192.0.2.10:8080/default.ipxe"), &boot_cfg)
                    .is_err(),
                "invalid fixture {invalid_kexec} must fail"
            );
        }

        let sample_err_raw =
            std::fs::read_to_string(fixtures.join("api-error.sample.json")).unwrap();
        let sample_err: serde_json::Value = serde_json::from_str(&sample_err_raw).unwrap();
        assert!(openapi_codes.contains(sample_err["code"].as_str().unwrap()));
        assert!(sample_err["error"].is_string());
        assert!(sample_err["details"].is_object());
    }

    #[test]
    fn wifi_log_summary_extracts_events_and_redacts_secrets() {
        let log = "\
Successfully initialized wpa_supplicant\n\
wlan0: Trying to associate with aa:bb:cc:dd:ee:ff (SSID='LabNet' freq=5180 MHz)\n\
psk=\"super-secret-value\"\n\
wlan0: CTRL-EVENT-ASSOC-REJECT bssid=aa:bb:cc:dd:ee:ff status_code=16\n\
passphrase=should-never-appear\n";
        let summary = sanitize_wifi_log_summary(log).expect("should extract event");
        assert!(summary.contains("CTRL-EVENT-ASSOC-REJECT"));
        assert!(!summary.contains("super-secret-value"));
        assert!(!summary.contains("should-never-appear"));

        let secret_only = "psk=\"top-secret\"\npassword=hidden\nsae_password=nope\n";
        assert_eq!(sanitize_wifi_log_summary(secret_only), None);
    }
}
