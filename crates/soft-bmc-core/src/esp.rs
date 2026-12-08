use std::path::{Path, PathBuf};

/// GPT EFI System Partition Type GUID (`C12A7328-F81F-11D2-BA4B-00A0C93EC93B`)
/// in standard UEFI mixed-endian binary representation.
const GPT_ESP_TYPE_GUID: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];

/// systemd-boot EFI variable path recording the GPT PARTUUID of the booted ESP.
const LOADER_DEVICE_PART_UUID_VAR: &str =
    "/sys/firmware/efi/efivars/LoaderDevicePartUUID-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootedEsp {
    pub disk_name: String,
    pub disk_path: PathBuf,
    pub part_path: PathBuf,
    pub part_name: String,
    pub removable: bool,
    pub is_usb_bootstrap: bool,
    pub matched_by: &'static str,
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
}

struct GptPartEntry {
    number: u32,
    type_guid: [u8; 16],
    unique_guid: [u8; 16],
    name: String,
}

/// Search common existing mount points for a `soft-bmc*.efi` UKI.
pub fn find_uki_in_existing_mounts() -> Option<PathBuf> {
    for candidate in ["/boot/efi", "/efi", "/boot/EFI", "/mnt/esp"] {
        let p = Path::new(candidate);
        if let Some(uki) = find_uki_in_esp(p) {
            return Some(uki);
        }
    }
    None
}

/// Find the first `EFI/Linux/soft-bmc*.efi` file under an ESP root directory.
pub fn find_uki_in_esp(esp_root: &Path) -> Option<PathBuf> {
    let linux_dir = esp_root.join("EFI").join("Linux");
    let entries = std::fs::read_dir(&linux_dir).ok()?;
    let mut candidates: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("soft-bmc") && n.ends_with(".efi"))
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
/// partition tables directly from `/sys/block/*` (no external `blkid` needed).
pub fn discover_esp_device() -> Option<PathBuf> {
    for disk in block_disk_names() {
        let dev_path = PathBuf::from(format!("/dev/{disk}"));
        if let Some(part_num) = find_gpt_esp_partition_number(&dev_path) {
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
    let d1 = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let d2 = u16::from_le_bytes([raw[4], raw[5]]);
    let d3 = u16::from_le_bytes([raw[6], raw[7]]);
    format!(
        "{d1:08x}-{d2:04x}-{d3:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15]
    )
}

/// Decode a GPT UTF-16LE partition name field (up to 72 bytes).
pub fn parse_gpt_part_name(raw: &[u8]) -> String {
    let mut u16s = Vec::with_capacity(raw.len() / 2);
    for &[lo, hi] in raw.as_chunks::<2>().0 {
        let code = u16::from_le_bytes([lo, hi]);
        if code == 0 {
            break;
        }
        u16s.push(code);
    }
    String::from_utf16_lossy(&u16s).trim().to_string()
}

fn read_gpt_entries(disk_dev: &Path) -> Option<Vec<GptPartEntry>> {
    use std::io::{Read, Seek, SeekFrom};

    let mut f = std::fs::File::open(disk_dev).ok()?;
    let mut hdr = [0u8; 92];
    f.seek(SeekFrom::Start(512)).ok()?;
    f.read_exact(&mut hdr).ok()?;
    if &hdr[0..8] != b"EFI PART" {
        return None;
    }

    let entries_lba = u64::from_le_bytes(hdr[72..80].try_into().ok()?);
    let num_entries = u32::from_le_bytes(hdr[80..84].try_into().ok()?) as usize;
    let entry_size = u32::from_le_bytes(hdr[84..88].try_into().ok()?) as usize;
    if entry_size < 128 || num_entries == 0 || num_entries > 1024 {
        return None;
    }

    f.seek(SeekFrom::Start(entries_lba * 512)).ok()?;
    let mut entry = vec![0u8; entry_size];
    let mut out = Vec::new();
    for idx in 0..num_entries {
        if f.read_exact(&mut entry).is_err() {
            break;
        }
        if entry[0..16].iter().all(|&b| b == 0) {
            continue;
        }
        let type_guid: [u8; 16] = entry[0..16].try_into().ok()?;
        let unique_guid: [u8; 16] = entry[16..32].try_into().ok()?;
        let name = parse_gpt_part_name(&entry[56..128]);
        out.push(GptPartEntry {
            number: (idx + 1) as u32,
            type_guid,
            unique_guid,
            name,
        });
    }
    Some(out)
}

/// Parse a GPT primary header at LBA 1 and return the 1-based partition index
/// of the first EFI System Partition entry.
pub fn find_gpt_esp_partition_number(disk_dev: &Path) -> Option<u32> {
    let entries = read_gpt_entries(disk_dev)?;
    entries
        .into_iter()
        .find(|e| e.type_guid == GPT_ESP_TYPE_GUID)
        .map(|e| e.number)
}

fn read_loader_device_part_uuid() -> Option<String> {
    std::fs::read(LOADER_DEVICE_PART_UUID_VAR)
        .ok()
        .and_then(|raw| parse_loader_device_part_uuid(&raw))
}

fn scan_esps(target_uuid: Option<&str>) -> (Option<BootedEsp>, Vec<BootedEsp>) {
    let mut fallback_esps: Vec<BootedEsp> = Vec::new();

    for disk in block_disk_names() {
        let disk_path = PathBuf::from(format!("/dev/{disk}"));
        let Some(entries) = read_gpt_entries(&disk_path) else {
            continue;
        };
        let removable = is_disk_removable(&disk);
        for entry in entries {
            let part_path = partition_dev_for_disk(&disk, entry.number);
            if !part_path.exists() {
                continue;
            }
            let is_usb_label = entry.name.eq_ignore_ascii_case("SOFTBMC-USB");
            if let Some(uuid) = target_uuid {
                let entry_uuid = format_gpt_mixed_endian_guid(&entry.unique_guid);
                if entry_uuid == uuid {
                    return (
                        Some(BootedEsp {
                            disk_name: disk,
                            disk_path,
                            part_path,
                            part_name: entry.name,
                            removable,
                            is_usb_bootstrap: removable || is_usb_label,
                            matched_by: "LoaderDevicePartUUID",
                        }),
                        fallback_esps,
                    );
                }
            }
            if entry.type_guid == GPT_ESP_TYPE_GUID {
                fallback_esps.push(BootedEsp {
                    disk_name: disk.clone(),
                    disk_path: disk_path.clone(),
                    part_path,
                    part_name: entry.name,
                    removable,
                    is_usb_bootstrap: removable || is_usb_label,
                    matched_by: "gpt-scan",
                });
            }
        }
    }

    (None, fallback_esps)
}

fn pick_fallback_esp(fallback_esps: Vec<BootedEsp>) -> Option<BootedEsp> {
    if let Some(usb) = fallback_esps.iter().find(|e| e.is_usb_bootstrap) {
        return Some(usb.clone());
    }
    fallback_esps.into_iter().next()
}

/// Detect the ESP from which `soft-bmc` booted.
///
/// Prefers `systemd-boot`'s `LoaderDevicePartUUID` efivar when available; falls
/// back to scanning `/sys/block/*` GPT ESPs (preferring `SOFTBMC-USB` or
/// removable media when multiple ESPs exist).
pub fn detect_booted_esp() -> Option<BootedEsp> {
    let efivar_uuid = read_loader_device_part_uuid();
    let (exact, fallback_esps) = scan_esps(efivar_uuid.as_deref());
    exact.or_else(|| pick_fallback_esp(fallback_esps))
}

/// Retry booted ESP detection briefly to tolerate USB/NVMe asynchronous probing.
///
/// When `LoaderDevicePartUUID` is set, retries until the exact booted partition
/// finishes enumerating (preventing a faster internal NVMe ESP from shadowing a
/// slower USB stick) before falling back to generic GPT ESP scanning.
pub fn detect_booted_esp_with_retry(attempts: usize, delay_ms: u64) -> Option<BootedEsp> {
    let efivar_uuid = read_loader_device_part_uuid();
    let mut last_fallbacks = Vec::new();
    for attempt in 0..attempts {
        let (exact, fallbacks) = scan_esps(efivar_uuid.as_deref());
        if let Some(esp) = exact {
            return Some(esp);
        }
        if efivar_uuid.is_none() {
            if let Some(esp) = pick_fallback_esp(fallbacks) {
                return Some(esp);
            }
        } else {
            last_fallbacks = fallbacks;
        }
        if attempt + 1 < attempts {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
    }
    pick_fallback_esp(last_fallbacks)
}

/// Parse `/soft-bmc/config.env` (`KEY=VALUE`, optional quotes, `#` comments).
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
            "SOFTBMC_IPXE_URL" => cfg.ipxe_url = Some(val),
            "SOFTBMC_WAIT" => {
                cfg.wait = Some(val == "1" || val.eq_ignore_ascii_case("true"));
            }
            "SOFTBMC_STATIC_IP" => cfg.static_ip = Some(val),
            "SOFTBMC_GATEWAY" => cfg.gateway = Some(val),
            "SOFTBMC_DNS" => cfg.dns = Some(val),
            _ => {}
        }
    }
    cfg
}

/// Parse `/soft-bmc/wifi.env` supporting both `NETWORK`/`NETWORK_KEY`
/// (plus `NETOWRK_KEY` typo fallback) and `SOFTBMC_WIFI_SSID`/`SOFTBMC_WIFI_PSK`
/// plus optional `COUNTRY` / `SOFTBMC_WIFI_COUNTRY`.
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
            "NETWORK" | "SOFTBMC_WIFI_SSID" => ssid = Some(unquoted.to_string()),
            "NETWORK_KEY" | "NETOWRK_KEY" | "SOFTBMC_WIFI_PSK" => psk = Some(unquoted.to_string()),
            "COUNTRY" | "SOFTBMC_WIFI_COUNTRY" => {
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
    let mut out = String::from("ctrl_interface=/run/wpa_supplicant\nupdate_config=0\n");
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
    out.push_str("    key_mgmt=WPA-PSK SAE\n");
    out.push_str("    ieee80211w=1\n");
    out.push_str("    scan_ssid=1\n");
    out.push_str("}\n");
    out
}

/// Mount the given ESP partition read-only, read optional `/soft-bmc/config.env`,
/// `/soft-bmc/authorized_keys`, `/soft-bmc/wifi.env`, and
/// `/soft-bmc/wpa_supplicant.conf`, then unmount immediately.
pub fn read_esp_bootstrap_config(
    esp_part: &Path,
    mount_point: &Path,
) -> Result<EspBootstrapConfig, String> {
    mount_vfat_ro(esp_part, mount_point)?;
    let softbmc_dir = mount_point.join("soft-bmc");
    let cfg_path = softbmc_dir.join("config.env");
    let keys_path = softbmc_dir.join("authorized_keys");
    let wifi_path = softbmc_dir.join("wifi.env");
    let wpa_path = softbmc_dir.join("wpa_supplicant.conf");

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

    let _ = unmount_path(mount_point);
    Ok(cfg)
}

/// Read the `soft-bmc*.efi` UKI bytes from the local GPT ESP (mounting read-only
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
            "no soft-bmc UKI found under {}/EFI/Linux",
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

    #[test]
    fn parses_loader_device_part_uuid_utf16le() {
        let uuid = "4A67B082-0A4C-41CF-B6C7-440B29BB8C4F";
        let mut raw = vec![0x06, 0x00, 0x00, 0x00]; // EFI_VARIABLE_BOOTSERVICE_ACCESS | RUNTIME_ACCESS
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
            format_gpt_mixed_endian_guid(&GPT_ESP_TYPE_GUID),
            "c12a7328-f81f-11d2-ba4b-00a0c93ec93b"
        );
    }

    #[test]
    fn parses_gpt_part_name() {
        let mut buf = vec![0u8; 72];
        for (i, u) in "SOFTBMC-USB".encode_utf16().enumerate() {
            buf[i * 2..i * 2 + 2].copy_from_slice(&u.to_le_bytes());
        }
        assert_eq!(parse_gpt_part_name(&buf), "SOFTBMC-USB");
    }

    #[test]
    fn parses_config_env_with_comments_and_quotes() {
        let raw = r#"
# soft-bmc USB bootstrap config
SOFTBMC_IPXE_URL="http://192.0.2.10:8080/auto.ipxe"
SOFTBMC_WAIT=1
SOFTBMC_STATIC_IP='192.0.2.50/24'
SOFTBMC_GATEWAY=192.0.2.1
SOFTBMC_DNS=192.0.2.1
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
    }

    #[test]
    fn parses_wifi_env_standard_and_softbmc_formats() {
        let raw_a = "NETWORK=example-iot\nNETWORK_KEY=\"pass-with-spaces 123\"\n";
        let cfg_a = parse_wifi_env(raw_a).expect("should parse NETWORK/NETWORK_KEY");
        assert_eq!(cfg_a.ssid, "example-iot");
        assert_eq!(cfg_a.psk, "pass-with-spaces 123");
        assert_eq!(cfg_a.country, None);

        let raw_b = "# comment\nSOFTBMC_WIFI_SSID='lab-wifi'\nSOFTBMC_WIFI_PSK='secret-key'\nSOFTBMC_WIFI_COUNTRY=pl\n";
        let cfg_b = parse_wifi_env(raw_b).expect("should parse SOFTBMC_WIFI_*");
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

        let conf = render_wpa_supplicant_conf(&cfg);
        assert!(conf.contains("country=US"));
        assert!(conf.contains("ssid=\"my\\\"net\""));
        assert!(conf.contains("psk=\"super-secret-psk\""));
        assert!(conf.contains("key_mgmt=WPA-PSK SAE"));
        assert!(conf.contains("scan_ssid=1"));

        let hex_cfg = WifiConfig {
            ssid: "hex-net".to_string(),
            psk: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
            country: None,
        };
        let hex_conf = render_wpa_supplicant_conf(&hex_cfg);
        assert!(hex_conf.contains(&format!("psk={}\n", hex_cfg.psk)));
    }
}
