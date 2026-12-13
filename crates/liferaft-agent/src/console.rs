use crate::state::AgentStatus;
use std::fs::File;
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};

/// Non-panicking replacement for `std::println!` inside PID 1 (`liferaft-agent`).
/// Swallows stdout `EIO`/`EPIPE` errors and mirrors to a healthy secondary serial
/// console when `/dev/console` is bound to `tty0`.
macro_rules! println {
    () => {
        $crate::console::log_stdout_args(format_args!(""))
    };
    ($($arg:tt)*) => {
        $crate::console::log_stdout_args(format_args!($($arg)*))
    };
}

/// Non-panicking replacement for `std::eprintln!` inside PID 1 (`liferaft-agent`).
macro_rules! eprintln {
    () => {
        $crate::console::log_stderr_args(format_args!(""))
    };
    ($($arg:tt)*) => {
        $crate::console::log_stderr_args(format_args!($($arg)*))
    };
}

static SERIAL_MIRROR_PATH: OnceLock<Option<&'static str>> = OnceLock::new();
static SERIAL_MIRROR_FILE: OnceLock<Mutex<Option<File>>> = OnceLock::new();

/// Probe once at early Linux PID 1 startup whether a secondary serial UART
/// (`/dev/ttyS0` on `x86_64`, `/dev/ttyAMA0` on `aarch64`) is distinct from
/// stdout and writable without `EIO`.
#[cfg(target_os = "linux")]
pub(crate) fn init_console_mirror() {
    let probed = liferaft_core::sys::probe_writable_serial_console();
    let _ = SERIAL_MIRROR_PATH.set(probed);
    let file = probed.and_then(open_serial_mirror_file);
    let _ = SERIAL_MIRROR_FILE.set(Mutex::new(file));
}

#[cfg(target_os = "linux")]
fn open_serial_mirror_file(path: &str) -> Option<File> {
    use std::os::unix::fs::OpenOptionsExt;

    std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(path)
        .ok()
}

/// Return the probed healthy secondary serial console path, if one exists and
/// is distinct from stdout.
pub(crate) fn healthy_serial_path() -> Option<&'static str> {
    SERIAL_MIRROR_PATH.get().copied().flatten()
}

fn mirror_to_serial(bytes: &[u8]) {
    let Some(lock) = SERIAL_MIRROR_FILE.get() else {
        return;
    };
    let mut guard = crate::state::lock_or_recover(lock);
    let Some(file) = guard.as_mut() else {
        return;
    };
    if let Err(err) = file.write_all(bytes) {
        if !matches!(
            err.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
        ) {
            // Stop mirroring if the serial device becomes unwritable (e.g. EIO).
            *guard = None;
        }
    }
}

pub(crate) fn log_stdout_args(args: std::fmt::Arguments<'_>) {
    let mut line = String::new();
    let _ = std::fmt::Write::write_fmt(&mut line, args);
    line.push('\n');
    liferaft_core::sys::write_lossy(&mut std::io::stdout().lock(), &line);
    mirror_to_serial(line.as_bytes());
}

pub(crate) fn log_stderr_args(args: std::fmt::Arguments<'_>) {
    let mut line = String::new();
    let _ = std::fmt::Write::write_fmt(&mut line, args);
    line.push('\n');
    liferaft_core::sys::write_lossy(&mut std::io::stderr().lock(), &line);
    mirror_to_serial(line.as_bytes());
}

pub(crate) struct UsbInstallerScreenInfo<'a> {
    pub(crate) version: &'a str,
    pub(crate) arch: &'a str,
    pub(crate) profile: &'a str,
    pub(crate) source_esp: &'a str,
    pub(crate) source_label: &'a str,
    pub(crate) target_disk: &'a str,
    pub(crate) target_transport: &'a str,
    pub(crate) target_size_bytes: u64,
    pub(crate) esp_size_mib: u64,
    pub(crate) existing_summary: &'a str,
    pub(crate) assets_summary: &'a str,
    pub(crate) network_summary: &'a str,
    pub(crate) preflight_summary: &'a str,
    pub(crate) guard_enabled: bool,
    pub(crate) countdown_secs: u64,
}

pub(crate) fn write_console(msg: &str) {
    liferaft_core::sys::write_lossy(&mut std::io::stdout().lock(), msg);
    mirror_to_serial(msg.as_bytes());
    if !liferaft_core::sys::stdout_targets_device("/dev/tty0") {
        if let Ok(mut tty0) = std::fs::OpenOptions::new().write(true).open("/dev/tty0") {
            let _ = tty0.write_all(msg.as_bytes());
            let _ = tty0.flush();
        }
    }
}

pub(crate) fn format_gib_mib(bytes: u64) -> String {
    let mib = bytes / (1024 * 1024);
    if mib >= 1024 {
        format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else {
        format!("{mib} MiB")
    }
}

pub(crate) fn render_usb_installer_screen(info: &UsbInstallerScreenInfo<'_>) -> String {
    let mode_line = if info.guard_enabled {
        format!(
            "GUARDED — Press ENTER to ERASE {} and install liferaft",
            info.target_disk
        )
    } else {
        format!(
            "AUTO-FLASH — Erasing {} in {}s (unattended)",
            info.target_disk, info.countdown_secs
        )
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
            "  Network : {network_summary}\n",
            "  PreFlgt : {preflight_summary}\n",
            "  Mode    : {mode_line}\n",
            "############################################################\n",
        ),
        version = info.version,
        arch = info.arch,
        profile = info.profile,
        source_esp = info.source_esp,
        source_label = info.source_label,
        target_disk = info.target_disk,
        target_transport = info.target_transport,
        target_size = format_gib_mib(info.target_size_bytes),
        esp_size_mib = info.esp_size_mib,
        existing_summary = info.existing_summary,
        assets_summary = info.assets_summary,
        network_summary = info.network_summary,
        preflight_summary = info.preflight_summary,
        mode_line = mode_line,
    )
}

pub(crate) fn render_hardware_discovery_summary(
    inv: &liferaft_core::preflight::HardwareInventory,
    preflight: Option<&liferaft_core::preflight::PreflightReport>,
) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "------------------------------------------------------------"
    );
    let _ = writeln!(
        out,
        "  HARDWARE & PLATFORM INVENTORY  (GET /v1/diagnostics/hardware)"
    );
    let _ = writeln!(
        out,
        "------------------------------------------------------------"
    );
    let platform = match (
        inv.firmware.dmi_vendor.as_deref(),
        inv.firmware.dmi_product_name.as_deref(),
    ) {
        (Some(v), Some(p)) => format!("{v} {p}"),
        (None, Some(p)) => p.to_string(),
        (Some(v), None) => v.to_string(),
        (None, None) => "unknown".to_string(),
    };
    let _ = writeln!(
        out,
        "  Platform: {platform} (bios={}, kernel={})",
        inv.firmware
            .dmi_bios_version
            .as_deref()
            .unwrap_or("unknown"),
        inv.kernel_release
    );
    let _ = writeln!(
        out,
        "  CPU/RAM : {} cores ({})  |  RAM={} (avail={})",
        inv.cpu.logical_cores,
        inv.cpu.model.as_deref().unwrap_or(inv.arch.as_str()),
        format_gib_mib(inv.memory.total_bytes),
        format_gib_mib(inv.memory.available_bytes),
    );
    let fw_table = match (inv.firmware.acpi_present, inv.firmware.devicetree_present) {
        (true, true) => "ACPI+DT",
        (true, false) => "ACPI",
        (false, true) => "DeviceTree",
        (false, false) => "none",
    };
    let _ = writeln!(
        out,
        "  Firmware: uefi={} table={fw_table} secure_boot={} efivars={}",
        inv.firmware.uefi,
        inv.firmware.secure_boot.as_str(),
        inv.firmware.efivars_present,
    );
    let _ = writeln!(
        out,
        "  Kexec   : kexec={} crashkernel_cap={} iommu_groups={} pci_devs={}",
        inv.kexec.kexec_supported,
        inv.kexec.crashkernel_supported,
        inv.iommu.group_count,
        inv.pci_devices.len(),
    );

    if inv.network_interfaces.is_empty() {
        let _ = writeln!(out, "  NICs    : none detected");
    } else {
        let _ = writeln!(out, "  NICs    :");
        for n in &inv.network_interfaces {
            let speed = n
                .speed_mbps
                .map(|s| format!("{s}Mb/s"))
                .unwrap_or_else(|| "-".to_string());
            let _ = writeln!(
                out,
                "    - {} ({}, drv={}, mac={}, carrier={}, speed={}, ip={})",
                n.name,
                n.kind,
                n.driver.as_deref().unwrap_or("none"),
                n.mac.as_deref().unwrap_or("unknown"),
                n.carrier,
                speed,
                n.ipv4.as_deref().unwrap_or("none"),
            );
        }
    }

    let pci_highlights: Vec<_> = inv
        .pci_devices
        .iter()
        .filter(|d| matches!(d.class_name.as_str(), "network" | "display" | "nvme"))
        .collect();
    if !pci_highlights.is_empty() {
        let _ = writeln!(out, "  PCI     :");
        for d in pci_highlights {
            let drv = d.driver.as_deref().unwrap_or("UNBOUND!");
            let _ = writeln!(
                out,
                "    - {} [{}] {}:{} drv={drv}",
                d.address, d.class_name, d.vendor_id, d.device_id
            );
        }
    }

    if !inv.storage_disks.is_empty() {
        let _ = writeln!(out, "  Disks   :");
        for d in &inv.storage_disks {
            let boot_tag = if d.is_boot_media { " [BOOT]" } else { "" };
            let labels = if d.gpt_labels.is_empty() {
                "none".to_string()
            } else {
                d.gpt_labels.join(",")
            };
            let _ = writeln!(
                out,
                "    - {} ({}, {}, parts={}, labels={}){boot_tag}",
                d.path,
                d.transport,
                format_gib_mib(d.size_bytes),
                d.partition_count,
                labels,
            );
        }
    }

    if let Some(report) = preflight {
        let _ = writeln!(
            out,
            "  Checks  : mode={} passed={} network_ready={}",
            report.mode.as_str(),
            report.passed,
            report.network_ready
        );
        for c in &report.checks {
            let _ = writeln!(out, "    [{}] {}: {}", c.status.as_str(), c.id, c.summary);
        }
    }
    let _ = writeln!(
        out,
        "------------------------------------------------------------"
    );
    out
}

pub(crate) fn render_console_banner(s: &AgentStatus, disks_summary: &str) -> String {
    let header = match s.boot_mode.as_str() {
        "crash" => "  LIFERAFT CRASH RECOVERY  [DIAGNOSTICS ACTIVE]",
        "usb-discovery" => "  LIFERAFT HARDWARE DISCOVERY  [NON-DESTRUCTIVE — READ-ONLY]",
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

pub(crate) fn summarize_disks_fast() -> String {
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

pub(crate) fn print_console_banner(status: &Arc<Mutex<AgentStatus>>) {
    let s = crate::state::lock_or_recover(status).clone();
    let disks_summary = summarize_disks_fast();
    let banner = render_console_banner(&s, &disks_summary);
    write_console(&banner);
}
