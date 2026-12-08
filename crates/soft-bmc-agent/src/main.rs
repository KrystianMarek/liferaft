use serde::{Deserialize, Serialize};
use soft_bmc_core::cpio::{build_newc_archive, CpioFile};
use soft_bmc_core::esp::{
    detect_boot_media_status_with_retry, esp_for_readonly_config, read_esp_bootstrap_config,
    read_local_esp_uki, render_wpa_supplicant_conf, BootMediaStatus, EspBootstrapConfig,
};
use soft_bmc_core::ipxe::{evaluate, BootSpec, EvalContext, IpxeAction};
use soft_bmc_core::kexec::kexec_file_load_and_boot;
use soft_bmc_core::storage::{
    apply_plan_detailed, inspect_storage, plan_storage_with_policy, ApplyOutcome, ApplyReport,
    StoragePlan, StoragePolicy, StorageState, StorageTemplate,
};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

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
    ssh_mode: String,
    network: NetworkStatus,
    ipxe_url: Option<String>,
    state: String,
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

    let status = Arc::new(Mutex::new(AgentStatus {
        name: "soft-bmc-agent",
        version: env!("CARGO_PKG_VERSION"),
        arch: std::env::consts::ARCH,
        profile: profile.clone(),
        boot_mode: boot_mode.clone(),
        booted_disk: booted_disk.clone(),
        booted_esp: booted_esp_part,
        boot_media: boot_media.clone(),
        ssh_mode: ssh_mode.clone(),
        network: net_status.clone(),
        ipxe_url: ipxe_url.clone(),
        state: if crash_mode {
            "crash-recovery".to_string()
        } else {
            "ready".to_string()
        },
        crash_report,
    }));

    let storage_policy = build_storage_policy(&boot_media, &esp_cfg, &params);
    start_status_server(Arc::clone(&status), boot_media.clone(), storage_policy);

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
        if let Some(url) = ipxe_url {
            {
                let mut s = status.lock().unwrap();
                s.state = format!("fetching-ipxe:{url}");
            }
            match run_ipxe_and_kexec(&url) {
                Ok(()) => {
                    let mut s = status.lock().unwrap();
                    s.state = "ready".to_string();
                }
                Err(err) => {
                    eprintln!("[SOFT-BMC] ERROR ipxe/kexec failed: {err}");
                    let mut s = status.lock().unwrap();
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
    let banner = format!(
        concat!(
            "============================================================\n",
            "  soft-bmc {} ({}, profile={}, mode={})\n",
            "  Network : iface={} mac={} ip={} ({})\n",
            "  API/SSH : http://{}:8443  |  ssh={} (port 22)\n",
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
        s.network.ipv4.as_deref().unwrap_or("0.0.0.0"),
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

fn run_ipxe_and_kexec(initial_url: &str) -> Result<(), String> {
    let mac = detect_primary_mac().unwrap_or_else(|| "52:54:00:12:34:56".to_string());
    let ctx = EvalContext::default()
        .with_var("mac", mac.clone())
        .with_var("arch", std::env::consts::ARCH);

    let mut current_url = initial_url.to_string();
    let mut hops = 0usize;

    let boot_spec: BootSpec = loop {
        hops += 1;
        if hops > 8 {
            return Err("exceeded maximum iPXE chain hops (8)".to_string());
        }

        println!("[SOFT-BMC] IPXE_FETCH url={current_url} mac={mac}");
        let script = http_get_text(&current_url)?;
        match evaluate(&script, &ctx).map_err(|e| format!("iPXE eval error: {e}"))? {
            IpxeAction::Chain { url, .. } => {
                println!("[SOFT-BMC] IPXE_CHAIN next={url}");
                current_url = url;
            }
            IpxeAction::Boot(spec) => {
                for line in &spec.echo_log {
                    println!("[SOFT-BMC] IPXE_ECHO {line}");
                }
                break spec;
            }
            IpxeAction::Exit => {
                println!(
                    "[SOFT-BMC] IPXE_HOLD (script requested exit; staying in BMC control mode)"
                );
                return Ok(());
            }
        }
    };

    println!("[SOFT-BMC] IPXE_RESOLVED {boot_spec}");

    println!("[SOFT-BMC] DOWNLOAD_KERNEL url={}", boot_spec.kernel_url);
    let kernel_bytes = http_get_bytes(&boot_spec.kernel_url)?;
    println!("[SOFT-BMC] DOWNLOADED_KERNEL bytes={}", kernel_bytes.len());

    let mut initrds = Vec::with_capacity(boot_spec.initrd_urls.len());
    for url in &boot_spec.initrd_urls {
        println!("[SOFT-BMC] DOWNLOAD_INITRD url={url}");
        let blob = http_get_bytes(url)?;
        println!("[SOFT-BMC] DOWNLOADED_INITRD bytes={}", blob.len());
        initrds.push(blob);
    }

    let mut final_cmdline = boot_spec.cmdline.clone();
    let has_crashkernel = final_cmdline
        .split_whitespace()
        .any(|t| t.starts_with("crashkernel="));
    let has_rdinit = final_cmdline
        .split_whitespace()
        .any(|t| t.starts_with("rdinit="));
    let is_generic_test = final_cmdline
        .split_whitespace()
        .any(|t| t == "softbmc.target=generic-linux");

    if has_crashkernel && !has_rdinit && !is_generic_test {
        if let Ok(loader_bin) = std::fs::read("/sbin/soft-bmc-crashloader") {
            let mut files = vec![CpioFile {
                path: "soft-bmc-preinit",
                mode: 0o755,
                data: &loader_bin,
            }];
            let uki_bytes = match read_local_esp_uki(Path::new("/run/soft-bmc-esp")) {
                Ok((p, bytes)) => {
                    println!(
                        "[SOFT-BMC] EMBED_CRASH_UKI path={} bytes={}",
                        p.display(),
                        bytes.len()
                    );
                    Some(bytes)
                }
                Err(e) => {
                    eprintln!(
                        "[SOFT-BMC] WARN could not read local ESP UKI for preinit overlay: {e}"
                    );
                    None
                }
            };
            if let Some(ref uki) = uki_bytes {
                files.push(CpioFile {
                    path: "soft-bmc-crash.efi",
                    mode: 0o644,
                    data: uki,
                });
            }
            let overlay = build_newc_archive(&files);
            println!(
                "[SOFT-BMC] INJECT_PREINIT rdinit=/soft-bmc-preinit overlay_bytes={}",
                overlay.len()
            );
            initrds.push(overlay);
            final_cmdline.push_str(" rdinit=/soft-bmc-preinit");
        }
    }

    println!(
        "[SOFT-BMC] KEXEC_LOAD kernel_bytes={} initrd_count={} cmdline={}",
        kernel_bytes.len(),
        initrds.len(),
        final_cmdline
    );

    kexec_file_load_and_boot(kernel_bytes, &initrds, &final_cmdline)
        .map_err(|e| format!("kexec failed: {e}"))
}

fn http_get_text(url: &str) -> Result<String, String> {
    let bytes = http_get_bytes(url)?;
    String::from_utf8(bytes).map_err(|e| format!("invalid UTF-8 from {url}: {e}"))
}

fn http_get_bytes(url: &str) -> Result<Vec<u8>, String> {
    let mut last_err = String::new();
    for attempt in 1..=5 {
        match ureq::get(url).timeout(Duration::from_secs(60)).call() {
            Ok(resp) => {
                let mut reader = resp.into_reader();
                let mut buf = Vec::new();
                reader
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("read error from {url}: {e}"))?;
                return Ok(buf);
            }
            Err(e) => {
                last_err = format!("GET {url} attempt {attempt}/5 failed: {e}");
                eprintln!("[SOFT-BMC] {last_err}");
                thread::sleep(Duration::from_secs(1));
            }
        }
    }
    Err(last_err)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KexecRequest {
    #[serde(default)]
    ipxe_url: Option<String>,
}

#[derive(Debug, Default)]
struct HttpRequest {
    method: String,
    path: String,
    query: String,
    headers: HashMap<String, String>,
    body: String,
}

fn read_http_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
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

fn start_status_server(
    status: Arc<Mutex<AgentStatus>>,
    boot_media: BootMediaStatus,
    storage_policy: StoragePolicy,
) {
    let storage_lock = Arc::new(Mutex::new(()));
    thread::spawn(move || {
        let Ok(listener) = TcpListener::bind("0.0.0.0:8443") else {
            eprintln!("[SOFT-BMC] WARN could not bind status HTTP listener on :8443");
            return;
        };
        println!("[SOFT-BMC] HTTP_STATUS_LISTENING addr=0.0.0.0:8443");
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let Some(req) = read_http_request(&mut stream) else {
                continue;
            };

            let (status_line, body) =
                handle_http_request(&req, &status, &boot_media, &storage_policy, &storage_lock);

            let resp = format!(
                "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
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

fn handle_http_request(
    req: &HttpRequest,
    status: &Arc<Mutex<AgentStatus>>,
    boot_media: &BootMediaStatus,
    storage_policy: &StoragePolicy,
    storage_lock: &Arc<Mutex<()>>,
) -> (&'static str, String) {
    match (req.method.as_str(), req.path.as_str()) {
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
        ("POST", "/v1/boot/kexec") => {
            let parsed_url = if req.body.trim().is_empty() {
                None
            } else {
                serde_json::from_str::<KexecRequest>(&req.body)
                    .ok()
                    .and_then(|r| r.ipxe_url)
            };
            let target_url = parsed_url.or_else(|| status.lock().unwrap().ipxe_url.clone());
            let Some(url) = target_url else {
                return (
                    "HTTP/1.1 400 Bad Request",
                    json_error("no ipxeUrl provided and no default softbmc.ipxe_url configured"),
                );
            };
            let status_clone = Arc::clone(status);
            let url_clone = url.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(250));
                {
                    let mut s = status_clone.lock().unwrap();
                    s.state = format!("fetching-ipxe:{url_clone}");
                }
                if let Err(err) = run_ipxe_and_kexec(&url_clone) {
                    eprintln!("[SOFT-BMC] ERROR triggered ipxe/kexec failed: {err}");
                    let mut s = status_clone.lock().unwrap();
                    s.state = format!("error:{err}");
                }
            });
            (
                "HTTP/1.1 202 Accepted",
                serde_json::json!({ "status": "kexec-scheduled", "ipxeUrl": url }).to_string(),
            )
        }
        _ => {
            let s = status.lock().unwrap();
            (
                "HTTP/1.1 200 OK",
                serde_json::to_string_pretty(&*s).unwrap_or_else(|_| "{}".to_string()),
            )
        }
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
}
