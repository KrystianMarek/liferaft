use crate::gpt::{
    format_gpt_guid_lower, parse_gpt_auto, parse_gpt_part_name as gpt_parse_part_name,
    GPT_ESP_TYPE_GUID_RAW,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// systemd-boot EFI variable path recording the GPT PARTUUID of the booted ESP.
const LOADER_DEVICE_PART_UUID_VAR: &str =
    "/sys/firmware/efi/efivars/LoaderDevicePartUUID-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiskTransport {
    Usb,
    Nvme,
    Virtio,
    Sata,
    Mmc,
    Scsi,
    #[default]
    Unknown,
}

impl DiskTransport {
    pub fn as_str(&self) -> &'static str {
        match self {
            DiskTransport::Usb => "usb",
            DiskTransport::Nvme => "nvme",
            DiskTransport::Virtio => "virtio",
            DiskTransport::Sata => "sata",
            DiskTransport::Mmc => "mmc",
            DiskTransport::Scsi => "scsi",
            DiskTransport::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootedEsp {
    pub disk_name: String,
    pub disk_path: PathBuf,
    pub disk_guid: String,
    pub part_path: PathBuf,
    pub part_name: String,
    pub part_uuid: String,
    pub sector_size: u64,
    pub removable: bool,
    pub transport: DiskTransport,
    pub is_usb_bootstrap: bool,
    pub matched_by: String,
}

/// Result of resolving which ESP / disk booted `liferaft`.
///
/// Storage mutations fail closed unless this is `BootMediaStatus::Proven`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum BootMediaStatus {
    Proven {
        esp: BootedEsp,
    },
    Ambiguous {
        reason: String,
        candidates: Vec<BootedEsp>,
    },
    Unknown {
        reason: String,
    },
    CrashRecovery {
        reason: String,
    },
}

impl BootMediaStatus {
    pub fn proven_esp(&self) -> Option<&BootedEsp> {
        match self {
            BootMediaStatus::Proven { esp } => Some(esp),
            _ => None,
        }
    }

    pub fn is_proven(&self) -> bool {
        matches!(self, BootMediaStatus::Proven { .. })
    }

    /// Promote a proven MMC boot ESP (for example a Raspberry Pi 5 microSD
    /// bootstrap card) into bootstrap-installer mode when explicitly opted in
    /// via `LIFERAFT_MMC_BOOTSTRAP=1` or `liferaft.mmc_bootstrap=1`.
    ///
    /// Never promotes NVMe, SATA, SCSI, or Virtio internal disks.
    pub fn apply_mmc_bootstrap_opt_in(&mut self, enabled: bool) {
        if !enabled {
            return;
        }
        if let BootMediaStatus::Proven { esp } = self {
            if esp.transport == DiskTransport::Mmc {
                esp.is_usb_bootstrap = true;
            }
        }
    }

    pub fn mutation_refusal_reason(&self) -> Option<String> {
        match self {
            BootMediaStatus::Proven { .. } => None,
            BootMediaStatus::Ambiguous { reason, .. } => {
                Some(format!("boot-media identity is ambiguous: {reason}"))
            }
            BootMediaStatus::Unknown { reason } => {
                Some(format!("boot-media identity is unknown: {reason}"))
            }
            BootMediaStatus::CrashRecovery { reason } => Some(format!(
                "storage mutations refused in crash-recovery mode: {reason}"
            )),
        }
    }
}

/// Candidate GPT partition discovered during boot-media scanning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedGptPartition {
    pub disk_name: String,
    pub disk_path: PathBuf,
    pub disk_guid: String,
    pub part_path: PathBuf,
    pub part_name: String,
    pub part_uuid: String,
    pub is_esp: bool,
    pub sector_size: u64,
    pub removable: bool,
    pub transport: DiskTransport,
}

#[derive(Clone, PartialEq, Eq)]
pub struct WifiConfig {
    pub ssid: String,
    pub psk: String,
    pub country: Option<String>,
}

impl std::fmt::Debug for WifiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WifiConfig")
            .field("ssid", &self.ssid)
            .field("psk", &"<redacted>")
            .field("country", &self.country)
            .finish()
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct EspTlsMaterials {
    pub ca_pem: Option<String>,
    pub node_cert_pem: Option<String>,
    pub node_key_pem: Option<String>,
}

impl std::fmt::Debug for EspTlsMaterials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EspTlsMaterials")
            .field("ca_pem_present", &self.ca_pem.is_some())
            .field("node_cert_pem_present", &self.node_cert_pem.is_some())
            .field(
                "node_key_pem",
                &self.node_key_pem.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EspBootstrapConfig {
    pub ipxe_url: Option<String>,
    pub wait: Option<bool>,
    pub static_ip: Option<String>,
    pub gateway: Option<String>,
    pub dns: Option<String>,
    pub authorized_keys: Option<String>,
    pub wifi: Option<WifiConfig>,
    pub raw_wpa_supplicant_conf: Option<String>,
    pub protected_vgs: Vec<String>,
    pub protected_part_labels: Vec<String>,
    pub allow_insecure_dev_api: Option<bool>,
    pub download_timeout_secs: Option<u64>,
    pub local_boot_fallback: Option<bool>,
    pub local_boot_part_label: Option<String>,
    pub local_boot_lv: Option<String>,
    pub local_boot_manifest_sha256: Option<String>,
    pub local_boot_allow_unsigned: Option<bool>,
    pub boot_signing_pub: Option<String>,
    pub usb_install_guard: Option<bool>,
    pub usb_install_countdown_secs: Option<u64>,
    pub usb_install_disk: Option<String>,
    pub usb_install_esp_mib: Option<u64>,
    pub mmc_bootstrap: Option<bool>,
    pub boot_config: Option<crate::boot_config::BootConfig>,
    pub tls: EspTlsMaterials,
}

/// Classify a block device's transport bus from its canonical `/sys/block/<name>`
/// (or `/sys/block/<name>/device`) sysfs path.
pub fn classify_sysfs_transport(sysfs_canonical_path: &str) -> DiskTransport {
    let lower = sysfs_canonical_path.to_ascii_lowercase();
    let segments: Vec<&str> = lower.split('/').filter(|s| !s.is_empty()).collect();

    if segments.iter().any(|s| {
        (s.starts_with("usb") && s[3..].chars().all(|c| c.is_ascii_digit()) && s.len() > 3)
            || s.contains("usb-storage")
            || *s == "usb"
    }) {
        return DiskTransport::Usb;
    }
    if segments
        .iter()
        .any(|s| *s == "nvme" || (s.starts_with("nvme") && s.contains('n')))
    {
        return DiskTransport::Nvme;
    }
    if segments.iter().any(|s| s.starts_with("virtio")) {
        return DiskTransport::Virtio;
    }
    if segments
        .iter()
        .any(|s| s.starts_with("mmc") || *s == "mmc_host")
    {
        return DiskTransport::Mmc;
    }
    if segments
        .iter()
        .any(|s| s.starts_with("ata") && s[3..].chars().all(|c| c.is_ascii_digit()) && s.len() > 3)
    {
        return DiskTransport::Sata;
    }
    if segments
        .iter()
        .any(|s| s.starts_with("host") || s.starts_with("target"))
    {
        return DiskTransport::Scsi;
    }
    DiskTransport::Unknown
}

/// Resolve the real transport bus for a Linux block device via sysfs symlinks.
pub fn detect_disk_transport(disk_name: &str) -> DiskTransport {
    let block_sys = format!("/sys/block/{disk_name}");
    if let Ok(canon) = std::fs::canonicalize(&block_sys) {
        let t = classify_sysfs_transport(&canon.to_string_lossy());
        if t != DiskTransport::Unknown {
            return t;
        }
    }
    let dev_sys = format!("/sys/block/{disk_name}/device");
    if let Ok(canon) = std::fs::canonicalize(&dev_sys) {
        return classify_sysfs_transport(&canon.to_string_lossy());
    }
    DiskTransport::Unknown
}

/// Search common existing mount points for a `liferaft*.efi` UKI.
pub fn find_uki_in_existing_mounts() -> Option<PathBuf> {
    for candidate in ["/boot/efi", "/efi", "/boot/EFI", "/mnt/esp"] {
        let p = Path::new(candidate);
        if let Some(uki) = find_uki_in_esp(p) {
            return Some(uki);
        }
    }
    None
}

/// Find the first `EFI/Linux/liferaft*.efi` file under an ESP root directory.
pub fn find_uki_in_esp(esp_root: &Path) -> Option<PathBuf> {
    let linux_dir = esp_root.join("EFI").join("Linux");
    let entries = std::fs::read_dir(&linux_dir).ok()?;
    let mut candidates: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("liferaft") && n.ends_with(".efi"))
                .unwrap_or(false)
        })
        .collect();
    candidates.sort();
    candidates.into_iter().next()
}

fn block_disk_names() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/block") else {
        return Vec::new();
    };
    let mut disks: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| {
            !name.starts_with("loop")
                && !name.starts_with("ram")
                && !name.starts_with("dm-")
                && !name.starts_with("zram")
                && !name.starts_with("sr")
        })
        .collect();
    disks.sort();
    disks
}

fn partition_dev_for_disk(disk: &str, part_num: u32) -> PathBuf {
    let needs_p = disk
        .chars()
        .last()
        .map(|c| c.is_ascii_digit())
        .unwrap_or(false);
    if needs_p {
        PathBuf::from(format!("/dev/{disk}p{part_num}"))
    } else {
        PathBuf::from(format!("/dev/{disk}{part_num}"))
    }
}

fn is_disk_removable(disk: &str) -> bool {
    std::fs::read_to_string(format!("/sys/block/{disk}/removable"))
        .map(|s| s.trim() == "1")
        .unwrap_or(false)
}

/// Discover the first GPT EFI System Partition block device by reading GPT
/// partition tables directly from `/sys/block/*` (supports both `512e` and `4Kn`).
pub fn discover_esp_device() -> Option<PathBuf> {
    for disk in block_disk_names() {
        let dev_path = PathBuf::from(format!("/dev/{disk}"));
        if let Some(part_num) = find_gpt_esp_partition_number_for_disk(&dev_path, Some(&disk)) {
            let part_dev = partition_dev_for_disk(&disk, part_num);
            if part_dev.exists() {
                return Some(part_dev);
            }
        }
    }
    None
}

/// Retry ESP discovery briefly to tolerate asynchronous block device probing.
pub fn discover_esp_device_with_retry(attempts: usize, delay_ms: u64) -> Option<PathBuf> {
    for attempt in 0..attempts {
        if let Some(dev) = discover_esp_device() {
            return Some(dev);
        }
        if attempt + 1 < attempts {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
    }
    None
}

/// Parse `systemd-boot`'s `LoaderDevicePartUUID` efivar raw bytes (4-byte EFI
/// variable attribute header followed by UTF-16LE UUID string).
pub fn parse_loader_device_part_uuid(raw: &[u8]) -> Option<String> {
    if raw.len() < 6 {
        return None;
    }
    let payload = &raw[4..];
    let mut u16s = Vec::with_capacity(payload.len() / 2);
    for &[lo, hi] in payload.as_chunks::<2>().0 {
        let code = u16::from_le_bytes([lo, hi]);
        if code == 0 {
            break;
        }
        u16s.push(code);
    }
    let decoded = String::from_utf16(&u16s).ok()?;
    let trimmed = decoded
        .trim()
        .trim_matches(|c| c == '{' || c == '}')
        .to_ascii_lowercase();
    if trimmed.len() == 36 && trimmed.chars().filter(|&c| c == '-').count() == 4 {
        Some(trimmed)
    } else {
        None
    }
}

/// Format a 16-byte UEFI/GPT mixed-endian GUID into lowercase hyphenated form.
pub fn format_gpt_mixed_endian_guid(raw: &[u8; 16]) -> String {
    format_gpt_guid_lower(raw)
}

/// Decode a GPT UTF-16LE partition name field (up to 72 bytes).
pub fn parse_gpt_part_name(raw: &[u8]) -> String {
    gpt_parse_part_name(raw)
}

/// Parse a GPT primary header (auto-detecting 512e vs 4Kn logical sector size)
/// and return the 1-based partition index of the first EFI System Partition.
pub fn find_gpt_esp_partition_number(disk_dev: &Path) -> Option<u32> {
    find_gpt_esp_partition_number_for_disk(disk_dev, None)
}

fn find_gpt_esp_partition_number_for_disk(disk_dev: &Path, disk_name: Option<&str>) -> Option<u32> {
    let table = parse_gpt_auto(disk_dev, disk_name).ok()??;
    table
        .entries
        .into_iter()
        .find(|e| e.type_guid == GPT_ESP_TYPE_GUID_RAW)
        .map(|e| e.number)
}

fn read_loader_device_part_uuid() -> Option<String> {
    std::fs::read(LOADER_DEVICE_PART_UUID_VAR)
        .ok()
        .and_then(|raw| parse_loader_device_part_uuid(&raw))
}

fn scan_live_gpt_partitions() -> Vec<ScannedGptPartition> {
    let mut out = Vec::new();
    for disk in block_disk_names() {
        let disk_path = PathBuf::from(format!("/dev/{disk}"));
        let Ok(Some(table)) = parse_gpt_auto(&disk_path, Some(&disk)) else {
            continue;
        };
        if !table.primary.header_crc32_valid {
            continue;
        }
        let disk_guid = format_gpt_guid_lower(&table.primary.disk_guid);
        let removable = is_disk_removable(&disk);
        let transport = detect_disk_transport(&disk);

        for entry in table.entries {
            let part_path = partition_dev_for_disk(&disk, entry.number);
            if !part_path.exists() {
                continue;
            }
            out.push(ScannedGptPartition {
                disk_name: disk.clone(),
                disk_path: disk_path.clone(),
                disk_guid: disk_guid.clone(),
                part_path,
                part_name: entry.name,
                part_uuid: format_gpt_guid_lower(&entry.unique_guid),
                is_esp: entry.type_guid == GPT_ESP_TYPE_GUID_RAW,
                sector_size: table.sector_size,
                removable,
                transport,
            });
        }
    }
    out
}

fn to_booted_esp(p: &ScannedGptPartition, matched_by: &str) -> BootedEsp {
    BootedEsp {
        disk_name: p.disk_name.clone(),
        disk_path: p.disk_path.clone(),
        disk_guid: p.disk_guid.clone(),
        part_path: p.part_path.clone(),
        part_name: p.part_name.clone(),
        part_uuid: p.part_uuid.clone(),
        sector_size: p.sector_size,
        removable: p.removable,
        transport: p.transport,
        // Prove USB bootstrap strictly from kernel bus/transport topology, never
        // from partition label or removable flag alone.
        is_usb_bootstrap: p.transport == DiskTransport::Usb,
        matched_by: matched_by.to_string(),
    }
}

/// Pure resolver for boot-media identity.
///
/// Fails closed (returns `Ambiguous` or `Unknown`) unless firmware
/// `LoaderDevicePartUUID` uniquely identifies a single discovered GPT partition
/// with a valid primary GPT header.
pub fn resolve_boot_media_identity(
    efivar_uuid: Option<&str>,
    partitions: &[ScannedGptPartition],
) -> BootMediaStatus {
    let esp_candidates: Vec<BootedEsp> = partitions
        .iter()
        .filter(|p| p.is_esp)
        .map(|p| to_booted_esp(p, "gpt-scan"))
        .collect();

    if let Some(target_uuid) = efivar_uuid {
        let matches: Vec<BootedEsp> = partitions
            .iter()
            .filter(|p| p.part_uuid.eq_ignore_ascii_case(target_uuid))
            .map(|p| to_booted_esp(p, "LoaderDevicePartUUID"))
            .collect();

        return match matches.len() {
            1 => BootMediaStatus::Proven {
                esp: matches.into_iter().next().unwrap(),
            },
            0 => BootMediaStatus::Unknown {
                reason: format!(
                    "LoaderDevicePartUUID {target_uuid} did not match any discovered GPT partition"
                ),
            },
            n => BootMediaStatus::Ambiguous {
                reason: format!(
                    "LoaderDevicePartUUID {target_uuid} matched {n} partitions across attached disks"
                ),
                candidates: matches,
            },
        };
    }

    match esp_candidates.len() {
        0 => BootMediaStatus::Unknown {
            reason: "LoaderDevicePartUUID efivar unavailable and no GPT ESP found".to_string(),
        },
        n => BootMediaStatus::Ambiguous {
            reason: format!(
                "LoaderDevicePartUUID efivar unavailable; cannot prove which of {n} GPT ESP(s) booted"
            ),
            candidates: esp_candidates,
        },
    }
}

/// Resolve boot-media identity with retry to tolerate asynchronous USB/NVMe
/// bus probing during early PID 1 startup.
pub fn detect_boot_media_status_with_retry(attempts: usize, delay_ms: u64) -> BootMediaStatus {
    let efivar_uuid = read_loader_device_part_uuid();
    let mut last_status = BootMediaStatus::Unknown {
        reason: "no disks probed".to_string(),
    };

    for attempt in 0..attempts {
        let parts = scan_live_gpt_partitions();
        let status = resolve_boot_media_identity(efivar_uuid.as_deref(), &parts);
        match &status {
            BootMediaStatus::Proven { .. } => return status,
            BootMediaStatus::Ambiguous { .. } if efivar_uuid.is_some() => return status,
            _ => {
                last_status = status;
            }
        }
        if attempt + 1 < attempts {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
    }
    last_status
}

/// Select an ESP suitable for read-only bootstrap config loading (never used to
/// authorize storage mutations unless `BootMediaStatus::Proven`).
pub fn esp_for_readonly_config(status: &BootMediaStatus) -> Option<&BootedEsp> {
    match status {
        BootMediaStatus::Proven { esp } => Some(esp),
        BootMediaStatus::Ambiguous { candidates, .. } if candidates.len() == 1 => {
            candidates.first()
        }
        _ => None,
    }
}

/// Legacy helper returning a proven booted ESP (or unambiguous single fallback
/// for read-only UKI lookup).
pub fn detect_booted_esp_with_retry(attempts: usize, delay_ms: u64) -> Option<BootedEsp> {
    let status = detect_boot_media_status_with_retry(attempts, delay_ms);
    esp_for_readonly_config(&status).cloned()
}

/// Parse `/liferaft/config.env` (`KEY=VALUE`, optional quotes, `#` comments).
pub fn parse_config_env(raw: &str) -> EspBootstrapConfig {
    let mut cfg = EspBootstrapConfig::default();
    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .trim()
            .to_string();
        if val.is_empty() {
            continue;
        }
        match key {
            "LIFERAFT_IPXE_URL" => cfg.ipxe_url = Some(val),
            "LIFERAFT_WAIT" => {
                cfg.wait = Some(val == "1" || val.eq_ignore_ascii_case("true"));
            }
            "LIFERAFT_STATIC_IP" => cfg.static_ip = Some(val),
            "LIFERAFT_GATEWAY" => cfg.gateway = Some(val),
            "LIFERAFT_DNS" => cfg.dns = Some(val),
            "LIFERAFT_PROTECTED_VGS" => {
                cfg.protected_vgs = val
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            "LIFERAFT_PROTECTED_PART_LABELS" => {
                cfg.protected_part_labels = val
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            "LIFERAFT_ALLOW_INSECURE_DEV_API" => {
                cfg.allow_insecure_dev_api = Some(val == "1" || val.eq_ignore_ascii_case("true"));
            }
            "LIFERAFT_DOWNLOAD_TIMEOUT_SECS" => {
                if let Ok(secs) = val.parse::<u64>() {
                    if secs >= 10 {
                        cfg.download_timeout_secs = Some(secs);
                    }
                }
            }
            "LIFERAFT_LOCAL_BOOT_FALLBACK" => {
                cfg.local_boot_fallback = Some(val == "1" || val.eq_ignore_ascii_case("true"));
            }
            "LIFERAFT_LOCAL_BOOT_PART_LABEL" => cfg.local_boot_part_label = Some(val),
            "LIFERAFT_LOCAL_BOOT_LV" => cfg.local_boot_lv = Some(val),
            "LIFERAFT_LOCAL_BOOT_MANIFEST_SHA256" => cfg.local_boot_manifest_sha256 = Some(val),
            "LIFERAFT_LOCAL_BOOT_ALLOW_UNSIGNED" => {
                cfg.local_boot_allow_unsigned =
                    Some(val == "1" || val.eq_ignore_ascii_case("true"));
            }
            "LIFERAFT_USB_INSTALL_GUARD" => {
                cfg.usb_install_guard = Some(val == "1" || val.eq_ignore_ascii_case("true"));
            }
            "LIFERAFT_USB_INSTALL_COUNTDOWN_SECS" => {
                if let Ok(secs) = val.parse::<u64>() {
                    if secs <= 120 {
                        cfg.usb_install_countdown_secs = Some(secs);
                    }
                }
            }
            "LIFERAFT_INSTALL_DISK" => cfg.usb_install_disk = Some(val),
            "LIFERAFT_INSTALL_ESP_MIB" => {
                if let Ok(mib) = val.parse::<u64>() {
                    cfg.usb_install_esp_mib = Some(mib);
                }
            }
            "LIFERAFT_MMC_BOOTSTRAP" => {
                cfg.mmc_bootstrap = Some(val == "1" || val.eq_ignore_ascii_case("true"));
            }
            _ => {}
        }
    }
    cfg
}

/// Parse `/liferaft/wifi.env` supporting both `NETWORK`/`NETWORK_KEY`
/// (plus `NETOWRK_KEY` typo fallback) and `LIFERAFT_WIFI_SSID`/`LIFERAFT_WIFI_PSK`
/// plus optional `COUNTRY` / `LIFERAFT_WIFI_COUNTRY`.
pub fn parse_wifi_env(raw: &str) -> Option<WifiConfig> {
    let mut ssid: Option<String> = None;
    let mut psk: Option<String> = None;
    let mut country: Option<String> = None;

    for raw_line in raw.lines() {
        let line = raw_line.trim_end_matches('\r').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        let unquoted = if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
            || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
        {
            &val[1..val.len() - 1]
        } else {
            val
        };
        if unquoted.is_empty() {
            continue;
        }
        match key {
            "NETWORK" | "LIFERAFT_WIFI_SSID" => ssid = Some(unquoted.to_string()),
            "NETWORK_KEY" | "NETOWRK_KEY" | "LIFERAFT_WIFI_PSK" => psk = Some(unquoted.to_string()),
            "COUNTRY" | "LIFERAFT_WIFI_COUNTRY" => {
                let cc = unquoted.trim().to_ascii_uppercase();
                if cc.len() == 2 && cc.bytes().all(|b| b.is_ascii_alphabetic()) {
                    country = Some(cc);
                }
            }
            _ => {}
        }
    }

    Some(WifiConfig {
        ssid: ssid?,
        psk: psk?,
        country,
    })
}

fn escape_wpa_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' | '\r' => {}
            _ => out.push(ch),
        }
    }
    out
}

/// Render a `wpa_supplicant.conf` for WPA2-PSK / WPA3-SAE transition networks.
pub fn render_wpa_supplicant_conf(cfg: &WifiConfig) -> String {
    let mut out = String::from("ctrl_interface=/run/wpa_supplicant\nupdate_config=0\nsae_pwe=2\n");
    if let Some(ref cc) = cfg.country {
        out.push_str(&format!("country={cc}\n"));
    }
    let ssid_esc = escape_wpa_quoted(&cfg.ssid);
    let is_raw_hex_psk = cfg.psk.len() == 64 && cfg.psk.bytes().all(|b| b.is_ascii_hexdigit());
    let psk_line = if is_raw_hex_psk {
        format!("    psk={}\n", cfg.psk)
    } else {
        format!("    psk=\"{}\"\n", escape_wpa_quoted(&cfg.psk))
    };
    out.push_str("network={\n");
    out.push_str(&format!("    ssid=\"{ssid_esc}\"\n"));
    out.push_str(&psk_line);
    out.push_str("    key_mgmt=WPA-PSK WPA-PSK-SHA256 SAE\n");
    out.push_str("    ieee80211w=1\n");
    out.push_str("    scan_ssid=1\n");
    out.push_str("}\n");
    out
}

/// Read TLS mTLS credentials from an ESP `/liferaft` directory.
/// Checks `/liferaft/pki/{ca.crt|ca.pem, node.crt, node.key}` first; if none of
/// those files exist under `pki/`, falls back to flat `/liferaft/{ca.crt|ca.pem, node.crt, node.key}`.
pub fn read_esp_tls_from_dir(liferaft_dir: &Path) -> EspTlsMaterials {
    let read_nonempty = |p: PathBuf| -> Option<String> {
        std::fs::read_to_string(p)
            .ok()
            .filter(|s| !s.trim().is_empty())
    };
    let read_from = |dir: &Path| -> EspTlsMaterials {
        let ca_pem =
            read_nonempty(dir.join("ca.crt")).or_else(|| read_nonempty(dir.join("ca.pem")));
        let node_cert_pem = read_nonempty(dir.join("node.crt"));
        let node_key_pem = read_nonempty(dir.join("node.key"));
        EspTlsMaterials {
            ca_pem,
            node_cert_pem,
            node_key_pem,
        }
    };

    let pki_dir = liferaft_dir.join("pki");
    let from_pki = read_from(&pki_dir);
    if from_pki.ca_pem.is_some()
        || from_pki.node_cert_pem.is_some()
        || from_pki.node_key_pem.is_some()
    {
        return from_pki;
    }

    read_from(liferaft_dir)
}

/// Mount the given ESP partition read-only, read optional `/liferaft/config.env`,
/// `/liferaft/authorized_keys`, `/liferaft/wifi.env`, `/liferaft/wpa_supplicant.conf`,
/// and TLS credentials (`/liferaft/pki/{ca.crt,node.crt,node.key}`),
/// then unmount immediately.
pub fn read_esp_bootstrap_config(
    esp_part: &Path,
    mount_point: &Path,
) -> Result<EspBootstrapConfig, String> {
    mount_vfat_ro(esp_part, mount_point)?;
    let liferaft_dir = mount_point.join("liferaft");
    let cfg_path = liferaft_dir.join("config.env");
    let keys_path = liferaft_dir.join("authorized_keys");
    let wifi_path = liferaft_dir.join("wifi.env");
    let wpa_path = liferaft_dir.join("wpa_supplicant.conf");

    let mut cfg = match std::fs::read_to_string(&cfg_path) {
        Ok(raw) => parse_config_env(&raw),
        Err(_) => EspBootstrapConfig::default(),
    };

    if let Ok(keys) = std::fs::read_to_string(&keys_path) {
        let cleaned: Vec<&str> = keys
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        if !cleaned.is_empty() {
            cfg.authorized_keys = Some(format!("{}\n", cleaned.join("\n")));
        }
    }

    if let Ok(raw_wifi) = std::fs::read_to_string(&wifi_path) {
        cfg.wifi = parse_wifi_env(&raw_wifi);
    }

    if let Ok(raw_wpa) = std::fs::read_to_string(&wpa_path) {
        if !raw_wpa.trim().is_empty() {
            cfg.raw_wpa_supplicant_conf = Some(raw_wpa);
        }
    }

    cfg.tls = read_esp_tls_from_dir(&liferaft_dir);
    cfg.boot_signing_pub =
        std::fs::read_to_string(liferaft_dir.join("pki").join("boot-signing.pub"))
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::fs::read_to_string(liferaft_dir.join("boot-signing.pub"))
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });

    if let Ok(Some(bc)) = crate::boot_config::read_boot_config_from_esp_root(mount_point) {
        cfg.boot_config = Some(bc);
    }

    let _ = unmount_path(mount_point);
    Ok(cfg)
}

/// Read the `liferaft*.efi` UKI bytes from the local GPT ESP (mounting read-only
/// temporarily and unmounting immediately afterwards).
pub fn read_local_esp_uki(mount_point: &Path) -> Result<(PathBuf, Vec<u8>), String> {
    if let Some(existing) = find_uki_in_existing_mounts() {
        let bytes = std::fs::read(&existing)
            .map_err(|e| format!("failed to read {}: {e}", existing.display()))?;
        return Ok((existing, bytes));
    }

    let dev = detect_booted_esp_with_retry(10, 200)
        .map(|b| b.part_path)
        .or_else(|| discover_esp_device_with_retry(10, 200))
        .ok_or_else(|| "could not locate GPT EFI System Partition device".to_string())?;
    mount_vfat_ro(&dev, mount_point)?;
    let res = match find_uki_in_esp(mount_point) {
        Some(uki_path) => std::fs::read(&uki_path)
            .map(|bytes| (uki_path.clone(), bytes))
            .map_err(|e| format!("failed to read {}: {e}", uki_path.display())),
        None => Err(format!(
            "no liferaft UKI found under {}/EFI/Linux",
            mount_point.display()
        )),
    };
    let _ = unmount_path(mount_point);
    res
}

#[cfg(target_os = "linux")]
pub fn mount_vfat_ro(dev: &Path, target: &Path) -> Result<(), String> {
    use std::ffi::CString;

    std::fs::create_dir_all(target)
        .map_err(|e| format!("failed to create mount dir {}: {e}", target.display()))?;
    let c_dev = CString::new(dev.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    let c_target = CString::new(target.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    let c_fs = CString::new("vfat").unwrap();
    let rc = unsafe {
        libc::mount(
            c_dev.as_ptr(),
            c_target.as_ptr(),
            c_fs.as_ptr(),
            libc::MS_RDONLY,
            std::ptr::null(),
        )
    };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!(
            "mount({}, {}, vfat, MS_RDONLY) failed: {err}",
            dev.display(),
            target.display()
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn mount_vfat_ro(_dev: &Path, _target: &Path) -> Result<(), String> {
    Err("mounting ESP is only supported on Linux".to_string())
}

#[cfg(target_os = "linux")]
pub fn mount_vfat_rw(dev: &Path, target: &Path) -> Result<(), String> {
    use std::ffi::CString;

    std::fs::create_dir_all(target)
        .map_err(|e| format!("failed to create mount dir {}: {e}", target.display()))?;
    let c_dev = CString::new(dev.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    let c_target = CString::new(target.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    let c_fs = CString::new("vfat").unwrap();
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
            "mount({}, {}, vfat, rw) failed: {err}",
            dev.display(),
            target.display()
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn mount_vfat_rw(_dev: &Path, _target: &Path) -> Result<(), String> {
    Err("mounting ESP is only supported on Linux".to_string())
}

/// Atomically persist `/liferaft/boot-config.json` onto the given ESP partition
/// (mounts vfat read-write briefly, writes temp + fsync + rename, unmounts immediately).
pub fn write_esp_boot_config(
    esp_part: &Path,
    mount_point: &Path,
    cfg: &crate::boot_config::BootConfig,
) -> Result<(), String> {
    cfg.validate()?;
    mount_vfat_rw(esp_part, mount_point)?;
    let res = crate::boot_config::write_boot_config_to_esp_root(mount_point, cfg);
    let umount_res = unmount_path(mount_point);
    res?;
    umount_res.map_err(|e| format!("failed to unmount ESP after writing boot-config.json: {e}"))?;
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn unmount_path(target: &Path) -> Result<(), String> {
    use std::ffi::CString;
    let c_target = CString::new(target.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    let rc = unsafe { libc::umount2(c_target.as_ptr(), 0) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn unmount_path(_target: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpt::test_fixtures::{build_gpt_image, FixturePart};

    #[test]
    fn parses_loader_device_part_uuid_utf16le() {
        let uuid = "4A67B082-0A4C-41CF-B6C7-440B29BB8C4F";
        let mut raw = vec![0x06, 0x00, 0x00, 0x00];
        for u in uuid.encode_utf16() {
            raw.extend_from_slice(&u.to_le_bytes());
        }
        raw.extend_from_slice(&0u16.to_le_bytes());
        assert_eq!(
            parse_loader_device_part_uuid(&raw).as_deref(),
            Some("4a67b082-0a4c-41cf-b6c7-440b29bb8c4f")
        );
    }

    #[test]
    fn formats_gpt_mixed_endian_guid() {
        assert_eq!(
            format_gpt_mixed_endian_guid(&GPT_ESP_TYPE_GUID_RAW),
            "c12a7328-f81f-11d2-ba4b-00a0c93ec93b"
        );
    }

    #[test]
    fn parses_gpt_part_name() {
        let mut buf = vec![0u8; 72];
        for (i, u) in "LIFERAFT-USB".encode_utf16().enumerate() {
            buf[i * 2..i * 2 + 2].copy_from_slice(&u.to_le_bytes());
        }
        assert_eq!(parse_gpt_part_name(&buf), "LIFERAFT-USB");
    }

    #[test]
    fn classifies_sysfs_transports_strictly_by_bus_path() {
        assert_eq!(
            classify_sysfs_transport(
                "/sys/devices/pci0000:00/0000:00:14.0/usb2/2-1/2-1:1.0/host0/target0:0:0/0:0:0:0/block/sda"
            ),
            DiskTransport::Usb
        );
        assert_eq!(
            classify_sysfs_transport("/sys/devices/pci0000:00/0000:00:04.0/nvme/nvme0/nvme0n1"),
            DiskTransport::Nvme
        );
        assert_eq!(
            classify_sysfs_transport("/sys/devices/pci0000:00/0000:00:03.0/virtio1/block/vda"),
            DiskTransport::Virtio
        );
        assert_eq!(
            classify_sysfs_transport(
                "/sys/devices/pci0000:00/0000:00:1f.2/ata1/host0/target0:0:0/0:0:0:0/block/sda"
            ),
            DiskTransport::Sata
        );
        assert_eq!(
            classify_sysfs_transport(
                "/sys/devices/platform/soc/mmc_host/mmc0/mmc0:aaaa/block/mmcblk0"
            ),
            DiskTransport::Mmc
        );
    }

    #[test]
    fn detects_512e_and_4kn_esp_partition_numbers() {
        for ssz in [512u64, 4096u64] {
            let img = build_gpt_image(
                ssz,
                256,
                [0xaa; 16],
                &[FixturePart {
                    number: 1,
                    type_guid: GPT_ESP_TYPE_GUID_RAW,
                    unique_guid: [0xbb; 16],
                    start_lba: 40,
                    end_lba: 100,
                    name: "EFI System Partition".to_string(),
                    payload: vec![],
                }],
            );
            let p = std::env::temp_dir().join(format!(
                "liferaft-esp-fixture-{}-{ssz}.img",
                std::process::id()
            ));
            std::fs::write(&p, &img).unwrap();
            assert_eq!(find_gpt_esp_partition_number(&p), Some(1));
            let _ = std::fs::remove_file(&p);
        }
    }

    #[test]
    fn resolves_multi_esp_and_fails_closed_on_ambiguity() {
        let nvme_esp = ScannedGptPartition {
            disk_name: "nvme0n1".to_string(),
            disk_path: PathBuf::from("/dev/nvme0n1"),
            disk_guid: "11111111-1111-1111-1111-111111111111".to_string(),
            part_path: PathBuf::from("/dev/nvme0n1p1"),
            part_name: "LIFERAFT-USB".to_string(), // Spoofed label on NVMe!
            part_uuid: "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa".to_string(),
            is_esp: true,
            sector_size: 4096,
            removable: false,
            transport: DiskTransport::Nvme,
        };
        let usb_esp = ScannedGptPartition {
            disk_name: "sda".to_string(),
            disk_path: PathBuf::from("/dev/sda"),
            disk_guid: "22222222-2222-2222-2222-222222222222".to_string(),
            part_path: PathBuf::from("/dev/sda1"),
            part_name: "EFI System Partition".to_string(),
            part_uuid: "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb".to_string(),
            is_esp: true,
            sector_size: 512,
            removable: true,
            transport: DiskTransport::Usb,
        };

        // 1) Exact LoaderDevicePartUUID match on NVMe proves non-USB even with spoofed label.
        let proven_nvme = resolve_boot_media_identity(
            Some("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"),
            &[nvme_esp.clone(), usb_esp.clone()],
        );
        match proven_nvme {
            BootMediaStatus::Proven { esp } => {
                assert_eq!(esp.disk_path, PathBuf::from("/dev/nvme0n1"));
                assert_eq!(esp.sector_size, 4096);
                assert_eq!(esp.transport, DiskTransport::Nvme);
                assert!(!esp.is_usb_bootstrap);
            }
            other => panic!("expected Proven NVMe, got {other:?}"),
        }

        // 2) Exact match on USB proves USB strictly by transport path.
        let proven_usb = resolve_boot_media_identity(
            Some("bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb"),
            &[nvme_esp.clone(), usb_esp.clone()],
        );
        match proven_usb {
            BootMediaStatus::Proven { esp } => {
                assert_eq!(esp.disk_path, PathBuf::from("/dev/sda"));
                assert!(esp.is_usb_bootstrap);
                assert_eq!(esp.transport, DiskTransport::Usb);
            }
            other => panic!("expected Proven USB, got {other:?}"),
        }

        // 3) Missing LoaderDevicePartUUID with multiple ESPs -> Ambiguous (fail closed).
        let ambig_no_var = resolve_boot_media_identity(None, &[nvme_esp.clone(), usb_esp.clone()]);
        assert!(matches!(ambig_no_var, BootMediaStatus::Ambiguous { .. }));
        assert!(ambig_no_var.mutation_refusal_reason().is_some());

        // 4) Duplicate PARTUUID across two disks -> Ambiguous (fail closed).
        let mut dup_usb = usb_esp.clone();
        dup_usb.part_uuid = nvme_esp.part_uuid.clone();
        let ambig_dup =
            resolve_boot_media_identity(Some(&nvme_esp.part_uuid), &[nvme_esp.clone(), dup_usb]);
        assert!(matches!(ambig_dup, BootMediaStatus::Ambiguous { .. }));

        // 5) Unmatched LoaderDevicePartUUID -> Unknown (fail closed).
        let unknown =
            resolve_boot_media_identity(Some("cccccccc-cccc-cccc-cccc-cccccccccccc"), &[nvme_esp]);
        assert!(matches!(unknown, BootMediaStatus::Unknown { .. }));
        assert!(unknown.mutation_refusal_reason().is_some());
    }

    #[test]
    fn parses_config_env_with_comments_quotes_and_protected_lists() {
        let raw = r#"
# liferaft USB bootstrap config
LIFERAFT_IPXE_URL="http://192.0.2.10:8080/auto.ipxe"
LIFERAFT_WAIT=1
LIFERAFT_STATIC_IP='192.0.2.50/24'
LIFERAFT_GATEWAY=192.0.2.1
LIFERAFT_DNS=192.0.2.1
LIFERAFT_PROTECTED_VGS="vg_host, vg_backup"
LIFERAFT_PROTECTED_PART_LABELS="STATE,EPHEMERAL"
LIFERAFT_USB_INSTALL_GUARD=0
LIFERAFT_USB_INSTALL_COUNTDOWN_SECS=3
LIFERAFT_INSTALL_DISK="/dev/nvme0n1"
LIFERAFT_INSTALL_ESP_MIB=1024
LIFERAFT_MMC_BOOTSTRAP=1
IGNORED_KEY=foo
"#;
        let cfg = parse_config_env(raw);
        assert_eq!(
            cfg.ipxe_url.as_deref(),
            Some("http://192.0.2.10:8080/auto.ipxe")
        );
        assert_eq!(cfg.wait, Some(true));
        assert_eq!(cfg.static_ip.as_deref(), Some("192.0.2.50/24"));
        assert_eq!(cfg.gateway.as_deref(), Some("192.0.2.1"));
        assert_eq!(cfg.dns.as_deref(), Some("192.0.2.1"));
        assert_eq!(cfg.protected_vgs, vec!["vg_host", "vg_backup"]);
        assert_eq!(cfg.protected_part_labels, vec!["STATE", "EPHEMERAL"]);
        assert_eq!(cfg.usb_install_guard, Some(false));
        assert_eq!(cfg.usb_install_countdown_secs, Some(3));
        assert_eq!(cfg.usb_install_disk.as_deref(), Some("/dev/nvme0n1"));
        assert_eq!(cfg.usb_install_esp_mib, Some(1024));
        assert_eq!(cfg.mmc_bootstrap, Some(true));
    }

    #[test]
    fn mmc_bootstrap_opt_in_promotes_only_proven_mmc_never_nvme() {
        let mut mmc_status = BootMediaStatus::Proven {
            esp: BootedEsp {
                disk_name: "mmcblk0".to_string(),
                disk_path: PathBuf::from("/dev/mmcblk0"),
                disk_guid: "11111111-2222-3333-4444-555555555555".to_string(),
                part_path: PathBuf::from("/dev/mmcblk0p1"),
                part_name: "LIFERAFT-RPI5".to_string(),
                part_uuid: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string(),
                sector_size: 512,
                removable: false,
                transport: DiskTransport::Mmc,
                is_usb_bootstrap: false,
                matched_by: "LoaderDevicePartUUID".to_string(),
            },
        };
        mmc_status.apply_mmc_bootstrap_opt_in(false);
        assert!(!mmc_status.proven_esp().unwrap().is_usb_bootstrap);
        mmc_status.apply_mmc_bootstrap_opt_in(true);
        assert!(mmc_status.proven_esp().unwrap().is_usb_bootstrap);

        let mut nvme_status = BootMediaStatus::Proven {
            esp: BootedEsp {
                disk_name: "nvme0n1".to_string(),
                disk_path: PathBuf::from("/dev/nvme0n1"),
                disk_guid: "22222222-2222-3333-4444-555555555555".to_string(),
                part_path: PathBuf::from("/dev/nvme0n1p1"),
                part_name: "EFI System Partition".to_string(),
                part_uuid: "bbbbbbbb-bbbb-cccc-dddd-eeeeeeeeeeee".to_string(),
                sector_size: 512,
                removable: false,
                transport: DiskTransport::Nvme,
                is_usb_bootstrap: false,
                matched_by: "LoaderDevicePartUUID".to_string(),
            },
        };
        nvme_status.apply_mmc_bootstrap_opt_in(true);
        assert!(!nvme_status.proven_esp().unwrap().is_usb_bootstrap);
    }

    #[test]
    fn parses_wifi_env_standard_and_liferaft_formats() {
        let raw_a = "NETWORK=example-iot\nNETWORK_KEY=\"pass-with-spaces 123\"\n";
        let cfg_a = parse_wifi_env(raw_a).expect("should parse NETWORK/NETWORK_KEY");
        assert_eq!(cfg_a.ssid, "example-iot");
        assert_eq!(cfg_a.psk, "pass-with-spaces 123");
        assert_eq!(cfg_a.country, None);

        let raw_b = "# comment\nLIFERAFT_WIFI_SSID='lab-wifi'\nLIFERAFT_WIFI_PSK='secret-key'\nLIFERAFT_WIFI_COUNTRY=pl\n";
        let cfg_b = parse_wifi_env(raw_b).expect("should parse LIFERAFT_WIFI_*");
        assert_eq!(cfg_b.ssid, "lab-wifi");
        assert_eq!(cfg_b.psk, "secret-key");
        assert_eq!(cfg_b.country.as_deref(), Some("PL"));
    }

    #[test]
    fn renders_wpa_supplicant_conf_and_redacts_debug_output() {
        let cfg = WifiConfig {
            ssid: "my\"net".to_string(),
            psk: "super-secret-psk".to_string(),
            country: Some("US".to_string()),
        };
        let dbg = format!("{cfg:?}");
        assert!(dbg.contains("my\"net") || dbg.contains("my"));
        assert!(
            !dbg.contains("super-secret-psk"),
            "Debug output must never leak Wi-Fi PSK: {dbg}"
        );

        let tls = EspTlsMaterials {
            ca_pem: Some("CA".to_string()),
            node_cert_pem: Some("CERT".to_string()),
            node_key_pem: Some("PRIVATE-KEY-SECRET".to_string()),
        };
        let tls_dbg = format!("{tls:?}");
        assert!(!tls_dbg.contains("PRIVATE-KEY-SECRET"));
        assert!(tls_dbg.contains("<redacted>"));

        let conf = render_wpa_supplicant_conf(&cfg);
        assert!(conf.contains("sae_pwe=2"));
        assert!(conf.contains("country=US"));
        assert!(conf.contains("ssid=\"my\\\"net\""));
        assert!(conf.contains("psk=\"super-secret-psk\""));
        assert!(conf.contains("key_mgmt=WPA-PSK WPA-PSK-SHA256 SAE"));
        assert!(conf.contains("scan_ssid=1"));

        let hex_cfg = WifiConfig {
            ssid: "hex-net".to_string(),
            psk: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
            country: None,
        };
        let hex_conf = render_wpa_supplicant_conf(&hex_cfg);
        assert!(hex_conf.contains(&format!("psk={}\n", hex_cfg.psk)));
    }

    #[test]
    fn reads_esp_tls_from_pki_subdir_with_flat_fallback() {
        let dir =
            std::env::temp_dir().join(format!("liferaft-esp-tls-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pki = dir.join("pki");
        std::fs::create_dir_all(&pki).unwrap();

        // Flat fallback works when pki/ is empty.
        std::fs::write(dir.join("ca.pem"), "FLAT-CA").unwrap();
        std::fs::write(dir.join("node.crt"), "FLAT-CERT").unwrap();
        std::fs::write(dir.join("node.key"), "FLAT-KEY").unwrap();
        let flat = read_esp_tls_from_dir(&dir);
        assert_eq!(flat.ca_pem.as_deref(), Some("FLAT-CA"));
        assert_eq!(flat.node_cert_pem.as_deref(), Some("FLAT-CERT"));
        assert_eq!(flat.node_key_pem.as_deref(), Some("FLAT-KEY"));

        // /liferaft/pki/{ca.crt,node.crt,node.key} takes precedence over flat files.
        std::fs::write(pki.join("ca.crt"), "PKI-CA").unwrap();
        std::fs::write(pki.join("node.crt"), "PKI-CERT").unwrap();
        std::fs::write(pki.join("node.key"), "PKI-KEY").unwrap();
        let nested = read_esp_tls_from_dir(&dir);
        assert_eq!(nested.ca_pem.as_deref(), Some("PKI-CA"));
        assert_eq!(nested.node_cert_pem.as_deref(), Some("PKI-CERT"));
        assert_eq!(nested.node_key_pem.as_deref(), Some("PKI-KEY"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
