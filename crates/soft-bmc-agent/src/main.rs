use serde::{Deserialize, Serialize};
use soft_bmc_core::cpio::{build_newc_archive, CpioFile};
use soft_bmc_core::esp::{
    detect_booted_esp_with_retry, read_esp_bootstrap_config, read_local_esp_uki, BootedEsp,
    EspBootstrapConfig,
};
use soft_bmc_core::ipxe::{evaluate, BootSpec, EvalContext, IpxeAction};
use soft_bmc_core::kexec::kexec_file_load_and_boot;
use soft_bmc_core::storage::apply::activate_all_vgs;
use soft_bmc_core::storage::{apply_plan, inspect_storage, plan_storage, StorageTemplate};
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

    let booted_esp: Option<BootedEsp> = if crash_mode {
        None
    } else {
        detect_booted_esp_with_retry(40, 250)
    };

    let esp_cfg: EspBootstrapConfig = booted_esp
        .as_ref()
        .and_then(|esp| {
            match read_esp_bootstrap_config(&esp.part_path, Path::new("/run/soft-bmc-esp")) {
                Ok(cfg) => {
                    println!(
                        "[SOFT-BMC] ESP_CONFIG_LOADED part={} matched_by={} usb={} ipxe_override={} wait_override={} keys={}",
                        esp.part_path.display(),
                        esp.matched_by,
                        esp.is_usb_bootstrap,
                        cfg.ipxe_url.as_deref().unwrap_or("none"),
                        cfg.wait.map(|w| if w { "1" } else { "0" }).unwrap_or("none"),
                        cfg.authorized_keys.is_some()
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

    let is_usb_bootstrap = booted_esp
        .as_ref()
        .map(|e| e.is_usb_bootstrap)
        .unwrap_or(false);
    let booted_disk = booted_esp
        .as_ref()
        .map(|e| e.disk_path.to_string_lossy().into_owned());
    let booted_esp_part = booted_esp
        .as_ref()
        .map(|e| e.part_path.to_string_lossy().into_owned());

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

    let net_status = configure_network(
        ip_cfg.as_deref(),
        gw_cfg.as_deref(),
        dns_cfg.as_deref(),
        is_usb_bootstrap,
    );

    let ssh_mode = if profile == "dev" {
        start_dropbear_if_present(esp_cfg.authorized_keys.as_deref())
    } else {
        "disabled".to_string()
    };

    if !crash_mode {
        activate_all_vgs();
    }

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

    let protected_usb_disk = if is_usb_bootstrap {
        booted_disk.clone()
    } else {
        None
    };
    start_status_server(Arc::clone(&status), protected_usb_disk);

    if is_usb_bootstrap && net_status.ipv4.is_none() && ip_cfg.is_none() {
        spawn_background_dhcp_retry(Arc::clone(&status));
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
                    let kind = if d.removable { "usb" } else { "disk" };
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
        s.network.mode,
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

struct HttpRequest {
    method: String,
    path: String,
    query: String,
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
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0).min(256 * 1024);
            }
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
        body: String::from_utf8_lossy(&body_bytes).into_owned(),
    })
}

fn query_flag_true(query: &str, key: &str) -> bool {
    query.split('&').any(|pair| {
        if let Some((k, v)) = pair.split_once('=') {
            k == key && (v == "1" || v.eq_ignore_ascii_case("true"))
        } else {
            pair == key
        }
    })
}

fn json_error(msg: impl Into<String>) -> String {
    serde_json::json!({ "error": msg.into() }).to_string()
}

fn start_status_server(status: Arc<Mutex<AgentStatus>>, protected_usb_disk: Option<String>) {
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
                handle_http_request(&req, &status, protected_usb_disk.as_deref());

            let resp = format!(
                "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
}

fn handle_http_request(
    req: &HttpRequest,
    status: &Arc<Mutex<AgentStatus>>,
    protected_usb_disk: Option<&str>,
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
        ("GET", "/v1/storage/inspect") => {
            activate_all_vgs();
            match inspect_storage() {
                Ok(state) => (
                    "HTTP/1.1 200 OK",
                    serde_json::to_string_pretty(&state).unwrap_or_else(|_| "{}".to_string()),
                ),
                Err(e) => ("HTTP/1.1 500 Internal Server Error", json_error(e)),
            }
        }
        ("POST", "/v1/storage/plan") => {
            let tpl = match StorageTemplate::parse_str(&req.body) {
                Ok(t) => t,
                Err(e) => return ("HTTP/1.1 400 Bad Request", json_error(e.to_string())),
            };
            if let Some(usb_disk) = protected_usb_disk {
                if tpl.spec.disk.by_path.as_deref() == Some(usb_disk) {
                    return (
                        "HTTP/1.1 422 Unprocessable Entity",
                        json_error(format!(
                            "refusing to modify booted USB bootstrap disk {usb_disk}"
                        )),
                    );
                }
            }
            activate_all_vgs();
            let state = match inspect_storage() {
                Ok(s) => s,
                Err(e) => return ("HTTP/1.1 500 Internal Server Error", json_error(e)),
            };
            match plan_storage(&tpl, &state) {
                Ok(plan) => {
                    if let Some(usb_disk) = protected_usb_disk {
                        if plan.target_disk == usb_disk {
                            return (
                                "HTTP/1.1 422 Unprocessable Entity",
                                json_error(format!(
                                    "refusing to modify booted USB bootstrap disk {usb_disk}"
                                )),
                            );
                        }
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
        ("POST", "/v1/storage/apply") => {
            let dry_run = query_flag_true(&req.query, "dry_run");
            let tpl = match StorageTemplate::parse_str(&req.body) {
                Ok(t) => t,
                Err(e) => return ("HTTP/1.1 400 Bad Request", json_error(e.to_string())),
            };
            if let Some(usb_disk) = protected_usb_disk {
                if tpl.spec.disk.by_path.as_deref() == Some(usb_disk) {
                    return (
                        "HTTP/1.1 422 Unprocessable Entity",
                        json_error(format!(
                            "refusing to modify booted USB bootstrap disk {usb_disk}"
                        )),
                    );
                }
            }
            activate_all_vgs();
            let state = match inspect_storage() {
                Ok(s) => s,
                Err(e) => return ("HTTP/1.1 500 Internal Server Error", json_error(e)),
            };
            let plan = match plan_storage(&tpl, &state) {
                Ok(p) => p,
                Err(e) => {
                    return (
                        "HTTP/1.1 422 Unprocessable Entity",
                        json_error(e.to_string()),
                    )
                }
            };
            if let Some(usb_disk) = protected_usb_disk {
                if plan.target_disk == usb_disk {
                    return (
                        "HTTP/1.1 422 Unprocessable Entity",
                        json_error(format!(
                            "refusing to modify booted USB bootstrap disk {usb_disk}"
                        )),
                    );
                }
            }
            match apply_plan(&plan, dry_run) {
                Ok(report) => {
                    let post_state = inspect_storage().ok();
                    let payload = serde_json::json!({
                        "plan": plan,
                        "report": report,
                        "state": post_state,
                    });
                    (
                        "HTTP/1.1 200 OK",
                        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string()),
                    )
                }
                Err(e) => ("HTTP/1.1 500 Internal Server Error", json_error(e)),
            }
        }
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
    let mut ifaces = list_wired_ifaces();
    ifaces.sort_by_key(|i| (!iface_has_carrier(i), i.clone()));
    for iface in ifaces {
        if let Some(mac) = read_iface_mac(&iface) {
            return Some(mac);
        }
    }
    None
}

fn configure_network(
    static_ip: Option<&str>,
    gateway: Option<&str>,
    dns: Option<&str>,
    is_usb_bootstrap: bool,
) -> NetworkStatus {
    let _ = Command::new("/bin/busybox")
        .args(["ip", "link", "set", "lo", "up"])
        .status();

    let mut ifaces = Vec::new();
    for _ in 0..25 {
        ifaces = list_wired_ifaces();
        if !ifaces.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }

    if ifaces.is_empty() {
        eprintln!("[SOFT-BMC] WARN no wired physical network interface found");
        return NetworkStatus {
            mode: "no-nic".to_string(),
            ..Default::default()
        };
    }

    for iface in &ifaces {
        let _ = Command::new("/bin/busybox")
            .args(["ip", "link", "set", iface, "up"])
            .status();
    }

    // Allow link negotiation / carrier detection across all wired NICs
    let wait_steps = if is_usb_bootstrap { 20 } else { 10 };
    for _ in 0..wait_steps {
        if ifaces.iter().any(|i| iface_has_carrier(i)) {
            break;
        }
        thread::sleep(Duration::from_millis(250));
    }

    ifaces.sort_by_key(|i| (!iface_has_carrier(i), i.clone()));

    if let Some(ip_cidr) = static_ip {
        let iface = ifaces[0].clone();
        let _ = Command::new("/bin/busybox")
            .args(["ip", "addr", "flush", "dev", &iface])
            .status();
        let _ = Command::new("/bin/busybox")
            .args(["ip", "addr", "add", ip_cidr, "dev", &iface])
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
                    "ip", "route", "replace", "default", "via", gw_ip, "dev", &iface,
                ])
                .status();
        }
        if let Some(dns_ip) = dns {
            let _ = std::fs::write("/etc/resolv.conf", format!("nameserver {dns_ip}\n"));
        }
        let mac = read_iface_mac(&iface);
        let ipv4 = Some(ip_cidr.split('/').next().unwrap_or(ip_cidr).to_string());
        println!(
            "[SOFT-BMC] NET_UP iface={iface} mac={} mode=static ip={ip_cidr}",
            mac.as_deref().unwrap_or("unknown")
        );
        return NetworkStatus {
            iface: Some(iface),
            mac,
            ipv4,
            mode: "static".to_string(),
        };
    }

    let dhcp_tries = if is_usb_bootstrap { "6" } else { "5" };
    let dhcp_interval = if is_usb_bootstrap { "2" } else { "1" };
    for iface in &ifaces {
        let dhcp_ok = Command::new("/bin/busybox")
            .args([
                "udhcpc",
                "-i",
                iface,
                "-n",
                "-q",
                "-t",
                dhcp_tries,
                "-T",
                dhcp_interval,
                "-s",
                "/etc/udhcpc.script",
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);

        if dhcp_ok {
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
            };
        }
    }

    let primary = ifaces[0].clone();
    let mac = read_iface_mac(&primary);
    if is_usb_bootstrap {
        eprintln!(
            "[SOFT-BMC] WARN DHCP did not obtain a lease on {:?}; retrying in background",
            ifaces
        );
        NetworkStatus {
            iface: Some(primary),
            mac,
            ipv4: None,
            mode: "dhcp-pending".to_string(),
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
        }
    }
}

fn spawn_background_dhcp_retry(status: Arc<Mutex<AgentStatus>>) {
    thread::spawn(move || loop {
        thread::sleep(Duration::from_secs(15));
        let mut ifaces = list_wired_ifaces();
        for iface in &ifaces {
            let _ = Command::new("/bin/busybox")
                .args(["ip", "link", "set", iface, "up"])
                .status();
        }
        ifaces.sort_by_key(|i| (!iface_has_carrier(i), i.clone()));
        for iface in &ifaces {
            if !iface_has_carrier(iface) {
                continue;
            }
            let ok = Command::new("/bin/busybox")
                .args([
                    "udhcpc",
                    "-i",
                    iface,
                    "-n",
                    "-q",
                    "-t",
                    "3",
                    "-T",
                    "2",
                    "-s",
                    "/etc/udhcpc.script",
                ])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ok {
                let mac = read_iface_mac(iface);
                let ipv4 = read_iface_ipv4(iface);
                println!(
                    "[SOFT-BMC] NET_UP iface={iface} mac={} mode=dhcp ip={}",
                    mac.as_deref().unwrap_or("unknown"),
                    ipv4.as_deref().unwrap_or("unknown")
                );
                {
                    let mut s = status.lock().unwrap();
                    s.network = NetworkStatus {
                        iface: Some(iface.clone()),
                        mac,
                        ipv4,
                        mode: "dhcp".to_string(),
                    };
                }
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
