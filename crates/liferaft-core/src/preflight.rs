use crate::bootstrap::{select_install_target_disk, DEFAULT_ESP_SIZE_MIB};
use crate::esp::BootMediaStatus;
use crate::storage::{DiskInfo, StorageState};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

const SECURE_BOOT_EFIVAR: &str = "SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c";
const SETUP_MODE_EFIVAR: &str = "SetupMode-8be4df61-93ca-11d2-aa0d-00e098032b8c";

/// USB bootstrap operational mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsbBootMode {
    /// Default: run pre-flight gate, then enter destructive USB-to-NVMe installer.
    #[default]
    Install,
    /// Non-destructive hardware & capability discovery OS; never touches internal disks.
    Discover,
}

impl UsbBootMode {
    pub fn as_str(self) -> &'static str {
        match self {
            UsbBootMode::Install => "install",
            UsbBootMode::Discover => "discover",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "install" | "flash" | "autoflash" => Some(UsbBootMode::Install),
            "discover" | "discovery" | "inventory" | "inspect" => Some(UsbBootMode::Discover),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SecureBootState {
    Enabled,
    Disabled,
    SetupMode,
    #[default]
    Unknown,
}

impl SecureBootState {
    pub fn as_str(self) -> &'static str {
        match self {
            SecureBootState::Enabled => "enabled",
            SecureBootState::Disabled => "disabled",
            SecureBootState::SetupMode => "setup-mode",
            SecureBootState::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CpuInventory {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub logical_cores: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub online_cpus: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryInventory {
    pub total_bytes: u64,
    pub available_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FirmwareInventory {
    pub uefi: bool,
    pub efivars_present: bool,
    pub secure_boot: SecureBootState,
    pub acpi_present: bool,
    pub devicetree_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dmi_vendor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dmi_product_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dmi_product_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dmi_bios_version: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KexecCapability {
    pub kexec_supported: bool,
    pub crashkernel_supported: bool,
    pub crashkernel_reserved_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cmdline_crashkernel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x86_no5lvl: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IommuInventory {
    pub enabled: bool,
    pub group_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetIfaceInventory {
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pci_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operstate: Option<String>,
    pub carrier: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed_mbps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipv4: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PciDeviceInventory {
    pub address: String,
    pub domain: u32,
    pub vendor_id: String,
    pub device_id: String,
    pub class_code: String,
    pub class_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iommu_group: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskInventorySummary {
    pub path: String,
    pub transport: String,
    pub size_bytes: u64,
    pub removable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub partition_count: usize,
    pub gpt_labels: Vec<String>,
    pub is_boot_media: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HardwareInventory {
    pub arch: String,
    pub kernel_release: String,
    pub cpu: CpuInventory,
    pub memory: MemoryInventory,
    pub firmware: FirmwareInventory,
    pub kexec: KexecCapability,
    pub iommu: IommuInventory,
    pub network_interfaces: Vec<NetIfaceInventory>,
    pub pci_devices: Vec<PciDeviceInventory>,
    pub storage_disks: Vec<DiskInventorySummary>,
}

/// Live network state passed into pre-flight evaluation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveNetworkSummary {
    pub iface: Option<String>,
    pub mac: Option<String>,
    pub ipv4: Option<String>,
    pub mode: String,
    pub wifi_ssid: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightConfig {
    pub mode: UsbBootMode,
    pub require_network: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_url: Option<String>,
    pub esp_size_mib: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_disk_override: Option<String>,
}

impl Default for PreflightConfig {
    fn default() -> Self {
        Self {
            mode: UsbBootMode::Install,
            require_network: true,
            probe_url: None,
            esp_size_mib: DEFAULT_ESP_SIZE_MIB,
            target_disk_override: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckSeverity {
    Required,
    Advisory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
    Skipped,
}

impl CheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CheckStatus::Pass => "PASS",
            CheckStatus::Warn => "WARN",
            CheckStatus::Fail => "FAIL",
            CheckStatus::Skipped => "SKIP",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightCheck {
    pub id: String,
    pub severity: CheckSeverity,
    pub status: CheckStatus,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Compact summary embedded in `GET /v1/status` for quick visibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightSummary {
    pub mode: UsbBootMode,
    pub passed: bool,
    pub gate_enforced: bool,
    pub network_ready: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_disk: Option<String>,
    pub required_passed: usize,
    pub required_total: usize,
    pub warnings: usize,
    pub failure_reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightReport {
    pub mode: UsbBootMode,
    pub passed: bool,
    pub gate_enforced: bool,
    pub network_ready: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_disk: Option<String>,
    pub failure_reasons: Vec<String>,
    pub checks: Vec<PreflightCheck>,
}

impl PreflightReport {
    pub fn summary(&self) -> PreflightSummary {
        let required_total = self
            .checks
            .iter()
            .filter(|c| c.severity == CheckSeverity::Required && c.status != CheckStatus::Skipped)
            .count();
        let required_passed = self
            .checks
            .iter()
            .filter(|c| c.severity == CheckSeverity::Required && c.status == CheckStatus::Pass)
            .count();
        let warnings = self
            .checks
            .iter()
            .filter(|c| c.status == CheckStatus::Warn)
            .count();
        PreflightSummary {
            mode: self.mode,
            passed: self.passed,
            gate_enforced: self.gate_enforced,
            network_ready: self.network_ready,
            target_disk: self.target_disk.clone(),
            required_passed,
            required_total,
            warnings,
            failure_reasons: self.failure_reasons.clone(),
        }
    }
}

fn read_trimmed(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim().trim_end_matches('\0').trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn symlink_basename(path: &Path) -> Option<String> {
    std::fs::read_link(path).ok().and_then(|target| {
        target
            .file_name()
            .and_then(|n| n.to_str())
            .map(String::from)
    })
}

fn parse_efivar_u8_flag(path: &Path) -> Option<u8> {
    let bytes = std::fs::read(path).ok()?;
    // efivarfs stores 4-byte attributes header followed by payload bytes.
    if bytes.len() >= 5 {
        Some(bytes[4])
    } else {
        None
    }
}

fn detect_secure_boot(efivars_dir: &Path) -> SecureBootState {
    if !efivars_dir.exists() {
        return SecureBootState::Unknown;
    }
    let sb = parse_efivar_u8_flag(&efivars_dir.join(SECURE_BOOT_EFIVAR));
    let setup = parse_efivar_u8_flag(&efivars_dir.join(SETUP_MODE_EFIVAR));
    match (sb, setup) {
        (Some(1), _) => SecureBootState::Enabled,
        (Some(0), Some(1)) => SecureBootState::SetupMode,
        (Some(0), _) => SecureBootState::Disabled,
        _ => SecureBootState::Unknown,
    }
}

fn parse_cpuinfo(raw: &str) -> (Option<String>, usize) {
    let mut model_name: Option<String> = None;
    let mut fallback_model: Option<String> = None;
    let mut processor_count: usize = 0;

    for line in raw.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if key.eq_ignore_ascii_case("processor") {
            processor_count += 1;
        } else if model_name.is_none() && key.eq_ignore_ascii_case("model name") && !val.is_empty()
        {
            model_name = Some(val.to_string());
        } else if fallback_model.is_none()
            && (key == "Model" || key == "Hardware")
            && !val.is_empty()
        {
            // Match exact-case ARM/DT "Model" or "Hardware" so x86_64 numeric
            // "model : 6" stepping lines are never mistaken for the CPU name.
            fallback_model = Some(val.to_string());
        }
    }
    (model_name.or(fallback_model), processor_count)
}

fn parse_meminfo_bytes(raw: &str) -> MemoryInventory {
    let mut total_kib: u64 = 0;
    let mut avail_kib: u64 = 0;
    for line in raw.lines() {
        let Some((k, rest)) = line.split_once(':') else {
            continue;
        };
        let val_kib = rest
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        match k.trim() {
            "MemTotal" => total_kib = val_kib,
            "MemAvailable" => avail_kib = val_kib,
            _ => {}
        }
    }
    MemoryInventory {
        total_bytes: total_kib.saturating_mul(1024),
        available_bytes: avail_kib.saturating_mul(1024),
    }
}

/// Classify a 24-bit PCI class code (`0xCCSSPP`) into a human-friendly category.
pub fn classify_pci_class(class_hex: &str) -> &'static str {
    let clean = class_hex
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X");
    let Ok(val) = u32::from_str_radix(clean, 16) else {
        return "other";
    };
    let base_class = (val >> 16) & 0xff;
    let sub_class = (val >> 8) & 0xff;
    match (base_class, sub_class) {
        (0x01, 0x08) => "nvme",
        (0x01, _) => "storage",
        (0x02, _) => "network",
        (0x03, _) => "display",
        (0x06, _) => "bridge",
        (0x0c, 0x03) => "usb",
        _ => "other",
    }
}

fn strip_hex_prefix(raw: &str) -> String {
    raw.trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X")
        .to_ascii_lowercase()
}

fn parse_pci_domain(address: &str) -> u32 {
    address
        .split(':')
        .next()
        .and_then(|d| u32::from_str_radix(d, 16).ok())
        .unwrap_or(0)
}

fn collect_pci_devices(sys_root: &Path) -> Vec<PciDeviceInventory> {
    let pci_dir = sys_root.join("bus/pci/devices");
    let Ok(entries) = std::fs::read_dir(&pci_dir) else {
        return Vec::new();
    };
    let mut addrs: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    addrs.sort();

    let mut out = Vec::new();
    for address in addrs {
        let dev = pci_dir.join(&address);
        let Some(vendor_raw) = read_trimmed(&dev.join("vendor")) else {
            continue;
        };
        let Some(device_raw) = read_trimmed(&dev.join("device")) else {
            continue;
        };
        let class_raw = read_trimmed(&dev.join("class")).unwrap_or_else(|| "0x000000".to_string());
        let driver = symlink_basename(&dev.join("driver"));
        let iommu_group = symlink_basename(&dev.join("iommu_group")).and_then(|g| g.parse().ok());
        out.push(PciDeviceInventory {
            domain: parse_pci_domain(&address),
            address,
            vendor_id: strip_hex_prefix(&vendor_raw),
            device_id: strip_hex_prefix(&device_raw),
            class_name: classify_pci_class(&class_raw).to_string(),
            class_code: strip_hex_prefix(&class_raw),
            driver,
            iommu_group,
        });
    }
    out
}

fn collect_net_ifaces(
    sys_root: &Path,
    live_ipv4_by_iface: &HashMap<String, String>,
) -> Vec<NetIfaceInventory> {
    let net_dir = sys_root.join("class/net");
    let Ok(entries) = std::fs::read_dir(&net_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n != "lo")
        .collect();
    names.sort();

    let mut out = Vec::new();
    for name in names {
        let iface_dir = net_dir.join(&name);
        let has_device = iface_dir.join("device").exists();
        let has_wireless = iface_dir.join("wireless").exists();
        let kind = if has_wireless {
            "wireless"
        } else if has_device {
            "wired"
        } else {
            "virtual"
        }
        .to_string();

        let mac = read_trimmed(&iface_dir.join("address")).filter(|m| m != "00:00:00:00:00:00");
        let driver = symlink_basename(&iface_dir.join("device/driver"));
        let pci_address = symlink_basename(&iface_dir.join("device"))
            .filter(|a| a.contains(':') && a.contains('.'));
        let operstate = read_trimmed(&iface_dir.join("operstate"));
        let carrier = read_trimmed(&iface_dir.join("carrier")).as_deref() == Some("1")
            || operstate.as_deref() == Some("up");
        let speed_mbps = read_trimmed(&iface_dir.join("speed"))
            .and_then(|s| s.parse::<i64>().ok())
            .filter(|&v| v > 0)
            .and_then(|v| u32::try_from(v).ok());
        let ipv4 = live_ipv4_by_iface.get(&name).cloned();

        out.push(NetIfaceInventory {
            name,
            kind,
            mac,
            driver,
            pci_address,
            operstate,
            carrier,
            speed_mbps,
            ipv4,
        });
    }
    out
}

fn summarize_storage_disks(
    sys_root: &Path,
    storage_state: Option<&StorageState>,
    boot_media: &BootMediaStatus,
) -> Vec<DiskInventorySummary> {
    let boot_disk = boot_media
        .proven_esp()
        .map(|e| e.disk_path.to_string_lossy().into_owned());
    let Some(state) = storage_state else {
        return Vec::new();
    };
    state
        .disks
        .iter()
        .map(|d: &DiskInfo| {
            let short = d.path.trim_start_matches("/dev/");
            let model = read_trimmed(&sys_root.join(format!("block/{short}/device/model")));
            let gpt_labels = d
                .partitions
                .iter()
                .filter_map(|p| {
                    if p.name.is_empty() {
                        None
                    } else {
                        Some(p.name.clone())
                    }
                })
                .collect();
            DiskInventorySummary {
                path: d.path.clone(),
                transport: d.transport.as_str().to_string(),
                size_bytes: d.size_bytes,
                removable: d.removable,
                model,
                partition_count: d.partitions.len(),
                gpt_labels,
                is_boot_media: boot_disk.as_deref() == Some(d.path.as_str()),
            }
        })
        .collect()
}

/// Collect a passive, read-only hardware inventory from custom `sys_root` and
/// `proc_root` directories (enables deterministic unit testing without Linux sysfs).
pub fn collect_hardware_inventory_from(
    sys_root: &Path,
    proc_root: &Path,
    arch: &str,
    storage_state: Option<&StorageState>,
    boot_media: &BootMediaStatus,
    live_ipv4_by_iface: &HashMap<String, String>,
) -> HardwareInventory {
    let kernel_release = read_trimmed(&proc_root.join("sys/kernel/osrelease"))
        .unwrap_or_else(|| "unknown".to_string());

    let cpuinfo_raw = std::fs::read_to_string(proc_root.join("cpuinfo")).unwrap_or_default();
    let (model, logical_cores) = parse_cpuinfo(&cpuinfo_raw);
    let online_cpus = read_trimmed(&sys_root.join("devices/system/cpu/online"));

    let meminfo_raw = std::fs::read_to_string(proc_root.join("meminfo")).unwrap_or_default();
    let memory = parse_meminfo_bytes(&meminfo_raw);

    let efi_dir = sys_root.join("firmware/efi");
    let efivars_dir = efi_dir.join("efivars");
    let dmi_dir = sys_root.join("class/dmi/id");
    let firmware = FirmwareInventory {
        uefi: efi_dir.exists(),
        efivars_present: efivars_dir.exists(),
        secure_boot: detect_secure_boot(&efivars_dir),
        acpi_present: sys_root.join("firmware/acpi").exists(),
        devicetree_present: sys_root.join("firmware/devicetree/base").exists(),
        dmi_vendor: read_trimmed(&dmi_dir.join("sys_vendor")),
        dmi_product_name: read_trimmed(&dmi_dir.join("product_name")),
        dmi_product_version: read_trimmed(&dmi_dir.join("product_version")),
        dmi_bios_version: read_trimmed(&dmi_dir.join("bios_version")),
    };

    let cmdline_raw = std::fs::read_to_string(proc_root.join("cmdline")).unwrap_or_default();
    let cmdline_crashkernel = cmdline_raw
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("crashkernel=").map(String::from));
    let x86_no5lvl = if arch == "x86_64" {
        Some(cmdline_raw.split_whitespace().any(|tok| tok == "no5lvl"))
    } else {
        None
    };
    let crashkernel_reserved_bytes = read_trimmed(&sys_root.join("kernel/kexec_crash_size"))
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let kexec = KexecCapability {
        kexec_supported: sys_root.join("kernel/kexec_loaded").exists(),
        crashkernel_supported: sys_root.join("kernel/kexec_crash_loaded").exists(),
        crashkernel_reserved_bytes,
        cmdline_crashkernel,
        x86_no5lvl,
    };

    let iommu_dir = sys_root.join("kernel/iommu_groups");
    let group_count = std::fs::read_dir(&iommu_dir)
        .map(|rd| rd.flatten().count())
        .unwrap_or(0);
    let iommu = IommuInventory {
        enabled: group_count > 0,
        group_count,
    };

    let pci_devices = collect_pci_devices(sys_root);
    let network_interfaces = collect_net_ifaces(sys_root, live_ipv4_by_iface);
    let storage_disks = summarize_storage_disks(sys_root, storage_state, boot_media);

    HardwareInventory {
        arch: arch.to_string(),
        kernel_release,
        cpu: CpuInventory {
            model,
            logical_cores,
            online_cpus,
        },
        memory,
        firmware,
        kexec,
        iommu,
        network_interfaces,
        pci_devices,
        storage_disks,
    }
}

/// Collect a passive, read-only hardware inventory from the live Linux host.
pub fn collect_hardware_inventory(
    storage_state: Option<&StorageState>,
    boot_media: &BootMediaStatus,
    live_ipv4_by_iface: &HashMap<String, String>,
) -> HardwareInventory {
    collect_hardware_inventory_from(
        Path::new("/sys"),
        Path::new("/proc"),
        std::env::consts::ARCH,
        storage_state,
        boot_media,
        live_ipv4_by_iface,
    )
}

/// Parse an `http://` or `https://` URL into `(scheme, host, port, path)`.
fn parse_probe_url(url: &str) -> Result<(&str, String, u16, String), String> {
    let (scheme, rest, default_port) = if let Some(r) = url.strip_prefix("http://") {
        ("http", r, 80u16)
    } else if let Some(r) = url.strip_prefix("https://") {
        ("https", r, 443u16)
    } else {
        return Err(format!(
            "unsupported probe URL scheme (expected http:// or https://): {url}"
        ));
    };

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err(format!("missing host in probe URL: {url}"));
    }

    let (host, port) = if authority.starts_with('[') {
        let Some(end) = authority.find(']') else {
            return Err(format!("invalid IPv6 host in probe URL: {url}"));
        };
        let host_part = &authority[1..end];
        let port_part = &authority[end + 1..];
        let port = if let Some(p) = port_part.strip_prefix(':') {
            p.parse::<u16>()
                .map_err(|_| format!("invalid port in probe URL: {url}"))?
        } else if port_part.is_empty() {
            default_port
        } else {
            return Err(format!("invalid authority in probe URL: {url}"));
        };
        (host_part.to_string(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| format!("invalid port in probe URL: {url}"))?;
        (h.to_string(), port)
    } else {
        (authority.to_string(), default_port)
    };

    if host.is_empty() {
        return Err(format!("empty host in probe URL: {url}"));
    }
    Ok((scheme, host, port, path.to_string()))
}

/// Probe reachability of an `http://` or `https://` endpoint within `timeout`.
///
/// Any valid HTTP status response (including `403`/`404`, e.g. Tinkerbell Smee
/// `allowPXE=false`) proves L3/L4/L7 connectivity. For `https://`, a successful
/// TCP connect proves L3/L4 reachability without requiring CA trust on the USB.
pub fn probe_url_reachability(url: &str, timeout: Duration) -> Result<String, String> {
    let (scheme, host, port, path) = parse_probe_url(url)?;
    let addrs: Vec<_> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("DNS/address resolution failed for {host}:{port}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("no socket addresses resolved for {host}:{port}"));
    }

    let mut last_err = String::new();
    let mut connected: Option<TcpStream> = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(e) => {
                last_err = format!("{addr}: {e}");
            }
        }
    }
    let Some(mut stream) = connected else {
        return Err(format!("TCP connect to {host}:{port} failed ({last_err})"));
    };

    if scheme == "https" {
        return Ok(format!("tcp-connected {host}:{port}"));
    }

    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!("HEAD {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("HTTP probe write to {host}:{port} failed: {e}"))?;

    let mut buf = [0u8; 256];
    let n = stream
        .read(&mut buf)
        .map_err(|e| format!("HTTP probe read from {host}:{port} failed: {e}"))?;
    let first_line = String::from_utf8_lossy(&buf[..n])
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if first_line.starts_with("HTTP/") {
        Ok(first_line)
    } else {
        Err(format!(
            "non-HTTP response from {host}:{port} ({first_line:?})"
        ))
    }
}

/// Evaluate all required and advisory USB pre-flight checks against collected
/// hardware inventory, storage state, boot media identity, and network status.
pub fn evaluate_preflight(
    cfg: &PreflightConfig,
    inventory: &HardwareInventory,
    storage_state: Option<&StorageState>,
    boot_media: &BootMediaStatus,
    live_net: &LiveNetworkSummary,
    probe_result: Option<Result<String, String>>,
) -> PreflightReport {
    let mut checks = Vec::new();
    let mut resolved_target_disk: Option<String> = None;

    // 1. Proven USB/MMC bootstrap media
    match boot_media {
        BootMediaStatus::Proven { esp } if esp.is_usb_bootstrap => {
            checks.push(PreflightCheck {
                id: "boot_media".to_string(),
                severity: CheckSeverity::Required,
                status: CheckStatus::Pass,
                summary: format!(
                    "proven bootstrap media {} ({})",
                    esp.part_path.display(),
                    esp.transport.as_str()
                ),
                detail: None,
            });
        }
        BootMediaStatus::Proven { esp } => {
            checks.push(PreflightCheck {
                id: "boot_media".to_string(),
                severity: CheckSeverity::Required,
                status: CheckStatus::Fail,
                summary: format!(
                    "booted ESP {} on {} is not USB/MMC bootstrap media",
                    esp.part_path.display(),
                    esp.disk_path.display()
                ),
                detail: None,
            });
        }
        other => {
            checks.push(PreflightCheck {
                id: "boot_media".to_string(),
                severity: CheckSeverity::Required,
                status: CheckStatus::Fail,
                summary: other
                    .mutation_refusal_reason()
                    .unwrap_or_else(|| "boot media identity is not proven".to_string()),
                detail: None,
            });
        }
    }

    // 2. Unambiguous, adequately sized internal target disk
    let min_disk_bytes = cfg.esp_size_mib.saturating_add(4) * 1024 * 1024;
    match storage_state {
        Some(state) => {
            match select_install_target_disk(state, boot_media, cfg.target_disk_override.as_deref())
            {
                Ok(disk) => {
                    resolved_target_disk = Some(disk.path.clone());
                    if disk.size_bytes >= min_disk_bytes {
                        checks.push(PreflightCheck {
                            id: "target_disk".to_string(),
                            severity: CheckSeverity::Required,
                            status: CheckStatus::Pass,
                            summary: format!(
                                "{} ({}, {} MiB) ready for {} MiB ESP",
                                disk.path,
                                disk.transport.as_str(),
                                disk.size_bytes / (1024 * 1024),
                                cfg.esp_size_mib
                            ),
                            detail: None,
                        });
                    } else {
                        checks.push(PreflightCheck {
                            id: "target_disk".to_string(),
                            severity: CheckSeverity::Required,
                            status: CheckStatus::Fail,
                            summary: format!(
                                "target disk {} is too small ({} MiB < {} MiB required)",
                                disk.path,
                                disk.size_bytes / (1024 * 1024),
                                cfg.esp_size_mib.saturating_add(4)
                            ),
                            detail: None,
                        });
                    }
                }
                Err(e) => {
                    checks.push(PreflightCheck {
                        id: "target_disk".to_string(),
                        severity: CheckSeverity::Required,
                        status: CheckStatus::Fail,
                        summary: e.to_string(),
                        detail: None,
                    });
                }
            }
        }
        None => {
            checks.push(PreflightCheck {
                id: "target_disk".to_string(),
                severity: CheckSeverity::Required,
                status: CheckStatus::Fail,
                summary: "storage inspection unavailable".to_string(),
                detail: None,
            });
        }
    }

    // 3. UEFI firmware readiness
    if inventory.firmware.uefi {
        let table = match (
            inventory.firmware.acpi_present,
            inventory.firmware.devicetree_present,
        ) {
            (true, true) => "ACPI+DT",
            (true, false) => "ACPI",
            (false, true) => "DeviceTree",
            (false, false) => "unknown",
        };
        checks.push(PreflightCheck {
            id: "uefi_firmware".to_string(),
            severity: CheckSeverity::Required,
            status: CheckStatus::Pass,
            summary: format!(
                "UEFI active ({table}, efivars={})",
                inventory.firmware.efivars_present
            ),
            detail: None,
        });
    } else {
        checks.push(PreflightCheck {
            id: "uefi_firmware".to_string(),
            severity: CheckSeverity::Required,
            status: CheckStatus::Fail,
            summary: "/sys/firmware/efi not present (legacy BIOS unsupported)".to_string(),
            detail: None,
        });
    }

    // 4. kexec capability
    if inventory.kexec.kexec_supported {
        checks.push(PreflightCheck {
            id: "kexec_readiness".to_string(),
            severity: CheckSeverity::Required,
            status: CheckStatus::Pass,
            summary: format!(
                "kexec supported (crashkernel_cap={})",
                inventory.kexec.crashkernel_supported
            ),
            detail: None,
        });
    } else {
        checks.push(PreflightCheck {
            id: "kexec_readiness".to_string(),
            severity: CheckSeverity::Required,
            status: CheckStatus::Fail,
            summary: "/sys/kernel/kexec_loaded absent (kernel lacks kexec support)".to_string(),
            detail: None,
        });
    }

    // 5 & 6. Network link + IPv4 connectivity
    let has_ipv4 = live_net
        .ipv4
        .as_deref()
        .is_some_and(|ip| !ip.trim().is_empty());
    let has_carrier = inventory.network_interfaces.iter().any(|n| n.carrier);
    let any_iface_up = has_carrier || live_net.iface.is_some();

    if cfg.require_network {
        if any_iface_up {
            checks.push(PreflightCheck {
                id: "network_link".to_string(),
                severity: CheckSeverity::Required,
                status: CheckStatus::Pass,
                summary: format!(
                    "link up on {} (mode={})",
                    live_net.iface.as_deref().unwrap_or("detected-nic"),
                    live_net.mode
                ),
                detail: live_net.mac.clone(),
            });
        } else {
            checks.push(PreflightCheck {
                id: "network_link".to_string(),
                severity: CheckSeverity::Required,
                status: CheckStatus::Fail,
                summary: format!(
                    "no carrier/association on any network interface ({} interfaces present)",
                    inventory.network_interfaces.len()
                ),
                detail: Some(
                    "connect Ethernet, verify NIC driver/firmware, or configure Wi-Fi; override with LIFERAFT_USB_PREFLIGHT_NET=0 only if intentional".to_string(),
                ),
            });
        }

        if has_ipv4 {
            checks.push(PreflightCheck {
                id: "network_ipv4".to_string(),
                severity: CheckSeverity::Required,
                status: CheckStatus::Pass,
                summary: format!(
                    "IPv4 {} on {} ({})",
                    live_net.ipv4.as_deref().unwrap_or(""),
                    live_net.iface.as_deref().unwrap_or("unknown"),
                    live_net.mode
                ),
                detail: live_net
                    .wifi_ssid
                    .as_ref()
                    .map(|s| format!("wifi_ssid={s}")),
            });
        } else {
            checks.push(PreflightCheck {
                id: "network_ipv4".to_string(),
                severity: CheckSeverity::Required,
                status: CheckStatus::Fail,
                summary: format!(
                    "no IPv4 address obtained via DHCP/static (mode={})",
                    live_net.mode
                ),
                detail: Some(
                    "refusing destructive flash without verified network reachability; set LIFERAFT_USB_PREFLIGHT_NET=0 to override".to_string(),
                ),
            });
        }
    } else {
        checks.push(PreflightCheck {
            id: "network_link".to_string(),
            severity: CheckSeverity::Required,
            status: CheckStatus::Skipped,
            summary: "network pre-flight gate disabled (LIFERAFT_USB_PREFLIGHT_NET=0)".to_string(),
            detail: None,
        });
        checks.push(PreflightCheck {
            id: "network_ipv4".to_string(),
            severity: CheckSeverity::Required,
            status: CheckStatus::Skipped,
            summary: "IPv4 pre-flight gate disabled (LIFERAFT_USB_PREFLIGHT_NET=0)".to_string(),
            detail: None,
        });
    }

    // 7. Optional HTTP(S) reachability probe
    if let Some(ref probe_url) = cfg.probe_url {
        if !cfg.require_network {
            checks.push(PreflightCheck {
                id: "network_reachability".to_string(),
                severity: CheckSeverity::Required,
                status: CheckStatus::Skipped,
                summary: format!("probe to {probe_url} skipped (network gate disabled)"),
                detail: None,
            });
        } else {
            match probe_result {
                Some(Ok(resp)) => checks.push(PreflightCheck {
                    id: "network_reachability".to_string(),
                    severity: CheckSeverity::Required,
                    status: CheckStatus::Pass,
                    summary: format!("reachable {probe_url} ({resp})"),
                    detail: None,
                }),
                Some(Err(err)) => checks.push(PreflightCheck {
                    id: "network_reachability".to_string(),
                    severity: CheckSeverity::Required,
                    status: CheckStatus::Fail,
                    summary: format!("probe to {probe_url} failed: {err}"),
                    detail: None,
                }),
                None => checks.push(PreflightCheck {
                    id: "network_reachability".to_string(),
                    severity: CheckSeverity::Required,
                    status: CheckStatus::Fail,
                    summary: format!("probe to {probe_url} not executed (network not ready)"),
                    detail: None,
                }),
            }
        }
    }

    // Advisory 8. Unbound PCI Network Controllers (catches missing drivers like RTL8127 / mlx5_core)
    let unbound_nics: Vec<String> = inventory
        .pci_devices
        .iter()
        .filter(|d| d.class_name == "network" && d.driver.is_none())
        .map(|d| format!("{} ({}:{})", d.address, d.vendor_id, d.device_id))
        .collect();
    if unbound_nics.is_empty() {
        let nic_pci_count = inventory
            .pci_devices
            .iter()
            .filter(|d| d.class_name == "network")
            .count();
        checks.push(PreflightCheck {
            id: "pci_unbound_nics".to_string(),
            severity: CheckSeverity::Advisory,
            status: CheckStatus::Pass,
            summary: format!("all {nic_pci_count} PCI network controller(s) have a bound driver"),
            detail: None,
        });
    } else {
        checks.push(PreflightCheck {
            id: "pci_unbound_nics".to_string(),
            severity: CheckSeverity::Advisory,
            status: CheckStatus::Warn,
            summary: format!(
                "{} PCI network controller(s) have NO bound driver: {}",
                unbound_nics.len(),
                unbound_nics.join(", ")
            ),
            detail: Some(
                "kernel/initramfs may be missing the driver or firmware for this NIC".to_string(),
            ),
        });
    }

    // Advisory 9. Secure Boot state
    match inventory.firmware.secure_boot {
        SecureBootState::Disabled | SecureBootState::SetupMode => {
            checks.push(PreflightCheck {
                id: "secure_boot".to_string(),
                severity: CheckSeverity::Advisory,
                status: CheckStatus::Pass,
                summary: format!("Secure Boot {}", inventory.firmware.secure_boot.as_str()),
                detail: None,
            });
        }
        SecureBootState::Enabled => {
            checks.push(PreflightCheck {
                id: "secure_boot".to_string(),
                severity: CheckSeverity::Advisory,
                status: CheckStatus::Warn,
                summary: "Secure Boot is ENABLED".to_string(),
                detail: Some(
                    "unsigned UKIs and unsigned kexec target kernels will be rejected unless Secure Boot is disabled or custom db/MOK keys are enrolled".to_string(),
                ),
            });
        }
        SecureBootState::Unknown => {
            checks.push(PreflightCheck {
                id: "secure_boot".to_string(),
                severity: CheckSeverity::Advisory,
                status: CheckStatus::Warn,
                summary: "Secure Boot state unknown (efivar unreadable)".to_string(),
                detail: None,
            });
        }
    }

    // Advisory 10. Crashkernel capability
    checks.push(PreflightCheck {
        id: "crashkernel_capability".to_string(),
        severity: CheckSeverity::Advisory,
        status: if inventory.kexec.crashkernel_supported {
            CheckStatus::Pass
        } else {
            CheckStatus::Warn
        },
        summary: if inventory.kexec.crashkernel_supported {
            "crash-kernel kexec -p interface available".to_string()
        } else {
            "/sys/kernel/kexec_crash_loaded absent".to_string()
        },
        detail: None,
    });

    // Advisory 11. IOMMU & GPU binding (VFIO cleanliness)
    let bound_gpus: Vec<String> = inventory
        .pci_devices
        .iter()
        .filter(|d| d.class_name == "display")
        .filter_map(|d| {
            d.driver.as_ref().and_then(|drv| {
                if matches!(drv.as_str(), "nvidia" | "nouveau" | "amdgpu") {
                    Some(format!("{}({drv})", d.address))
                } else {
                    None
                }
            })
        })
        .collect();
    let gpu_count = inventory
        .pci_devices
        .iter()
        .filter(|d| d.class_name == "display")
        .count();
    checks.push(PreflightCheck {
        id: "iommu_and_gpu".to_string(),
        severity: CheckSeverity::Advisory,
        status: if bound_gpus.is_empty() {
            CheckStatus::Pass
        } else {
            CheckStatus::Warn
        },
        summary: if bound_gpus.is_empty() {
            format!(
                "IOMMU groups={}, display/GPU PCI devices={} (clean)",
                inventory.iommu.group_count, gpu_count
            )
        } else {
            format!(
                "IOMMU groups={}, GPU driver bound on {}",
                inventory.iommu.group_count,
                bound_gpus.join(", ")
            )
        },
        detail: None,
    });

    let failure_reasons: Vec<String> = checks
        .iter()
        .filter(|c| c.severity == CheckSeverity::Required && c.status == CheckStatus::Fail)
        .map(|c| format!("{}: {}", c.id, c.summary))
        .collect();

    let passed = failure_reasons.is_empty();
    let network_ready = has_ipv4
        && checks
            .iter()
            .filter(|c| c.id == "network_reachability")
            .all(|c| c.status != CheckStatus::Fail);

    PreflightReport {
        mode: cfg.mode,
        passed,
        gate_enforced: cfg.mode == UsbBootMode::Install,
        network_ready,
        target_disk: resolved_target_disk,
        failure_reasons,
        checks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::esp::{BootedEsp, DiskTransport};
    use crate::storage::GptPartInfo;
    use std::net::TcpListener;
    use std::path::PathBuf;

    fn make_temp_root(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "liferaft-preflight-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_usb_boot_media() -> BootMediaStatus {
        BootMediaStatus::Proven {
            esp: BootedEsp {
                disk_name: "sda".to_string(),
                disk_path: PathBuf::from("/dev/sda"),
                disk_guid: "11111111-1111-1111-1111-111111111111".to_string(),
                part_path: PathBuf::from("/dev/sda1"),
                part_name: "LIFERAFT-USB".to_string(),
                part_uuid: "22222222-2222-2222-2222-222222222222".to_string(),
                sector_size: 512,
                removable: true,
                transport: DiskTransport::Usb,
                is_usb_bootstrap: true,
                matched_by: "efivar:LoaderDevicePartUUID".to_string(),
            },
        }
    }

    fn sample_storage_state(nvme_size_bytes: u64) -> StorageState {
        StorageState {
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
                    last_usable_lba: 1064926,
                    partitions: vec![GptPartInfo {
                        number: 1,
                        path: "/dev/sda1".to_string(),
                        name: "LIFERAFT-USB".to_string(),
                        type_guid: "c12a7328-f81f-11d2-ba4b-00a0c93ec93b".to_string(),
                        part_uuid: "22222222-2222-2222-2222-222222222222".to_string(),
                        start_lba: 2048,
                        end_lba: 1050623,
                        start_byte: 2048 * 512,
                        end_byte: 1050623 * 512,
                        size_bytes: 512 * 1024 * 1024,
                        is_esp: true,
                        detected_fs: Some("vfat".to_string()),
                        fs_probe_status: crate::storage::FsProbeStatus::Probed,
                    }],
                },
                DiskInfo {
                    path: "/dev/nvme0n1".to_string(),
                    name: "nvme0n1".to_string(),
                    size_bytes: nvme_size_bytes,
                    sector_size: 512,
                    removable: false,
                    transport: DiskTransport::Nvme,
                    has_gpt: true,
                    disk_guid: Some("44444444-4444-4444-4444-444444444444".to_string()),
                    gpt_header_valid: true,
                    backup_gpt_valid: true,
                    backup_at_disk_end: true,
                    gpt_errors: vec![],
                    esp_attestation: None,
                    last_usable_lba: nvme_size_bytes / 512 - 34,
                    partitions: vec![GptPartInfo {
                        number: 1,
                        path: "/dev/nvme0n1p1".to_string(),
                        name: "OLD_OS".to_string(),
                        type_guid: "0fc63daf-8483-4772-8e79-3d69d8477de4".to_string(),
                        part_uuid: "33333333-3333-3333-3333-333333333333".to_string(),
                        start_lba: 2048,
                        end_lba: 526335,
                        start_byte: 2048 * 512,
                        end_byte: 526335 * 512,
                        size_bytes: 256 * 1024 * 1024,
                        is_esp: false,
                        detected_fs: Some("ext4".to_string()),
                        fs_probe_status: crate::storage::FsProbeStatus::Probed,
                    }],
                },
            ],
            ..StorageState::default()
        }
    }

    #[test]
    fn unit_collect_hardware_inventory_from_mock_spark_sysfs() {
        let root = make_temp_root("spark");
        let sys = root.join("sys");
        let proc = root.join("proc");

        // /proc fixtures
        std::fs::create_dir_all(proc.join("sys/kernel")).unwrap();
        std::fs::write(proc.join("sys/kernel/osrelease"), "6.18.0-liferaft\n").unwrap();
        std::fs::write(
            proc.join("cpuinfo"),
            "processor\t: 0\nModel\t\t: NVIDIA GB10\nprocessor\t: 1\n",
        )
        .unwrap();
        std::fs::write(
            proc.join("meminfo"),
            "MemTotal:       134217728 kB\nMemAvailable:   120000000 kB\n",
        )
        .unwrap();
        std::fs::write(proc.join("cmdline"), "console=tty0 crashkernel=512M\n").unwrap();

        // /sys firmware + DMI + kexec + IOMMU
        let efivars = sys.join("firmware/efi/efivars");
        std::fs::create_dir_all(&efivars).unwrap();
        std::fs::write(efivars.join(SECURE_BOOT_EFIVAR), [0, 0, 0, 0, 1]).unwrap();
        std::fs::create_dir_all(sys.join("firmware/acpi")).unwrap();
        let dmi = sys.join("class/dmi/id");
        std::fs::create_dir_all(&dmi).unwrap();
        std::fs::write(dmi.join("sys_vendor"), "NVIDIA\n").unwrap();
        std::fs::write(dmi.join("product_name"), "NVIDIA_DGX_Spark\n").unwrap();
        std::fs::write(dmi.join("product_version"), "Rev A.7\n").unwrap();
        std::fs::write(dmi.join("bios_version"), "1.111.17\n").unwrap();
        std::fs::create_dir_all(sys.join("kernel/iommu_groups/0")).unwrap();
        std::fs::create_dir_all(sys.join("kernel/iommu_groups/1")).unwrap();
        std::fs::write(sys.join("kernel/kexec_loaded"), "0\n").unwrap();
        std::fs::write(sys.join("kernel/kexec_crash_loaded"), "0\n").unwrap();
        std::fs::write(sys.join("kernel/kexec_crash_size"), "536870912\n").unwrap();
        std::fs::create_dir_all(sys.join("devices/system/cpu")).unwrap();
        std::fs::write(sys.join("devices/system/cpu/online"), "0-19\n").unwrap();

        // Multi-domain PCIe: unbound RTL8127 (domain 0000) + bound ConnectX-7 (domain 0002)
        let rtl = sys.join("bus/pci/devices/0000:07:00.0");
        std::fs::create_dir_all(&rtl).unwrap();
        std::fs::write(rtl.join("vendor"), "0x10ec\n").unwrap();
        std::fs::write(rtl.join("device"), "0x8127\n").unwrap();
        std::fs::write(rtl.join("class"), "0x020000\n").unwrap();

        let cx7 = sys.join("bus/pci/devices/0002:01:00.0");
        std::fs::create_dir_all(&cx7).unwrap();
        std::fs::write(cx7.join("vendor"), "0x15b3\n").unwrap();
        std::fs::write(cx7.join("device"), "0x1021\n").unwrap();
        std::fs::write(cx7.join("class"), "0x020000\n").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/sys/bus/pci/drivers/mlx5_core", cx7.join("driver"))
                .unwrap();
            std::os::unix::fs::symlink("/sys/kernel/iommu_groups/1", cx7.join("iommu_group"))
                .unwrap();
        }

        // Network interface + NVMe model
        let eth0 = sys.join("class/net/eth0");
        std::fs::create_dir_all(eth0.join("device")).unwrap();
        std::fs::write(eth0.join("address"), "aa:bb:cc:dd:ee:ff\n").unwrap();
        std::fs::write(eth0.join("operstate"), "up\n").unwrap();
        std::fs::write(eth0.join("carrier"), "1\n").unwrap();
        std::fs::write(eth0.join("speed"), "10000\n").unwrap();
        std::fs::create_dir_all(sys.join("block/nvme0n1/device")).unwrap();
        std::fs::write(sys.join("block/nvme0n1/device/model"), "SAMSUNG MZVL2\n").unwrap();

        let storage = sample_storage_state(4_000_000_000_000);
        let boot_media = sample_usb_boot_media();
        let mut live_ips = HashMap::new();
        live_ips.insert("eth0".to_string(), "192.168.10.200".to_string());

        let inv = collect_hardware_inventory_from(
            &sys,
            &proc,
            "aarch64",
            Some(&storage),
            &boot_media,
            &live_ips,
        );

        assert_eq!(inv.arch, "aarch64");
        assert_eq!(inv.cpu.logical_cores, 2);
        assert_eq!(inv.cpu.model.as_deref(), Some("NVIDIA GB10"));
        assert_eq!(inv.memory.total_bytes, 134_217_728 * 1024);
        assert!(inv.firmware.uefi);
        assert!(inv.firmware.acpi_present);
        assert!(!inv.firmware.devicetree_present);
        assert_eq!(inv.firmware.secure_boot, SecureBootState::Enabled);
        assert_eq!(
            inv.firmware.dmi_product_name.as_deref(),
            Some("NVIDIA_DGX_Spark")
        );
        assert!(inv.kexec.kexec_supported);
        assert!(inv.kexec.crashkernel_supported);
        assert_eq!(inv.iommu.group_count, 2);
        assert_eq!(inv.pci_devices.len(), 2);
        assert_eq!(inv.pci_devices[0].domain, 0);
        assert_eq!(inv.pci_devices[0].driver, None);
        assert_eq!(inv.pci_devices[1].domain, 2);
        #[cfg(unix)]
        assert_eq!(inv.pci_devices[1].driver.as_deref(), Some("mlx5_core"));
        assert_eq!(inv.network_interfaces.len(), 1);
        assert_eq!(inv.network_interfaces[0].speed_mbps, Some(10000));
        assert_eq!(
            inv.network_interfaces[0].ipv4.as_deref(),
            Some("192.168.10.200")
        );
        assert_eq!(inv.storage_disks.len(), 2);
        assert_eq!(inv.storage_disks[1].model.as_deref(), Some("SAMSUNG MZVL2"));

        // Evaluate pre-flight: should pass required checks, warn on Secure Boot + unbound RTL8127
        let report = evaluate_preflight(
            &PreflightConfig::default(),
            &inv,
            Some(&storage),
            &boot_media,
            &LiveNetworkSummary {
                iface: Some("eth0".to_string()),
                mac: Some("aa:bb:cc:dd:ee:ff".to_string()),
                ipv4: Some("192.168.10.200".to_string()),
                mode: "dhcp".to_string(),
                wifi_ssid: None,
            },
            None,
        );
        assert!(
            report.passed,
            "report failures: {:?}",
            report.failure_reasons
        );
        assert!(report.checks.iter().any(|c| c.id == "pci_unbound_nics"
            && c.status == CheckStatus::Warn
            && c.summary.contains("10ec:8127")));
        assert!(report
            .checks
            .iter()
            .any(|c| c.id == "secure_boot" && c.status == CheckStatus::Warn));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unit_preflight_blocks_when_network_missing_and_allows_explicit_override() {
        let storage = sample_storage_state(2 * 1024 * 1024 * 1024);
        let boot_media = sample_usb_boot_media();
        let inv = HardwareInventory {
            arch: "x86_64".to_string(),
            kernel_release: "6.12.0".to_string(),
            firmware: FirmwareInventory {
                uefi: true,
                efivars_present: true,
                secure_boot: SecureBootState::Disabled,
                acpi_present: true,
                ..Default::default()
            },
            kexec: KexecCapability {
                kexec_supported: true,
                crashkernel_supported: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let no_net = LiveNetworkSummary {
            iface: None,
            mac: None,
            ipv4: None,
            mode: "unconfigured".to_string(),
            wifi_ssid: None,
        };

        // Fail-closed default
        let blocked = evaluate_preflight(
            &PreflightConfig::default(),
            &inv,
            Some(&storage),
            &boot_media,
            &no_net,
            None,
        );
        assert!(!blocked.passed);
        assert!(!blocked.network_ready);
        assert!(blocked
            .failure_reasons
            .iter()
            .any(|r| r.contains("network_ipv4")));

        // Explicit override (LIFERAFT_USB_PREFLIGHT_NET=0)
        let override_cfg = PreflightConfig {
            require_network: false,
            ..Default::default()
        };
        let allowed = evaluate_preflight(
            &override_cfg,
            &inv,
            Some(&storage),
            &boot_media,
            &no_net,
            None,
        );
        assert!(
            allowed.passed,
            "override should pass: {:?}",
            allowed.failure_reasons
        );
        assert!(allowed
            .checks
            .iter()
            .any(|c| c.id == "network_ipv4" && c.status == CheckStatus::Skipped));
    }

    #[test]
    fn unit_preflight_probe_url_reachability_passes_on_http_403_and_fails_on_closed_port() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 256];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
            }
        });

        let ok =
            probe_url_reachability(&format!("http://{addr}/auto.ipxe"), Duration::from_secs(2))
                .expect("HTTP 403 proves L7 reachability");
        assert!(ok.contains("403"));
        srv.join().unwrap();

        let bad = probe_url_reachability("ftp://example.com/file", Duration::from_secs(1));
        assert!(bad.is_err());
    }

    #[test]
    fn unit_parse_cpuinfo_prefers_x86_model_name_over_numeric_model() {
        let x86_cpuinfo = "\
processor\t: 0
vendor_id\t: AuthenticAMD
cpu family\t: 26
model\t\t: 68
model name\t: AMD Ryzen 9 9955HX 16-Core Processor
processor\t: 1
model\t\t: 68
model name\t: AMD Ryzen 9 9955HX 16-Core Processor
";
        let (model, cores) = parse_cpuinfo(x86_cpuinfo);
        assert_eq!(
            model.as_deref(),
            Some("AMD Ryzen 9 9955HX 16-Core Processor")
        );
        assert_eq!(cores, 2);

        let arm_cpuinfo = "processor\t: 0\nModel\t\t: Raspberry Pi 5 Model B Rev 1.1\n";
        let (arm_model, arm_cores) = parse_cpuinfo(arm_cpuinfo);
        assert_eq!(arm_model.as_deref(), Some("Raspberry Pi 5 Model B Rev 1.1"));
        assert_eq!(arm_cores, 1);
    }

    #[test]
    fn unit_usb_boot_mode_parsing() {
        assert_eq!(UsbBootMode::parse("install"), Some(UsbBootMode::Install));
        assert_eq!(UsbBootMode::parse("DISCOVER"), Some(UsbBootMode::Discover));
        assert_eq!(UsbBootMode::parse("inventory"), Some(UsbBootMode::Discover));
        assert_eq!(UsbBootMode::parse("unknown"), None);
    }
}
