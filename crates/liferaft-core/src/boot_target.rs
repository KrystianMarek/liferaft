use crate::esp::BootMediaStatus;
use crate::storage::{DiskInfo, StoragePolicy, StorageState, GPT_ESP_TYPE_GUID_STR};
use crate::uki::extract_uki;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const BOOT_TARGET_API_VERSION: &str = "liferaft.io/v1alpha1";
pub const BOOT_TARGET_KIND: &str = "BootTarget";
pub const BOOT_TARGET_DIR: &str = "liferaft-boot";
pub const BOOT_TARGET_MANIFEST_REL: &str = "liferaft-boot/manifest.json";
pub const BOOT_TARGET_SIG_REL: &str = "liferaft-boot/manifest.sig";
pub const DEFAULT_LOCAL_BOOT_PART_LABEL: &str = "LIFERAFT-BOOT";
pub const DEFAULT_MAX_BOOT_ARTIFACT_BYTES: usize = 512 * 1024 * 1024;
pub const MIN_MAX_BOOT_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_CONFIGURABLE_BOOT_ARTIFACT_BYTES: usize = 2 * 1024 * 1024 * 1024;
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;

/// Validate a per-node runtime `max_artifact_bytes` override against bounded
/// safety limits (`16 MiB`..=`2 GiB`), preserving `512 MiB` as the global default.
pub fn validate_max_boot_artifact_bytes(bytes: u64) -> Result<usize, String> {
    if bytes < MIN_MAX_BOOT_ARTIFACT_BYTES as u64 {
        return Err(format!(
            "maxArtifactBytes ({bytes}) is below minimum ({MIN_MAX_BOOT_ARTIFACT_BYTES} bytes / 16 MiB)"
        ));
    }
    if bytes > MAX_CONFIGURABLE_BOOT_ARTIFACT_BYTES as u64 {
        return Err(format!(
            "maxArtifactBytes ({bytes}) exceeds maximum ({MAX_CONFIGURABLE_BOOT_ARTIFACT_BYTES} bytes / 2 GiB)"
        ));
    }
    usize::try_from(bytes)
        .map_err(|_| format!("maxArtifactBytes ({bytes}) does not fit platform usize"))
}

/// Parse a `LIFERAFT_MAX_BOOT_ARTIFACT_BYTES` value as plain integer bytes or
/// binary-unit suffixes (`M`/`MiB`, `G`/`GiB`, `K`/`KiB`, case-insensitive) and
/// validate against [`MIN_MAX_BOOT_ARTIFACT_BYTES`]..=[`MAX_CONFIGURABLE_BOOT_ARTIFACT_BYTES`].
pub fn parse_max_boot_artifact_bytes(raw: &str) -> Result<usize, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("max boot artifact bytes value is empty".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    let (num_str, multiplier): (&str, u64) = if let Some(s) = lower.strip_suffix("gib") {
        (s, 1024 * 1024 * 1024)
    } else if let Some(s) = lower.strip_suffix('g') {
        (s, 1024 * 1024 * 1024)
    } else if let Some(s) = lower.strip_suffix("mib") {
        (s, 1024 * 1024)
    } else if let Some(s) = lower.strip_suffix('m') {
        (s, 1024 * 1024)
    } else if let Some(s) = lower.strip_suffix("kib") {
        (s, 1024)
    } else if let Some(s) = lower.strip_suffix('k') {
        (s, 1024)
    } else if let Some(s) = lower.strip_suffix('b') {
        (s, 1)
    } else {
        (lower.as_str(), 1)
    };
    let base = num_str
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("invalid max boot artifact bytes value '{trimmed}'"))?;
    let total = base
        .checked_mul(multiplier)
        .ok_or_else(|| format!("max boot artifact bytes value '{trimmed}' overflows u64"))?;
    validate_max_boot_artifact_bytes(total)
}

#[derive(Debug, Error)]
pub enum BootTargetError {
    #[error("schema validation failed: {0}")]
    Schema(String),
    #[error("boot-media identity is not proven: {0}")]
    BootMediaUnproven(String),
    #[error("booted USB bootstrap disk is protected: {0}")]
    BootedUsbProtected(String),
    #[error("Partition 1 ESP cannot be used as a workload boot target: {0}")]
    EspProtected(String),
    #[error("policy violation: {0}")]
    PolicyViolation(String),
    #[error("source not found: {0}")]
    NotFound(String),
    #[error("verification failed: {0}")]
    VerificationFailed(String),
    #[error("I/O error: {0}")]
    Io(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BootTargetSource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lv: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

impl BootTargetSource {
    pub fn validate(&self) -> Result<(), BootTargetError> {
        let count = usize::from(self.part_label.is_some())
            + usize::from(self.part_uuid.is_some())
            + usize::from(self.lv.is_some())
            + usize::from(self.device.is_some());
        if count != 1 {
            return Err(BootTargetError::Schema(
                "local boot source must specify exactly one of partLabel, partUuid, lv, or device"
                    .to_string(),
            ));
        }
        if let Some(ref lbl) = self.part_label {
            if lbl.trim().is_empty() {
                return Err(BootTargetError::Schema(
                    "source.partLabel cannot be empty".to_string(),
                ));
            }
        }
        if let Some(ref uuid) = self.part_uuid {
            if uuid.trim().is_empty() {
                return Err(BootTargetError::Schema(
                    "source.partUuid cannot be empty".to_string(),
                ));
            }
        }
        if let Some(ref lv) = self.lv {
            let parts: Vec<&str> = lv.split('/').collect();
            if parts.len() != 2 || parts[0].trim().is_empty() || parts[1].trim().is_empty() {
                return Err(BootTargetError::Schema(format!(
                    "source.lv '{lv}' must be formatted as '<vg>/<lv>'"
                )));
            }
        }
        if let Some(ref dev) = self.device {
            if !dev.starts_with("/dev/") || dev.contains("..") {
                return Err(BootTargetError::Schema(format!(
                    "source.device '{dev}' must be an absolute /dev/... path without '..'"
                )));
            }
        }
        Ok(())
    }

    pub fn describe(&self) -> String {
        if let Some(ref lbl) = self.part_label {
            format!("partLabel:{lbl}")
        } else if let Some(ref uuid) = self.part_uuid {
            format!("partUuid:{uuid}")
        } else if let Some(ref lv) = self.lv {
            format!("lv:{lv}")
        } else if let Some(ref dev) = self.device {
            format!("device:{dev}")
        } else {
            "none".to_string()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BootArtifactRef {
    pub path: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BootTargetManifest {
    pub api_version: String,
    pub kind: String,
    pub name: String,
    pub arch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uki: Option<BootArtifactRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel: Option<BootArtifactRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub initrds: Vec<BootArtifactRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dtb: Option<BootArtifactRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmdline: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_cmdline: Option<String>,
}

impl BootTargetManifest {
    pub fn validate(&self, expected_arch: &str) -> Result<(), BootTargetError> {
        if self.api_version != BOOT_TARGET_API_VERSION {
            return Err(BootTargetError::Schema(format!(
                "unsupported apiVersion '{}': expected '{BOOT_TARGET_API_VERSION}'",
                self.api_version
            )));
        }
        if self.kind != BOOT_TARGET_KIND {
            return Err(BootTargetError::Schema(format!(
                "unsupported kind '{}': expected '{BOOT_TARGET_KIND}'",
                self.kind
            )));
        }
        if self.name.trim().is_empty()
            || !self
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(BootTargetError::Schema(format!(
                "invalid manifest name '{}' (allowed: [A-Za-z0-9._-])",
                self.name
            )));
        }
        if self.arch != expected_arch {
            return Err(BootTargetError::Schema(format!(
                "manifest arch '{}' does not match host arch '{expected_arch}'",
                self.arch
            )));
        }

        match (&self.uki, &self.kernel) {
            (Some(uki), None) => {
                if !self.initrds.is_empty() {
                    return Err(BootTargetError::Schema(
                        "manifest with 'uki' cannot also specify 'initrds'".to_string(),
                    ));
                }
                if self.cmdline.is_some() {
                    return Err(BootTargetError::Schema(
                        "manifest with 'uki' must use 'extraCmdline' instead of 'cmdline'"
                            .to_string(),
                    ));
                }
                validate_artifact_ref(uki, "uki")?;
            }
            (None, Some(kernel)) => {
                validate_artifact_ref(kernel, "kernel")?;
                for (idx, initrd) in self.initrds.iter().enumerate() {
                    validate_artifact_ref(initrd, &format!("initrds[{idx}]"))?;
                }
            }
            (Some(_), Some(_)) => {
                return Err(BootTargetError::Schema(
                    "manifest cannot specify both 'uki' and 'kernel'".to_string(),
                ));
            }
            (None, None) => {
                return Err(BootTargetError::Schema(
                    "manifest must specify either 'uki' or 'kernel'".to_string(),
                ));
            }
        }
        if let Some(ref dtb) = self.dtb {
            validate_artifact_ref(dtb, "dtb")?;
        }
        Ok(())
    }
}

pub fn validate_sha256_hex(raw: &str, field: &str) -> Result<String, BootTargetError> {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.len() != 64 || !norm.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(BootTargetError::Schema(format!(
            "invalid SHA-256 hex digest for {field}: '{raw}'"
        )));
    }
    Ok(norm)
}

pub fn validate_rel_artifact_path(rel: &str, field: &str) -> Result<Vec<String>, BootTargetError> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') || rel.contains('\0') {
        return Err(BootTargetError::Schema(format!(
            "invalid relative path for {field}: '{rel}'"
        )));
    }
    let mut components = Vec::new();
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(BootTargetError::Schema(format!(
                "invalid path segment in {field}: '{rel}'"
            )));
        }
        if !seg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(BootTargetError::Schema(format!(
                "unsupported character in {field} path '{rel}'"
            )));
        }
        components.push(seg.to_string());
    }
    if components.is_empty() {
        return Err(BootTargetError::Schema(format!(
            "empty relative path for {field}"
        )));
    }
    Ok(components)
}

fn validate_artifact_ref(r: &BootArtifactRef, field: &str) -> Result<(), BootTargetError> {
    validate_rel_artifact_path(&r.path, &format!("{field}.path"))?;
    validate_sha256_hex(&r.sha256, &format!("{field}.sha256"))?;
    Ok(())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Resolved, ownership-verified local boot device (either a non-ESP GPT
/// partition or a single-disk owned LVM logical volume).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedLocalBootSource {
    pub backing_disk: String,
    pub device_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lv_vg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lv_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part_number: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part_label: Option<String>,
    pub description: String,
}

fn check_disk_allowed_for_local_boot(
    disk: &DiskInfo,
    boot_media: &BootMediaStatus,
    policy: &StoragePolicy,
) -> Result<(), BootTargetError> {
    if let Some(esp) = boot_media.proven_esp() {
        if esp.is_usb_bootstrap && esp.disk_path.to_string_lossy() == disk.path {
            return Err(BootTargetError::BootedUsbProtected(format!(
                "refusing to use booted USB bootstrap disk {} as a workload boot source",
                disk.path
            )));
        }
    }
    if policy.protected_disks.contains(&disk.path) {
        return Err(BootTargetError::BootedUsbProtected(format!(
            "refusing to use protected disk {} as a workload boot source",
            disk.path
        )));
    }
    if disk.transport == crate::esp::DiskTransport::Usb {
        return Err(BootTargetError::PolicyViolation(format!(
            "refusing USB transport disk {} as a persistent local boot target",
            disk.path
        )));
    }
    Ok(())
}

/// Resolve and validate a `BootTargetSource` against inspected storage state,
/// proven boot-media identity, and storage policy.
///
/// Guarantees:
/// - Fails closed unless `boot_media` is `BootMediaStatus::Proven`.
/// - Never selects Partition 1 or any GPT EFI System Partition (`EF00`).
/// - Never selects a booted USB disk or USB transport disk.
/// - For LVM targets, requires unambiguous single-disk `disk -> PV -> VG -> LV`
///   ownership on an internal non-USB disk.
pub fn resolve_local_boot_source(
    source: &BootTargetSource,
    state: &StorageState,
    boot_media: &BootMediaStatus,
    policy: &StoragePolicy,
) -> Result<ResolvedLocalBootSource, BootTargetError> {
    source.validate()?;
    if let Some(reason) = boot_media.mutation_refusal_reason() {
        return Err(BootTargetError::BootMediaUnproven(reason));
    }

    if let Some(ref lv_spec) = source.lv {
        let (vg_name, lv_name) = lv_spec
            .split_once('/')
            .ok_or_else(|| BootTargetError::Schema("invalid lv format".to_string()))?;
        let lv = state
            .lvs
            .iter()
            .find(|l| l.vg_name == vg_name && l.lv_name == lv_name)
            .ok_or_else(|| {
                BootTargetError::NotFound(format!("logical volume '{vg_name}/{lv_name}' not found"))
            })?;

        let vg_pvs: Vec<_> = state
            .pvs
            .iter()
            .filter(|pv| pv.vg_name == vg_name)
            .collect();
        if vg_pvs.is_empty() {
            return Err(BootTargetError::PolicyViolation(format!(
                "VG '{vg_name}' has no observed backing PV"
            )));
        }
        let mut backing_disks = Vec::new();
        for pv in &vg_pvs {
            let owner = state.disks.iter().find(|d| {
                d.path == pv.pv_name || d.partitions.iter().any(|p| p.path == pv.pv_name)
            });
            let Some(disk) = owner else {
                return Err(BootTargetError::PolicyViolation(format!(
                    "PV '{}' backing VG '{vg_name}' could not be mapped to an observed disk",
                    pv.pv_name
                )));
            };
            if !backing_disks.iter().any(|p: &String| p == &disk.path) {
                backing_disks.push(disk.path.clone());
            }
        }
        if backing_disks.len() != 1 {
            return Err(BootTargetError::PolicyViolation(format!(
                "VG '{vg_name}' spans multiple disks ({backing_disks:?}); refusing ambiguous multi-disk local boot source"
            )));
        }
        let disk = state
            .disks
            .iter()
            .find(|d| d.path == backing_disks[0])
            .ok_or_else(|| BootTargetError::NotFound(backing_disks[0].clone()))?;
        check_disk_allowed_for_local_boot(disk, boot_media, policy)?;

        let dev_path = if !lv.path.is_empty() {
            PathBuf::from(&lv.path)
        } else {
            PathBuf::from(format!("/dev/{vg_name}/{lv_name}"))
        };
        return Ok(ResolvedLocalBootSource {
            backing_disk: disk.path.clone(),
            device_path: dev_path,
            lv_vg: Some(vg_name.to_string()),
            lv_name: Some(lv_name.to_string()),
            part_number: None,
            part_label: None,
            description: format!("lv:{vg_name}/{lv_name}"),
        });
    }

    // Partition-based selectors: partLabel, partUuid, or explicit device path.
    let mut matches: Vec<(&DiskInfo, &crate::storage::GptPartInfo)> = Vec::new();
    for disk in &state.disks {
        for part in &disk.partitions {
            let matched = if let Some(ref lbl) = source.part_label {
                part.name.eq_ignore_ascii_case(lbl)
            } else if let Some(ref uuid) = source.part_uuid {
                part.part_uuid.eq_ignore_ascii_case(uuid)
            } else if let Some(ref dev) = source.device {
                part.path == *dev
            } else {
                false
            };
            if matched {
                matches.push((disk, part));
            }
        }
    }

    if matches.is_empty() {
        return Err(BootTargetError::NotFound(format!(
            "local boot source '{}' not found on any observed GPT disk",
            source.describe()
        )));
    }
    if matches.len() > 1 {
        let paths: Vec<&str> = matches.iter().map(|(_, p)| p.path.as_str()).collect();
        return Err(BootTargetError::PolicyViolation(format!(
            "local boot source '{}' matched multiple partitions ({paths:?}); disambiguate with partUuid or device",
            source.describe()
        )));
    }

    let (disk, part) = matches[0];
    check_disk_allowed_for_local_boot(disk, boot_media, policy)?;

    let is_esp_guid = part.type_guid.eq_ignore_ascii_case(GPT_ESP_TYPE_GUID_STR);
    if part.number == 1 || is_esp_guid {
        return Err(BootTargetError::EspProtected(format!(
            "partition {} (number={}, type={}) is Partition 1 / EFI System Partition and cannot be used for workload boot targets",
            part.path, part.number, part.type_guid
        )));
    }
    if !(disk.gpt_header_valid && disk.backup_gpt_valid) {
        return Err(BootTargetError::PolicyViolation(format!(
            "disk {} does not have a valid primary+backup GPT",
            disk.path
        )));
    }

    Ok(ResolvedLocalBootSource {
        backing_disk: disk.path.clone(),
        device_path: PathBuf::from(&part.path),
        lv_vg: None,
        lv_name: None,
        part_number: Some(part.number),
        part_label: if part.name.is_empty() {
            None
        } else {
            Some(part.name.clone())
        },
        description: format!("part:{} ({})", part.path, part.name),
    })
}

pub type ManifestSignatureVerifier<'a> = &'a dyn Fn(&[u8], &[u8]) -> Result<(), String>;

/// Trust anchor policy used to authenticate `liferaft-boot/manifest.json`
/// before reading or kexec'ing artifacts from a local boot partition/LV.
pub enum LocalBootTrustAnchor<'a> {
    /// Require the exact 64-char SHA-256 hex digest of `manifest.json`.
    PinnedSha256(String),
    /// Verify `manifest.json` against `manifest.sig` using an external
    /// signature verifier (e.g. Ed25519 via `ring::signature`).
    SignatureVerifier(ManifestSignatureVerifier<'a>),
    /// Dev-mode explicit opt-in (`LIFERAFT_LOCAL_BOOT_ALLOW_UNSIGNED=1`).
    /// Never permitted in `prod` profile.
    AllowUnsignedDev,
}

#[derive(Debug, Clone)]
pub struct VerifiedLocalBootPayload {
    pub manifest: BootTargetManifest,
    pub manifest_sha256: String,
    pub kernel: Vec<u8>,
    pub initrds: Vec<Vec<u8>>,
    pub dtb: Option<Vec<u8>>,
    pub cmdline: String,
}

/// Read a confined relative file under `root` without following symlinks and
/// enforcing `max_bytes`.
pub fn read_confined_file(
    root: &Path,
    rel: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, BootTargetError> {
    let components = validate_rel_artifact_path(rel, "path")?;
    let mut cur = root.to_path_buf();
    for (idx, comp) in components.iter().enumerate() {
        cur.push(comp);
        let meta = fs::symlink_metadata(&cur).map_err(|e| {
            BootTargetError::Io(format!(
                "failed to stat confined path {}: {e}",
                cur.display()
            ))
        })?;
        if meta.file_type().is_symlink() {
            return Err(BootTargetError::VerificationFailed(format!(
                "refusing symlink in local boot source at {}",
                cur.display()
            )));
        }
        let is_last = idx + 1 == components.len();
        if !is_last && !meta.is_dir() {
            return Err(BootTargetError::VerificationFailed(format!(
                "expected directory component at {}",
                cur.display()
            )));
        }
        if is_last && !meta.is_file() {
            return Err(BootTargetError::VerificationFailed(format!(
                "expected regular file at {}",
                cur.display()
            )));
        }
    }

    let mut file = open_regular_nofollow(&cur)?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut chunk)
            .map_err(|e| BootTargetError::Io(format!("read error on {}: {e}", cur.display())))?;
        if n == 0 {
            break;
        }
        if buf.len().saturating_add(n) > max_bytes {
            return Err(BootTargetError::VerificationFailed(format!(
                "artifact '{}' exceeds maximum allowed size ({max_bytes} bytes)",
                rel
            )));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(buf)
}

#[cfg(target_os = "linux")]
fn open_regular_nofollow(path: &Path) -> Result<File, BootTargetError> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| BootTargetError::Io(format!("failed to open {}: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| BootTargetError::Io(format!("fstat failed on {}: {e}", path.display())))?;
    if !meta.is_file() {
        return Err(BootTargetError::VerificationFailed(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    Ok(file)
}

#[cfg(not(target_os = "linux"))]
fn open_regular_nofollow(path: &Path) -> Result<File, BootTargetError> {
    File::open(path)
        .map_err(|e| BootTargetError::Io(format!("failed to open {}: {e}", path.display())))
}

/// Load, authenticate, and verify a local boot manifest and all referenced
/// kernel/initrd or UKI payloads from a read-only mounted directory.
pub fn load_verified_local_boot_from_dir(
    mount_root: &Path,
    expected_arch: &str,
    trust: &LocalBootTrustAnchor<'_>,
    max_artifact_bytes: usize,
) -> Result<VerifiedLocalBootPayload, BootTargetError> {
    let manifest_bytes =
        read_confined_file(mount_root, BOOT_TARGET_MANIFEST_REL, MAX_MANIFEST_BYTES)?;
    let manifest_sha256 = sha256_hex(&manifest_bytes);

    match trust {
        LocalBootTrustAnchor::PinnedSha256(expected) => {
            let norm_expected = validate_sha256_hex(expected, "expectedManifestSha256")?;
            if manifest_sha256 != norm_expected {
                return Err(BootTargetError::VerificationFailed(format!(
                    "manifest SHA-256 mismatch: expected {norm_expected}, got {manifest_sha256}"
                )));
            }
        }
        LocalBootTrustAnchor::SignatureVerifier(verify_fn) => {
            let sig_bytes = read_confined_file(mount_root, BOOT_TARGET_SIG_REL, 4096)?;
            verify_fn(&manifest_bytes, &sig_bytes).map_err(|e| {
                BootTargetError::VerificationFailed(format!(
                    "manifest signature verification failed: {e}"
                ))
            })?;
        }
        LocalBootTrustAnchor::AllowUnsignedDev => {}
    }

    let manifest: BootTargetManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|e| BootTargetError::Schema(format!("invalid {BOOT_TARGET_MANIFEST_REL}: {e}")))?;
    manifest.validate(expected_arch)?;

    let boot_dir = mount_root.join(BOOT_TARGET_DIR);
    let dtb = if let Some(ref dtb_ref) = manifest.dtb {
        let bytes = read_confined_file(&boot_dir, &dtb_ref.path, max_artifact_bytes)?;
        let actual = sha256_hex(&bytes);
        if actual != dtb_ref.sha256.to_ascii_lowercase() {
            return Err(BootTargetError::VerificationFailed(format!(
                "dtb '{}' SHA-256 mismatch: expected {}, got {actual}",
                dtb_ref.path, dtb_ref.sha256
            )));
        }
        Some(bytes)
    } else {
        None
    };
    if let Some(ref uki_ref) = manifest.uki {
        let uki_bytes = read_confined_file(&boot_dir, &uki_ref.path, max_artifact_bytes)?;
        let actual = sha256_hex(&uki_bytes);
        if actual != uki_ref.sha256.to_ascii_lowercase() {
            return Err(BootTargetError::VerificationFailed(format!(
                "UKI '{}' SHA-256 mismatch: expected {}, got {actual}",
                uki_ref.path, uki_ref.sha256
            )));
        }
        let assets = extract_uki(&uki_bytes).map_err(|e| {
            BootTargetError::VerificationFailed(format!("invalid UKI '{}': {e}", uki_ref.path))
        })?;
        let mut cmdline = assets.cmdline;
        if let Some(ref extra) = manifest.extra_cmdline {
            if !extra.trim().is_empty() {
                if !cmdline.is_empty() {
                    cmdline.push(' ');
                }
                cmdline.push_str(extra.trim());
            }
        }
        return Ok(VerifiedLocalBootPayload {
            manifest,
            manifest_sha256,
            kernel: assets.linux,
            initrds: vec![assets.initrd],
            dtb,
            cmdline,
        });
    }

    let kernel_ref = manifest
        .kernel
        .as_ref()
        .ok_or_else(|| BootTargetError::Schema("missing kernel artifact".to_string()))?;
    let kernel = read_confined_file(&boot_dir, &kernel_ref.path, max_artifact_bytes)?;
    let actual_kernel_sha = sha256_hex(&kernel);
    if actual_kernel_sha != kernel_ref.sha256.to_ascii_lowercase() {
        return Err(BootTargetError::VerificationFailed(format!(
            "kernel '{}' SHA-256 mismatch: expected {}, got {actual_kernel_sha}",
            kernel_ref.path, kernel_ref.sha256
        )));
    }

    let mut initrds = Vec::with_capacity(manifest.initrds.len());
    for initrd_ref in &manifest.initrds {
        let bytes = read_confined_file(&boot_dir, &initrd_ref.path, max_artifact_bytes)?;
        let actual = sha256_hex(&bytes);
        if actual != initrd_ref.sha256.to_ascii_lowercase() {
            return Err(BootTargetError::VerificationFailed(format!(
                "initrd '{}' SHA-256 mismatch: expected {}, got {actual}",
                initrd_ref.path, initrd_ref.sha256
            )));
        }
        initrds.push(bytes);
    }

    let mut cmdline = manifest.cmdline.clone().unwrap_or_default();
    if let Some(ref extra) = manifest.extra_cmdline {
        if !extra.trim().is_empty() {
            if !cmdline.is_empty() {
                cmdline.push(' ');
            }
            cmdline.push_str(extra.trim());
        }
    }

    Ok(VerifiedLocalBootPayload {
        manifest,
        manifest_sha256,
        kernel,
        initrds,
        dtb,
        cmdline,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectedBootTarget {
    pub source: BootTargetSource,
    pub device_path: String,
    pub fs_type: String,
    pub name: String,
    pub arch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uki: Option<BootArtifactRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kernel: Option<BootArtifactRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub initrds: Vec<BootArtifactRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dtb: Option<BootArtifactRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cmdline: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_cmdline: Option<String>,
    pub manifest_sha256: String,
    pub signature_present: bool,
    pub verification_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_detail: Option<String>,
}

/// Inspect a mounted directory for `liferaft-boot/manifest.json` without reading
/// large kernel/initrd payloads into memory. Checks manifest schema, referenced
/// file presence (no symlinks), and trust anchor status.
/// Trust and architecture verification options for [`inspect_boot_target_from_dir`].
pub struct InspectBootTargetOptions<'a> {
    pub expected_arch: &'a str,
    pub expected_manifest_sha256: Option<&'a str>,
    pub signature_verifier: Option<ManifestSignatureVerifier<'a>>,
    pub allow_unsigned_dev: bool,
}

pub fn inspect_boot_target_from_dir(
    mount_root: &Path,
    source: BootTargetSource,
    device_path: String,
    fs_type: String,
    opts: &InspectBootTargetOptions<'_>,
) -> Option<InspectedBootTarget> {
    let expected_arch = opts.expected_arch;
    let expected_manifest_sha256 = opts.expected_manifest_sha256;
    let signature_verifier = opts.signature_verifier;
    let allow_unsigned_dev = opts.allow_unsigned_dev;
    let manifest_bytes =
        read_confined_file(mount_root, BOOT_TARGET_MANIFEST_REL, MAX_MANIFEST_BYTES).ok()?;
    let manifest_sha256 = sha256_hex(&manifest_bytes);
    let sig_bytes = read_confined_file(mount_root, BOOT_TARGET_SIG_REL, 4096).ok();
    let signature_present = sig_bytes.is_some();

    let manifest: BootTargetManifest = match serde_json::from_slice(&manifest_bytes) {
        Ok(m) => m,
        Err(e) => {
            return Some(InspectedBootTarget {
                source,
                device_path,
                fs_type,
                name: "<invalid>".to_string(),
                arch: String::new(),
                uki: None,
                kernel: None,
                initrds: Vec::new(),
                dtb: None,
                cmdline: None,
                extra_cmdline: None,
                manifest_sha256,
                signature_present,
                verification_status: "invalid".to_string(),
                verification_detail: Some(format!("invalid manifest JSON: {e}")),
            });
        }
    };

    let (verification_status, verification_detail) = if let Err(e) =
        manifest.validate(expected_arch)
    {
        ("invalid".to_string(), Some(e.to_string()))
    } else {
        let boot_dir = mount_root.join(BOOT_TARGET_DIR);
        let mut missing_err: Option<String> = None;
        let check_exists = |rel: &str| -> Result<(), String> {
            let comps = validate_rel_artifact_path(rel, "path").map_err(|e| e.to_string())?;
            let mut cur = boot_dir.clone();
            for (idx, c) in comps.iter().enumerate() {
                cur.push(c);
                let meta = fs::symlink_metadata(&cur)
                    .map_err(|e| format!("artifact '{rel}' not accessible: {e}"))?;
                if meta.file_type().is_symlink() {
                    return Err(format!("artifact '{rel}' is a symlink"));
                }
                let is_last = idx + 1 == comps.len();
                if is_last && !meta.is_file() {
                    return Err(format!("artifact '{rel}' is not a regular file"));
                }
                if !is_last && !meta.is_dir() {
                    return Err(format!("artifact '{rel}' parent is not a directory"));
                }
            }
            Ok(())
        };

        if let Some(ref uki_ref) = manifest.uki {
            if let Err(e) = check_exists(&uki_ref.path) {
                missing_err = Some(e);
            }
        }
        if let Some(ref k_ref) = manifest.kernel {
            if let Err(e) = check_exists(&k_ref.path) {
                missing_err = Some(e);
            }
        }
        for initrd_ref in &manifest.initrds {
            if missing_err.is_none() {
                if let Err(e) = check_exists(&initrd_ref.path) {
                    missing_err = Some(e);
                }
            }
        }
        if missing_err.is_none() {
            if let Some(ref dtb_ref) = manifest.dtb {
                if let Err(e) = check_exists(&dtb_ref.path) {
                    missing_err = Some(e);
                }
            }
        }

        if let Some(err) = missing_err {
            ("invalid".to_string(), Some(err))
        } else if let Some(pinned) = expected_manifest_sha256 {
            if manifest_sha256.eq_ignore_ascii_case(pinned.trim()) {
                ("verified-pinned-sha256".to_string(), None)
            } else {
                (
                    "untrusted".to_string(),
                    Some(format!(
                        "manifest SHA-256 {manifest_sha256} does not match pinned {pinned}"
                    )),
                )
            }
        } else if let Some(verify_fn) = signature_verifier {
            match sig_bytes {
                Some(ref sig) => match verify_fn(&manifest_bytes, sig) {
                    Ok(()) => ("verified-signature".to_string(), None),
                    Err(e) => (
                        "untrusted".to_string(),
                        Some(format!("signature verification failed: {e}")),
                    ),
                },
                None => (
                    "untrusted".to_string(),
                    Some("missing liferaft-boot/manifest.sig".to_string()),
                ),
            }
        } else if allow_unsigned_dev {
            (
                "unsigned-dev-allowed".to_string(),
                Some("unsigned local boot allowed in dev profile".to_string()),
            )
        } else {
            (
                    "untrusted".to_string(),
                    Some(
                        "no trust anchor configured (no boot-signing.pub and no pinned manifest SHA-256)"
                            .to_string(),
                    ),
                )
        }
    };

    Some(InspectedBootTarget {
        source,
        device_path,
        fs_type,
        name: manifest.name,
        arch: manifest.arch,
        uki: manifest.uki,
        kernel: manifest.kernel,
        initrds: manifest.initrds,
        dtb: manifest.dtb,
        cmdline: manifest.cmdline,
        extra_cmdline: manifest.extra_cmdline,
        manifest_sha256,
        signature_present,
        verification_status,
        verification_detail,
    })
}

fn ensure_confined_dir(root: &Path, components: &[String]) -> Result<PathBuf, BootTargetError> {
    let mut cur = root.to_path_buf();
    for comp in components {
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(BootTargetError::VerificationFailed(format!(
                    "refusing non-directory or symlink at {}",
                    cur.display()
                )));
            }
        } else {
            fs::create_dir(&cur).map_err(|e| {
                BootTargetError::Io(format!("failed to create dir {}: {e}", cur.display()))
            })?;
        }
    }
    Ok(cur)
}

fn write_confined_file(root: &Path, rel: &str, data: &[u8]) -> Result<(), BootTargetError> {
    let components = validate_rel_artifact_path(rel, "artifact")?;
    let (parent_parts, leaf) = components.split_at(components.len() - 1);
    let parent_dir = ensure_confined_dir(root, parent_parts)?;
    let target = parent_dir.join(&leaf[0]);
    if let Ok(meta) = fs::symlink_metadata(&target) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(BootTargetError::VerificationFailed(format!(
                "refusing to overwrite symlink or non-regular file {}",
                target.display()
            )));
        }
    }
    let tmp = parent_dir.join(format!(".{}.tmp", leaf[0]));
    if let Ok(meta) = fs::symlink_metadata(&tmp) {
        if meta.file_type().is_symlink() {
            return Err(BootTargetError::VerificationFailed(format!(
                "refusing symlink temp file {}",
                tmp.display()
            )));
        }
    }
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| BootTargetError::Io(format!("failed to open {}: {e}", tmp.display())))?;
        f.write_all(data)
            .map_err(|e| BootTargetError::Io(format!("failed to write {}: {e}", tmp.display())))?;
        f.sync_all()
            .map_err(|e| BootTargetError::Io(format!("failed to fsync {}: {e}", tmp.display())))?;
    }
    fs::rename(&tmp, &target).map_err(|e| {
        BootTargetError::Io(format!(
            "failed to rename {} -> {}: {e}",
            tmp.display(),
            target.display()
        ))
    })?;
    Ok(())
}

/// Atomically stage verified boot artifacts + `manifest.json` (and optional
/// `manifest.sig`) under `<mount_root>/liferaft-boot/`, then read back and
/// verify every written SHA-256 digest. Returns the manifest SHA-256.
pub fn write_staged_local_boot_to_dir(
    mount_root: &Path,
    expected_arch: &str,
    manifest: &BootTargetManifest,
    artifacts: &[(&str, &[u8])],
    signature_bytes: Option<&[u8]>,
) -> Result<String, BootTargetError> {
    write_staged_local_boot_to_dir_with_limit(
        mount_root,
        expected_arch,
        manifest,
        artifacts,
        signature_bytes,
        DEFAULT_MAX_BOOT_ARTIFACT_BYTES,
    )
}

/// Atomically stage verified boot artifacts + `manifest.json` (and optional
/// `manifest.sig`) under `<mount_root>/liferaft-boot/`, then read back and
/// verify every written SHA-256 digest using a caller-supplied artifact size limit.
pub fn write_staged_local_boot_to_dir_with_limit(
    mount_root: &Path,
    expected_arch: &str,
    manifest: &BootTargetManifest,
    artifacts: &[(&str, &[u8])],
    signature_bytes: Option<&[u8]>,
    max_artifact_bytes: usize,
) -> Result<String, BootTargetError> {
    manifest.validate(expected_arch)?;
    let boot_dir = ensure_confined_dir(mount_root, &[BOOT_TARGET_DIR.to_string()])?;

    for (rel, bytes) in artifacts {
        write_confined_file(&boot_dir, rel, bytes)?;
    }

    let manifest_bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|e| BootTargetError::Io(format!("failed to serialize manifest: {e}")))?;
    let manifest_sha256 = sha256_hex(&manifest_bytes);
    write_confined_file(mount_root, BOOT_TARGET_MANIFEST_REL, &manifest_bytes)?;
    if let Some(sig) = signature_bytes {
        write_confined_file(mount_root, BOOT_TARGET_SIG_REL, sig)?;
    }

    // Immediate read-back verification against the exact manifest SHA-256.
    let trust = LocalBootTrustAnchor::PinnedSha256(manifest_sha256.clone());
    let _ =
        load_verified_local_boot_from_dir(mount_root, expected_arch, &trust, max_artifact_bytes)?;
    Ok(manifest_sha256)
}

pub fn mount_boot_source(
    dev: &Path,
    mount_dir: &Path,
    read_only: bool,
) -> Result<&'static str, BootTargetError> {
    if !cfg!(target_os = "linux") {
        return Err(BootTargetError::Io(
            "mounting boot sources is only supported on Linux".to_string(),
        ));
    }
    fs::create_dir_all(mount_dir).map_err(|e| {
        BootTargetError::Io(format!(
            "failed to create mount dir {}: {e}",
            mount_dir.display()
        ))
    })?;

    use crate::sys::mount_flags;
    let mut flags = mount_flags::NOSUID | mount_flags::NODEV | mount_flags::NOEXEC;
    if read_only {
        flags |= mount_flags::RDONLY;
    }

    let dev_str = dev.to_string_lossy();
    let mut last_err = String::new();
    for fs_type in ["ext4", "vfat", "xfs"] {
        match crate::sys::mount_fs(&dev_str, mount_dir, fs_type, flags) {
            Ok(()) => return Ok(fs_type),
            Err(err) => {
                last_err = format!(
                    "mount({}, {}, {fs_type}, ro={read_only}) failed: {err}",
                    dev.display(),
                    mount_dir.display()
                );
            }
        }
    }
    Err(BootTargetError::Io(last_err))
}

pub fn unmount_boot_source(mount_dir: &Path) -> Result<(), BootTargetError> {
    crate::sys::unmount_fs(mount_dir).map_err(|err| {
        BootTargetError::Io(format!("umount2({}) failed: {err}", mount_dir.display()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::esp::{BootedEsp, DiskTransport};
    use crate::storage::{GptPartInfo, LvInfo, PvInfo, StorageProbes, VgInfo};

    fn sample_proven_nvme_boot_media() -> BootMediaStatus {
        BootMediaStatus::Proven {
            esp: BootedEsp {
                disk_name: "nvme0n1".to_string(),
                disk_path: PathBuf::from("/dev/nvme0n1"),
                disk_guid: "11111111-1111-1111-1111-111111111111".to_string(),
                part_path: PathBuf::from("/dev/nvme0n1p1"),
                part_name: "EFI System Partition".to_string(),
                part_uuid: "22222222-2222-2222-2222-222222222222".to_string(),
                sector_size: 512,
                removable: false,
                transport: DiskTransport::Nvme,
                is_usb_bootstrap: false,
                matched_by: "LoaderDevicePartUUID".to_string(),
            },
        }
    }

    fn sample_storage_state() -> StorageState {
        StorageState {
            probe_complete: true,
            probes: StorageProbes::default(),
            disks: vec![
                DiskInfo {
                    name: "nvme0n1".to_string(),
                    path: "/dev/nvme0n1".to_string(),
                    size_bytes: 100 * 1024 * 1024 * 1024,
                    sector_size: 512,
                    removable: false,
                    transport: DiskTransport::Nvme,
                    has_gpt: true,
                    disk_guid: Some("11111111-1111-1111-1111-111111111111".to_string()),
                    gpt_header_valid: true,
                    backup_gpt_valid: true,
                    backup_at_disk_end: true,
                    gpt_errors: Vec::new(),
                    esp_attestation: None,
                    last_usable_lba: 200_000_000,
                    partitions: vec![
                        GptPartInfo {
                            number: 1,
                            path: "/dev/nvme0n1p1".to_string(),
                            start_lba: 2048,
                            end_lba: 1050623,
                            start_byte: 2048 * 512,
                            end_byte: 1050624 * 512 - 1,
                            size_bytes: 512 * 1024 * 1024,
                            type_guid: GPT_ESP_TYPE_GUID_STR.to_string(),
                            part_uuid: "22222222-2222-2222-2222-222222222222".to_string(),
                            name: "EFI System Partition".to_string(),
                            is_esp: true,
                            detected_fs: Some("vfat".to_string()),
                            fs_probe_status: crate::storage::FsProbeStatus::Probed,
                        },
                        GptPartInfo {
                            number: 2,
                            path: "/dev/nvme0n1p2".to_string(),
                            start_lba: 1050624,
                            end_lba: 2099199,
                            start_byte: 1050624 * 512,
                            end_byte: 2099200 * 512 - 1,
                            size_bytes: 512 * 1024 * 1024,
                            type_guid: "0FC63DAF-8483-4772-8E79-3D69D8477DE4".to_string(),
                            part_uuid: "33333333-3333-3333-3333-333333333333".to_string(),
                            name: "LIFERAFT-BOOT".to_string(),
                            is_esp: false,
                            detected_fs: Some("ext4".to_string()),
                            fs_probe_status: crate::storage::FsProbeStatus::Probed,
                        },
                        GptPartInfo {
                            number: 3,
                            path: "/dev/nvme0n1p3".to_string(),
                            start_lba: 2099200,
                            end_lba: 199_999_999,
                            start_byte: 2099200 * 512,
                            end_byte: 200_000_000 * 512 - 1,
                            size_bytes: 90 * 1024 * 1024 * 1024,
                            type_guid: "E6D6D379-F507-44C2-A23C-238F2A3DF928".to_string(),
                            part_uuid: "44444444-4444-4444-4444-444444444444".to_string(),
                            name: "LVM".to_string(),
                            is_esp: false,
                            detected_fs: Some("lvm2-pv".to_string()),
                            fs_probe_status: crate::storage::FsProbeStatus::Probed,
                        },
                    ],
                },
                DiskInfo {
                    name: "sda".to_string(),
                    path: "/dev/sda".to_string(),
                    size_bytes: 520 * 1024 * 1024,
                    sector_size: 512,
                    removable: true,
                    transport: DiskTransport::Usb,
                    has_gpt: true,
                    disk_guid: Some("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa".to_string()),
                    gpt_header_valid: true,
                    backup_gpt_valid: true,
                    backup_at_disk_end: true,
                    gpt_errors: Vec::new(),
                    esp_attestation: None,
                    last_usable_lba: 1_000_000,
                    partitions: vec![GptPartInfo {
                        number: 2,
                        path: "/dev/sda2".to_string(),
                        start_lba: 2048,
                        end_lba: 500_000,
                        start_byte: 2048 * 512,
                        end_byte: 500_001 * 512 - 1,
                        size_bytes: 200 * 1024 * 1024,
                        type_guid: "0FC63DAF-8483-4772-8E79-3D69D8477DE4".to_string(),
                        part_uuid: "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb".to_string(),
                        name: "USB-BOOT".to_string(),
                        is_esp: false,
                        detected_fs: None,
                        fs_probe_status: crate::storage::FsProbeStatus::ProbedEmpty,
                    }],
                },
            ],
            pvs: vec![PvInfo {
                pv_name: "/dev/nvme0n1p3".to_string(),
                vg_name: "vg-node".to_string(),
                pv_uuid: "pv-uuid-1".to_string(),
                pv_size_bytes: 90 * 1024 * 1024 * 1024,
                pv_free_bytes: 50 * 1024 * 1024 * 1024,
            }],
            vgs: vec![VgInfo {
                vg_name: "vg-node".to_string(),
                vg_uuid: "vg-uuid-1".to_string(),
                vg_size_bytes: 90 * 1024 * 1024 * 1024,
                vg_free_bytes: 50 * 1024 * 1024 * 1024,
            }],
            lvs: vec![LvInfo {
                vg_name: "vg-node".to_string(),
                lv_name: "boot".to_string(),
                path: "/dev/vg-node/boot".to_string(),
                lv_size_bytes: 512 * 1024 * 1024,
                active: false,
                detected_fs: Some("ext4".to_string()),
                fs_probe_status: crate::storage::FsProbeStatus::LvInactive,
            }],
        }
    }

    #[test]
    fn resolves_liferaft_boot_partition_and_lv_and_refuses_esp_and_usb() {
        let state = sample_storage_state();
        let boot_media = sample_proven_nvme_boot_media();
        let policy = StoragePolicy::default();

        let resolved_part = resolve_local_boot_source(
            &BootTargetSource {
                part_label: Some("LIFERAFT-BOOT".to_string()),
                ..Default::default()
            },
            &state,
            &boot_media,
            &policy,
        )
        .unwrap();
        assert_eq!(resolved_part.device_path, PathBuf::from("/dev/nvme0n1p2"));
        assert_eq!(resolved_part.backing_disk, "/dev/nvme0n1");

        let resolved_lv = resolve_local_boot_source(
            &BootTargetSource {
                lv: Some("vg-node/boot".to_string()),
                ..Default::default()
            },
            &state,
            &boot_media,
            &policy,
        )
        .unwrap();
        assert_eq!(resolved_lv.device_path, PathBuf::from("/dev/vg-node/boot"));
        assert_eq!(resolved_lv.lv_vg.as_deref(), Some("vg-node"));

        // Must refuse Partition 1 ESP
        let esp_err = resolve_local_boot_source(
            &BootTargetSource {
                part_label: Some("EFI System Partition".to_string()),
                ..Default::default()
            },
            &state,
            &boot_media,
            &policy,
        )
        .unwrap_err();
        assert!(matches!(esp_err, BootTargetError::EspProtected(_)));

        // Must refuse USB disk
        let usb_err = resolve_local_boot_source(
            &BootTargetSource {
                part_label: Some("USB-BOOT".to_string()),
                ..Default::default()
            },
            &state,
            &boot_media,
            &policy,
        )
        .unwrap_err();
        assert!(matches!(usb_err, BootTargetError::PolicyViolation(_)));

        // Must fail closed on unknown boot media
        let unknown_err = resolve_local_boot_source(
            &BootTargetSource {
                part_label: Some("LIFERAFT-BOOT".to_string()),
                ..Default::default()
            },
            &state,
            &BootMediaStatus::Unknown {
                reason: "efivar missing".to_string(),
            },
            &policy,
        )
        .unwrap_err();
        assert!(matches!(unknown_err, BootTargetError::BootMediaUnproven(_)));
    }

    #[test]
    fn stage_and_verify_local_boot_detects_tampering_and_symlinks() {
        let dir =
            std::env::temp_dir().join(format!("liferaft-boot-target-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let kernel = b"FAKE_LINUX_KERNEL_BYTES";
        let initrd = b"FAKE_INITRD_CPIO_BYTES";
        let dtb = b"FAKE_FDT_DTB_BYTES";
        let manifest = BootTargetManifest {
            api_version: BOOT_TARGET_API_VERSION.to_string(),
            kind: BOOT_TARGET_KIND.to_string(),
            name: "talos-v1.9.5".to_string(),
            arch: "x86_64".to_string(),
            uki: None,
            kernel: Some(BootArtifactRef {
                path: "vmlinuz".to_string(),
                sha256: sha256_hex(kernel),
            }),
            initrds: vec![BootArtifactRef {
                path: "initramfs.xz".to_string(),
                sha256: sha256_hex(initrd),
            }],
            dtb: Some(BootArtifactRef {
                path: "board.dtb".to_string(),
                sha256: sha256_hex(dtb),
            }),
            cmdline: Some("talos.platform=metal console=ttyS0".to_string()),
            extra_cmdline: Some("no5lvl".to_string()),
        };

        let manifest_sha = write_staged_local_boot_to_dir(
            &dir,
            "x86_64",
            &manifest,
            &[
                ("vmlinuz", kernel),
                ("initramfs.xz", initrd),
                ("board.dtb", dtb),
            ],
            Some(b"SIG_BYTES"),
        )
        .unwrap();

        // Pinned SHA-256 verification succeeds
        let loaded = load_verified_local_boot_from_dir(
            &dir,
            "x86_64",
            &LocalBootTrustAnchor::PinnedSha256(manifest_sha.clone()),
            1024 * 1024,
        )
        .unwrap();
        assert_eq!(loaded.kernel, kernel);
        assert_eq!(loaded.initrds, vec![initrd.to_vec()]);
        assert_eq!(loaded.dtb.as_deref(), Some(dtb.as_slice()));
        assert_eq!(loaded.cmdline, "talos.platform=metal console=ttyS0 no5lvl");

        // Signature verifier callback works
        let verifier = |_msg: &[u8], sig: &[u8]| {
            if sig == b"SIG_BYTES" {
                Ok(())
            } else {
                Err("bad sig".to_string())
            }
        };
        let loaded_sig = load_verified_local_boot_from_dir(
            &dir,
            "x86_64",
            &LocalBootTrustAnchor::SignatureVerifier(&verifier),
            1024 * 1024,
        )
        .unwrap();
        assert_eq!(loaded_sig.manifest_sha256, manifest_sha);

        // Custom staging limit rejects artifacts larger than max_artifact_bytes and accepts within limit
        let small_limit_err = write_staged_local_boot_to_dir_with_limit(
            &dir,
            "x86_64",
            &manifest,
            &[
                ("vmlinuz", kernel),
                ("initramfs.xz", initrd),
                ("board.dtb", dtb),
            ],
            Some(b"SIG_BYTES"),
            4,
        )
        .unwrap_err();
        assert!(
            matches!(small_limit_err, BootTargetError::VerificationFailed(ref m) if m.contains("exceeds"))
        );
        let custom_ok_sha = write_staged_local_boot_to_dir_with_limit(
            &dir,
            "x86_64",
            &manifest,
            &[
                ("vmlinuz", kernel),
                ("initramfs.xz", initrd),
                ("board.dtb", dtb),
            ],
            Some(b"SIG_BYTES"),
            1024 * 1024,
        )
        .unwrap();
        assert_eq!(custom_ok_sha, manifest_sha);

        // Bounds & suffix parser checks
        assert_eq!(
            parse_max_boot_artifact_bytes("536870912").unwrap(),
            DEFAULT_MAX_BOOT_ARTIFACT_BYTES
        );
        assert_eq!(
            parse_max_boot_artifact_bytes("1024MiB").unwrap(),
            1024 * 1024 * 1024
        );
        assert_eq!(
            parse_max_boot_artifact_bytes("2g").unwrap(),
            MAX_CONFIGURABLE_BOOT_ARTIFACT_BYTES
        );
        assert_eq!(
            parse_max_boot_artifact_bytes("16M").unwrap(),
            MIN_MAX_BOOT_ARTIFACT_BYTES
        );
        assert!(parse_max_boot_artifact_bytes("8M").is_err());
        assert!(parse_max_boot_artifact_bytes("3GiB").is_err());
        assert!(parse_max_boot_artifact_bytes("not-a-size").is_err());
        assert!(validate_max_boot_artifact_bytes(MIN_MAX_BOOT_ARTIFACT_BYTES as u64 - 1).is_err());
        assert!(
            validate_max_boot_artifact_bytes(MAX_CONFIGURABLE_BOOT_ARTIFACT_BYTES as u64 + 1)
                .is_err()
        );

        // Wrong pinned digest is rejected
        let wrong_pin = "0".repeat(64);
        let pin_err = load_verified_local_boot_from_dir(
            &dir,
            "x86_64",
            &LocalBootTrustAnchor::PinnedSha256(wrong_pin),
            1024 * 1024,
        )
        .unwrap_err();
        assert!(matches!(pin_err, BootTargetError::VerificationFailed(_)));

        // Tampering with kernel bytes is caught by artifact SHA-256
        fs::write(dir.join("liferaft-boot/vmlinuz"), b"TAMPERED_KERNEL").unwrap();
        let tamper_err = load_verified_local_boot_from_dir(
            &dir,
            "x86_64",
            &LocalBootTrustAnchor::PinnedSha256(manifest_sha.clone()),
            1024 * 1024,
        )
        .unwrap_err();
        assert!(matches!(tamper_err, BootTargetError::VerificationFailed(_)));

        // Symlink replacement is refused
        #[cfg(unix)]
        {
            fs::remove_file(dir.join("liferaft-boot/vmlinuz")).unwrap();
            std::os::unix::fs::symlink("/etc/hosts", dir.join("liferaft-boot/vmlinuz")).unwrap();
            let sym_err = load_verified_local_boot_from_dir(
                &dir,
                "x86_64",
                &LocalBootTrustAnchor::PinnedSha256(manifest_sha),
                1024 * 1024,
            )
            .unwrap_err();
            assert!(matches!(sym_err, BootTargetError::VerificationFailed(_)));
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
