use crate::boot::{
    http_get_bytes_streaming, parse_ed25519_public_key, verify_ed25519_signature, BootRuntimeConfig,
};
use liferaft_core::boot_target::ManifestSignatureVerifier;
use liferaft_core::esp::{mount_vfat_ro, mount_vfat_rw, unmount_path, BootMediaStatus};
use liferaft_core::uki_upgrade::{
    apply_uki_upgrade, rollback_uki_upgrade, UkiReleaseManifest, UkiRollbackResult,
    UkiUpgradeOptions, UkiUpgradeResult,
};
use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_MANIFEST_BYTES: usize = 256 * 1024;
const MAX_SIG_BYTES: usize = 4096;
const MAX_UKI_BYTES: usize = 128 * 1024 * 1024;
const AGENT_UKI_UPGRADE_MOUNT: &str = "/run/liferaft-uki-upgrade-esp";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct UkiUpgradeRequest {
    pub manifest_url: String,
    #[serde(default)]
    pub uki_url: Option<String>,
    #[serde(default)]
    pub signature_url: Option<String>,
    #[serde(default)]
    pub expected_sha256: Option<String>,
    #[serde(default)]
    pub board: Option<String>,
    #[serde(default)]
    pub require_backup: bool,
    #[serde(default)]
    pub allow_unsigned_dev: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct UkiRollbackRequest {}

pub(crate) type ApiHandlerError = (&'static str, &'static str, String);

struct EspMountGuard {
    mount_dir: PathBuf,
}

impl EspMountGuard {
    fn mount(part_path: &Path, writable: bool) -> Result<Self, String> {
        let mount_dir = PathBuf::from(AGENT_UKI_UPGRADE_MOUNT);
        if writable {
            mount_vfat_rw(part_path, &mount_dir)?;
        } else {
            mount_vfat_ro(part_path, &mount_dir)?;
        }
        Ok(Self { mount_dir })
    }

    fn path(&self) -> &Path {
        &self.mount_dir
    }
}

impl Drop for EspMountGuard {
    fn drop(&mut self) {
        let _ = unmount_path(&self.mount_dir);
    }
}

pub(crate) fn check_esp_writable_for_uki_upgrade(
    boot_media: &BootMediaStatus,
) -> Result<&liferaft_core::esp::BootedEsp, ApiHandlerError> {
    if let Some(reason) = boot_media.mutation_refusal_reason() {
        return Err((
            "HTTP/1.1 422 Unprocessable Entity",
            "boot_media_unproven",
            reason,
        ));
    }
    let Some(esp) = boot_media.proven_esp() else {
        return Err((
            "HTTP/1.1 422 Unprocessable Entity",
            "boot_media_unproven",
            "booted ESP identity is not proven".to_string(),
        ));
    };
    if esp.is_usb_bootstrap {
        return Err((
            "HTTP/1.1 422 Unprocessable Entity",
            "booted_usb_protected",
            format!(
                "refusing to modify UKI on booted USB bootstrap disk {}",
                esp.disk_path.display()
            ),
        ));
    }
    Ok(esp)
}

fn validate_http_url(url: &str, field: &str) -> Result<(), ApiHandlerError> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err((
            "HTTP/1.1 400 Bad Request",
            "invalid_request",
            format!("{field} must be an http:// or https:// URL"),
        ));
    }
    Ok(())
}

fn sibling_url(manifest_url: &str, filename: &str) -> String {
    let base = manifest_url
        .split_once('?')
        .map(|(u, _)| u)
        .unwrap_or(manifest_url);
    match base.rfind('/') {
        Some(idx) => format!("{}{}", &base[..=idx], filename),
        None => filename.to_string(),
    }
}

fn resolve_esp_signing_pubkey(
    esp_root: &Path,
    fallback: Option<&[u8]>,
) -> Result<Option<Vec<u8>>, ApiHandlerError> {
    for rel in [
        "liferaft/pki/uki-signing.pub",
        "liferaft/pki/boot-signing.pub",
    ] {
        let path = esp_root.join(rel);
        if path.is_file() {
            let raw = fs::read_to_string(&path).map_err(|e| {
                (
                    "HTTP/1.1 422 Unprocessable Entity",
                    "verification_failed",
                    format!("failed to read {}: {e}", path.display()),
                )
            })?;
            let key = parse_ed25519_public_key(&raw).map_err(|e| {
                (
                    "HTTP/1.1 422 Unprocessable Entity",
                    "verification_failed",
                    format!("invalid Ed25519 public key in {}: {e}", path.display()),
                )
            })?;
            return Ok(Some(key));
        }
    }
    Ok(fallback.map(|k| k.to_vec()))
}

pub(crate) fn execute_uki_upgrade_on_dir<F>(
    esp_root: &Path,
    req: &UkiUpgradeRequest,
    boot_cfg: &BootRuntimeConfig,
    commit: bool,
    host_arch_override: Option<String>,
    mut fetcher: F,
) -> Result<UkiUpgradeResult, ApiHandlerError>
where
    F: FnMut(&str, usize) -> Result<Vec<u8>, String>,
{
    validate_http_url(&req.manifest_url, "manifestUrl")?;
    if let Some(ref u) = req.uki_url {
        validate_http_url(u, "ukiUrl")?;
    }
    if let Some(ref s) = req.signature_url {
        validate_http_url(s, "signatureUrl")?;
    }

    let manifest_raw = fetcher(&req.manifest_url, MAX_MANIFEST_BYTES).map_err(|e| {
        (
            "HTTP/1.1 422 Unprocessable Entity",
            "verification_failed",
            format!(
                "failed to fetch UkiRelease manifest {}: {e}",
                req.manifest_url
            ),
        )
    })?;
    let manifest: UkiReleaseManifest = serde_json::from_slice(&manifest_raw).map_err(|e| {
        (
            "HTTP/1.1 400 Bad Request",
            "schema_error",
            format!("invalid UkiRelease manifest JSON: {e}"),
        )
    })?;
    manifest.validate().map_err(|e| {
        (
            "HTTP/1.1 400 Bad Request",
            "schema_error",
            format!("invalid UkiRelease manifest: {e}"),
        )
    })?;

    let sig_bytes = if let Some(ref sig_url) = req.signature_url {
        let bytes = fetcher(sig_url, MAX_SIG_BYTES).map_err(|e| {
            (
                "HTTP/1.1 422 Unprocessable Entity",
                "verification_failed",
                format!("failed to fetch manifest signature {sig_url}: {e}"),
            )
        })?;
        Some(bytes)
    } else {
        let sibling_sig_url = sibling_url(&req.manifest_url, "uki-manifest.sig");
        fetcher(&sibling_sig_url, MAX_SIG_BYTES).ok().or_else(|| {
            let suffixed = format!("{}.sig", req.manifest_url);
            fetcher(&suffixed, MAX_SIG_BYTES).ok()
        })
    };

    let pubkey = resolve_esp_signing_pubkey(esp_root, boot_cfg.boot_signing_pubkey.as_deref())?;
    let verify_cb = |msg: &[u8], sig: &[u8]| -> Result<(), String> {
        let pk = pubkey
            .as_deref()
            .ok_or_else(|| "no Ed25519 UKI signing public key available on ESP".to_string())?;
        verify_ed25519_signature(pk, msg, sig)
    };
    let verifier: Option<ManifestSignatureVerifier<'_>> = if pubkey.is_some() {
        Some(&verify_cb)
    } else {
        None
    };

    let uki_url = req
        .uki_url
        .clone()
        .unwrap_or_else(|| sibling_url(&req.manifest_url, &manifest.filename));
    let uki_bytes = fetcher(&uki_url, MAX_UKI_BYTES).map_err(|e| {
        (
            "HTTP/1.1 422 Unprocessable Entity",
            "verification_failed",
            format!("failed to fetch UKI artifact {uki_url}: {e}"),
        )
    })?;

    let allow_unsigned_dev =
        req.allow_unsigned_dev && boot_cfg.allow_unsigned_dev && boot_cfg.profile != "prod";
    let options = UkiUpgradeOptions {
        host_arch: host_arch_override,
        host_board: req.board.clone(),
        expected_sha256: req.expected_sha256.clone(),
        allow_unsigned_dev,
        dry_run: !commit,
        require_backup: req.require_backup,
        free_bytes_override: None,
    };

    apply_uki_upgrade(
        esp_root,
        &manifest_raw,
        sig_bytes.as_deref(),
        &uki_bytes,
        verifier,
        &options,
    )
    .map_err(|e| {
        (
            "HTTP/1.1 422 Unprocessable Entity",
            "verification_failed",
            e,
        )
    })
}

pub(crate) fn execute_uki_rollback_on_dir(
    esp_root: &Path,
    commit: bool,
) -> Result<UkiRollbackResult, ApiHandlerError> {
    rollback_uki_upgrade(esp_root, !commit).map_err(|e| {
        if e.contains("no previous UKI upgrade record found") {
            ("HTTP/1.1 404 Not Found", "not_found", e)
        } else {
            (
                "HTTP/1.1 422 Unprocessable Entity",
                "verification_failed",
                e,
            )
        }
    })
}

pub(crate) fn uki_upgrade_live(
    boot_media: &BootMediaStatus,
    req: &UkiUpgradeRequest,
    boot_cfg: &BootRuntimeConfig,
    commit: bool,
) -> Result<UkiUpgradeResult, ApiHandlerError> {
    let esp = check_esp_writable_for_uki_upgrade(boot_media)?;
    let guard = EspMountGuard::mount(&esp.part_path, commit).map_err(|e| {
        (
            "HTTP/1.1 500 Internal Server Error",
            "internal_error",
            format!(
                "failed to mount booted ESP {} for UKI upgrade: {e}",
                esp.part_path.display()
            ),
        )
    })?;
    let timeout = boot_cfg.download_timeout.max(Duration::from_secs(60));
    execute_uki_upgrade_on_dir(
        guard.path(),
        req,
        boot_cfg,
        commit,
        None,
        |url, max_bytes| http_get_bytes_streaming(url, timeout, max_bytes, |_| {}),
    )
}

pub(crate) fn uki_rollback_live(
    boot_media: &BootMediaStatus,
    commit: bool,
) -> Result<UkiRollbackResult, ApiHandlerError> {
    let esp = check_esp_writable_for_uki_upgrade(boot_media)?;
    let guard = EspMountGuard::mount(&esp.part_path, commit).map_err(|e| {
        (
            "HTTP/1.1 500 Internal Server Error",
            "internal_error",
            format!(
                "failed to mount booted ESP {} for UKI rollback: {e}",
                esp.part_path.display()
            ),
        )
    })?;
    execute_uki_rollback_on_dir(guard.path(), commit)
}
