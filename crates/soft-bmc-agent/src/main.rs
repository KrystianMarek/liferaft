use serde::Serialize;
use soft_bmc_core::ipxe::{evaluate, BootSpec, EvalContext, IpxeAction};
use soft_bmc_core::kexec::kexec_file_load_and_boot;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone, Serialize)]
struct AgentStatus {
    name: &'static str,
    version: &'static str,
    arch: &'static str,
    profile: String,
    ipxe_url: Option<String>,
    state: String,
}

fn main() {
    init_early_linux();

    let params = parse_proc_cmdline();
    let profile = params
        .get("softbmc.profile")
        .cloned()
        .unwrap_or_else(|| "dev".to_string());
    let ipxe_url = params.get("softbmc.ipxe_url").cloned();
    let ip_cfg = params.get("softbmc.ip").cloned();
    let wait_only = params
        .get("softbmc.wait")
        .map(|v| v == "1")
        .unwrap_or(false);

    println!(
        "[SOFT-BMC] READY arch={} profile={} ipxe_url={}",
        std::env::consts::ARCH,
        profile,
        ipxe_url.as_deref().unwrap_or("none")
    );

    configure_network(ip_cfg.as_deref());

    if profile == "dev" {
        start_dropbear_if_present();
    }

    let status = Arc::new(Mutex::new(AgentStatus {
        name: "soft-bmc-agent",
        version: env!("CARGO_PKG_VERSION"),
        arch: std::env::consts::ARCH,
        profile: profile.clone(),
        ipxe_url: ipxe_url.clone(),
        state: "ready".to_string(),
    }));

    start_status_server(Arc::clone(&status));

    if !wait_only {
        if let Some(url) = ipxe_url {
            {
                let mut s = status.lock().unwrap();
                s.state = format!("fetching-ipxe:{url}");
            }
            match run_ipxe_and_kexec(&url) {
                Ok(()) => {
                    println!("[SOFT-BMC] kexec returned unexpectedly");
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
                return Err("iPXE script exited without booting".to_string());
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

    println!(
        "[SOFT-BMC] KEXEC_LOAD kernel_bytes={} initrd_count={} cmdline={}",
        kernel_bytes.len(),
        initrds.len(),
        boot_spec.cmdline
    );

    kexec_file_load_and_boot(kernel_bytes, &initrds, &boot_spec.cmdline)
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

fn start_status_server(status: Arc<Mutex<AgentStatus>>) {
    thread::spawn(move || {
        let Ok(listener) = TcpListener::bind("0.0.0.0:8443") else {
            eprintln!("[SOFT-BMC] WARN could not bind status HTTP listener on :8443");
            return;
        };
        println!("[SOFT-BMC] HTTP_STATUS_LISTENING addr=0.0.0.0:8443");
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut req_buf = [0u8; 512];
            let _ = stream.read(&mut req_buf);
            let body = {
                let s = status.lock().unwrap();
                serde_json::to_string_pretty(&*s).unwrap_or_else(|_| "{}".to_string())
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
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

fn list_physical_ifaces() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| {
            n != "lo" && std::path::Path::new(&format!("/sys/class/net/{n}/device")).exists()
        })
        .collect();
    names.sort();
    names
}

fn detect_primary_mac() -> Option<String> {
    for iface in list_physical_ifaces() {
        let path = format!("/sys/class/net/{iface}/address");
        if let Ok(addr) = std::fs::read_to_string(path) {
            let mac = addr.trim().to_string();
            if !mac.is_empty() && mac != "00:00:00:00:00:00" {
                return Some(mac);
            }
        }
    }
    None
}

fn configure_network(static_ip: Option<&str>) {
    let _ = Command::new("/bin/busybox")
        .args(["ip", "link", "set", "lo", "up"])
        .status();

    // Wait briefly for physical/virtio NIC PCI probe
    let mut iface = None;
    for _ in 0..25 {
        if let Some(first) = list_physical_ifaces().into_iter().next() {
            iface = Some(first);
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }

    let Some(iface) = iface else {
        eprintln!("[SOFT-BMC] WARN no non-loopback network interface found");
        return;
    };

    let _ = Command::new("/bin/busybox")
        .args(["ip", "link", "set", &iface, "up"])
        .status();

    // Default to QEMU SLIRP static config if explicitly provided, otherwise try
    // udhcpc and fall back to QEMU user-net 10.0.2.15/24 gw 10.0.2.2.
    if let Some(ip_cidr) = static_ip {
        let _ = Command::new("/bin/busybox")
            .args(["ip", "addr", "add", ip_cidr, "dev", &iface])
            .status();
        let _ = Command::new("/bin/busybox")
            .args(["ip", "route", "add", "default", "via", "10.0.2.2"])
            .status();
        println!("[SOFT-BMC] NET_UP iface={iface} mode=static ip={ip_cidr}");
        return;
    }

    let dhcp_ok = Command::new("/bin/busybox")
        .args([
            "udhcpc",
            "-i",
            &iface,
            "-n",
            "-q",
            "-t",
            "5",
            "-T",
            "1",
            "-s",
            "/etc/udhcpc.script",
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if dhcp_ok {
        println!("[SOFT-BMC] NET_UP iface={iface} mode=dhcp");
    } else {
        let _ = Command::new("/bin/busybox")
            .args(["ip", "addr", "add", "10.0.2.15/24", "dev", &iface])
            .status();
        let _ = Command::new("/bin/busybox")
            .args(["ip", "route", "add", "default", "via", "10.0.2.2"])
            .status();
        println!("[SOFT-BMC] NET_UP iface={iface} mode=fallback-slirp ip=10.0.2.15/24");
    }
}

fn start_dropbear_if_present() {
    if std::path::Path::new("/usr/sbin/dropbear").exists() {
        let _ = std::fs::create_dir_all("/etc/dropbear");
        match Command::new("/usr/sbin/dropbear")
            .args(["-R", "-E", "-B", "-p", "22"])
            .spawn()
        {
            Ok(_) => println!("[SOFT-BMC] DEV_SSH_STARTED port=22"),
            Err(e) => eprintln!("[SOFT-BMC] WARN dropbear launch failed: {e}"),
        }
    }
}

fn init_early_linux() {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;

        let dirs = ["/proc", "/sys", "/dev", "/dev/pts", "/run", "/tmp", "/etc"];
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

        // Load virtio kernel modules if kernel is modular (e.g. Alpine virt kernel)
        if std::path::Path::new("/sbin/init-modules.sh").exists() {
            let _ = Command::new("/bin/busybox")
                .args(["sh", "/sbin/init-modules.sh"])
                .status();
        }
    }
}
