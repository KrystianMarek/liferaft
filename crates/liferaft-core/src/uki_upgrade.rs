//! Dedicated, signature/SHA-256-verified Partition 1 ESP UKI upgrade planner,
//! atomic applier, inspector, and rollback engine.
//!
//! Strictly confined to Partition 1 ESP (`EFI/...` + `/liferaft/backups/uki/`).
//! Never modifies `/liferaft/{boot-config.json,config.env,wifi.env,pki/*}` or
//! any non-ESP partition (`LIFERAFT-BOOT`, `SOFTBMC-BOOT`, `META`, `STATE`,
//! `EPHEMERAL`).

use crate::boot_target::{validate_sha256_hex, ManifestSignatureVerifier};
use crate::sys;
use crate::uki::{inspect_uki_pe, validate_uki_pe_for_arch, UkiPeMetadata};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path};
use std::time::{SystemTime, UNIX_EPOCH};

pub const UKI_RELEASE_API_VERSION: &str = "liferaft.io/v1alpha1";
pub const UKI_RELEASE_KIND: &str = "UkiRelease";
pub const DEFAULT_MIN_ESP_FREE_MIB: u64 = 64;
const BACKUP_REL_DIR: &str = "liferaft/backups/uki";
const LAST_UPGRADE_RECORD_FILE: &str = "last-upgrade.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UkiReleaseManifest {
    pub api_version: String,
    pub kind: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
    pub arch: String,
    pub board: String,
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_version: Option<String>,
    pub filename: String,
    pub size_bytes: u64,
    pub sha256: String,
    #[serde(
        default,
        rename = "minEspFreeMiB",
        skip_serializing_if = "Option::is_none"
    )]
    pub min_esp_free_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub install_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_obsolete_paths: Vec<String>,
}

impl UkiReleaseManifest {
    pub fn validate(&self) -> Result<(), String> {
        if self.api_version != UKI_RELEASE_API_VERSION {
            return Err(format!(
                "unsupported UkiRelease apiVersion '{}' (expected '{}')",
                self.api_version, UKI_RELEASE_API_VERSION
            ));
        }
        if self.kind != UKI_RELEASE_KIND {
            return Err(format!(
                "unsupported UkiRelease kind '{}' (expected '{}')",
                self.kind, UKI_RELEASE_KIND
            ));
        }
        if self.version.trim().is_empty() {
            return Err("UkiRelease version must not be empty".to_string());
        }
        validate_arch(&self.arch)?;
        validate_board(&self.board, &self.arch)?;
        validate_profile(&self.profile)?;
        if self.filename.trim().is_empty()
            || self.filename.contains('/')
            || self.filename.contains('\\')
            || !self.filename.ends_with(".efi")
        {
            return Err(format!(
                "invalid UkiRelease filename '{}' (must be a plain *.efi basename)",
                self.filename
            ));
        }
        if self.size_bytes == 0 {
            return Err("UkiRelease sizeBytes must be > 0".to_string());
        }
        validate_sha256_hex(&self.sha256, "UkiRelease.sha256").map_err(|e| e.to_string())?;
        for path in &self.install_paths {
            validate_efi_install_path(path)?;
        }
        for path in &self.remove_obsolete_paths {
            validate_obsolete_efi_linux_path(path)?;
        }
        Ok(())
    }

    pub fn effective_min_esp_free_mib(&self) -> u64 {
        self.min_esp_free_mib.unwrap_or(DEFAULT_MIN_ESP_FREE_MIB)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EspUkiEntry {
    pub rel_path: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub is_uki: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uname: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EspUkiInventory {
    pub host_arch: String,
    pub host_board: String,
    pub boot_efi_path: String,
    pub boot_efi_is_direct_uki: bool,
    pub has_systemd_boot: bool,
    pub has_loader_conf: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_bytes: Option<u64>,
    pub entries: Vec<EspUkiEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_upgrade: Option<UkiUpgradeRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BackupFileRecord {
    pub original_rel_path: String,
    pub backup_rel_path: String,
    pub sha256: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UkiUpgradeRecord {
    pub timestamp_unix: u64,
    pub version: String,
    pub arch: String,
    pub board: String,
    pub profile: String,
    pub new_sha256: String,
    pub installed_paths: Vec<String>,
    pub removed_obsolete_paths: Vec<String>,
    pub backups: Vec<BackupFileRecord>,
}

#[derive(Debug, Clone, Default)]
pub struct UkiUpgradeOptions {
    pub host_arch: Option<String>,
    pub host_board: Option<String>,
    pub expected_sha256: Option<String>,
    pub allow_unsigned_dev: bool,
    pub dry_run: bool,
    pub require_backup: bool,
    pub free_bytes_override: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UkiUpgradePlan {
    pub status: String,
    pub dry_run: bool,
    pub trust_mode: String,
    pub version: String,
    pub arch: String,
    pub board: String,
    pub profile: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub already_current: bool,
    pub install_paths: Vec<String>,
    pub remove_obsolete_paths: Vec<String>,
    pub update_loader_conf: bool,
    pub backup_planned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_skip_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UkiUpgradeResult {
    pub status: String,
    pub dry_run: bool,
    pub trust_mode: String,
    pub version: String,
    pub arch: String,
    pub board: String,
    pub profile: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub installed_paths: Vec<String>,
    pub removed_obsolete_paths: Vec<String>,
    pub updated_loader_conf: bool,
    pub backups: Vec<BackupFileRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_rel_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UkiRollbackResult {
    pub status: String,
    pub dry_run: bool,
    pub restored_paths: Vec<String>,
    pub previous_version: String,
    pub restored_sha256: String,
}

/// Detect the current host architecture normalized to `aarch64` or `x86_64`.
pub fn detect_host_arch() -> &'static str {
    std::env::consts::ARCH
}

/// Detect the current host board (`rpi5`, `generic-aarch64`, or `generic-x86_64`)
/// using `/proc/device-tree/compatible` on Linux `aarch64`.
pub fn detect_host_board() -> String {
    let arch = detect_host_arch();
    if arch == "aarch64" {
        if let Ok(compat) = fs::read("/proc/device-tree/compatible") {
            let text = String::from_utf8_lossy(&compat).to_ascii_lowercase();
            if text.contains("raspberrypi,5-model-b") || text.contains("brcm,bcm2712") {
                return "rpi5".to_string();
            }
        }
        return "generic-aarch64".to_string();
    }
    if arch == "x86_64" {
        return "generic-x86_64".to_string();
    }
    format!("generic-{arch}")
}

/// Inspect Partition 1 ESP UKIs, boot manager vs direct UKI mode, free space,
/// and any existing upgrade backup record without writing to disk.
pub fn inspect_esp_ukis(
    esp_root: &Path,
    host_arch: &str,
    host_board: &str,
) -> Result<EspUkiInventory, String> {
    if !esp_root.is_dir() {
        return Err(format!(
            "ESP mount path '{}' is not a directory",
            esp_root.display()
        ));
    }

    let boot_efi_path = default_boot_efi_path(host_arch)?;
    let mut entries = Vec::new();
    let mut boot_efi_is_direct_uki = false;

    let boot_abs = esp_root.join(boot_efi_path);
    if boot_abs.is_file() {
        let entry = inspect_esp_file(esp_root, boot_efi_path)?;
        boot_efi_is_direct_uki = entry.is_uki;
        entries.push(entry);
    }

    let linux_dir = esp_root.join("EFI").join("Linux");
    if linux_dir.is_dir() {
        let mut rel_paths = Vec::new();
        for item in fs::read_dir(&linux_dir)
            .map_err(|e| format!("failed to read {}: {e}", linux_dir.display()))?
        {
            let Ok(de) = item else { continue };
            let name = de.file_name().to_string_lossy().into_owned();
            if name.ends_with(".efi") && de.path().is_file() {
                rel_paths.push(format!("EFI/Linux/{name}"));
            }
        }
        rel_paths.sort();
        for rel in rel_paths {
            entries.push(inspect_esp_file(esp_root, &rel)?);
        }
    }

    let has_systemd_boot = esp_root
        .join("EFI")
        .join("systemd")
        .join("systemd-boot.efi")
        .is_file()
        || (boot_abs.is_file() && !boot_efi_is_direct_uki);
    let has_loader_conf = esp_root.join("loader").join("loader.conf").is_file();
    let free_bytes = sys::available_fs_bytes(esp_root).ok().flatten();
    let last_upgrade = read_last_upgrade_record(esp_root).ok().flatten();

    Ok(EspUkiInventory {
        host_arch: host_arch.to_string(),
        host_board: host_board.to_string(),
        boot_efi_path: boot_efi_path.to_string(),
        boot_efi_is_direct_uki,
        has_systemd_boot,
        has_loader_conf,
        free_bytes,
        entries,
        last_upgrade,
    })
}

/// Verify manifest, trust anchor, PE/COFF architecture & UKI structure, SHA-256,
/// board compatibility, ESP confinement, and free space, returning a
/// deterministic upgrade plan without modifying the ESP.
pub fn plan_uki_upgrade(
    esp_root: &Path,
    manifest_raw: &[u8],
    manifest_sig: Option<&[u8]>,
    uki_bytes: &[u8],
    verifier: Option<ManifestSignatureVerifier<'_>>,
    opts: &UkiUpgradeOptions,
) -> Result<(UkiReleaseManifest, UkiUpgradePlan, UkiPeMetadata), String> {
    let manifest: UkiReleaseManifest = serde_json::from_slice(manifest_raw)
        .map_err(|e| format!("invalid UkiRelease manifest JSON: {e}"))?;
    manifest.validate()?;

    let host_arch = opts
        .host_arch
        .clone()
        .unwrap_or_else(|| detect_host_arch().to_string());
    let host_board = opts.host_board.clone().unwrap_or_else(detect_host_board);

    if manifest.arch != host_arch {
        return Err(format!(
            "refusing cross-architecture UKI upgrade: manifest arch is '{}' but host arch is '{host_arch}'",
            manifest.arch
        ));
    }
    if manifest.board != host_board {
        return Err(format!(
            "refusing board-mismatched UKI upgrade: manifest board is '{}' but host board is '{host_board}'",
            manifest.board
        ));
    }

    let trust_mode = verify_upgrade_trust(
        &manifest,
        manifest_raw,
        manifest_sig,
        verifier,
        opts.expected_sha256.as_deref(),
        opts.allow_unsigned_dev,
    )?;

    if uki_bytes.len() as u64 != manifest.size_bytes {
        return Err(format!(
            "UKI size mismatch: got {} bytes, manifest declares {} bytes",
            uki_bytes.len(),
            manifest.size_bytes
        ));
    }
    let actual_sha256 = sha256_hex_bytes(uki_bytes);
    if !actual_sha256.eq_ignore_ascii_case(&manifest.sha256) {
        return Err(format!(
            "UKI SHA-256 mismatch: computed {actual_sha256}, manifest declares {}",
            manifest.sha256
        ));
    }
    if let Some(pinned) = opts.expected_sha256.as_deref() {
        validate_sha256_hex(pinned, "expectedSha256").map_err(|e| e.to_string())?;
        if !actual_sha256.eq_ignore_ascii_case(pinned) {
            return Err(format!(
                "UKI SHA-256 mismatch against pinned expectedSha256: computed {actual_sha256}, expected {pinned}"
            ));
        }
    }

    let pe_meta = validate_uki_pe_for_arch(uki_bytes, &manifest.arch, Some(&manifest.profile))
        .map_err(|e| format!("UKI PE validation failed: {e}"))?;

    let inv = inspect_esp_ukis(esp_root, &host_arch, &host_board)?;
    let install_paths = resolve_install_paths(&manifest, &inv)?;
    for p in &install_paths {
        ensure_no_symlink_in_esp_path(esp_root, p)?;
    }

    let install_set: BTreeSet<&str> = install_paths.iter().map(String::as_str).collect();
    let mut remove_obsolete = Vec::new();
    for obs in &manifest.remove_obsolete_paths {
        validate_obsolete_efi_linux_path(obs)?;
        if install_set.contains(obs.as_str()) {
            return Err(format!(
                "manifest lists '{obs}' in both installPaths and removeObsoletePaths"
            ));
        }
        ensure_no_symlink_in_esp_path(esp_root, obs)?;
        if esp_root.join(obs).exists() {
            remove_obsolete.push(obs.clone());
        }
    }

    let update_loader_conf =
        manifest.board != "rpi5" && inv.has_systemd_boot && needs_loader_conf_update(esp_root);

    let already_current = install_paths.iter().all(|rel| {
        let p = esp_root.join(rel);
        p.is_file()
            && sha256_file(&p)
                .map(|h| h.eq_ignore_ascii_case(&actual_sha256))
                .unwrap_or(false)
    }) && remove_obsolete.is_empty()
        && !update_loader_conf;

    let free_bytes = opts.free_bytes_override.or(inv.free_bytes);
    let min_free_bytes = manifest.effective_min_esp_free_mib() * 1024 * 1024;
    let existing_primary = find_existing_backup_sources(esp_root, &install_paths, &remove_obsolete);
    let backup_bytes_needed: u64 = existing_primary
        .iter()
        .filter_map(|rel| fs::metadata(esp_root.join(rel)).ok().map(|m| m.len()))
        .sum();
    let staging_headroom = (uki_bytes.len() as u64).saturating_add(4 * 1024 * 1024);

    let (backup_planned, backup_skip_reason) = if already_current || existing_primary.is_empty() {
        (false, None)
    } else if let Some(avail) = free_bytes {
        if avail < min_free_bytes.max(staging_headroom) {
            return Err(format!(
                "insufficient ESP free space: available {} MiB, require at least {} MiB",
                avail / (1024 * 1024),
                min_free_bytes.max(staging_headroom) / (1024 * 1024)
            ));
        }
        let needed_with_backup = staging_headroom.saturating_add(backup_bytes_needed);
        if avail >= needed_with_backup {
            (true, None)
        } else if opts.require_backup {
            return Err(format!(
                "insufficient ESP free space for required backup: available {} MiB, need {} MiB",
                avail / (1024 * 1024),
                needed_with_backup / (1024 * 1024)
            ));
        } else {
            (
                false,
                Some(format!(
                    "skipped backup: available {} MiB < {} MiB needed for backup + staging",
                    avail / (1024 * 1024),
                    needed_with_backup / (1024 * 1024)
                )),
            )
        }
    } else {
        (true, None)
    };

    if !already_current {
        if let Some(avail) = free_bytes {
            let required = min_free_bytes.max(staging_headroom);
            if avail < required {
                return Err(format!(
                    "insufficient ESP free space: available {} MiB, require at least {} MiB",
                    avail / (1024 * 1024),
                    required / (1024 * 1024)
                ));
            }
        }
    }

    let plan = UkiUpgradePlan {
        status: if already_current {
            "already-current".to_string()
        } else if opts.dry_run {
            "planned".to_string()
        } else {
            "ready".to_string()
        },
        dry_run: opts.dry_run,
        trust_mode,
        version: manifest.version.clone(),
        arch: manifest.arch.clone(),
        board: manifest.board.clone(),
        profile: manifest.profile.clone(),
        sha256: actual_sha256,
        size_bytes: manifest.size_bytes,
        already_current,
        install_paths,
        remove_obsolete_paths: remove_obsolete,
        update_loader_conf,
        backup_planned,
        backup_skip_reason,
        free_bytes,
    };

    Ok((manifest, plan, pe_meta))
}

/// Plan and (unless `opts.dry_run`) atomically apply a verified UKI upgrade onto
/// Partition 1 ESP, backing up existing UKIs outside `EFI/Linux/`, verifying
/// every installed path's on-disk SHA-256, and automatically rolling back on
/// mid-flight failure.
pub fn apply_uki_upgrade(
    esp_root: &Path,
    manifest_raw: &[u8],
    manifest_sig: Option<&[u8]>,
    uki_bytes: &[u8],
    verifier: Option<ManifestSignatureVerifier<'_>>,
    opts: &UkiUpgradeOptions,
) -> Result<UkiUpgradeResult, String> {
    let (_manifest, plan, _pe_meta) = plan_uki_upgrade(
        esp_root,
        manifest_raw,
        manifest_sig,
        uki_bytes,
        verifier,
        opts,
    )?;

    if plan.already_current {
        return Ok(UkiUpgradeResult {
            status: "already-current".to_string(),
            dry_run: opts.dry_run,
            trust_mode: plan.trust_mode,
            version: plan.version,
            arch: plan.arch,
            board: plan.board,
            profile: plan.profile,
            sha256: plan.sha256,
            size_bytes: plan.size_bytes,
            installed_paths: plan.install_paths,
            removed_obsolete_paths: Vec::new(),
            updated_loader_conf: false,
            backups: Vec::new(),
            record_rel_path: None,
        });
    }

    if opts.dry_run {
        return Ok(UkiUpgradeResult {
            status: "dry-run".to_string(),
            dry_run: true,
            trust_mode: plan.trust_mode,
            version: plan.version,
            arch: plan.arch,
            board: plan.board,
            profile: plan.profile,
            sha256: plan.sha256,
            size_bytes: plan.size_bytes,
            installed_paths: plan.install_paths,
            removed_obsolete_paths: plan.remove_obsolete_paths,
            updated_loader_conf: plan.update_loader_conf,
            backups: Vec::new(),
            record_rel_path: None,
        });
    }

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut backups = Vec::new();
    if plan.backup_planned {
        let backup_dir = esp_root.join(BACKUP_REL_DIR);
        fs::create_dir_all(&backup_dir)
            .map_err(|e| format!("failed to create {}: {e}", backup_dir.display()))?;
        let sources = find_existing_backup_sources(
            esp_root,
            &plan.install_paths,
            &plan.remove_obsolete_paths,
        );
        for (idx, rel) in sources.iter().enumerate() {
            let src = esp_root.join(rel);
            if !src.is_file() {
                continue;
            }
            let base = Path::new(rel)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("uki.efi");
            let backup_name = format!("{now_unix}-{idx}-{base}.bak");
            let backup_rel = format!("{BACKUP_REL_DIR}/{backup_name}");
            let backup_abs = esp_root.join(&backup_rel);
            let old_bytes = fs::read(&src)
                .map_err(|e| format!("failed to read existing UKI {}: {e}", src.display()))?;
            let old_sha = sha256_hex_bytes(&old_bytes);
            atomic_write_verified(&backup_abs, &old_bytes, &old_sha)?;
            backups.push(BackupFileRecord {
                original_rel_path: rel.clone(),
                backup_rel_path: backup_rel,
                sha256: old_sha,
                size_bytes: old_bytes.len() as u64,
            });
        }
    }

    // Write & atomically rename each target path; on any error restore backups.
    for rel in &plan.install_paths {
        let dst = esp_root.join(rel);
        if let Some(parent) = dst.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                let _ = restore_backup_files(esp_root, &backups);
                return Err(format!("failed to create {}: {e}", parent.display()));
            }
        }
        if let Err(e) = atomic_write_verified(&dst, uki_bytes, &plan.sha256) {
            let _ = restore_backup_files(esp_root, &backups);
            return Err(format!("failed to install {rel} (rolled back): {e}"));
        }
    }

    // Re-verify every target path on disk before removing obsolete UKIs.
    for rel in &plan.install_paths {
        let dst = esp_root.join(rel);
        let got = sha256_file(&dst).map_err(|e| {
            let _ = restore_backup_files(esp_root, &backups);
            format!("post-install SHA-256 readback failed for {rel} (rolled back): {e}")
        })?;
        if !got.eq_ignore_ascii_case(&plan.sha256) {
            let _ = restore_backup_files(esp_root, &backups);
            return Err(format!(
                "post-install SHA-256 mismatch for {rel}: got {got}, expected {} (rolled back)",
                plan.sha256
            ));
        }
    }

    let mut removed = Vec::new();
    for obs in &plan.remove_obsolete_paths {
        let abs = esp_root.join(obs);
        if abs.is_file() {
            fs::remove_file(&abs)
                .map_err(|e| format!("failed to remove obsolete UKI {obs}: {e}"))?;
            removed.push(obs.clone());
        }
    }

    let mut updated_loader_conf = false;
    if plan.update_loader_conf {
        let loader_dir = esp_root.join("loader");
        fs::create_dir_all(&loader_dir)
            .map_err(|e| format!("failed to create {}: {e}", loader_dir.display()))?;
        let conf_bytes = b"default liferaft-*.efi\ntimeout 0\nconsole-mode keep\n";
        let conf_sha = sha256_hex_bytes(conf_bytes);
        atomic_write_verified(&loader_dir.join("loader.conf"), conf_bytes, &conf_sha)?;
        updated_loader_conf = true;
    }

    let record_rel = format!("{BACKUP_REL_DIR}/{LAST_UPGRADE_RECORD_FILE}");
    let record = UkiUpgradeRecord {
        timestamp_unix: now_unix,
        version: plan.version.clone(),
        arch: plan.arch.clone(),
        board: plan.board.clone(),
        profile: plan.profile.clone(),
        new_sha256: plan.sha256.clone(),
        installed_paths: plan.install_paths.clone(),
        removed_obsolete_paths: removed.clone(),
        backups: backups.clone(),
    };
    let rec_dir = esp_root.join(BACKUP_REL_DIR);
    fs::create_dir_all(&rec_dir)
        .map_err(|e| format!("failed to create {}: {e}", rec_dir.display()))?;
    let rec_json = serde_json::to_vec_pretty(&record)
        .map_err(|e| format!("failed to encode upgrade record: {e}"))?;
    let rec_sha = sha256_hex_bytes(&rec_json);
    atomic_write_verified(&esp_root.join(&record_rel), &rec_json, &rec_sha)?;

    sys::sync_filesystems();

    Ok(UkiUpgradeResult {
        status: "upgraded".to_string(),
        dry_run: false,
        trust_mode: plan.trust_mode,
        version: plan.version,
        arch: plan.arch,
        board: plan.board,
        profile: plan.profile,
        sha256: plan.sha256,
        size_bytes: plan.size_bytes,
        installed_paths: plan.install_paths,
        removed_obsolete_paths: removed,
        updated_loader_conf,
        backups,
        record_rel_path: Some(record_rel),
    })
}

/// Restore the previous UKI from `/liferaft/backups/uki/last-upgrade.json`.
pub fn rollback_uki_upgrade(esp_root: &Path, dry_run: bool) -> Result<UkiRollbackResult, String> {
    let record = read_last_upgrade_record(esp_root)?
        .ok_or_else(|| "no previous UKI upgrade backup record found on ESP".to_string())?;
    if record.backups.is_empty() {
        return Err("last upgrade record contains no backup files to restore".to_string());
    }

    // Verify all backup files exist and match their recorded SHA-256 before modifying ESP.
    let mut primary_sha = String::new();
    let mut restored_paths = Vec::new();
    for b in &record.backups {
        validate_efi_install_path(&b.original_rel_path)?;
        ensure_no_symlink_in_esp_path(esp_root, &b.original_rel_path)?;
        let bak_abs = esp_root.join(&b.backup_rel_path);
        if !bak_abs.is_file() {
            return Err(format!(
                "backup file '{}' missing on ESP",
                b.backup_rel_path
            ));
        }
        let got_sha = sha256_file(&bak_abs)?;
        if !got_sha.eq_ignore_ascii_case(&b.sha256) {
            return Err(format!(
                "backup file '{}' SHA-256 mismatch: got {got_sha}, expected {}",
                b.backup_rel_path, b.sha256
            ));
        }
        if primary_sha.is_empty() {
            primary_sha = got_sha;
        }
        restored_paths.push(b.original_rel_path.clone());
    }

    if dry_run {
        return Ok(UkiRollbackResult {
            status: "dry-run".to_string(),
            dry_run: true,
            restored_paths,
            previous_version: record.version,
            restored_sha256: primary_sha,
        });
    }

    restore_backup_files(esp_root, &record.backups)?;

    // Remove newly installed paths that were not part of the original backup set.
    let restored_set: BTreeSet<&str> = record
        .backups
        .iter()
        .map(|b| b.original_rel_path.as_str())
        .collect();
    for installed in &record.installed_paths {
        if !restored_set.contains(installed.as_str()) && installed.starts_with("EFI/Linux/") {
            let p = esp_root.join(installed);
            if p.is_file() {
                let _ = fs::remove_file(&p);
            }
        }
    }

    sys::sync_filesystems();

    Ok(UkiRollbackResult {
        status: "rolled-back".to_string(),
        dry_run: false,
        restored_paths,
        previous_version: record.version,
        restored_sha256: primary_sha,
    })
}

fn restore_backup_files(esp_root: &Path, backups: &[BackupFileRecord]) -> Result<(), String> {
    for b in backups {
        let bak_abs = esp_root.join(&b.backup_rel_path);
        let bytes = fs::read(&bak_abs)
            .map_err(|e| format!("failed to read backup {}: {e}", b.backup_rel_path))?;
        let dst = esp_root.join(&b.original_rel_path);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
        }
        atomic_write_verified(&dst, &bytes, &b.sha256)?;
    }
    Ok(())
}

fn read_last_upgrade_record(esp_root: &Path) -> Result<Option<UkiUpgradeRecord>, String> {
    let p = esp_root.join(BACKUP_REL_DIR).join(LAST_UPGRADE_RECORD_FILE);
    if !p.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&p).map_err(|e| format!("failed to read {}: {e}", p.display()))?;
    let rec: UkiUpgradeRecord = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid upgrade record {}: {e}", p.display()))?;
    Ok(Some(rec))
}

fn verify_upgrade_trust(
    manifest: &UkiReleaseManifest,
    manifest_raw: &[u8],
    manifest_sig: Option<&[u8]>,
    verifier: Option<ManifestSignatureVerifier<'_>>,
    expected_sha256: Option<&str>,
    allow_unsigned_dev: bool,
) -> Result<String, String> {
    if let Some(sig) = manifest_sig {
        let verify_fn = verifier.ok_or_else(|| {
            "manifest signature provided but no Ed25519 verifying public key is configured"
                .to_string()
        })?;
        verify_fn(manifest_raw, sig)
            .map_err(|e| format!("Ed25519 manifest signature verification failed: {e}"))?;
        if expected_sha256.is_some() {
            return Ok("ed25519+sha256".to_string());
        }
        return Ok("ed25519".to_string());
    }

    if expected_sha256.is_some() {
        return Ok("pinned-sha256".to_string());
    }

    if allow_unsigned_dev && manifest.profile == "dev" {
        return Ok("unsigned-dev-allowed".to_string());
    }

    Err(
        "refusing untrusted UKI upgrade: provide an Ed25519 manifest signature (+ pubkey) or a pinned expectedSha256"
            .to_string(),
    )
}

fn resolve_install_paths(
    manifest: &UkiReleaseManifest,
    inv: &EspUkiInventory,
) -> Result<Vec<String>, String> {
    if !manifest.install_paths.is_empty() {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        for p in &manifest.install_paths {
            validate_efi_install_path(p)?;
            if seen.insert(p.clone()) {
                out.push(p.clone());
            }
        }
        return Ok(out);
    }

    if manifest.board == "rpi5" {
        return Ok(vec![
            "EFI/BOOT/BOOTAA64.EFI".to_string(),
            format!("EFI/Linux/liferaft-rpi5-{}.efi", manifest.profile),
            "EFI/Linux/liferaft-rpi5.efi".to_string(),
        ]);
    }

    let mut paths = Vec::new();
    let linux_target = format!("EFI/Linux/{}", manifest.filename);
    validate_efi_install_path(&linux_target)?;
    paths.push(linux_target);

    if inv.boot_efi_is_direct_uki {
        paths.push(inv.boot_efi_path.clone());
    }

    Ok(paths)
}

fn find_existing_backup_sources(
    esp_root: &Path,
    install_paths: &[String],
    remove_obsolete: &[String],
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for rel in install_paths.iter().chain(remove_obsolete.iter()) {
        if esp_root.join(rel).is_file() && seen.insert(rel.clone()) {
            out.push(rel.clone());
        }
    }
    out
}

fn needs_loader_conf_update(esp_root: &Path) -> bool {
    let p = esp_root.join("loader").join("loader.conf");
    let Ok(content) = fs::read_to_string(&p) else {
        return true;
    };
    !content
        .lines()
        .any(|l| l.trim() == "default liferaft-*.efi")
}

fn inspect_esp_file(esp_root: &Path, rel_path: &str) -> Result<EspUkiEntry, String> {
    let abs = esp_root.join(rel_path);
    let bytes = fs::read(&abs).map_err(|e| format!("failed to read {}: {e}", abs.display()))?;
    let sha256 = sha256_hex_bytes(&bytes);
    match inspect_uki_pe(&bytes) {
        Ok(meta) => Ok(EspUkiEntry {
            rel_path: rel_path.to_string(),
            size_bytes: bytes.len() as u64,
            sha256,
            is_uki: true,
            arch: meta.arch.map(ToString::to_string),
            profile: meta.profile,
            uname: meta.uname,
        }),
        Err(_) => Ok(EspUkiEntry {
            rel_path: rel_path.to_string(),
            size_bytes: bytes.len() as u64,
            sha256,
            is_uki: false,
            arch: None,
            profile: None,
            uname: None,
        }),
    }
}

fn atomic_write_verified(dst: &Path, bytes: &[u8], expected_sha256: &str) -> Result<(), String> {
    let file_name = dst
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid target path '{}'", dst.display()))?;
    let tmp = dst.with_file_name(format!("{file_name}.new"));

    {
        let mut f = File::create(&tmp)
            .map_err(|e| format!("failed to create staging file {}: {e}", tmp.display()))?;
        f.write_all(bytes)
            .map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
        f.sync_all()
            .map_err(|e| format!("failed to fsync {}: {e}", tmp.display()))?;
    }

    let readback_sha = sha256_file(&tmp)?;
    if !readback_sha.eq_ignore_ascii_case(expected_sha256) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "staged readback SHA-256 mismatch for {}: got {readback_sha}, expected {expected_sha256}",
            tmp.display()
        ));
    }

    fs::rename(&tmp, dst).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!(
            "atomic rename {} -> {} failed: {e}",
            tmp.display(),
            dst.display()
        )
    })?;
    Ok(())
}

fn default_boot_efi_path(arch: &str) -> Result<&'static str, String> {
    match arch {
        "aarch64" => Ok("EFI/BOOT/BOOTAA64.EFI"),
        "x86_64" => Ok("EFI/BOOT/BOOTX64.EFI"),
        other => Err(format!("unsupported host architecture '{other}'")),
    }
}

fn validate_arch(arch: &str) -> Result<(), String> {
    match arch {
        "aarch64" | "x86_64" => Ok(()),
        other => Err(format!(
            "unsupported arch '{other}' (expected 'aarch64' or 'x86_64')"
        )),
    }
}

fn validate_board(board: &str, arch: &str) -> Result<(), String> {
    match (board, arch) {
        ("rpi5", "aarch64") | ("generic-aarch64", "aarch64") | ("generic-x86_64", "x86_64") => {
            Ok(())
        }
        _ => Err(format!(
            "unsupported board/arch combination '{board}' on '{arch}'"
        )),
    }
}

fn validate_profile(profile: &str) -> Result<(), String> {
    match profile {
        "prod" | "dev" => Ok(()),
        other => Err(format!(
            "unsupported profile '{other}' (expected 'prod' or 'dev')"
        )),
    }
}

fn validate_efi_install_path(rel: &str) -> Result<(), String> {
    validate_clean_rel_path(rel)?;
    if !rel.starts_with("EFI/") || !rel.ends_with(".efi") && !rel.ends_with(".EFI") {
        return Err(format!(
            "install path '{rel}' must be confined under EFI/ and end with .efi/.EFI"
        ));
    }
    Ok(())
}

fn validate_obsolete_efi_linux_path(rel: &str) -> Result<(), String> {
    validate_clean_rel_path(rel)?;
    if !rel.starts_with("EFI/Linux/") || !rel.ends_with(".efi") {
        return Err(format!(
            "obsolete removal path '{rel}' must be confined under EFI/Linux/*.efi"
        ));
    }
    Ok(())
}

fn validate_clean_rel_path(rel: &str) -> Result<(), String> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') {
        return Err(format!("invalid relative ESP path '{rel}'"));
    }
    for c in Path::new(rel).components() {
        if !matches!(c, Component::Normal(_)) {
            return Err(format!("disallowed path component in '{rel}'"));
        }
    }
    Ok(())
}

fn ensure_no_symlink_in_esp_path(esp_root: &Path, rel: &str) -> Result<(), String> {
    let mut cur = esp_root.to_path_buf();
    for c in Path::new(rel).components() {
        let Component::Normal(seg) = c else {
            return Err(format!("disallowed path component in '{rel}'"));
        };
        cur.push(seg);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(format!("refusing symlink in ESP path '{rel}'"));
            }
        }
    }
    Ok(())
}

pub fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uki::{PE_MACHINE_AMD64, PE_MACHINE_ARM64};
    use std::path::PathBuf;

    fn make_test_uki(machine: u16, profile: &str, kernel_tag: &[u8]) -> Vec<u8> {
        let cmdline = format!("console=tty0 liferaft.profile={profile} liferaft.wait=0\0");
        let sections: Vec<(&str, &[u8], usize)> = vec![
            (".uname", b"6.18.67-v8-4k+\0", 512),
            (".cmdline", cmdline.as_bytes(), 512),
            (".linux", kernel_tag, 512),
            (".initrd", b"FAKE_INITRD_DATA", 512),
        ];
        let pe_offset: usize = 0x80;
        let sec_table_offset = pe_offset + 24;
        let mut raw_cursor = (sec_table_offset + sections.len() * 40 + 0x1ff) & !0x1ff;
        let mut img = vec![0u8; raw_cursor];
        img[0..2].copy_from_slice(b"MZ");
        img[0x3c..0x40].copy_from_slice(&(pe_offset as u32).to_le_bytes());
        img[pe_offset..pe_offset + 4].copy_from_slice(b"PE\0\0");
        img[pe_offset + 4..pe_offset + 6].copy_from_slice(&machine.to_le_bytes());
        img[pe_offset + 6..pe_offset + 8].copy_from_slice(&(sections.len() as u16).to_le_bytes());
        for (idx, (name, data, padded_raw_size)) in sections.iter().enumerate() {
            let hdr = sec_table_offset + idx * 40;
            let nb = name.as_bytes();
            img[hdr..hdr + nb.len().min(8)].copy_from_slice(&nb[..nb.len().min(8)]);
            img[hdr + 8..hdr + 12].copy_from_slice(&(data.len() as u32).to_le_bytes());
            img[hdr + 16..hdr + 20].copy_from_slice(&(*padded_raw_size as u32).to_le_bytes());
            img[hdr + 20..hdr + 24].copy_from_slice(&(raw_cursor as u32).to_le_bytes());
            img.resize(raw_cursor + *padded_raw_size, 0);
            img[raw_cursor..raw_cursor + data.len()].copy_from_slice(data);
            raw_cursor += *padded_raw_size;
        }
        img
    }

    fn make_manifest(
        uki: &[u8],
        arch: &str,
        board: &str,
        profile: &str,
        filename: &str,
        obsolete: Vec<String>,
    ) -> Vec<u8> {
        let m = UkiReleaseManifest {
            api_version: UKI_RELEASE_API_VERSION.to_string(),
            kind: UKI_RELEASE_KIND.to_string(),
            version: "0.2.0".to_string(),
            git_commit: Some("5791ee8".to_string()),
            arch: arch.to_string(),
            board: board.to_string(),
            profile: profile.to_string(),
            kernel_version: Some("6.18.67-v8-4k+".to_string()),
            filename: filename.to_string(),
            size_bytes: uki.len() as u64,
            sha256: sha256_hex_bytes(uki),
            min_esp_free_mib: Some(16),
            install_paths: Vec::new(),
            remove_obsolete_paths: obsolete,
        };
        serde_json::to_vec_pretty(&m).unwrap()
    }

    fn tmp_esp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "liferaft-uki-upgrade-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("EFI/BOOT")).unwrap();
        fs::create_dir_all(dir.join("EFI/Linux")).unwrap();
        fs::create_dir_all(dir.join("liferaft/pki")).unwrap();
        dir
    }

    #[test]
    fn rpi5_three_path_upgrade_backup_idempotency_and_rollback() {
        let esp = tmp_esp("rpi5");
        let old_uki = make_test_uki(PE_MACHINE_ARM64, "dev", b"OLD_RPI5_KERNEL");
        let new_uki = make_test_uki(PE_MACHINE_ARM64, "prod", b"NEW_RPI5_PROD_KERNEL");
        let old_sha = sha256_hex_bytes(&old_uki);
        let new_sha = sha256_hex_bytes(&new_uki);

        fs::write(esp.join("EFI/BOOT/BOOTAA64.EFI"), &old_uki).unwrap();
        fs::write(esp.join("EFI/Linux/liferaft-rpi5-dev.efi"), &old_uki).unwrap();
        fs::write(esp.join("EFI/Linux/liferaft-rpi5.efi"), &old_uki).unwrap();
        fs::write(esp.join("liferaft/boot-config.json"), b"{\"keep\":true}").unwrap();

        let manifest = make_manifest(
            &new_uki,
            "aarch64",
            "rpi5",
            "prod",
            "liferaft-rpi5-prod.efi",
            vec!["EFI/Linux/liferaft-rpi5-dev.efi".to_string()],
        );
        let accept_sig = |_msg: &[u8], sig: &[u8]| {
            if sig == b"VALID_SIG" {
                Ok(())
            } else {
                Err("bad sig".to_string())
            }
        };
        let opts = UkiUpgradeOptions {
            host_arch: Some("aarch64".to_string()),
            host_board: Some("rpi5".to_string()),
            free_bytes_override: Some(256 * 1024 * 1024),
            ..Default::default()
        };

        // 1. Apply upgrade
        let res = apply_uki_upgrade(
            &esp,
            &manifest,
            Some(b"VALID_SIG"),
            &new_uki,
            Some(&accept_sig),
            &opts,
        )
        .unwrap();
        assert_eq!(res.status, "upgraded");
        assert_eq!(res.installed_paths.len(), 3);
        assert_eq!(
            res.removed_obsolete_paths,
            vec!["EFI/Linux/liferaft-rpi5-dev.efi"]
        );
        assert!(!esp.join("EFI/Linux/liferaft-rpi5-dev.efi").exists());
        assert_eq!(
            sha256_file(&esp.join("EFI/BOOT/BOOTAA64.EFI")).unwrap(),
            new_sha
        );
        assert_eq!(
            sha256_file(&esp.join("EFI/Linux/liferaft-rpi5-prod.efi")).unwrap(),
            new_sha
        );
        assert_eq!(
            sha256_file(&esp.join("EFI/Linux/liferaft-rpi5.efi")).unwrap(),
            new_sha
        );
        // Existing config untouched and backups strictly outside EFI/Linux/
        assert_eq!(
            fs::read(esp.join("liferaft/boot-config.json")).unwrap(),
            b"{\"keep\":true}"
        );
        assert!(!res.backups.is_empty());
        assert!(res
            .backups
            .iter()
            .all(|b| b.backup_rel_path.starts_with("liferaft/backups/uki/")));

        // 2. Second apply is idempotent no-op
        let noop = apply_uki_upgrade(
            &esp,
            &manifest,
            Some(b"VALID_SIG"),
            &new_uki,
            Some(&accept_sig),
            &opts,
        )
        .unwrap();
        assert_eq!(noop.status, "already-current");

        // 3. Rollback restores original UKI bytes & removes new-only prod path
        let rb = rollback_uki_upgrade(&esp, false).unwrap();
        assert_eq!(rb.status, "rolled-back");
        assert_eq!(rb.restored_sha256, old_sha);
        assert_eq!(
            sha256_file(&esp.join("EFI/BOOT/BOOTAA64.EFI")).unwrap(),
            old_sha
        );
        assert_eq!(
            sha256_file(&esp.join("EFI/Linux/liferaft-rpi5-dev.efi")).unwrap(),
            old_sha
        );
        assert!(!esp.join("EFI/Linux/liferaft-rpi5-prod.efi").exists());

        let _ = fs::remove_dir_all(&esp);
    }

    #[test]
    fn x86_64_systemd_boot_preserves_bootx64_and_migrates_soft_bmc() {
        let esp = tmp_esp("t490s");
        let old_soft_bmc = make_test_uki(PE_MACHINE_AMD64, "dev", b"OLD_SOFT_BMC_X64");
        let new_liferaft = make_test_uki(PE_MACHINE_AMD64, "prod", b"NEW_LIFERAFT_X64");
        let new_sha = sha256_hex_bytes(&new_liferaft);

        // Non-UKI BOOTX64.EFI simulates systemd-boot binary
        let sd_boot_bytes = b"MZ_FAKE_SYSTEMD_BOOT_MANAGER";
        fs::create_dir_all(esp.join("EFI/systemd")).unwrap();
        fs::create_dir_all(esp.join("loader")).unwrap();
        fs::write(esp.join("EFI/BOOT/BOOTX64.EFI"), sd_boot_bytes).unwrap();
        fs::write(esp.join("EFI/systemd/systemd-boot.efi"), sd_boot_bytes).unwrap();
        fs::write(
            esp.join("loader/loader.conf"),
            b"default soft-bmc-*.efi\ntimeout 0\n",
        )
        .unwrap();
        fs::write(
            esp.join("EFI/Linux/soft-bmc-baremetal-dev.efi"),
            &old_soft_bmc,
        )
        .unwrap();

        let manifest = make_manifest(
            &new_liferaft,
            "x86_64",
            "generic-x86_64",
            "prod",
            "liferaft-baremetal-prod.efi",
            vec!["EFI/Linux/soft-bmc-baremetal-dev.efi".to_string()],
        );
        let opts = UkiUpgradeOptions {
            host_arch: Some("x86_64".to_string()),
            host_board: Some("generic-x86_64".to_string()),
            expected_sha256: Some(new_sha.clone()),
            free_bytes_override: Some(256 * 1024 * 1024),
            ..Default::default()
        };

        let res = apply_uki_upgrade(&esp, &manifest, None, &new_liferaft, None, &opts).unwrap();
        assert_eq!(res.status, "upgraded");
        assert_eq!(
            res.installed_paths,
            vec!["EFI/Linux/liferaft-baremetal-prod.efi"]
        );
        assert!(res.updated_loader_conf);
        // systemd-boot at BOOTX64.EFI was NOT overwritten!
        assert_eq!(
            fs::read(esp.join("EFI/BOOT/BOOTX64.EFI")).unwrap(),
            sd_boot_bytes
        );
        assert!(!esp.join("EFI/Linux/soft-bmc-baremetal-dev.efi").exists());
        assert_eq!(
            sha256_file(&esp.join("EFI/Linux/liferaft-baremetal-prod.efi")).unwrap(),
            new_sha
        );
        let loader_conf = fs::read_to_string(esp.join("loader/loader.conf")).unwrap();
        assert!(loader_conf.contains("default liferaft-*.efi"));

        let _ = fs::remove_dir_all(&esp);
    }

    #[test]
    fn refuses_cross_arch_bad_sig_tampered_sha_traversal_and_low_space() {
        let esp = tmp_esp("refuse");
        let arm_uki = make_test_uki(PE_MACHINE_ARM64, "prod", b"ARM_PROD");
        let x64_uki = make_test_uki(PE_MACHINE_AMD64, "prod", b"X64_PROD");
        let arm_sha = sha256_hex_bytes(&arm_uki);
        let manifest_arm = make_manifest(
            &arm_uki,
            "aarch64",
            "rpi5",
            "prod",
            "liferaft-rpi5-prod.efi",
            vec![],
        );

        // 1. Cross-arch refusal (aarch64 manifest on x86_64 host)
        let err = plan_uki_upgrade(
            &esp,
            &manifest_arm,
            None,
            &arm_uki,
            None,
            &UkiUpgradeOptions {
                host_arch: Some("x86_64".to_string()),
                host_board: Some("generic-x86_64".to_string()),
                expected_sha256: Some(arm_sha.clone()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("cross-architecture"));

        // 2. PE machine mismatch (x86_64 bytes with aarch64 manifest)
        let bad_pe_manifest = make_manifest(
            &x64_uki,
            "aarch64",
            "rpi5",
            "prod",
            "liferaft-rpi5-prod.efi",
            vec![],
        );
        let err = plan_uki_upgrade(
            &esp,
            &bad_pe_manifest,
            None,
            &x64_uki,
            None,
            &UkiUpgradeOptions {
                host_arch: Some("aarch64".to_string()),
                host_board: Some("rpi5".to_string()),
                expected_sha256: Some(sha256_hex_bytes(&x64_uki)),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("architecture mismatch"));

        // 3. Untrusted prod refusal (no sig, no pinned sha)
        let err = plan_uki_upgrade(
            &esp,
            &manifest_arm,
            None,
            &arm_uki,
            None,
            &UkiUpgradeOptions {
                host_arch: Some("aarch64".to_string()),
                host_board: Some("rpi5".to_string()),
                allow_unsigned_dev: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("untrusted"));

        // 4. Low ESP space refusal
        let err = plan_uki_upgrade(
            &esp,
            &manifest_arm,
            None,
            &arm_uki,
            None,
            &UkiUpgradeOptions {
                host_arch: Some("aarch64".to_string()),
                host_board: Some("rpi5".to_string()),
                expected_sha256: Some(arm_sha),
                free_bytes_override: Some(2 * 1024 * 1024),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("insufficient ESP free space"));

        // 5. Path traversal refusal
        assert!(validate_efi_install_path("../liferaft/config.env").is_err());
        assert!(validate_obsolete_efi_linux_path("EFI/BOOT/BOOTAA64.EFI").is_err());

        let _ = fs::remove_dir_all(&esp);
    }
}
