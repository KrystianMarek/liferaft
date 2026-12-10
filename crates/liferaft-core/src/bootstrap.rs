use crate::esp::{BootMediaStatus, DiskTransport};
use crate::gpt::parse_gpt_with_sector_size;
use crate::storage::{
    apply::{mount_rw, reread_partitions, verify_kernel_partition_geometry, wait_for_device},
    inspect::{
        attest_disk_esp, inspect_storage, partition_dev_path, probe_fs_signature, DiskInfo,
        EspAttestation, StorageState,
    },
    plan::StoragePolicy,
    resolve_bin, MIB,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const DEFAULT_ESP_SIZE_MIB: u64 = 512;
pub const MIN_ESP_SIZE_MIB: u64 = 256;
pub const MAX_ESP_SIZE_MIB: u64 = 4096;
pub const TARGET_ESP_PART_LABEL: &str = "EFI System Partition";
pub const TARGET_ESP_FS_LABEL: &str = "LIFERAFTESP";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootstrapInstallError {
    InvalidRequest(String),
    BootMediaNotUsb(String),
    BootedUsbProtected(String),
    PolicyViolation(String),
    VerificationFailed(String),
    ExecutionFailed(String),
}

impl std::fmt::Display for BootstrapInstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRequest(m)
            | Self::BootMediaNotUsb(m)
            | Self::BootedUsbProtected(m)
            | Self::PolicyViolation(m)
            | Self::VerificationFailed(m)
            | Self::ExecutionFailed(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for BootstrapInstallError {}

impl BootstrapInstallError {
    pub fn http_status(&self) -> &'static str {
        match self {
            Self::InvalidRequest(_) => "HTTP/1.1 400 Bad Request",
            Self::BootMediaNotUsb(_) | Self::BootedUsbProtected(_) | Self::PolicyViolation(_) => {
                "HTTP/1.1 422 Unprocessable Entity"
            }
            Self::VerificationFailed(_) | Self::ExecutionFailed(_) => {
                "HTTP/1.1 500 Internal Server Error"
            }
        }
    }

    pub fn error_code(&self) -> &'static str {
        match self {
            Self::InvalidRequest(_) => "invalid_request",
            Self::BootMediaNotUsb(_) => "boot_media_unproven",
            Self::BootedUsbProtected(_) => "booted_usb_protected",
            Self::PolicyViolation(_) => "policy_violation",
            Self::VerificationFailed(_) => "verification_failed",
            Self::ExecutionFailed(_) => "internal_error",
        }
    }
}

fn default_esp_size_mib() -> u64 {
    DEFAULT_ESP_SIZE_MIB
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BootstrapConfigOverrides {
    #[serde(default)]
    pub wait: Option<bool>,
    #[serde(default)]
    pub ipxe_url: Option<String>,
    #[serde(default)]
    pub static_ip: Option<String>,
    #[serde(default)]
    pub gateway: Option<String>,
    #[serde(default)]
    pub dns: Option<String>,
    #[serde(default)]
    pub download_timeout_secs: Option<u64>,
    #[serde(default)]
    pub local_boot_fallback: Option<bool>,
    #[serde(default)]
    pub local_boot_part_label: Option<String>,
    #[serde(default)]
    pub local_boot_lv: Option<String>,
    #[serde(default)]
    pub local_boot_manifest_sha256: Option<String>,
    #[serde(default)]
    pub allow_insecure_dev_api: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BootstrapInstallRequest {
    pub target_disk: String,
    #[serde(
        default = "default_esp_size_mib",
        rename = "espSizeMiB",
        alias = "espSizeMib"
    )]
    pub esp_size_mib: u64,
    #[serde(default)]
    pub wipe_existing: bool,
    #[serde(default = "default_true")]
    pub copy_pki: bool,
    #[serde(default)]
    pub copy_wifi: bool,
    #[serde(default)]
    pub copy_authorized_keys: bool,
    #[serde(default)]
    pub config_overrides: BootstrapConfigOverrides,
    #[serde(default)]
    pub protected_vgs: Vec<String>,
    #[serde(default)]
    pub protected_part_labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootstrapAssetDigest {
    pub rel_path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub struct CollectedBootstrapAssets {
    /// Files to write to the target FAT32 ESP, keyed by clean relative path
    /// (e.g. `EFI/BOOT/BOOTX64.EFI`, `EFI/Linux/liferaft-baremetal-prod.efi`).
    pub files: BTreeMap<String, Vec<u8>>,
    pub digests: Vec<BootstrapAssetDigest>,
    pub pki_present: bool,
    pub wifi_present: bool,
    pub authorized_keys_present: bool,
    pub board_firmware_present: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootstrapInstallPlan {
    pub source_usb_disk: String,
    pub source_usb_esp: String,
    pub target_disk: String,
    pub target_disk_name: String,
    pub target_transport: DiskTransport,
    pub target_size_bytes: u64,
    pub target_sector_size: u64,
    #[serde(rename = "espSizeMiB")]
    pub esp_size_mib: u64,
    pub target_esp_part_path: String,
    pub target_esp_part_label: String,
    pub target_esp_fs_label: String,
    pub wipe_existing: bool,
    pub target_had_existing_data: bool,
    pub pki_staged: bool,
    pub wifi_staged: bool,
    pub authorized_keys_staged: bool,
    #[serde(default)]
    pub board_firmware_staged: bool,
    pub actions: Vec<String>,
    pub assets: Vec<BootstrapAssetDigest>,
    pub synthesized_config_env: String,
    pub plan_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootstrapInstallReport {
    pub target_disk: String,
    pub target_esp_part_path: String,
    pub esp_attestation: EspAttestation,
    pub verified_files: Vec<BootstrapAssetDigest>,
    pub state_digest: String,
    pub storage_state: StorageState,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn validate_env_value(field: &str, value: &str) -> Result<String, BootstrapInstallError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(BootstrapInstallError::InvalidRequest(format!(
            "configOverrides.{field} cannot be empty"
        )));
    }
    if trimmed
        .chars()
        .any(|c| c == '\n' || c == '\r' || c == '\0' || c == '"' || c == '\\')
    {
        return Err(BootstrapInstallError::InvalidRequest(format!(
            "configOverrides.{field} contains disallowed characters (quotes, backslashes, or newlines)"
        )));
    }
    Ok(trimmed.to_string())
}

/// Synthesize deterministic `/liferaft/config.env` for the installed internal ESP.
///
/// Defaults `LIFERAFT_WAIT=1` so an installed host remains reachable in BMC mode
/// unless the caller explicitly sets `wait: false`. Never propagates
/// `LIFERAFT_ALLOW_INSECURE_DEV_API=1` unless explicitly requested.
pub fn synthesize_config_env(
    overrides: &BootstrapConfigOverrides,
) -> Result<String, BootstrapInstallError> {
    let mut lines = vec![
        "# liferaft internal ESP runtime configuration (installed by liferaft USB installer)"
            .to_string(),
        format!(
            "LIFERAFT_WAIT={}",
            if overrides.wait.unwrap_or(true) { 1 } else { 0 }
        ),
    ];

    if let Some(ref url) = overrides.ipxe_url {
        let v = validate_env_value("ipxeUrl", url)?;
        if !v.starts_with("http://") && !v.starts_with("https://") {
            return Err(BootstrapInstallError::InvalidRequest(format!(
                "configOverrides.ipxeUrl must start with http:// or https://, got '{v}'"
            )));
        }
        lines.push(format!("LIFERAFT_IPXE_URL=\"{v}\""));
    }
    if let Some(ref ip) = overrides.static_ip {
        let v = validate_env_value("staticIp", ip)?;
        lines.push(format!("LIFERAFT_STATIC_IP=\"{v}\""));
    }
    if let Some(ref gw) = overrides.gateway {
        let v = validate_env_value("gateway", gw)?;
        lines.push(format!("LIFERAFT_GATEWAY=\"{v}\""));
    }
    if let Some(ref dns) = overrides.dns {
        let v = validate_env_value("dns", dns)?;
        lines.push(format!("LIFERAFT_DNS=\"{v}\""));
    }
    if let Some(secs) = overrides.download_timeout_secs {
        if !(30..=7200).contains(&secs) {
            return Err(BootstrapInstallError::InvalidRequest(format!(
                "configOverrides.downloadTimeoutSecs must be between 30 and 7200, got {secs}"
            )));
        }
        lines.push(format!("LIFERAFT_DOWNLOAD_TIMEOUT_SECS={secs}"));
    }
    if let Some(fallback) = overrides.local_boot_fallback {
        lines.push(format!(
            "LIFERAFT_LOCAL_BOOT_FALLBACK={}",
            if fallback { 1 } else { 0 }
        ));
    }
    if overrides.local_boot_part_label.is_some() && overrides.local_boot_lv.is_some() {
        return Err(BootstrapInstallError::InvalidRequest(
            "configOverrides.localBootPartLabel and localBootLv are mutually exclusive".to_string(),
        ));
    }
    if let Some(ref lbl) = overrides.local_boot_part_label {
        let v = validate_env_value("localBootPartLabel", lbl)?;
        lines.push(format!("LIFERAFT_LOCAL_BOOT_PART_LABEL=\"{v}\""));
    }
    if let Some(ref lv) = overrides.local_boot_lv {
        let v = validate_env_value("localBootLv", lv)?;
        lines.push(format!("LIFERAFT_LOCAL_BOOT_LV=\"{v}\""));
    }
    if let Some(ref sha) = overrides.local_boot_manifest_sha256 {
        let v = validate_env_value("localBootManifestSha256", sha)?;
        if v.len() != 64 || !v.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(BootstrapInstallError::InvalidRequest(
                "configOverrides.localBootManifestSha256 must be a 64-char hex SHA-256".to_string(),
            ));
        }
        lines.push(format!(
            "LIFERAFT_LOCAL_BOOT_MANIFEST_SHA256=\"{}\"",
            v.to_ascii_lowercase()
        ));
    }
    if overrides.allow_insecure_dev_api == Some(true) {
        lines.push("LIFERAFT_ALLOW_INSECURE_DEV_API=1".to_string());
    }

    lines.push(String::new());
    Ok(lines.join("\n"))
}

fn read_regular_file_bytes(path: &Path) -> Result<Vec<u8>, BootstrapInstallError> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| {
        BootstrapInstallError::ExecutionFailed(format!("failed to stat {}: {e}", path.display()))
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(BootstrapInstallError::PolicyViolation(format!(
            "refusing non-regular file or symlink on source ESP: {}",
            path.display()
        )));
    }
    std::fs::read(path).map_err(|e| {
        BootstrapInstallError::ExecutionFailed(format!("failed to read {}: {e}", path.display()))
    })
}

/// Read and SHA-256 hash all required and opted-in bootstrap assets from a
/// mounted source USB ESP directory (`esp_root`), plus synthesize
/// `liferaft/config.env`.
pub fn collect_source_assets_from_dir(
    esp_root: &Path,
    req: &BootstrapInstallRequest,
) -> Result<CollectedBootstrapAssets, BootstrapInstallError> {
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();

    // 1) UEFI fallback bootloader (BOOTX64.EFI / BOOTAA64.EFI)
    let mut found_boot_efi = false;
    for boot_name in ["BOOTX64.EFI", "BOOTAA64.EFI"] {
        let rel = format!("EFI/BOOT/{boot_name}");
        let p = esp_root.join(&rel);
        if p.exists() {
            let bytes = read_regular_file_bytes(&p)?;
            if bytes.is_empty() {
                return Err(BootstrapInstallError::VerificationFailed(format!(
                    "source bootloader {rel} is empty"
                )));
            }
            files.insert(rel, bytes);
            found_boot_efi = true;
        }
    }
    if !found_boot_efi {
        return Err(BootstrapInstallError::VerificationFailed(format!(
            "source USB ESP {} is missing EFI/BOOT/BOOTX64.EFI or EFI/BOOT/BOOTAA64.EFI",
            esp_root.display()
        )));
    }

    // 2) Optional EFI/systemd/systemd-boot.efi
    let sd_boot_rel = "EFI/systemd/systemd-boot.efi".to_string();
    let sd_boot_path = esp_root.join(&sd_boot_rel);
    if sd_boot_path.exists() {
        let bytes = read_regular_file_bytes(&sd_boot_path)?;
        if !bytes.is_empty() {
            files.insert(sd_boot_rel, bytes);
        }
    }

    // 3) liferaft UKI image(s) under EFI/Linux/
    let efi_linux_dir = esp_root.join("EFI/Linux");
    let entries = std::fs::read_dir(&efi_linux_dir).map_err(|e| {
        BootstrapInstallError::VerificationFailed(format!(
            "source USB ESP is missing EFI/Linux directory ({}): {e}",
            efi_linux_dir.display()
        ))
    })?;
    let mut uki_names: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("liferaft-") && name.ends_with(".efi") {
            uki_names.push(name);
        }
    }
    uki_names.sort();
    if uki_names.is_empty() {
        return Err(BootstrapInstallError::VerificationFailed(format!(
            "source USB ESP {} contains no EFI/Linux/liferaft-*.efi UKI",
            esp_root.display()
        )));
    }
    for name in uki_names {
        let rel = format!("EFI/Linux/{name}");
        let bytes = read_regular_file_bytes(&esp_root.join(&rel))?;
        if bytes.is_empty() {
            return Err(BootstrapInstallError::VerificationFailed(format!(
                "source UKI {rel} is empty"
            )));
        }
        files.insert(rel, bytes);
    }

    // 4) loader/loader.conf (preserve from USB if present, else standard)
    let loader_conf_rel = "loader/loader.conf".to_string();
    let loader_conf_path = esp_root.join(&loader_conf_rel);
    let loader_bytes = if loader_conf_path.exists() {
        read_regular_file_bytes(&loader_conf_path)?
    } else {
        b"default liferaft-*.efi\ntimeout 0\nconsole-mode keep\n".to_vec()
    };
    files.insert(loader_conf_rel, loader_bytes);

    // 5) Synthesized /liferaft/config.env
    let config_env = synthesize_config_env(&req.config_overrides)?;
    files.insert("liferaft/config.env".to_string(), config_env.into_bytes());

    // 6) Optional /liferaft/pki/{ca.crt,node.crt,node.key} (fail closed on partial bundle)
    let mut pki_present = false;
    if req.copy_pki {
        let pki_dir = esp_root.join("liferaft/pki");
        if pki_dir.exists() {
            let ca_path = if pki_dir.join("ca.crt").exists() {
                Some(pki_dir.join("ca.crt"))
            } else if pki_dir.join("ca.pem").exists() {
                Some(pki_dir.join("ca.pem"))
            } else {
                None
            };
            let cert_path = pki_dir.join("node.crt");
            let key_path = pki_dir.join("node.key");
            let has_any = ca_path.is_some() || cert_path.exists() || key_path.exists();
            if has_any {
                let ca_path = ca_path.ok_or_else(|| {
                    BootstrapInstallError::VerificationFailed(
                        "partial PKI bundle on source USB ESP: missing ca.crt/ca.pem".to_string(),
                    )
                })?;
                if !cert_path.exists() || !key_path.exists() {
                    return Err(BootstrapInstallError::VerificationFailed(
                        "partial PKI bundle on source USB ESP: missing node.crt or node.key"
                            .to_string(),
                    ));
                }
                let ca_bytes = read_regular_file_bytes(&ca_path)?;
                let cert_bytes = read_regular_file_bytes(&cert_path)?;
                let key_bytes = read_regular_file_bytes(&key_path)?;
                if ca_bytes.is_empty() || cert_bytes.is_empty() || key_bytes.is_empty() {
                    return Err(BootstrapInstallError::VerificationFailed(
                        "empty PKI file on source USB ESP".to_string(),
                    ));
                }
                files.insert("liferaft/pki/ca.crt".to_string(), ca_bytes);
                files.insert("liferaft/pki/node.crt".to_string(), cert_bytes);
                files.insert("liferaft/pki/node.key".to_string(), key_bytes);
                pki_present = true;
            }
        }
    }

    // 7) Optional Wi-Fi credentials (opt-in)
    let mut wifi_present = false;
    if req.copy_wifi {
        for rel in ["liferaft/wifi.env", "liferaft/wpa_supplicant.conf"] {
            let p = esp_root.join(rel);
            if p.exists() {
                let bytes = read_regular_file_bytes(&p)?;
                if !bytes.is_empty() {
                    files.insert(rel.to_string(), bytes);
                    wifi_present = true;
                }
            }
        }
    }

    // 8) Optional SSH authorized_keys (opt-in)
    let mut authorized_keys_present = false;
    if req.copy_authorized_keys {
        let rel = "liferaft/authorized_keys";
        let p = esp_root.join(rel);
        if p.exists() {
            let bytes = read_regular_file_bytes(&p)?;
            if !bytes.is_empty() {
                files.insert(rel.to_string(), bytes);
                authorized_keys_present = true;
            }
        }
    }

    // 9) Optional Raspberry Pi 5 board firmware files on ESP root
    // (config.txt, u-boot.bin, bcm2712*.dtb / *.dtb, overlays/*.dtbo + overlay_map.dtb)
    // so NVMe Partition 1 can cold-boot directly without the microSD card inserted.
    let mut board_firmware_present = false;
    let config_txt_path = esp_root.join("config.txt");
    let uboot_bin_path = esp_root.join("u-boot.bin");
    if config_txt_path.exists() || uboot_bin_path.exists() {
        if !config_txt_path.exists() || !uboot_bin_path.exists() {
            return Err(BootstrapInstallError::VerificationFailed(
                "partial board firmware bundle on source ESP: both config.txt and u-boot.bin are required"
                    .to_string(),
            ));
        }
        for rel in ["config.txt", "u-boot.bin"] {
            let bytes = read_regular_file_bytes(&esp_root.join(rel))?;
            if bytes.is_empty() {
                return Err(BootstrapInstallError::VerificationFailed(format!(
                    "source board firmware file {rel} is empty"
                )));
            }
            files.insert(rel.to_string(), bytes);
        }

        let root_entries = std::fs::read_dir(esp_root).map_err(|e| {
            BootstrapInstallError::ExecutionFailed(format!(
                "failed to list source ESP root {}: {e}",
                esp_root.display()
            ))
        })?;
        let mut dtb_names: Vec<String> = Vec::new();
        for entry in root_entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.ends_with(".dtb") {
                dtb_names.push(name);
            }
        }
        dtb_names.sort();
        if dtb_names.is_empty() {
            return Err(BootstrapInstallError::VerificationFailed(format!(
                "source board firmware ESP {} contains config.txt + u-boot.bin but no *.dtb files",
                esp_root.display()
            )));
        }
        for name in dtb_names {
            let bytes = read_regular_file_bytes(&esp_root.join(&name))?;
            if bytes.is_empty() {
                return Err(BootstrapInstallError::VerificationFailed(format!(
                    "source DTB {name} is empty"
                )));
            }
            files.insert(name, bytes);
        }

        let overlays_dir = esp_root.join("overlays");
        if overlays_dir.is_dir() {
            let overlay_entries = std::fs::read_dir(&overlays_dir).map_err(|e| {
                BootstrapInstallError::ExecutionFailed(format!(
                    "failed to list overlays dir {}: {e}",
                    overlays_dir.display()
                ))
            })?;
            let mut overlay_names: Vec<String> = Vec::new();
            for entry in overlay_entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.ends_with(".dtbo") || name == "overlay_map.dtb" {
                    overlay_names.push(name);
                }
            }
            overlay_names.sort();
            for name in overlay_names {
                let rel = format!("overlays/{name}");
                let bytes = read_regular_file_bytes(&esp_root.join(&rel))?;
                if !bytes.is_empty() {
                    files.insert(rel, bytes);
                }
            }
        }
        board_firmware_present = true;
    }

    let digests = files
        .iter()
        .map(|(rel_path, bytes)| BootstrapAssetDigest {
            rel_path: rel_path.clone(),
            size_bytes: bytes.len() as u64,
            sha256: sha256_hex(bytes),
        })
        .collect();

    Ok(CollectedBootstrapAssets {
        files,
        digests,
        pki_present,
        wifi_present,
        authorized_keys_present,
        board_firmware_present,
    })
}

fn disk_matches_pv(disk: &DiskInfo, pv_name: &str) -> bool {
    if pv_name == disk.path {
        return true;
    }
    if disk.partitions.iter().any(|p| p.path == pv_name) {
        return true;
    }
    // Also match partition prefix (e.g. /dev/nvme0n1p1 or /dev/sda1)
    let prefix = if disk
        .path
        .chars()
        .last()
        .map(|c| c.is_ascii_digit())
        .unwrap_or(false)
    {
        format!("{}p", disk.path)
    } else {
        disk.path.clone()
    };
    pv_name.starts_with(&prefix)
        && pv_name[prefix.len()..].chars().all(|c| c.is_ascii_digit())
        && !pv_name[prefix.len()..].is_empty()
}

fn is_booted_usb_disk(disk: &DiskInfo, esp: &crate::esp::BootedEsp) -> bool {
    disk.path == esp.disk_path.to_string_lossy()
        || disk
            .disk_guid
            .as_deref()
            .map(|g| g.eq_ignore_ascii_case(&esp.disk_guid) && !esp.disk_guid.is_empty())
            .unwrap_or(false)
        || disk
            .partitions
            .iter()
            .any(|p| p.part_uuid.eq_ignore_ascii_case(&esp.part_uuid) && !esp.part_uuid.is_empty())
}

/// Select the internal non-removable target disk for USB auto-installation.
///
/// Always excludes the booted USB disk, removable disks, and USB-transport disks.
/// When `configured_disk` is omitted, succeeds only when there is exactly one
/// eligible internal disk (failing closed on 0 or >1 ambiguous disks).
pub fn select_install_target_disk<'a>(
    state: &'a StorageState,
    boot_media: &BootMediaStatus,
    configured_disk: Option<&str>,
) -> Result<&'a DiskInfo, BootstrapInstallError> {
    if !state.probe_complete {
        return Err(BootstrapInstallError::PolicyViolation(format!(
            "storage probes are incomplete; refusing USB install ({})",
            state.probes.summary_errors().join("; ")
        )));
    }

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

    if let Some(explicit) = configured_disk.map(str::trim).filter(|s| !s.is_empty()) {
        let disk = state
            .disks
            .iter()
            .find(|d| d.path == explicit)
            .ok_or_else(|| {
                BootstrapInstallError::InvalidRequest(format!(
                    "configured LIFERAFT_INSTALL_DISK '{explicit}' not found in inspected storage inventory"
                ))
            })?;
        if is_booted_usb_disk(disk, esp) {
            return Err(BootstrapInstallError::BootedUsbProtected(format!(
                "refusing to install onto booted USB bootstrap disk {}",
                disk.path
            )));
        }
        if disk.transport == DiskTransport::Usb || disk.removable {
            return Err(BootstrapInstallError::PolicyViolation(format!(
                "refusing to install onto removable/USB disk {} (transport={}, removable={})",
                disk.path,
                disk.transport.as_str(),
                disk.removable
            )));
        }
        return Ok(disk);
    }

    let candidates: Vec<&DiskInfo> = state
        .disks
        .iter()
        .filter(|d| {
            !is_booted_usb_disk(d, esp) && d.transport != DiskTransport::Usb && !d.removable
        })
        .collect();

    match candidates.len() {
        0 => Err(BootstrapInstallError::PolicyViolation(
            "no eligible internal non-removable disk found for USB install".to_string(),
        )),
        1 => Ok(candidates[0]),
        _ => {
            let list = candidates
                .iter()
                .map(|d| {
                    format!(
                        "{}({},{:.1}GiB)",
                        d.path,
                        d.transport.as_str(),
                        d.size_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            Err(BootstrapInstallError::PolicyViolation(format!(
                "multiple internal disks detected ({list}); set LIFERAFT_INSTALL_DISK=/dev/... to select one explicitly"
            )))
        }
    }
}

/// Pure, side-effect-free planner for USB-to-internal-disk `liferaft`
/// Partition 1 ESP initialization.
pub fn plan_bootstrap_install(
    req: &BootstrapInstallRequest,
    state: &StorageState,
    boot_media: &BootMediaStatus,
    baseline_policy: &StoragePolicy,
    collected_assets: &CollectedBootstrapAssets,
    target_raw_fs_signature: Option<&str>,
) -> Result<BootstrapInstallPlan, BootstrapInstallError> {
    if !state.probe_complete {
        return Err(BootstrapInstallError::PolicyViolation(format!(
            "storage probes are incomplete; refusing bootstrap install ({})",
            state.probes.summary_errors().join("; ")
        )));
    }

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

    let target_disk_str = req.target_disk.trim();
    if target_disk_str.is_empty() || !target_disk_str.starts_with("/dev/") {
        return Err(BootstrapInstallError::InvalidRequest(format!(
            "targetDisk must be an absolute /dev/... block device path, got '{target_disk_str}'"
        )));
    }

    if !(MIN_ESP_SIZE_MIB..=MAX_ESP_SIZE_MIB).contains(&req.esp_size_mib) {
        return Err(BootstrapInstallError::InvalidRequest(format!(
            "espSizeMiB must be between {MIN_ESP_SIZE_MIB} and {MAX_ESP_SIZE_MIB}, got {}",
            req.esp_size_mib
        )));
    }

    let disk = state
        .disks
        .iter()
        .find(|d| d.path == target_disk_str)
        .ok_or_else(|| {
            BootstrapInstallError::InvalidRequest(format!(
                "target disk {target_disk_str} not found in inspected storage inventory"
            ))
        })?;

    // Never allow targeting the booted USB disk (by path, disk GUID, or ESP PARTUUID).
    let is_booted_usb = disk.path == esp.disk_path.to_string_lossy()
        || disk
            .disk_guid
            .as_deref()
            .map(|g| g.eq_ignore_ascii_case(&esp.disk_guid) && !esp.disk_guid.is_empty())
            .unwrap_or(false)
        || disk
            .partitions
            .iter()
            .any(|p| p.part_uuid.eq_ignore_ascii_case(&esp.part_uuid) && !esp.part_uuid.is_empty());
    if is_booted_usb {
        return Err(BootstrapInstallError::BootedUsbProtected(format!(
            "refusing to install onto booted USB bootstrap disk {}",
            disk.path
        )));
    }

    // Refuse USB or removable target disks.
    if disk.transport == DiskTransport::Usb || disk.removable {
        return Err(BootstrapInstallError::PolicyViolation(format!(
            "refusing to install onto removable/USB disk {} (transport={}, removable={})",
            disk.path,
            disk.transport.as_str(),
            disk.removable
        )));
    }

    // Check minimum size: 1 MiB start alignment + esp_size_mib + 3 MiB backup GPT headroom.
    let min_disk_bytes = (req.esp_size_mib + 4).saturating_mul(MIB);
    if disk.size_bytes < min_disk_bytes {
        return Err(BootstrapInstallError::PolicyViolation(format!(
            "target disk {} ({} MiB) is smaller than minimum required {} MiB for a {} MiB ESP",
            disk.path,
            disk.size_bytes / MIB,
            min_disk_bytes / MIB,
            req.esp_size_mib
        )));
    }

    // Gather merged protection sets (protected VGs & partition labels are NEVER wiped).
    let mut protected_vgs: BTreeSet<String> = baseline_policy
        .protected_vgs
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    for vg in &req.protected_vgs {
        if !vg.trim().is_empty() {
            protected_vgs.insert(vg.trim().to_ascii_lowercase());
        }
    }
    let mut protected_labels: BTreeSet<String> = baseline_policy
        .protected_part_labels
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    for lbl in &req.protected_part_labels {
        if !lbl.trim().is_empty() {
            protected_labels.insert(lbl.trim().to_ascii_lowercase());
        }
    }

    // Check protected VGs residing on target disk.
    let mut disk_pvs: Vec<String> = Vec::new();
    for pv in &state.pvs {
        if disk_matches_pv(disk, &pv.pv_name) {
            disk_pvs.push(format!("{} (vg={})", pv.pv_name, pv.vg_name));
            if !pv.vg_name.is_empty() && protected_vgs.contains(&pv.vg_name.to_ascii_lowercase()) {
                return Err(BootstrapInstallError::PolicyViolation(format!(
                    "target disk {} hosts protected LVM volume group '{}' on {}",
                    disk.path, pv.vg_name, pv.pv_name
                )));
            }
        }
    }

    // Check protected partition labels on target disk.
    for part in &disk.partitions {
        if !part.name.is_empty() && protected_labels.contains(&part.name.to_ascii_lowercase()) {
            return Err(BootstrapInstallError::PolicyViolation(format!(
                "target disk {} contains protected partition '{}' ({})",
                disk.path, part.name, part.path
            )));
        }
    }

    let target_had_existing_data = disk.has_gpt
        || !disk.partitions.is_empty()
        || !disk_pvs.is_empty()
        || target_raw_fs_signature.is_some();

    if target_had_existing_data && !req.wipe_existing {
        return Err(BootstrapInstallError::PolicyViolation(format!(
            "target disk {} is not empty (hasGpt={}, partitions={}, pvs={}, rawSig={:?}); set wipeExisting=true to explicitly wipe it",
            disk.path,
            disk.has_gpt,
            disk.partitions.len(),
            disk_pvs.len(),
            target_raw_fs_signature
        )));
    }

    let synthesized_config_env = synthesize_config_env(&req.config_overrides)?;
    let target_esp_part_path = partition_dev_path(&disk.name, 1);

    let actions = vec![
        format!(
            "sgdisk --clear --new=1:2048:+{}M --typecode=1:EF00 --change-name=1:\"{}\" {}",
            req.esp_size_mib, TARGET_ESP_PART_LABEL, disk.path
        ),
        format!("ioctl(BLKRRPART) and verify GPT CRC32 + sysfs geometry on {}", disk.path),
        format!(
            "mkfs.vfat -F 32 -s 8 -n {} {}",
            TARGET_ESP_FS_LABEL, target_esp_part_path
        ),
        format!(
            "mount {}, stage {} verified files (pki={}, wifi={}, authorizedKeys={}), verify SHA-256, sync, umount",
            target_esp_part_path,
            collected_assets.digests.len(),
            collected_assets.pki_present,
            collected_assets.wifi_present,
            collected_assets.authorized_keys_present
        ),
        format!(
            "attest Partition 1 raw SHA-256 on {} via attest_disk_esp()",
            disk.path
        ),
    ];

    let mut plan = BootstrapInstallPlan {
        source_usb_disk: esp.disk_path.to_string_lossy().to_string(),
        source_usb_esp: esp.part_path.to_string_lossy().to_string(),
        target_disk: disk.path.clone(),
        target_disk_name: disk.name.clone(),
        target_transport: disk.transport,
        target_size_bytes: disk.size_bytes,
        target_sector_size: disk.sector_size.max(512),
        esp_size_mib: req.esp_size_mib,
        target_esp_part_path,
        target_esp_part_label: TARGET_ESP_PART_LABEL.to_string(),
        target_esp_fs_label: TARGET_ESP_FS_LABEL.to_string(),
        wipe_existing: req.wipe_existing,
        target_had_existing_data,
        pki_staged: collected_assets.pki_present,
        wifi_staged: collected_assets.wifi_present,
        authorized_keys_staged: collected_assets.authorized_keys_present,
        board_firmware_staged: collected_assets.board_firmware_present,
        actions,
        assets: collected_assets.digests.clone(),
        synthesized_config_env,
        plan_digest: String::new(),
    };
    plan.plan_digest = compute_bootstrap_plan_digest(&plan);
    Ok(plan)
}

pub fn compute_bootstrap_plan_digest(plan: &BootstrapInstallPlan) -> String {
    let mut clone = plan.clone();
    clone.plan_digest.clear();
    let bytes = serde_json::to_vec(&clone).unwrap_or_default();
    sha256_hex(&bytes)
}

/// Write every file in `files` under `dst_root`, flush to disk, and re-read
/// each written file to verify its SHA-256 matches the source bytes bit-for-bit.
pub fn write_and_verify_esp_tree(
    dst_root: &Path,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<Vec<BootstrapAssetDigest>, BootstrapInstallError> {
    let mut verified = Vec::with_capacity(files.len());
    for (rel_path, expected_bytes) in files {
        if rel_path.is_empty()
            || rel_path.starts_with('/')
            || rel_path
                .split('/')
                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        {
            return Err(BootstrapInstallError::InvalidRequest(format!(
                "invalid relative ESP path '{rel_path}'"
            )));
        }
        let target = dst_root.join(rel_path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                BootstrapInstallError::ExecutionFailed(format!(
                    "failed to create directory {}: {e}",
                    parent.display()
                ))
            })?;
        }
        let mut f = std::fs::File::create(&target).map_err(|e| {
            BootstrapInstallError::ExecutionFailed(format!(
                "failed to create {}: {e}",
                target.display()
            ))
        })?;
        f.write_all(expected_bytes).map_err(|e| {
            BootstrapInstallError::ExecutionFailed(format!(
                "failed to write {}: {e}",
                target.display()
            ))
        })?;
        f.sync_all().map_err(|e| {
            BootstrapInstallError::ExecutionFailed(format!(
                "failed to sync {}: {e}",
                target.display()
            ))
        })?;
        drop(f);

        let actual_bytes = std::fs::read(&target).map_err(|e| {
            BootstrapInstallError::VerificationFailed(format!(
                "failed to re-read {} for verification: {e}",
                target.display()
            ))
        })?;
        let expected_sha = sha256_hex(expected_bytes);
        let actual_sha = sha256_hex(&actual_bytes);
        if actual_sha != expected_sha {
            return Err(BootstrapInstallError::VerificationFailed(format!(
                "SHA-256 verification mismatch on {rel_path}: expected {expected_sha}, got {actual_sha}"
            )));
        }
        verified.push(BootstrapAssetDigest {
            rel_path: rel_path.clone(),
            size_bytes: actual_bytes.len() as u64,
            sha256: actual_sha,
        });
    }
    Ok(verified)
}

/// Probe raw disk block signature (outside GPT) to detect unpartitioned filesystems
/// or LVM PVs directly on the raw block device.
pub fn probe_raw_disk_signature(disk_path: &Path) -> Option<String> {
    let (sig, _status) = probe_fs_signature(disk_path);
    sig
}

struct MountGuard {
    mount_point: PathBuf,
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        let _ = crate::boot_target::unmount_boot_source(&self.mount_point);
        let _ = std::fs::remove_dir(&self.mount_point);
    }
}

fn run_cmd(bin: &str, args: &[String]) -> Result<(), BootstrapInstallError> {
    let resolved = resolve_bin(bin);
    let out = Command::new(&resolved).args(args).output().map_err(|e| {
        BootstrapInstallError::ExecutionFailed(format!(
            "failed to spawn {resolved} {:?}: {e}",
            args
        ))
    })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(BootstrapInstallError::ExecutionFailed(format!(
            "{resolved} {:?} failed (exit {:?}): stdout='{}' stderr='{}'",
            args,
            out.status.code(),
            stdout.trim(),
            stderr.trim()
        )));
    }
    Ok(())
}

/// Execute a validated `BootstrapInstallPlan` against the live Linux target disk:
/// create GPT Partition 1 ESP (`EFI System Partition`), strict `BLKRRPART` +
/// GPT CRC32/sysfs verification, `mkfs.vfat -F 32 -s 8 -n LIFERAFTESP`, copy &
/// SHA-256 verify all EFI/UKI/PKI/config files, sync/umount, and attest Partition 1.
/// Zero the first 1 MiB of each existing partition on `target_disk` so old LVM PV
/// labels or filesystem superblocks cannot reappear if a later layout reuses the
/// same starting LBA.
fn wipe_existing_partition_headers(target_disk: &str) {
    use std::io::{Seek, SeekFrom};
    if let Ok(state) = inspect_storage() {
        if let Some(disk) = state.disks.iter().find(|d| d.path == target_disk) {
            if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(target_disk) {
                let zeros = vec![0u8; MIB as usize];
                for part in &disk.partitions {
                    let len = (part.size_bytes.min(MIB)) as usize;
                    if len > 0 && f.seek(SeekFrom::Start(part.start_byte)).is_ok() {
                        let _ = f.write_all(&zeros[..len]);
                    }
                }
                let _ = f.sync_all();
            }
        }
    }
}

pub fn execute_bootstrap_install_live(
    plan: &BootstrapInstallPlan,
    assets: &CollectedBootstrapAssets,
) -> Result<BootstrapInstallReport, BootstrapInstallError> {
    // 0) Wipe existing partition superblocks/LVM PV headers and zap stale GPT/MBR tables
    if plan.target_had_existing_data {
        wipe_existing_partition_headers(&plan.target_disk);
    }
    let _ = run_cmd(
        "sgdisk",
        &["--zap-all".to_string(), plan.target_disk.clone()],
    );

    // 1) Create clean GPT with Partition 1 ESP (1 MiB aligned, 512 MiB default, EF00)
    run_cmd(
        "sgdisk",
        &[
            "--clear".to_string(),
            format!("--new=1:2048:+{}M", plan.esp_size_mib),
            "--typecode=1:EF00".to_string(),
            format!("--change-name=1:{}", plan.target_esp_part_label),
            plan.target_disk.clone(),
        ],
    )?;

    // 2) Strict kernel partition table reread + wait for Partition 1 device node
    reread_partitions(&plan.target_disk).map_err(BootstrapInstallError::ExecutionFailed)?;
    wait_for_device(&plan.target_esp_part_path).map_err(BootstrapInstallError::ExecutionFailed)?;

    // 3) Verify primary/backup GPT CRC32 and kernel sysfs geometry
    let parsed = parse_gpt_with_sector_size(Path::new(&plan.target_disk), plan.target_sector_size)
        .map_err(|e| {
            BootstrapInstallError::VerificationFailed(format!(
                "post-sgdisk GPT verification failed on {}: {e}",
                plan.target_disk
            ))
        })?
        .ok_or_else(|| {
            BootstrapInstallError::VerificationFailed(format!(
                "post-sgdisk GPT header missing on {}",
                plan.target_disk
            ))
        })?;
    if !parsed.primary.header_crc32_valid
        || !parsed.primary.entries_crc32_valid
        || !parsed.backup_valid
    {
        return Err(BootstrapInstallError::VerificationFailed(format!(
            "post-sgdisk GPT CRC32 invalid on {} (primary_hdr={}, primary_entries={}, backup={}, errors={:?})",
            plan.target_disk,
            parsed.primary.header_crc32_valid,
            parsed.primary.entries_crc32_valid,
            parsed.backup_valid,
            parsed.errors
        )));
    }
    let part1 = parsed
        .entries
        .iter()
        .find(|p| p.number == 1)
        .ok_or_else(|| {
            BootstrapInstallError::VerificationFailed(format!(
                "Partition 1 missing from GPT on {} after sgdisk",
                plan.target_disk
            ))
        })?;
    let expected_start_byte = part1.start_lba.saturating_mul(plan.target_sector_size);
    let expected_size_bytes = part1
        .end_lba
        .saturating_sub(part1.start_lba)
        .saturating_add(1)
        .saturating_mul(plan.target_sector_size);
    verify_kernel_partition_geometry(
        &plan.target_disk_name,
        1,
        &plan.target_esp_part_path,
        expected_start_byte,
        expected_size_bytes,
    )
    .map_err(BootstrapInstallError::VerificationFailed)?;

    // 4) Format Partition 1 as 4 KiB-cluster FAT32 ESP
    run_cmd(
        "mkfs.vfat",
        &[
            "-F".to_string(),
            "32".to_string(),
            "-s".to_string(),
            "8".to_string(),
            "-n".to_string(),
            plan.target_esp_fs_label.clone(),
            plan.target_esp_part_path.clone(),
        ],
    )?;

    // 5) Mount Partition 1 privately, write & verify every file's SHA-256, sync, unmount
    let mnt_dir = PathBuf::from("/run/liferaft-bootstrap-target");
    mount_rw(&plan.target_esp_part_path, &mnt_dir, "vfat")
        .map_err(BootstrapInstallError::ExecutionFailed)?;
    let verified_files = {
        let _guard = MountGuard {
            mount_point: mnt_dir.clone(),
        };
        let verified = write_and_verify_esp_tree(&mnt_dir, &assets.files)?;
        #[cfg(target_os = "linux")]
        unsafe {
            libc::sync();
        }
        verified
    };
    #[cfg(target_os = "linux")]
    unsafe {
        libc::sync();
    }

    // 6) Attest the newly installed Partition 1 ESP raw SHA-256
    let (_table, esp_attestation) = attest_disk_esp(
        Path::new(&plan.target_disk),
        &plan.target_disk_name,
        plan.target_sector_size,
    )
    .map_err(|e| {
        BootstrapInstallError::VerificationFailed(format!(
            "failed to attest newly installed Partition 1 ESP on {}: {e}",
            plan.target_disk
        ))
    })?;
    if !esp_attestation.is_attested() {
        return Err(BootstrapInstallError::VerificationFailed(format!(
            "Partition 1 ESP attestation failed on {}: {:?}",
            plan.target_disk, esp_attestation.observation_error
        )));
    }

    // 7) Re-inspect live storage to return fresh state + digest
    let storage_state = inspect_storage().map_err(BootstrapInstallError::ExecutionFailed)?;
    let state_digest = storage_state.state_digest();

    Ok(BootstrapInstallReport {
        target_disk: plan.target_disk.clone(),
        target_esp_part_path: plan.target_esp_part_path.clone(),
        esp_attestation,
        verified_files,
        state_digest,
        storage_state,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::esp::BootedEsp;
    use crate::storage::inspect::{FsProbeStatus, GptPartInfo, PvInfo, StorageProbes};

    fn usb_boot_media() -> BootMediaStatus {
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
                matched_by: "LoaderDevicePartUUID".to_string(),
            },
        }
    }

    fn base_state_with_usb_and_blank_nvme() -> StorageState {
        StorageState {
            probe_complete: true,
            probes: StorageProbes::default(),
            disks: vec![
                DiskInfo {
                    path: "/dev/sda".to_string(),
                    name: "sda".to_string(),
                    size_bytes: 520 * MIB,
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
                        name: "LIFERAFT-USB".to_string(),
                        type_guid: "C12A7328-F81F-11D2-BA4B-00A0C93EC93B".to_string(),
                        part_uuid: "22222222-2222-2222-2222-222222222222".to_string(),
                        start_lba: 2048,
                        end_lba: 1050623,
                        start_byte: 2048 * 512,
                        end_byte: 1050624 * 512 - 1,
                        size_bytes: 512 * MIB,
                        is_esp: true,
                        detected_fs: Some("vfat".to_string()),
                        fs_probe_status: FsProbeStatus::Probed,
                    }],
                },
                DiskInfo {
                    path: "/dev/nvme0n1".to_string(),
                    name: "nvme0n1".to_string(),
                    size_bytes: 2048 * MIB,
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
        }
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(prefix: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "liferaft-bootstrap-{prefix}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_mock_usb_esp_dir(with_pki: bool) -> TestDir {
        let dir = TestDir::new("usb-esp");
        std::fs::create_dir_all(dir.path().join("EFI/BOOT")).unwrap();
        std::fs::create_dir_all(dir.path().join("EFI/systemd")).unwrap();
        std::fs::create_dir_all(dir.path().join("EFI/Linux")).unwrap();
        std::fs::create_dir_all(dir.path().join("loader")).unwrap();
        std::fs::write(dir.path().join("EFI/BOOT/BOOTX64.EFI"), b"fake-bootx64").unwrap();
        std::fs::write(
            dir.path().join("EFI/systemd/systemd-boot.efi"),
            b"fake-sd-boot",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("EFI/Linux/liferaft-baremetal-prod.efi"),
            b"fake-prod-uki",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("loader/loader.conf"),
            b"default liferaft-*.efi\ntimeout 0\n",
        )
        .unwrap();
        if with_pki {
            std::fs::create_dir_all(dir.path().join("liferaft/pki")).unwrap();
            std::fs::write(dir.path().join("liferaft/pki/ca.crt"), b"CA-PEM").unwrap();
            std::fs::write(dir.path().join("liferaft/pki/node.crt"), b"NODE-CRT").unwrap();
            std::fs::write(dir.path().join("liferaft/pki/node.key"), b"NODE-KEY").unwrap();
        }
        dir
    }

    fn default_req(target: &str) -> BootstrapInstallRequest {
        BootstrapInstallRequest {
            target_disk: target.to_string(),
            esp_size_mib: 512,
            wipe_existing: false,
            copy_pki: true,
            copy_wifi: false,
            copy_authorized_keys: false,
            config_overrides: BootstrapConfigOverrides::default(),
            protected_vgs: vec![],
            protected_part_labels: vec![],
        }
    }

    #[test]
    fn plan_succeeds_for_blank_nvme_and_is_deterministic() {
        let usb_dir = make_mock_usb_esp_dir(true);
        let req = default_req("/dev/nvme0n1");
        let assets = collect_source_assets_from_dir(usb_dir.path(), &req).unwrap();
        assert!(assets.pki_present);
        let state = base_state_with_usb_and_blank_nvme();
        let p1 = plan_bootstrap_install(
            &req,
            &state,
            &usb_boot_media(),
            &StoragePolicy::default(),
            &assets,
            None,
        )
        .unwrap();
        let p2 = plan_bootstrap_install(
            &req,
            &state,
            &usb_boot_media(),
            &StoragePolicy::default(),
            &assets,
            None,
        )
        .unwrap();
        assert_eq!(p1.plan_digest, p2.plan_digest);
        assert_eq!(p1.target_esp_part_path, "/dev/nvme0n1p1");
        assert_eq!(p1.target_esp_part_label, "EFI System Partition");
        assert!(p1.pki_staged);
        assert!(!p1.synthesized_config_env.contains("ALLOW_INSECURE_DEV_API"));
    }

    #[test]
    fn refuses_booted_usb_disk_with_422() {
        let usb_dir = make_mock_usb_esp_dir(true);
        let req = default_req("/dev/sda");
        let assets = collect_source_assets_from_dir(usb_dir.path(), &req).unwrap();
        let err = plan_bootstrap_install(
            &req,
            &base_state_with_usb_and_blank_nvme(),
            &usb_boot_media(),
            &StoragePolicy::default(),
            &assets,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, BootstrapInstallError::BootedUsbProtected(_)));
        assert_eq!(err.error_code(), "booted_usb_protected");
    }

    #[test]
    fn refuses_non_usb_boot_media() {
        let usb_dir = make_mock_usb_esp_dir(false);
        let req = default_req("/dev/nvme0n1");
        let assets = collect_source_assets_from_dir(usb_dir.path(), &req).unwrap();
        let normal_boot = BootMediaStatus::Proven {
            esp: BootedEsp {
                disk_name: "vda".to_string(),
                disk_path: PathBuf::from("/dev/vda"),
                disk_guid: "33333333-3333-3333-3333-333333333333".to_string(),
                part_path: PathBuf::from("/dev/vda1"),
                part_name: "EFI System Partition".to_string(),
                part_uuid: "44444444-4444-4444-4444-444444444444".to_string(),
                sector_size: 512,
                removable: false,
                transport: DiskTransport::Virtio,
                is_usb_bootstrap: false,
                matched_by: "LoaderDevicePartUUID".to_string(),
            },
        };
        let err = plan_bootstrap_install(
            &req,
            &base_state_with_usb_and_blank_nvme(),
            &normal_boot,
            &StoragePolicy::default(),
            &assets,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, BootstrapInstallError::BootMediaNotUsb(_)));
    }

    #[test]
    fn refuses_non_empty_disk_unless_wipe_existing_and_always_refuses_protected_vg() {
        let usb_dir = make_mock_usb_esp_dir(false);
        let mut req = default_req("/dev/nvme0n1");
        let assets = collect_source_assets_from_dir(usb_dir.path(), &req).unwrap();

        let mut state = base_state_with_usb_and_blank_nvme();
        state.disks[1].has_gpt = true;
        state.disks[1].partitions.push(GptPartInfo {
            number: 1,
            path: "/dev/nvme0n1p1".to_string(),
            name: "existing-data".to_string(),
            type_guid: "0FC63DAF-8483-4772-8E79-3D69D8477DE4".to_string(),
            part_uuid: "55555555-5555-5555-5555-555555555555".to_string(),
            start_lba: 2048,
            end_lba: 100000,
            start_byte: 2048 * 512,
            end_byte: 100001 * 512 - 1,
            size_bytes: 48 * MIB,
            is_esp: false,
            detected_fs: Some("ext4".to_string()),
            fs_probe_status: FsProbeStatus::Probed,
        });

        // Without wipeExisting -> refused
        let err = plan_bootstrap_install(
            &req,
            &state,
            &usb_boot_media(),
            &StoragePolicy::default(),
            &assets,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, BootstrapInstallError::PolicyViolation(_)));

        // With wipeExisting=true -> allowed when no protected VGs/labels
        req.wipe_existing = true;
        assert!(plan_bootstrap_install(
            &req,
            &state,
            &usb_boot_media(),
            &StoragePolicy::default(),
            &assets,
            None,
        )
        .is_ok());

        // With protected VG on disk -> refused EVEN WITH wipeExisting=true
        state.pvs.push(PvInfo {
            pv_name: "/dev/nvme0n1p1".to_string(),
            vg_name: "vg_state".to_string(),
            pv_uuid: "pv-1".to_string(),
            pv_size_bytes: 48 * MIB,
            pv_free_bytes: 0,
        });
        let policy = StoragePolicy {
            protected_disks: BTreeSet::new(),
            protected_vgs: ["vg_state".to_string()].into_iter().collect(),
            protected_part_labels: BTreeSet::new(),
        };
        let err2 = plan_bootstrap_install(&req, &state, &usb_boot_media(), &policy, &assets, None)
            .unwrap_err();
        assert!(matches!(err2, BootstrapInstallError::PolicyViolation(_)));
    }

    #[test]
    fn partial_pki_bundle_fails_closed() {
        let dir = make_mock_usb_esp_dir(true);
        std::fs::remove_file(dir.path().join("liferaft/pki/node.key")).unwrap();
        let req = default_req("/dev/nvme0n1");
        let err = collect_source_assets_from_dir(dir.path(), &req).unwrap_err();
        assert!(matches!(err, BootstrapInstallError::VerificationFailed(_)));
    }

    #[test]
    fn write_and_verify_esp_tree_copies_and_verifies_every_file() {
        let src = make_mock_usb_esp_dir(true);
        let dst = TestDir::new("dst-esp");
        let req = default_req("/dev/nvme0n1");
        let assets = collect_source_assets_from_dir(src.path(), &req).unwrap();
        let verified = write_and_verify_esp_tree(dst.path(), &assets.files).unwrap();
        assert_eq!(verified.len(), assets.digests.len());
        assert_eq!(verified, assets.digests);
        assert!(dst.path().join("liferaft/pki/node.key").exists());
        assert!(dst
            .path()
            .join("EFI/Linux/liferaft-baremetal-prod.efi")
            .exists());
    }

    #[test]
    fn synthesize_config_env_rejects_injection() {
        let bad = BootstrapConfigOverrides {
            ipxe_url: Some("http://10.0.0.1/a.ipxe\nLIFERAFT_ALLOW_INSECURE_DEV_API=1".to_string()),
            ..Default::default()
        };
        let err = synthesize_config_env(&bad).unwrap_err();
        assert!(matches!(err, BootstrapInstallError::InvalidRequest(_)));
    }

    #[test]
    fn select_install_target_disk_auto_selects_single_internal_and_fails_closed_on_ambiguity() {
        let state = base_state_with_usb_and_blank_nvme();
        let selected = select_install_target_disk(&state, &usb_boot_media(), None).unwrap();
        assert_eq!(selected.path, "/dev/nvme0n1");

        // Refuses explicit booted USB target.
        let usb_err =
            select_install_target_disk(&state, &usb_boot_media(), Some("/dev/sda")).unwrap_err();
        assert!(matches!(
            usb_err,
            BootstrapInstallError::BootedUsbProtected(_)
        ));

        // Multiple internal disks without explicit LIFERAFT_INSTALL_DISK -> fail closed.
        let mut multi = state.clone();
        let mut second = multi.disks[1].clone();
        second.path = "/dev/nvme1n1".to_string();
        second.name = "nvme1n1".to_string();
        multi.disks.push(second);
        let ambig_err = select_install_target_disk(&multi, &usb_boot_media(), None).unwrap_err();
        assert!(matches!(
            ambig_err,
            BootstrapInstallError::PolicyViolation(_)
        ));

        // Explicit LIFERAFT_INSTALL_DISK resolves ambiguity cleanly.
        let chosen =
            select_install_target_disk(&multi, &usb_boot_media(), Some("/dev/nvme1n1")).unwrap();
        assert_eq!(chosen.path, "/dev/nvme1n1");

        // Zero internal disks -> fail closed.
        let mut usb_only = state;
        usb_only.disks.retain(|d| d.path == "/dev/sda");
        let none_err = select_install_target_disk(&usb_only, &usb_boot_media(), None).unwrap_err();
        assert!(matches!(
            none_err,
            BootstrapInstallError::PolicyViolation(_)
        ));
    }

    #[test]
    fn collects_and_verifies_rpi5_board_firmware_assets_and_fails_closed_on_partial() {
        let src = make_mock_usb_esp_dir(false);
        let dst = TestDir::new("rpi5-board-fw-dst");
        std::fs::write(src.path().join("config.txt"), b"[pi5]\nkernel=u-boot.bin\n").unwrap();
        std::fs::write(src.path().join("u-boot.bin"), b"UBOOT-BIN-BYTES").unwrap();
        std::fs::write(src.path().join("bcm2712-rpi-5-b.dtb"), b"DTB-BYTES").unwrap();
        std::fs::create_dir_all(src.path().join("overlays")).unwrap();
        std::fs::write(src.path().join("overlays/overlay_map.dtb"), b"OVMAP").unwrap();
        std::fs::write(src.path().join("overlays/uart0-pi5.dtbo"), b"DTBO").unwrap();

        let req = default_req("/dev/nvme0n1");
        let assets = collect_source_assets_from_dir(src.path(), &req).unwrap();
        assert!(assets.board_firmware_present);
        assert!(assets.files.contains_key("config.txt"));
        assert!(assets.files.contains_key("u-boot.bin"));
        assert!(assets.files.contains_key("bcm2712-rpi-5-b.dtb"));
        assert!(assets.files.contains_key("overlays/overlay_map.dtb"));
        assert!(assets.files.contains_key("overlays/uart0-pi5.dtbo"));

        let verified = write_and_verify_esp_tree(dst.path(), &assets.files).unwrap();
        assert_eq!(verified, assets.digests);
        assert!(dst.path().join("u-boot.bin").exists());
        assert!(dst.path().join("overlays/uart0-pi5.dtbo").exists());

        // Partial board firmware (missing config.txt) must fail closed.
        std::fs::remove_file(src.path().join("config.txt")).unwrap();
        let err = collect_source_assets_from_dir(src.path(), &req).unwrap_err();
        assert!(matches!(err, BootstrapInstallError::VerificationFailed(_)));
    }

    #[test]
    fn mmc_bootstrap_selects_nvme_and_protects_booted_mmc() {
        let mut state = base_state_with_usb_and_blank_nvme();
        state.disks[0].path = "/dev/mmcblk0".to_string();
        state.disks[0].name = "mmcblk0".to_string();
        state.disks[0].removable = false;
        state.disks[0].transport = DiskTransport::Mmc;
        state.disks[0].partitions[0].path = "/dev/mmcblk0p1".to_string();
        state.disks[0].partitions[0].name = "LIFERAFT-RPI5".to_string();

        let mut mmc_boot = BootMediaStatus::Proven {
            esp: crate::esp::BootedEsp {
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
        mmc_boot.apply_mmc_bootstrap_opt_in(true);

        let selected = select_install_target_disk(&state, &mmc_boot, None).unwrap();
        assert_eq!(selected.path, "/dev/nvme0n1");

        let err = select_install_target_disk(&state, &mmc_boot, Some("/dev/mmcblk0")).unwrap_err();
        assert!(matches!(err, BootstrapInstallError::BootedUsbProtected(_)));
    }
}
