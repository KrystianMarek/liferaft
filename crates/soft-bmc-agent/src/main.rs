mod boot;
mod tls;

use boot::{
    execute_ipxe_kexec, execute_local_kexec, resolve_kexec_request, resolve_local_spec,
    stage_boot_target_live, BootInFlightGuard, BootRuntimeConfig, BootStatus, IpxeRunOutcome,
    ResolvedKexecPlan, StageBootTargetRequest,
};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde::Serialize;
use soft_bmc_core::bootstrap::{
    collect_source_assets_from_dir, execute_bootstrap_install_live, plan_bootstrap_install,
    probe_raw_disk_signature, BootstrapInstallError, BootstrapInstallPlan, BootstrapInstallReport,
    BootstrapInstallRequest, CollectedBootstrapAssets,
};
use soft_bmc_core::esp::{
    detect_boot_media_status_with_retry, esp_for_readonly_config, read_esp_bootstrap_config,
    render_wpa_supplicant_conf, BootMediaStatus, EspBootstrapConfig,
};
use soft_bmc_core::storage::{
    apply_plan_detailed, inspect_storage, plan_storage_with_policy, ApplyOutcome, ApplyReport,
    StoragePlan, StoragePolicy, StorageState, StorageTemplate,
};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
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

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct NetworkStatus {
    iface: Option<String>,
    mac: Option<String>,
    ipv4: Option<String>,
    mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    wifi_ssid: Option<String>,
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

fn main() {
    init_early_linux();

    let params = parse_proc_cmdline();
    let profile = params
        .get("softbmc.profile")
        .cloned()
        .unwrap_or_else(|| "dev".to_string());

    let crash_mode = Path::new("/proc/vmcore").exists()
        || params
            .get("softbmc.mode")
            .map(|v| v == "crash")
            .unwrap_or(false);

    let boot_media: BootMediaStatus = if crash_mode {
        BootMediaStatus::CrashRecovery {
            reason: "node booted into crash-recovery kernel".to_string(),
        }
    } else {
        detect_boot_media_status_with_retry(40, 250)
    };

    let config_esp = esp_for_readonly_config(&boot_media).cloned();
    let esp_cfg: EspBootstrapConfig = config_esp
        .as_ref()
        .and_then(|esp| {
            match read_esp_bootstrap_config(&esp.part_path, Path::new("/run/soft-bmc-esp")) {
                Ok(cfg) => {
                    let wifi_label = cfg
                        .wifi
                        .as_ref()
                        .map(|w| w.ssid.as_str())
                        .or_else(|| cfg.raw_wpa_supplicant_conf.as_ref().map(|_| "custom-wpa"));
                    println!(
                        "[SOFT-BMC] ESP_CONFIG_LOADED part={} matched_by={} transport={} sector_size={} usb={} ipxe_override={} wait_override={} keys={} wifi_ssid={}",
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
                        "[SOFT-BMC] WARN could not read ESP config from {}: {e}",
                        esp.part_path.display()
                    );
                    None
                }
            }
        })
        .unwrap_or_default();

    let proven_esp = boot_media.proven_esp();
    let is_usb_bootstrap = proven_esp.map(|e| e.is_usb_bootstrap).unwrap_or(false);
    let booted_disk = proven_esp.map(|e| e.disk_path.to_string_lossy().into_owned());
    let booted_esp_part = proven_esp.map(|e| e.part_path.to_string_lossy().into_owned());

    let ipxe_url = esp_cfg
        .ipxe_url
        .clone()
        .or_else(|| params.get("softbmc.ipxe_url").cloned());
    let ip_cfg = esp_cfg
        .static_ip
        .clone()
        .or_else(|| params.get("softbmc.ip").cloned());
    let gw_cfg = esp_cfg
        .gateway
        .clone()
        .or_else(|| params.get("softbmc.gw").cloned());
    let dns_cfg = esp_cfg
        .dns
        .clone()
        .or_else(|| params.get("softbmc.dns").cloned());

    let boot_mode = if crash_mode {
        "crash"
    } else if is_usb_bootstrap {
        "usb-bootstrap"
    } else {
        "normal"
    }
    .to_string();

    let wait_only = crash_mode
        || esp_cfg.wait.unwrap_or_else(|| {
            params
                .get("softbmc.wait")
                .map(|v| v == "1")
                .unwrap_or(false)
        });

    println!(
        "[SOFT-BMC] READY arch={} profile={} mode={} booted_disk={} ipxe_url={}",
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
            "[SOFT-BMC] CRASH_MODE_DETECTED vmcore_present={} vmcore_bytes={} vmcore_elf_valid={} pstore_count={} context_present={}",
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
        resolve_api_auth_mode(&profile, &esp_cfg, &params, Path::new("/etc/soft-bmc/pki"));
    let api_mode = api_auth.mode_label().to_string();
    let initial_state = if let ApiAuthMode::DisabledMissingPki { ref reason } = api_auth {
        eprintln!("[SOFT-BMC] ERROR {reason}");
        "error:missing-pki".to_string()
    } else if crash_mode {
        "crash-recovery".to_string()
    } else {
        "ready".to_string()
    };

    let status = Arc::new(Mutex::new(AgentStatus {
        name: "soft-bmc-agent",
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
        BootRuntimeConfig::from_env(&profile, &esp_cfg, &params, Path::new("/etc/soft-bmc/pki"));
    let boot_in_flight = Arc::new(AtomicBool::new(false));
    let storage_policy = build_storage_policy(&boot_media, &esp_cfg, &params);
    start_status_server(
        Arc::clone(&status),
        boot_media.clone(),
        storage_policy.clone(),
        boot_cfg.clone(),
        Arc::clone(&boot_in_flight),
        api_auth,
    );

    if is_usb_bootstrap && net_status.ipv4.is_none() {
        spawn_background_network_retry(
            Arc::clone(&status),
            ip_cfg.clone(),
            gw_cfg.clone(),
            dns_cfg.clone(),
            prepared_wifi.clone(),
        );
    }

    print_console_banner(&status);

    if crash_mode {
        println!("[SOFT-BMC] CRASH_RECOVERY_READY addr=0.0.0.0:8443");
    } else if !wait_only {
        let mac = detect_primary_mac().unwrap_or_else(|| "52:54:00:12:34:56".to_string());
        if let Some(url) = ipxe_url {
            if let Some(_guard) = BootInFlightGuard::try_acquire(&boot_in_flight) {
                let fallback_local = if boot_cfg.local_boot_fallback {
                    resolve_local_spec(None, &boot_cfg).ok()
                } else {
                    None
                };
                run_boot_plan(
                    ResolvedKexecPlan::Ipxe {
                        url,
                        fallback_local,
                    },
                    &mac,
                    &status,
                    &boot_media,
                    &storage_policy,
                    &boot_cfg,
                );
            }
        } else if boot_cfg.local_boot_fallback {
            match resolve_local_spec(None, &boot_cfg) {
                Ok(local_spec) => {
                    if let Some(_guard) = BootInFlightGuard::try_acquire(&boot_in_flight) {
                        run_boot_plan(
                            ResolvedKexecPlan::Local(local_spec),
                            &mac,
                            &status,
                            &boot_media,
                            &storage_policy,
                            &boot_cfg,
                        );
                    }
                }
                Err(err) => {
                    eprintln!("[SOFT-BMC] ERROR local boot fallback unavailable: {err}");
                    let mut s = status.lock().unwrap();
                    s.boot.mark_failed(&err);
                    s.state = format!("error:{err}");
                }
            }
        }
    }

    println!("[SOFT-BMC] CONTROL_LOOP_ACTIVE (awaiting SSH/HTTP)");
    loop {
        thread::sleep(Duration::from_secs(60));
    }
}

fn print_console_banner(status: &Arc<Mutex<AgentStatus>>) {
    let s = status.lock().unwrap().clone();
    let disks_summary = inspect_storage()
        .map(|st| {
            st.disks
                .iter()
                .map(|d| {
                    let kind = d.transport.as_str();
                    let mib = d.size_bytes / (1024 * 1024);
                    let size_str = if mib >= 1024 {
                        format!("{}GiB", mib / 1024)
                    } else {
                        format!("{mib}MiB")
                    };
                    format!("{}({kind},{size_str})", d.path)
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_else(|_| "unknown".to_string());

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
    let banner = format!(
        concat!(
            "============================================================\n",
            "  soft-bmc {} ({}, profile={}, mode={})\n",
            "  Network : iface={} mac={} ip={} ({})\n",
            "  API/SSH : {}  |  ssh={} (port 22)\n",
            "  Booted  : disk={} esp={}\n",
            "  Storage : {}\n",
            "  iPXE    : {}\n",
            "============================================================\n",
        ),
        s.version,
        s.arch,
        s.profile,
        s.boot_mode,
        s.network.iface.as_deref().unwrap_or("none"),
        s.network.mac.as_deref().unwrap_or("unknown"),
        s.network.ipv4.as_deref().unwrap_or("pending"),
        net_mode_display,
        api_display,
        s.ssh_mode,
        s.booted_disk.as_deref().unwrap_or("unknown"),
        s.booted_esp.as_deref().unwrap_or("unknown"),
        disks_summary,
        s.ipxe_url.as_deref().unwrap_or("none"),
    );
    print!("{banner}");
    if let Ok(mut tty0) = std::fs::OpenOptions::new().write(true).open("/dev/tty0") {
        let _ = tty0.write_all(banner.as_bytes());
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

    let crash_context = std::fs::read_to_string("/etc/soft-bmc/crash-context.json")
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
            match execute_ipxe_kexec(&url, mac, boot_cfg, &mut on_progress) {
                Ok(IpxeRunOutcome::Booted) => {}
                Ok(IpxeRunOutcome::Held) => {
                    if let Some(local_spec) = fallback_local {
                        println!(
                            "[SOFT-BMC] IPXE_FALLBACK_LOCAL reason=ipxe-exit source={}",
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
                    eprintln!("[SOFT-BMC] ERROR ipxe/kexec failed: {err}");
                    if let Some(local_spec) = fallback_local {
                        println!(
                            "[SOFT-BMC] IPXE_FALLBACK_LOCAL reason=ipxe-error source={}",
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
                eprintln!("[SOFT-BMC] ERROR local/kexec failed: {err}");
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

fn read_http_request<R: Read>(stream: &mut R) -> Option<HttpRequest> {
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut header_end = None;

    while header_end.is_none() && raw.len() < 64 * 1024 {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
        header_end = raw.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4);
    }

    let header_end = header_end?;
    let header_str = std::str::from_utf8(&raw[..header_end]).ok()?;
    let mut lines = header_str.lines();
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let full_target = parts.next().unwrap_or("/");
    let (path, query) = match full_target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (full_target.to_string(), String::new()),
    };

    let mut content_len: usize = 0;
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_len = val.parse().unwrap_or(0).min(256 * 1024);
            }
            headers.insert(key, val);
        }
    }

    let mut body_bytes = raw[header_end..].to_vec();
    while body_bytes.len() < content_len {
        let remaining = content_len - body_bytes.len();
        let to_read = remaining.min(chunk.len());
        let n = stream.read(&mut chunk[..to_read]).ok()?;
        if n == 0 {
            break;
        }
        body_bytes.extend_from_slice(&chunk[..n]);
    }
    body_bytes.truncate(content_len);

    Some(HttpRequest {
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

    let h_plan_digest = match headers.get("x-soft-bmc-plan-digest") {
        Some(v) => Some(validate_sha256_hex(v, "X-Soft-BMC-Plan-Digest")?),
        None => None,
    };
    let h_state_digest = match headers.get("x-soft-bmc-state-digest") {
        Some(v) => Some(validate_sha256_hex(v, "X-Soft-BMC-State-Digest")?),
        None => None,
    };

    let plan_digest = match (q_plan_digest, h_plan_digest) {
        (Some(q), Some(h)) if q != h => {
            return Err(
                "conflicting plan_digest query parameter and X-Soft-BMC-Plan-Digest header"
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
                "conflicting state_digest query parameter and X-Soft-BMC-State-Digest header"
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
            "confirm=true requires plan_digest (or X-Soft-BMC-Plan-Digest) or state_digest (or X-Soft-BMC-State-Digest)"
                .to_string(),
        );
    }

    Ok(StorageApplyIntent {
        commit,
        plan_digest,
        state_digest,
    })
}

fn json_error(msg: impl Into<String>) -> String {
    serde_json::json!({ "error": msg.into() }).to_string()
}

fn build_storage_policy(
    boot_media: &BootMediaStatus,
    esp_cfg: &soft_bmc_core::esp::EspBootstrapConfig,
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
    if let Some(csv) = params.get("softbmc.protected_vgs") {
        for item in csv.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            policy.protected_vgs.insert(item.to_string());
        }
    }
    if let Some(csv) = params.get("softbmc.protected_part_labels") {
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
                        .get("softbmc.allow_insecure_dev_api")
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
    boot_in_flight: Arc<AtomicBool>,
    api_auth: ApiAuthMode,
) {
    if let ApiAuthMode::DisabledMissingPki { ref reason } = api_auth {
        println!("[SOFT-BMC] API_LISTENER_DISABLED reason={reason}");
        return;
    }

    let storage_lock = Arc::new(Mutex::new(()));
    thread::spawn(move || {
        let Ok(listener) = TcpListener::bind("0.0.0.0:8443") else {
            eprintln!("[SOFT-BMC] WARN could not bind API listener on :8443");
            return;
        };
        match &api_auth {
            ApiAuthMode::Mtls { source, .. } => {
                println!("[SOFT-BMC] HTTPS_MTLS_LISTENING addr=0.0.0.0:8443 pki_source={source}");
            }
            ApiAuthMode::DevHttp {
                allow_insecure_writes,
            } => {
                println!(
                    "[SOFT-BMC] HTTP_STATUS_LISTENING addr=0.0.0.0:8443 mode={} insecure_writes={allow_insecure_writes}",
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
            boot_in_flight,
            api_auth,
        );
    });
}

#[allow(clippy::too_many_arguments)]
fn serve_api_listener(
    listener: TcpListener,
    status: Arc<Mutex<AgentStatus>>,
    boot_media: BootMediaStatus,
    storage_policy: StoragePolicy,
    storage_lock: Arc<Mutex<()>>,
    boot_cfg: BootRuntimeConfig,
    boot_in_flight: Arc<AtomicBool>,
    api_auth: ApiAuthMode,
) {
    for stream in listener.incoming().flatten() {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
        handle_api_connection(
            stream,
            &status,
            &boot_media,
            &storage_policy,
            &storage_lock,
            &boot_cfg,
            &boot_in_flight,
            &api_auth,
        );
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
            let Some(req) = read_http_request(&mut tls_stream) else {
                return;
            };
            let (status_line, body) = handle_http_request(
                &req,
                status,
                boot_media,
                storage_policy,
                storage_lock,
                boot_cfg,
                boot_in_flight,
                &auth,
            );
            write_http_json_response(&mut tls_stream, status_line, &body);
            tls_stream.conn.send_close_notify();
            let _ = tls_stream.conn.complete_io(&mut tls_stream.sock);
        }
        ApiAuthMode::DevHttp {
            allow_insecure_writes,
        } => {
            let Some(req) = read_http_request(&mut stream) else {
                return;
            };
            let auth = RequestAuth::DevHttp {
                allow_insecure_writes: *allow_insecure_writes,
            };
            let (status_line, body) = handle_http_request(
                &req,
                status,
                boot_media,
                storage_policy,
                storage_lock,
                boot_cfg,
                boot_in_flight,
                &auth,
            );
            write_http_json_response(&mut stream, status_line, &body);
        }
        ApiAuthMode::DisabledMissingPki { .. } => {}
    }
}

fn check_boot_media_allows_target(
    boot_media: &BootMediaStatus,
    target_disk: Option<&str>,
) -> Result<(), String> {
    if let Some(reason) = boot_media.mutation_refusal_reason() {
        return Err(reason);
    }
    if let Some(esp) = boot_media.proven_esp() {
        if esp.is_usb_bootstrap {
            let usb_disk = esp.disk_path.to_string_lossy();
            if target_disk == Some(usb_disk.as_ref()) {
                return Err(format!(
                    "refusing to modify booted USB bootstrap disk {usb_disk}"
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
        .get("x-soft-bmc-confirm")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    query_confirm || header_confirm
}

fn required_role_for_route(req: &HttpRequest) -> Result<ApiRole, (&'static str, String)> {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/")
        | ("GET", "/v1/status")
        | ("GET", "/v1/boot/status")
        | ("GET", "/v1/diagnostics/crash")
        | ("GET", "/v1/storage/inspect")
        | ("POST", "/v1/storage/plan") => Ok(ApiRole::ReadOnly),
        ("POST", "/v1/storage/apply")
        | ("POST", "/v1/boot/target/stage")
        | ("POST", "/v1/bootstrap/install") => {
            if request_wants_storage_commit(req) {
                Ok(ApiRole::Admin)
            } else {
                Ok(ApiRole::ReadOnly)
            }
        }
        ("POST", "/v1/boot/kexec") => Ok(ApiRole::BmcAutomation),
        (
            _,
            "/"
            | "/v1/status"
            | "/v1/boot/status"
            | "/v1/diagnostics/crash"
            | "/v1/storage/inspect"
            | "/v1/storage/plan"
            | "/v1/storage/apply"
            | "/v1/boot/target/stage"
            | "/v1/bootstrap/install"
            | "/v1/boot/kexec",
        ) => Err((
            "HTTP/1.1 405 Method Not Allowed",
            json_error(format!(
                "method {} not allowed for {}",
                req.method, req.path
            )),
        )),
        _ => Err((
            "HTTP/1.1 404 Not Found",
            json_error(format!("unknown endpoint: {} {}", req.method, req.path)),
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
                    json_error(format!(
                        "client role '{}' is not permitted for {} {} (requires '{}')",
                        identity.role.as_str(),
                        req.method,
                        req.path,
                        required.as_str()
                    )),
                ))
            }
        }
        RequestAuth::Mtls(Err(reason)) => Err(("HTTP/1.1 403 Forbidden", json_error(reason))),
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
                    json_error(
                        "unauthenticated management writes are disabled on plaintext HTTP; configure mTLS PKI or set SOFTBMC_ALLOW_INSECURE_DEV_API=1 / softbmc.allow_insecure_dev_api=1 in dev mode",
                    ),
                ))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_http_request(
    req: &HttpRequest,
    status: &Arc<Mutex<AgentStatus>>,
    boot_media: &BootMediaStatus,
    storage_policy: &StoragePolicy,
    storage_lock: &Arc<Mutex<()>>,
    boot_cfg: &BootRuntimeConfig,
    boot_in_flight: &Arc<AtomicBool>,
    auth: &RequestAuth,
) -> (&'static str, String) {
    if let Err(resp) = authorize_request(req, auth) {
        return resp;
    }

    match (req.method.as_str(), req.path.as_str()) {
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
                    json_error("node is not in crash recovery mode"),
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
            Err(e) => ("HTTP/1.1 500 Internal Server Error", json_error(e)),
        },
        ("POST", "/v1/storage/plan") => {
            let tpl = match StorageTemplate::parse_str(&req.body) {
                Ok(t) => t,
                Err(e) => return ("HTTP/1.1 400 Bad Request", json_error(e.to_string())),
            };
            if let Err(reason) =
                check_boot_media_allows_target(boot_media, tpl.spec.disk.by_path.as_deref())
            {
                return ("HTTP/1.1 422 Unprocessable Entity", json_error(reason));
            }
            let state = match inspect_storage() {
                Ok(s) => s,
                Err(e) => return ("HTTP/1.1 500 Internal Server Error", json_error(e)),
            };
            match plan_storage_with_policy(&tpl, &state, storage_policy) {
                Ok(plan) => {
                    if let Err(reason) =
                        check_boot_media_allows_target(boot_media, Some(&plan.target_disk))
                    {
                        return ("HTTP/1.1 422 Unprocessable Entity", json_error(reason));
                    }
                    (
                        "HTTP/1.1 200 OK",
                        serde_json::to_string_pretty(&plan).unwrap_or_else(|_| "{}".to_string()),
                    )
                }
                Err(e) => (
                    "HTTP/1.1 422 Unprocessable Entity",
                    json_error(e.to_string()),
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
        ("POST", "/v1/bootstrap/install") => handle_bootstrap_install(
            req,
            boot_media,
            storage_policy,
            storage_lock,
            inspect_storage,
            collect_live_usb_bootstrap_assets,
            |disk| probe_raw_disk_signature(Path::new(disk)),
            execute_bootstrap_install_live,
        ),
        ("GET", "/v1/boot/status") => {
            let s = status.lock().unwrap();
            (
                "HTTP/1.1 200 OK",
                serde_json::to_string_pretty(&s.boot).unwrap_or_else(|_| "{}".to_string()),
            )
        }
        ("POST", "/v1/boot/target/stage") => {
            let intent = match parse_storage_apply_intent(&req.query, &req.headers) {
                Ok(i) => i,
                Err(e) => return ("HTTP/1.1 400 Bad Request", json_error(e)),
            };
            let stage_req: StageBootTargetRequest = match serde_json::from_str(&req.body) {
                Ok(r) => r,
                Err(e) => {
                    return (
                        "HTTP/1.1 400 Bad Request",
                        json_error(format!("invalid POST /v1/boot/target/stage JSON: {e}")),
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
                Ok((val, code)) => (
                    code,
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".to_string()),
                ),
                Err((code, msg)) => (code, json_error(msg)),
            }
        }
        ("POST", "/v1/boot/kexec") => {
            let default_ipxe = status.lock().unwrap().ipxe_url.clone();
            let plan = match resolve_kexec_request(&req.body, default_ipxe.as_deref(), boot_cfg) {
                Ok(p) => p,
                Err(e) => return ("HTTP/1.1 400 Bad Request", json_error(e)),
            };
            let Some(guard) = BootInFlightGuard::try_acquire(boot_in_flight) else {
                return (
                    "HTTP/1.1 409 Conflict",
                    json_error("a boot/kexec transition is already in progress"),
                );
            };
            let (mode_str, target_str, resp_payload) = match &plan {
                ResolvedKexecPlan::Ipxe {
                    url,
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
        _ => (
            "HTTP/1.1 404 Not Found",
            json_error(format!("unknown endpoint: {} {}", req.method, req.path)),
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
                "POST /v1/bootstrap/install requires booting from a proven USB bootstrap ESP (current boot ESP {} on {} is not USB bootstrap)",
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

    let mnt_dir = PathBuf::from("/run/soft-bmc-usb-src");
    soft_bmc_core::boot_target::mount_boot_source(&esp.part_path, &mnt_dir, true)
        .map_err(|e| BootstrapInstallError::ExecutionFailed(e.to_string()))?;
    let res = collect_source_assets_from_dir(&mnt_dir, req);
    let _ = soft_bmc_core::boot_target::unmount_boot_source(&mnt_dir);
    let _ = std::fs::remove_dir(&mnt_dir);
    res
}

#[allow(clippy::too_many_arguments)]
fn handle_bootstrap_install<FInspect, FCollect, FRawSig, FExec>(
    req: &HttpRequest,
    boot_media: &BootMediaStatus,
    storage_policy: &StoragePolicy,
    storage_lock: &Arc<Mutex<()>>,
    mut inspect_fn: FInspect,
    mut collect_fn: FCollect,
    mut raw_sig_fn: FRawSig,
    mut exec_fn: FExec,
) -> (&'static str, String)
where
    FInspect: FnMut() -> Result<StorageState, String>,
    FCollect: FnMut(
        &BootMediaStatus,
        &BootstrapInstallRequest,
    ) -> Result<CollectedBootstrapAssets, BootstrapInstallError>,
    FRawSig: FnMut(&str) -> Option<String>,
    FExec: FnMut(
        &BootstrapInstallPlan,
        &CollectedBootstrapAssets,
    ) -> Result<BootstrapInstallReport, BootstrapInstallError>,
{
    let intent = match parse_storage_apply_intent(&req.query, &req.headers) {
        Ok(i) => i,
        Err(e) => return ("HTTP/1.1 400 Bad Request", json_error(e)),
    };
    let install_req: BootstrapInstallRequest = match serde_json::from_str(&req.body) {
        Ok(r) => r,
        Err(e) => {
            return (
                "HTTP/1.1 400 Bad Request",
                json_error(format!("invalid POST /v1/bootstrap/install JSON: {e}")),
            );
        }
    };

    if !intent.commit {
        let state = match inspect_fn() {
            Ok(s) => s,
            Err(e) => return ("HTTP/1.1 500 Internal Server Error", json_error(e)),
        };
        let state_digest = state.state_digest();
        let assets = match collect_fn(boot_media, &install_req) {
            Ok(a) => a,
            Err(e) => return (e.http_status(), json_error(e.to_string())),
        };
        let raw_sig = raw_sig_fn(&install_req.target_disk);
        let plan = match plan_bootstrap_install(
            &install_req,
            &state,
            boot_media,
            storage_policy,
            &assets,
            raw_sig.as_deref(),
        ) {
            Ok(p) => p,
            Err(e) => return (e.http_status(), json_error(e.to_string())),
        };
        let payload = serde_json::json!({
            "outcome": "preview",
            "stateDigest": state_digest,
            "planDigest": plan.plan_digest,
            "plan": plan,
            "state": state,
        });
        return (
            "HTTP/1.1 200 OK",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string()),
        );
    }

    let _guard = match storage_lock.try_lock() {
        Ok(g) => g,
        Err(_) => {
            return (
                "HTTP/1.1 409 Conflict",
                json_error("another storage or bootstrap mutation is already in progress"),
            );
        }
    };

    let live_state = match inspect_fn() {
        Ok(s) => s,
        Err(e) => return ("HTTP/1.1 500 Internal Server Error", json_error(e)),
    };
    let live_state_digest = live_state.state_digest();
    let assets = match collect_fn(boot_media, &install_req) {
        Ok(a) => a,
        Err(e) => return (e.http_status(), json_error(e.to_string())),
    };
    let raw_sig = raw_sig_fn(&install_req.target_disk);
    let live_plan = match plan_bootstrap_install(
        &install_req,
        &live_state,
        boot_media,
        storage_policy,
        &assets,
        raw_sig.as_deref(),
    ) {
        Ok(p) => p,
        Err(e) => return (e.http_status(), json_error(e.to_string())),
    };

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
            "error": "storage state or bootstrap install plan drifted since preview; re-preview before confirming",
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

    match exec_fn(&live_plan, &assets) {
        Ok(report) => {
            let payload = serde_json::json!({
                "outcome": "committed",
                "stateDigest": report.state_digest,
                "planDigest": live_plan.plan_digest,
                "plan": live_plan,
                "report": report,
            });
            (
                "HTTP/1.1 200 OK",
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string()),
            )
        }
        Err(e) => (e.http_status(), json_error(e.to_string())),
    }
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
        Err(e) => return ("HTTP/1.1 400 Bad Request", json_error(e)),
    };
    let tpl = match StorageTemplate::parse_str(&req.body) {
        Ok(t) => t,
        Err(e) => return ("HTTP/1.1 400 Bad Request", json_error(e.to_string())),
    };
    if let Err(reason) =
        check_boot_media_allows_target(boot_media, tpl.spec.disk.by_path.as_deref())
    {
        return ("HTTP/1.1 422 Unprocessable Entity", json_error(reason));
    }

    if !intent.commit {
        let state = match inspect_fn() {
            Ok(s) => s,
            Err(e) => return ("HTTP/1.1 500 Internal Server Error", json_error(e)),
        };
        let plan = match plan_storage_with_policy(&tpl, &state, storage_policy) {
            Ok(p) => p,
            Err(e) => {
                return (
                    "HTTP/1.1 422 Unprocessable Entity",
                    json_error(e.to_string()),
                );
            }
        };
        if let Err(reason) = check_boot_media_allows_target(boot_media, Some(&plan.target_disk)) {
            return ("HTTP/1.1 422 Unprocessable Entity", json_error(reason));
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
                json_error("another storage apply mutation is already in progress"),
            );
        }
    };

    let live_state = match inspect_fn() {
        Ok(s) => s,
        Err(e) => return ("HTTP/1.1 500 Internal Server Error", json_error(e)),
    };
    let live_state_digest = live_state.state_digest();
    let live_plan = match plan_storage_with_policy(&tpl, &live_state, storage_policy) {
        Ok(p) => p,
        Err(e) => {
            return (
                "HTTP/1.1 422 Unprocessable Entity",
                json_error(e.to_string()),
            );
        }
    };
    if let Err(reason) = check_boot_media_allows_target(boot_media, Some(&live_plan.target_disk)) {
        return ("HTTP/1.1 422 Unprocessable Entity", json_error(reason));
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
            "error": "storage state or plan drifted since inspection; re-inspect and re-plan before applying",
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
        eprintln!("[SOFT-BMC] WARN failed to write {conf_path}: {e}");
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
        "[SOFT-BMC] NET_UP iface={iface} mac={} mode={mode} ip={ip_cidr}",
        mac.as_deref().unwrap_or("unknown")
    );
    NetworkStatus {
        iface: Some(iface.to_string()),
        mac,
        ipv4,
        mode: mode.to_string(),
        wifi_ssid,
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

fn connect_wifi(
    wifi: &PreparedWifi,
    static_ip: Option<&str>,
    gateway: Option<&str>,
    dns: Option<&str>,
) -> Option<NetworkStatus> {
    if !Path::new("/usr/sbin/wpa_supplicant").exists() {
        eprintln!("[SOFT-BMC] WARN Wi-Fi configured but /usr/sbin/wpa_supplicant is not present");
        return None;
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
        eprintln!("[SOFT-BMC] WARN Wi-Fi configured but no wireless interface appeared");
        return None;
    }

    let iface = wlans[0].clone();
    println!(
        "[SOFT-BMC] WIFI_CONNECTING iface={iface} ssid={}",
        wifi.ssid_label.as_deref().unwrap_or("custom-wpa")
    );
    let _ = Command::new("/bin/busybox")
        .args(["ip", "link", "set", &iface, "up"])
        .status();

    let pid_file = "/run/wpa_supplicant.pid";
    if let Ok(old_pid) = std::fs::read_to_string(pid_file) {
        let trimmed = old_pid.trim();
        if !trimmed.is_empty() {
            let _ = Command::new("/bin/busybox")
                .args(["kill", trimmed])
                .status();
            thread::sleep(Duration::from_millis(200));
        }
    }
    let _ = std::fs::remove_file(format!("/run/wpa_supplicant/{iface}"));

    let started = Command::new("/usr/sbin/wpa_supplicant")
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
            "/run/wpa_supplicant.log",
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !started {
        eprintln!("[SOFT-BMC] WARN wpa_supplicant failed to start on {iface}");
        return None;
    }

    let mut associated = false;
    for _ in 0..50 {
        if iface_has_carrier(&iface) {
            associated = true;
            break;
        }
        thread::sleep(Duration::from_millis(500));
    }
    if !associated {
        eprintln!("[SOFT-BMC] WARN Wi-Fi association timed out on {iface}");
        return None;
    }
    println!(
        "[SOFT-BMC] WIFI_ASSOCIATED iface={iface} ssid={}",
        wifi.ssid_label.as_deref().unwrap_or("custom-wpa")
    );

    if let Some(ip_cidr) = static_ip {
        return Some(apply_static_ipv4(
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
            "[SOFT-BMC] NET_UP iface={iface} mac={} mode=wifi-dhcp ssid={} ip={}",
            mac.as_deref().unwrap_or("unknown"),
            wifi.ssid_label.as_deref().unwrap_or("custom-wpa"),
            ipv4.as_deref().unwrap_or("unknown")
        );
        return Some(NetworkStatus {
            iface: Some(iface),
            mac,
            ipv4,
            mode: "wifi-dhcp".to_string(),
            wifi_ssid: wifi.ssid_label.clone(),
        });
    }

    eprintln!("[SOFT-BMC] WARN Wi-Fi associated on {iface} but DHCP did not obtain a lease");
    None
}

fn configure_network(
    static_ip: Option<&str>,
    gateway: Option<&str>,
    dns: Option<&str>,
    is_usb_bootstrap: bool,
    wifi: Option<&PreparedWifi>,
) -> NetworkStatus {
    let _ = Command::new("/bin/busybox")
        .args(["ip", "link", "set", "lo", "up"])
        .status();

    let mut wired = Vec::new();
    let probe_steps = if wifi.is_some() { 10 } else { 25 };
    for _ in 0..probe_steps {
        wired = list_wired_ifaces();
        if !wired.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }

    for iface in &wired {
        let _ = Command::new("/bin/busybox")
            .args(["ip", "link", "set", iface, "up"])
            .status();
    }

    // Allow link negotiation / carrier detection across all wired NICs
    let wait_steps = if !wired.is_empty() {
        if wifi.is_some() {
            12
        } else if is_usb_bootstrap {
            20
        } else {
            10
        }
    } else {
        0
    };
    for _ in 0..wait_steps {
        if wired.iter().any(|i| iface_has_carrier(i)) {
            break;
        }
        thread::sleep(Duration::from_millis(250));
    }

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
                    "[SOFT-BMC] NET_UP iface={iface} mac={} mode=dhcp ip={}",
                    mac.as_deref().unwrap_or("unknown"),
                    ipv4.as_deref().unwrap_or("unknown")
                );
                return NetworkStatus {
                    iface: Some(iface.clone()),
                    mac,
                    ipv4,
                    mode: "dhcp".to_string(),
                    wifi_ssid: None,
                };
            }
        }
    }

    if let Some(wifi_cfg) = wifi {
        if let Some(net) = connect_wifi(wifi_cfg, static_ip, gateway, dns) {
            return net;
        }
    }

    let primary = wired
        .first()
        .cloned()
        .or_else(|| list_wireless_ifaces().into_iter().next());
    let Some(primary) = primary else {
        eprintln!("[SOFT-BMC] WARN no physical wired or wireless network interface found");
        return NetworkStatus {
            mode: "no-nic".to_string(),
            ..Default::default()
        };
    };

    let mac = read_iface_mac(&primary);
    if is_usb_bootstrap {
        let pending_mode = if wifi.is_some() {
            "wifi-pending"
        } else {
            "dhcp-pending"
        };
        eprintln!(
            "[SOFT-BMC] WARN network not yet ready (mode={pending_mode}); retrying in background"
        );
        NetworkStatus {
            iface: Some(primary),
            mac,
            ipv4: None,
            mode: pending_mode.to_string(),
            wifi_ssid: wifi.and_then(|w| w.ssid_label.clone()),
        }
    } else {
        let _ = Command::new("/bin/busybox")
            .args(["ip", "addr", "add", "10.0.2.15/24", "dev", &primary])
            .status();
        let _ = Command::new("/bin/busybox")
            .args(["ip", "route", "add", "default", "via", "10.0.2.2"])
            .status();
        println!("[SOFT-BMC] NET_UP iface={primary} mode=fallback-slirp ip=10.0.2.15/24");
        NetworkStatus {
            iface: Some(primary),
            mac,
            ipv4: Some("10.0.2.15".to_string()),
            mode: "fallback-slirp".to_string(),
            wifi_ssid: None,
        }
    }
}

fn spawn_background_network_retry(
    status: Arc<Mutex<AgentStatus>>,
    static_ip: Option<String>,
    gateway: Option<String>,
    dns: Option<String>,
    wifi: Option<PreparedWifi>,
) {
    thread::spawn(move || loop {
        thread::sleep(Duration::from_secs(15));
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
                    "[SOFT-BMC] NET_UP iface={iface} mac={} mode=dhcp ip={}",
                    mac.as_deref().unwrap_or("unknown"),
                    ipv4.as_deref().unwrap_or("unknown")
                );
                status.lock().unwrap().network = NetworkStatus {
                    iface: Some(iface.clone()),
                    mac,
                    ipv4,
                    mode: "dhcp".to_string(),
                    wifi_ssid: None,
                };
                print_console_banner(&status);
                return;
            }
        }
        if let Some(ref wifi_cfg) = wifi {
            if let Some(net) = connect_wifi(
                wifi_cfg,
                static_ip.as_deref(),
                gateway.as_deref(),
                dns.as_deref(),
            ) {
                status.lock().unwrap().network = net;
                print_console_banner(&status);
                return;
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
            println!("[SOFT-BMC] DEV_SSH_STARTED port=22 mode={mode}");
            mode.to_string()
        }
        Err(e) => {
            eprintln!("[SOFT-BMC] WARN dropbear launch failed: {e}");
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

        let dirs = [
            "/proc",
            "/sys",
            "/sys/fs/pstore",
            "/dev",
            "/dev/pts",
            "/run",
            "/run/lvm",
            "/run/lock/lvm",
            "/mnt",
            "/tmp",
            "/etc",
        ];
        for d in dirs {
            let _ = std::fs::create_dir_all(d);
        }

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
    use soft_bmc_core::esp::{BootedEsp, DiskTransport};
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
        use soft_bmc_core::storage::{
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
apiVersion: soft-bmc.io/v1alpha1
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
        hdrs.insert("x-soft-bmc-plan-digest".to_string(), plan_digest.clone());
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
        use rustls::{ClientConfig, ClientConnection, RootCertStore};
        use rustls_pki_types::pem::PemObject;
        use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
        use soft_bmc_core::esp::EspTlsMaterials;
        use std::net::SocketAddr;

        // 1) prod profile with missing PKI must fail closed (never plaintext HTTP).
        let empty_cfg = EspBootstrapConfig::default();
        let params = HashMap::new();
        let nonexistent_dir = PathBuf::from("/nonexistent-soft-bmc-pki-dir");
        let prod_missing = resolve_api_auth_mode("prod", &empty_cfg, &params, &nonexistent_dir);
        assert!(matches!(
            prod_missing,
            ApiAuthMode::DisabledMissingPki { .. }
        ));

        // Even with allow_insecure_dev_api=1, prod NEVER allows plaintext HTTP.
        let mut prod_insecure_params = HashMap::new();
        prod_insecure_params.insert(
            "softbmc.allow_insecure_dev_api".to_string(),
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
            name: "soft-bmc-agent",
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
        let srv_bif = Arc::clone(&boot_in_flight);
        thread::spawn(move || {
            serve_api_listener(
                listener, srv_status, srv_bm, srv_pol, srv_lock, srv_bcfg, srv_bif, mtls_auth,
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
    fn bootstrap_install_enforces_preview_digest_lock_and_rbac() {
        use soft_bmc_core::bootstrap::{
            BootstrapAssetDigest, BootstrapInstallReport, CollectedBootstrapAssets,
        };
        use soft_bmc_core::esp::{BootedEsp, DiskTransport};
        use soft_bmc_core::storage::{
            DiskInfo, EspAttestation, EspObservationStatus, FsProbeStatus, GptPartInfo,
            StorageProbes,
        };
        use std::collections::BTreeMap;

        let boot_media = BootMediaStatus::Proven {
            esp: BootedEsp {
                disk_name: "sda".to_string(),
                disk_path: PathBuf::from("/dev/sda"),
                disk_guid: "11111111-1111-1111-1111-111111111111".to_string(),
                part_path: PathBuf::from("/dev/sda1"),
                part_name: "SOFTBMC-USB".to_string(),
                part_uuid: "22222222-2222-2222-2222-222222222222".to_string(),
                sector_size: 512,
                removable: true,
                transport: DiskTransport::Usb,
                is_usb_bootstrap: true,
                matched_by: "LoaderDevicePartUUID".to_string(),
            },
        };
        let state = StorageState {
            probe_complete: true,
            probes: StorageProbes::default(),
            disks: vec![
                DiskInfo {
                    path: "/dev/sda".to_string(),
                    name: "sda".to_string(),
                    size_bytes: 520 * 1024 * 1024,
                    sector_size: 512,
                    removable: true,
                    transport: DiskTransport::Usb,
                    has_gpt: true,
                    disk_guid: Some("11111111-1111-1111-1111-111111111111".to_string()),
                    gpt_header_valid: true,
                    backup_gpt_valid: true,
                    backup_at_disk_end: true,
                    gpt_errors: vec![],
                    esp_attestation: None,
                    last_usable_lba: 1000000,
                    partitions: vec![GptPartInfo {
                        number: 1,
                        path: "/dev/sda1".to_string(),
                        name: "SOFTBMC-USB".to_string(),
                        type_guid: "C12A7328-F81F-11D2-BA4B-00A0C93EC93B".to_string(),
                        part_uuid: "22222222-2222-2222-2222-222222222222".to_string(),
                        start_lba: 2048,
                        end_lba: 1050623,
                        start_byte: 2048 * 512,
                        end_byte: 1050624 * 512 - 1,
                        size_bytes: 512 * 1024 * 1024,
                        is_esp: true,
                        detected_fs: Some("vfat".to_string()),
                        fs_probe_status: FsProbeStatus::Probed,
                    }],
                },
                DiskInfo {
                    path: "/dev/nvme0n1".to_string(),
                    name: "nvme0n1".to_string(),
                    size_bytes: 2048 * 1024 * 1024,
                    sector_size: 512,
                    removable: false,
                    transport: DiskTransport::Nvme,
                    has_gpt: false,
                    disk_guid: None,
                    gpt_header_valid: false,
                    backup_gpt_valid: false,
                    backup_at_disk_end: false,
                    gpt_errors: vec![],
                    esp_attestation: None,
                    last_usable_lba: 0,
                    partitions: vec![],
                },
            ],
            pvs: vec![],
            vgs: vec![],
            lvs: vec![],
        };
        let policy = StoragePolicy::default();
        let lock = Arc::new(Mutex::new(()));

        let fake_collect = |_bm: &BootMediaStatus, _r: &BootstrapInstallRequest| {
            let mut files = BTreeMap::new();
            files.insert("EFI/BOOT/BOOTX64.EFI".to_string(), b"boot".to_vec());
            Ok(CollectedBootstrapAssets {
                files,
                digests: vec![BootstrapAssetDigest {
                    rel_path: "EFI/BOOT/BOOTX64.EFI".to_string(),
                    size_bytes: 4,
                    sha256: "a".repeat(64),
                }],
                pki_present: true,
                wifi_present: false,
                authorized_keys_present: false,
            })
        };

        let mut hdrs = HashMap::new();
        hdrs.insert("x-soft-bmc-confirm".to_string(), "true".to_string());
        let hdr_req = HttpRequest {
            method: "POST".to_string(),
            path: "/v1/bootstrap/install".to_string(),
            headers: hdrs,
            ..Default::default()
        };
        assert_eq!(required_role_for_route(&hdr_req).unwrap(), ApiRole::Admin);

        let preview_req = HttpRequest {
            method: "POST".to_string(),
            path: "/v1/bootstrap/install".to_string(),
            body: r#"{"targetDisk":"/dev/nvme0n1"}"#.to_string(),
            ..Default::default()
        };
        let mut exec_called = false;
        let (code, body) = handle_bootstrap_install(
            &preview_req,
            &boot_media,
            &policy,
            &lock,
            || Ok(state.clone()),
            fake_collect,
            |_| None,
            |_, _| {
                exec_called = true;
                unreachable!()
            },
        );
        assert_eq!(code, "HTTP/1.1 200 OK");
        assert!(!exec_called);
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["outcome"], "preview");
        let plan_digest = parsed["planDigest"].as_str().unwrap().to_string();

        let drift_req = HttpRequest {
            method: "POST".to_string(),
            path: "/v1/bootstrap/install".to_string(),
            query: format!("confirm=true&plan_digest={}", "0".repeat(64)),
            body: r#"{"targetDisk":"/dev/nvme0n1"}"#.to_string(),
            ..Default::default()
        };
        let (code, _) = handle_bootstrap_install(
            &drift_req,
            &boot_media,
            &policy,
            &lock,
            || Ok(state.clone()),
            fake_collect,
            |_| None,
            |_, _| unreachable!(),
        );
        assert_eq!(code, "HTTP/1.1 409 Conflict");

        let commit_req = HttpRequest {
            method: "POST".to_string(),
            path: "/v1/bootstrap/install".to_string(),
            query: format!("confirm=true&plan_digest={plan_digest}"),
            body: r#"{"targetDisk":"/dev/nvme0n1"}"#.to_string(),
            ..Default::default()
        };
        let (code, body) = handle_bootstrap_install(
            &commit_req,
            &boot_media,
            &policy,
            &lock,
            || Ok(state.clone()),
            fake_collect,
            |_| None,
            |plan, assets| {
                exec_called = true;
                Ok(BootstrapInstallReport {
                    target_disk: plan.target_disk.clone(),
                    target_esp_part_path: plan.target_esp_part_path.clone(),
                    esp_attestation: EspAttestation {
                        part_number: 1,
                        part_path: plan.target_esp_part_path.clone(),
                        part_uuid: "99999999-9999-9999-9999-999999999999".to_string(),
                        start_lba: 2048,
                        end_lba: 1050623,
                        start_byte: 2048 * 512,
                        end_byte: 1050624 * 512 - 1,
                        size_bytes: 512 * 1024 * 1024,
                        raw_sha256: Some("b".repeat(64)),
                        observation_status: EspObservationStatus::Observed,
                        observation_error: None,
                    },
                    verified_files: assets.digests.clone(),
                    state_digest: state.state_digest(),
                    storage_state: state.clone(),
                })
            },
        );
        assert_eq!(code, "HTTP/1.1 200 OK");
        assert!(exec_called);
        let committed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(committed["outcome"], "committed");
    }
}
