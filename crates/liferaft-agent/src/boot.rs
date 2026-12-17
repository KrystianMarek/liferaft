use base64::Engine;
use liferaft_core::boot_config::{expand_boot_url, BootTargetEntry};
use liferaft_core::boot_target::{
    inspect_boot_target_from_dir, load_verified_local_boot_from_dir, mount_boot_source,
    parse_max_boot_artifact_bytes, resolve_local_boot_source, sha256_hex, unmount_boot_source,
    validate_max_boot_artifact_bytes, validate_sha256_hex,
    write_staged_local_boot_to_dir_with_limit, BootArtifactRef, BootTargetError,
    BootTargetManifest, BootTargetSource, InspectBootTargetOptions, InspectedBootTarget,
    LocalBootTrustAnchor, ResolvedLocalBootSource, BOOT_TARGET_API_VERSION, BOOT_TARGET_KIND,
    DEFAULT_LOCAL_BOOT_PART_LABEL, DEFAULT_MAX_BOOT_ARTIFACT_BYTES,
};
use liferaft_core::cpio::{build_newc_archive, CpioFile};
use liferaft_core::esp::{BootMediaStatus, DiskTransport, EspBootstrapConfig};
use liferaft_core::ipxe::{evaluate, BootSpec, EvalContext, IpxeAction};
use liferaft_core::kexec::{kexec_file_load_and_boot, kexec_load_with_dtb_and_boot};
use liferaft_core::storage::{
    activate_scoped_vg, deactivate_scoped_vg, inspect_storage, StoragePolicy, GPT_ESP_TYPE_GUID_STR,
};
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_DOWNLOAD_TIMEOUT_SECS: u64 = 600;
pub const HTTP_CONNECT_TIMEOUT_SECS: u64 = 15;
pub const HTTP_READ_STALL_TIMEOUT_SECS: u64 = 60;
pub const SMEE_PROBE_CONNECT_TIMEOUT_SECS: u64 = 4;
pub const SMEE_PROBE_READ_TIMEOUT_SECS: u64 = 5;
pub const SMEE_PROBE_MAX_ATTEMPTS: usize = 2;

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BootStatus {
    pub phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduled_target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub countdown_remaining_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_result: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
    pub bytes_downloaded: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at_unix: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at_unix: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Default for BootStatus {
    fn default() -> Self {
        Self {
            phase: "idle".to_string(),
            mode: None,
            target: None,
            scheduled_target: None,
            countdown_remaining_secs: None,
            probe_result: None,
            manifest_sha256: None,
            bytes_downloaded: 0,
            started_at_unix: None,
            updated_at_unix: None,
            error: None,
        }
    }
}

impl BootStatus {
    pub fn mark_probing(&mut self, url: &str) {
        let ts = now_unix();
        self.phase = "probing".to_string();
        self.mode = Some("ipxe".to_string());
        self.target = Some(url.to_string());
        self.scheduled_target = None;
        self.countdown_remaining_secs = None;
        self.probe_result = None;
        self.started_at_unix = Some(ts);
        self.updated_at_unix = Some(ts);
        self.error = None;
    }

    pub fn set_probe_result(&mut self, result: impl Into<String>) {
        self.probe_result = Some(result.into());
        self.updated_at_unix = Some(now_unix());
    }

    pub fn mark_countdown(&mut self, mode: &str, scheduled_target: &str, remaining_secs: u64) {
        let ts = now_unix();
        self.phase = "countdown".to_string();
        self.mode = Some(mode.to_string());
        self.target = Some(scheduled_target.to_string());
        self.scheduled_target = Some(scheduled_target.to_string());
        self.countdown_remaining_secs = Some(remaining_secs);
        self.started_at_unix = Some(ts);
        self.updated_at_unix = Some(ts);
        self.error = None;
    }

    pub fn update_countdown(&mut self, remaining_secs: u64) {
        self.countdown_remaining_secs = Some(remaining_secs);
        self.updated_at_unix = Some(now_unix());
    }

    pub fn mark_scheduled(&mut self, mode: &str, target: &str) {
        let ts = now_unix();
        self.phase = "scheduled".to_string();
        self.mode = Some(mode.to_string());
        self.target = Some(target.to_string());
        self.scheduled_target = None;
        self.countdown_remaining_secs = None;
        self.manifest_sha256 = None;
        self.bytes_downloaded = 0;
        self.started_at_unix = Some(ts);
        self.updated_at_unix = Some(ts);
        self.error = None;
    }

    pub fn mark_fetching(&mut self, target: &str) {
        self.phase = "fetching".to_string();
        self.target = Some(target.to_string());
        self.countdown_remaining_secs = None;
        self.updated_at_unix = Some(now_unix());
    }

    pub fn add_bytes(&mut self, delta: u64) {
        self.bytes_downloaded = self.bytes_downloaded.saturating_add(delta);
        self.updated_at_unix = Some(now_unix());
    }

    pub fn mark_verifying(&mut self, target: &str) {
        self.phase = "verifying".to_string();
        self.target = Some(target.to_string());
        self.countdown_remaining_secs = None;
        self.updated_at_unix = Some(now_unix());
    }

    pub fn mark_loading(&mut self, manifest_sha: Option<String>) {
        self.phase = "loading".to_string();
        self.countdown_remaining_secs = None;
        if let Some(sha) = manifest_sha {
            self.manifest_sha256 = Some(sha);
        }
        self.updated_at_unix = Some(now_unix());
    }

    pub fn mark_booting(&mut self) {
        self.phase = "booting".to_string();
        self.countdown_remaining_secs = None;
        self.updated_at_unix = Some(now_unix());
    }

    pub fn mark_held(&mut self) {
        self.phase = "held".to_string();
        self.countdown_remaining_secs = None;
        self.scheduled_target = None;
        self.error = None;
        self.updated_at_unix = Some(now_unix());
    }

    pub fn mark_failed(&mut self, err: impl Into<String>) {
        self.phase = "failed".to_string();
        self.countdown_remaining_secs = None;
        self.scheduled_target = None;
        self.error = Some(err.into());
        self.updated_at_unix = Some(now_unix());
    }
}

/// Shared non-blocking countdown / auto-boot cancellation controller.
#[derive(Debug, Default)]
pub struct CountdownControl {
    active: AtomicBool,
    cancelled: AtomicBool,
    generation: AtomicU64,
}

impl CountdownControl {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a new auto-boot/countdown epoch and return its generation token.
    pub fn begin(&self) -> u64 {
        self.cancelled.store(false, Ordering::Release);
        self.active.store(true, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Mark the countdown epoch finished (without flipping `cancelled`).
    pub fn finish(&self, gen: u64) {
        if self.generation.load(Ordering::Acquire) == gen {
            self.active.store(false, Ordering::Release);
        }
    }

    /// Cancel any active countdown or startup auto-boot transition.
    /// Returns `true` if a countdown/auto-boot was actively running.
    pub fn cancel(&self) -> bool {
        self.cancelled.store(true, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.active.swap(false, Ordering::AcqRel)
    }

    pub fn is_cancelled(&self, gen: u64) -> bool {
        self.cancelled.load(Ordering::Acquire) || self.generation.load(Ordering::Acquire) != gen
    }

    #[cfg(test)]
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone)]
pub struct BootRuntimeConfig {
    pub profile: String,
    pub download_timeout: Duration,
    pub max_artifact_bytes: usize,
    pub local_boot_fallback: bool,
    pub default_local_source: Option<BootTargetSource>,
    pub default_local_manifest_sha256: Option<String>,
    pub boot_signing_pubkey: Option<Vec<u8>>,
    pub allow_unsigned_dev: bool,
    pub node_name: Option<String>,
}

impl BootRuntimeConfig {
    pub fn from_env(
        profile: &str,
        esp_cfg: &EspBootstrapConfig,
        params: &HashMap<String, String>,
        initramfs_pki_dir: &Path,
    ) -> Self {
        let download_timeout_secs = esp_cfg
            .download_timeout_secs
            .or_else(|| {
                params
                    .get("liferaft.download_timeout_secs")
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|&s| s >= 10)
            })
            .unwrap_or(DEFAULT_DOWNLOAD_TIMEOUT_SECS);

        let local_boot_fallback = esp_cfg.local_boot_fallback.unwrap_or_else(|| {
            params
                .get("liferaft.local_boot_fallback")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false)
        });

        let local_lv = esp_cfg
            .local_boot_lv
            .clone()
            .or_else(|| params.get("liferaft.local_boot_lv").cloned());
        let local_part_label = esp_cfg
            .local_boot_part_label
            .clone()
            .or_else(|| params.get("liferaft.local_boot_part_label").cloned());

        let default_local_source = if let Some(lv) = local_lv {
            Some(BootTargetSource {
                lv: Some(lv),
                ..Default::default()
            })
        } else if let Some(lbl) = local_part_label {
            Some(BootTargetSource {
                part_label: Some(lbl),
                ..Default::default()
            })
        } else if local_boot_fallback {
            Some(BootTargetSource {
                part_label: Some(DEFAULT_LOCAL_BOOT_PART_LABEL.to_string()),
                ..Default::default()
            })
        } else {
            None
        };

        let default_local_manifest_sha256 = esp_cfg
            .local_boot_manifest_sha256
            .clone()
            .or_else(|| params.get("liferaft.local_boot_manifest_sha256").cloned())
            .and_then(|raw| validate_sha256_hex(&raw, "local_boot_manifest_sha256").ok());

        let raw_pub = esp_cfg.boot_signing_pub.clone().or_else(|| {
            std::fs::read_to_string(initramfs_pki_dir.join("boot-signing.pub"))
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
        let boot_signing_pubkey = raw_pub.and_then(|text| match parse_ed25519_public_key(&text) {
            Ok(bytes) => Some(bytes),
            Err(e) => {
                eprintln!("[LIFERAFT] WARN invalid boot-signing.pub ignored: {e}");
                None
            }
        });

        let allow_unsigned_dev = profile != "prod"
            && esp_cfg.local_boot_allow_unsigned.unwrap_or_else(|| {
                params
                    .get("liferaft.local_boot_allow_unsigned")
                    .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                    .unwrap_or(false)
            });

        let node_name = esp_cfg
            .node_name
            .clone()
            .or_else(|| params.get("liferaft.node_name").cloned());

        let max_artifact_bytes = esp_cfg
            .boot_config
            .as_ref()
            .and_then(|c| c.max_artifact_bytes)
            .and_then(|bytes| match validate_max_boot_artifact_bytes(bytes) {
                Ok(v) => Some(v),
                Err(err) => {
                    eprintln!(
                        "[LIFERAFT] WARN ignoring invalid boot-config.json maxArtifactBytes={bytes}: {err}"
                    );
                    None
                }
            })
            .or(esp_cfg.max_boot_artifact_bytes)
            .or_else(|| {
                params
                    .get("liferaft.max_boot_artifact_bytes")
                    .and_then(|raw| match parse_max_boot_artifact_bytes(raw) {
                        Ok(v) => Some(v),
                        Err(err) => {
                            eprintln!(
                                "[LIFERAFT] WARN ignoring invalid liferaft.max_boot_artifact_bytes='{raw}': {err}"
                            );
                            None
                        }
                    })
            })
            .unwrap_or(DEFAULT_MAX_BOOT_ARTIFACT_BYTES);

        Self {
            profile: profile.to_string(),
            download_timeout: Duration::from_secs(download_timeout_secs),
            max_artifact_bytes,
            local_boot_fallback,
            default_local_source,
            default_local_manifest_sha256,
            boot_signing_pubkey,
            allow_unsigned_dev,
            node_name,
        }
    }
}

/// Parse an Ed25519 32-byte public key from PEM SPKI (`-----BEGIN PUBLIC KEY-----`),
/// 64-char hex, or standard base64.
pub fn parse_ed25519_public_key(raw: &str) -> Result<Vec<u8>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty public key".to_string());
    }
    if trimmed.contains("-----BEGIN PUBLIC KEY-----") {
        let b64: String = trimmed
            .lines()
            .filter(|l| !l.trim().starts_with("-----"))
            .map(str::trim)
            .collect();
        let der = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| format!("invalid PEM base64: {e}"))?;
        // RFC 8410 Ed25519 SPKI DER prefix: 30 2a 30 05 06 03 2b 65 70 03 21 00 (12 bytes) + 32 bytes key
        const ED25519_SPKI_PREFIX: [u8; 12] = [
            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
        ];
        if der.len() == 44 && der[..12] == ED25519_SPKI_PREFIX {
            return Ok(der[12..].to_vec());
        }
        return Err(format!(
            "unsupported SPKI public key length/header (expected 44-byte Ed25519 SPKI DER, got {} bytes)",
            der.len()
        ));
    }
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut out = Vec::with_capacity(32);
        for i in (0..64).step_by(2) {
            let byte = u8::from_str_radix(&trimmed[i..i + 2], 16)
                .map_err(|e| format!("invalid hex key: {e}"))?;
            out.push(byte);
        }
        return Ok(out);
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .map_err(|e| format!("invalid base64 Ed25519 key: {e}"))?;
    if decoded.len() == 32 {
        Ok(decoded)
    } else {
        Err(format!(
            "expected 32-byte Ed25519 public key, got {} bytes",
            decoded.len()
        ))
    }
}

/// Decode a 64-byte Ed25519 signature from raw bytes, 128-char hex, or base64,
/// and verify `msg` against `pubkey`.
pub fn verify_ed25519_signature(pubkey: &[u8], msg: &[u8], sig_input: &[u8]) -> Result<(), String> {
    let sig_bytes: Vec<u8> = if sig_input.len() == 64 {
        sig_input.to_vec()
    } else {
        let s = std::str::from_utf8(sig_input)
            .map_err(|_| "signature must be 64 raw bytes, 128-char hex, or base64".to_string())?
            .trim();
        if s.len() == 128 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
            let mut out = Vec::with_capacity(64);
            for i in (0..128).step_by(2) {
                let byte = u8::from_str_radix(&s[i..i + 2], 16)
                    .map_err(|e| format!("invalid hex signature: {e}"))?;
                out.push(byte);
            }
            out
        } else {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(s)
                .map_err(|e| format!("invalid base64 signature: {e}"))?;
            if decoded.len() != 64 {
                return Err(format!(
                    "expected 64-byte Ed25519 signature, got {} bytes",
                    decoded.len()
                ));
            }
            decoded
        }
    };

    let key = UnparsedPublicKey::new(&ED25519, pubkey);
    key.verify(msg, &sig_bytes)
        .map_err(|_| "Ed25519 signature verification failed".to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BootRequestMode {
    Ipxe,
    Local,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LocalBootRequest {
    #[serde(default)]
    pub source: Option<BootTargetSource>,
    #[serde(default)]
    pub expected_manifest_sha256: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KexecRequest {
    #[serde(default)]
    pub mode: Option<BootRequestMode>,
    #[serde(default)]
    pub ipxe_url: Option<String>,
    #[serde(default)]
    pub use_default_ipxe_url: Option<bool>,
    #[serde(default)]
    pub dtb_url: Option<String>,
    #[serde(default)]
    pub local: Option<LocalBootRequest>,
    #[serde(default)]
    pub fallback_to_local: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLocalKexec {
    pub source: BootTargetSource,
    pub expected_manifest_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedKexecPlan {
    Ipxe {
        url: String,
        dtb_url: Option<String>,
        fallback_local: Option<ResolvedLocalKexec>,
    },
    Local(ResolvedLocalKexec),
}

fn validate_http_url(url: &str, field: &str) -> Result<String, String> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(format!("{field} must start with http:// or https://"));
    }
    if trimmed.len() <= 8 || trimmed.chars().any(char::is_whitespace) {
        return Err(format!("invalid URL for {field}"));
    }
    Ok(trimmed.to_string())
}

/// Strictly parse and validate a `POST /v1/boot/kexec` JSON body.
///
/// Never silently falls back to the configured default `ipxeUrl` on empty or
/// malformed bodies; callers must either pass `"ipxeUrl": "..."`,
/// `"useDefaultIpxeUrl": true`, or `"mode": "local"`.
pub fn resolve_kexec_request(
    body: &str,
    default_ipxe_url: Option<&str>,
    cfg: &BootRuntimeConfig,
) -> Result<ResolvedKexecPlan, String> {
    if body.trim().is_empty() {
        return Err(
            "POST /v1/boot/kexec requires a JSON body (e.g. {\"ipxeUrl\": \"...\"}, {\"useDefaultIpxeUrl\": true}, or {\"mode\": \"local\"})"
                .to_string(),
        );
    }

    let req: KexecRequest = serde_json::from_str(body)
        .map_err(|e| format!("invalid POST /v1/boot/kexec JSON body: {e}"))?;

    let mode = match req.mode {
        Some(m) => m,
        None => {
            if req.local.is_some()
                && req.ipxe_url.is_none()
                && req.use_default_ipxe_url != Some(true)
            {
                BootRequestMode::Local
            } else {
                BootRequestMode::Ipxe
            }
        }
    };

    match mode {
        BootRequestMode::Ipxe => {
            if req.ipxe_url.is_some() && req.use_default_ipxe_url == Some(true) {
                return Err("cannot combine 'ipxeUrl' with 'useDefaultIpxeUrl: true'".to_string());
            }
            let url = if let Some(ref explicit) = req.ipxe_url {
                validate_http_url(explicit, "ipxeUrl")?
            } else if req.use_default_ipxe_url == Some(true) {
                let def = default_ipxe_url.ok_or_else(|| {
                    "useDefaultIpxeUrl requested but no default liferaft.ipxe_url is configured"
                        .to_string()
                })?;
                validate_http_url(def, "liferaft.ipxe_url")?
            } else {
                return Err(
                    "ipxe boot requires explicit 'ipxeUrl' or 'useDefaultIpxeUrl: true'"
                        .to_string(),
                );
            };

            let fallback_local = if req.fallback_to_local == Some(true) {
                Some(resolve_local_spec(req.local.as_ref(), cfg)?)
            } else if req.local.is_some() {
                return Err(
                    "'local' configuration in ipxe mode requires 'fallbackToLocal: true'"
                        .to_string(),
                );
            } else {
                None
            };

            let dtb_url = match req.dtb_url {
                Some(ref u) => Some(validate_http_url(u, "dtbUrl")?),
                None => None,
            };

            Ok(ResolvedKexecPlan::Ipxe {
                url,
                dtb_url,
                fallback_local,
            })
        }
        BootRequestMode::Local => {
            if req.ipxe_url.is_some() || req.use_default_ipxe_url == Some(true) {
                return Err(
                    "cannot specify 'ipxeUrl' or 'useDefaultIpxeUrl' when mode is 'local'"
                        .to_string(),
                );
            }
            let local = resolve_local_spec(req.local.as_ref(), cfg)?;
            Ok(ResolvedKexecPlan::Local(local))
        }
    }
}

pub fn resolve_local_spec(
    req_local: Option<&LocalBootRequest>,
    cfg: &BootRuntimeConfig,
) -> Result<ResolvedLocalKexec, String> {
    let source = req_local
        .and_then(|l| l.source.clone())
        .or_else(|| cfg.default_local_source.clone())
        .ok_or_else(|| {
            "local boot requires 'local.source' or configured LIFERAFT_LOCAL_BOOT_PART_LABEL / LIFERAFT_LOCAL_BOOT_LV"
                .to_string()
        })?;
    source.validate().map_err(|e| e.to_string())?;

    let expected_manifest_sha256 = match req_local
        .and_then(|l| l.expected_manifest_sha256.as_deref())
    {
        Some(raw) => Some(
            validate_sha256_hex(raw, "local.expectedManifestSha256").map_err(|e| e.to_string())?,
        ),
        None => cfg.default_local_manifest_sha256.clone(),
    };

    if expected_manifest_sha256.is_none()
        && cfg.boot_signing_pubkey.is_none()
        && !cfg.allow_unsigned_dev
    {
        return Err(
            "local boot requires a verification trust anchor: pass local.expectedManifestSha256, configure LIFERAFT_LOCAL_BOOT_MANIFEST_SHA256, or provision boot-signing.pub"
                .to_string(),
        );
    }

    Ok(ResolvedLocalKexec {
        source,
        expected_manifest_sha256,
    })
}

/// RAII guard for tracking an active boot transition without holding a Mutex
/// across slow network or kexec work.
pub struct BootInFlightGuard {
    flag: Arc<AtomicBool>,
}

impl BootInFlightGuard {
    pub fn try_acquire(flag: &Arc<AtomicBool>) -> Option<Self> {
        if flag
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            Some(Self {
                flag: Arc::clone(flag),
            })
        } else {
            None
        }
    }
}

impl Drop for BootInFlightGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

/// Streaming HTTP GET with separate connect timeout (15s), per-read idle stall
/// timeout (60s), configurable overall transfer deadline (default 600s), and
/// safety byte cap so large kernel/initrd images over Wi-Fi do not hit a fixed
/// 60s total timeout.
pub fn http_get_bytes_streaming<F>(
    url: &str,
    overall_timeout: Duration,
    max_bytes: usize,
    mut on_chunk: F,
) -> Result<Vec<u8>, String>
where
    F: FnMut(u64),
{
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS))
        .timeout_read(Duration::from_secs(HTTP_READ_STALL_TIMEOUT_SECS))
        .timeout_write(Duration::from_secs(30))
        .build();

    let mut last_err = String::new();
    for attempt in 1..=5 {
        let start = Instant::now();
        match agent.get(url).call() {
            Ok(resp) => {
                if let Some(cl) = resp
                    .header("Content-Length")
                    .and_then(|v| v.parse::<usize>().ok())
                {
                    if cl > max_bytes {
                        return Err(format!(
                            "artifact {url} Content-Length ({cl} bytes) exceeds limit ({max_bytes} bytes)"
                        ));
                    }
                }
                let mut reader = resp.into_reader();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 64 * 1024];
                let mut read_err: Option<String> = None;
                loop {
                    if start.elapsed() > overall_timeout {
                        read_err = Some(format!(
                            "download of {url} exceeded overall timeout of {}s after {} bytes",
                            overall_timeout.as_secs(),
                            buf.len()
                        ));
                        break;
                    }
                    match reader.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            if buf.len().saturating_add(n) > max_bytes {
                                return Err(format!(
                                    "artifact {url} exceeded maximum allowed size ({max_bytes} bytes)"
                                ));
                            }
                            buf.extend_from_slice(&chunk[..n]);
                            on_chunk(n as u64);
                        }
                        Err(e) => {
                            read_err = Some(format!(
                                "stream read error from {url} after {} bytes: {e}",
                                buf.len()
                            ));
                            break;
                        }
                    }
                }
                if let Some(err) = read_err {
                    last_err = format!("GET {url} attempt {attempt}/5 failed: {err}");
                    eprintln!("[LIFERAFT] {last_err}");
                    thread::sleep(Duration::from_secs(1));
                    continue;
                }
                return Ok(buf);
            }
            Err(ureq::Error::Status(code, _)) if (400..500).contains(&code) => {
                return Err(format!("GET {url} failed with HTTP {code}"));
            }
            Err(e) => {
                last_err = format!("GET {url} attempt {attempt}/5 failed: {e}");
                eprintln!("[LIFERAFT] {last_err}");
                thread::sleep(Duration::from_secs(1));
            }
        }
    }
    Err(last_err)
}

pub fn http_get_text_streaming(url: &str, overall_timeout: Duration) -> Result<String, String> {
    let bytes = http_get_bytes_streaming(url, overall_timeout, 1024 * 1024, |_| {})?;
    String::from_utf8(bytes).map_err(|e| format!("invalid UTF-8 from {url}: {e}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpxeRunOutcome {
    Held,
    Booted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpxeProbeOutcome {
    Script { url: String, body: String },
    NotAllowed { url: String, status: u16 },
    Unreachable { url: String, reason: String },
}

/// Fast, bounded probe for initial iPXE script fetch (e.g., Tinkerbell Smee
/// `allowPXE` endpoint). Uses a short connect/read timeout (4s/5s, max 2
/// attempts) and returns instantaneously with 0 retries on HTTP 403/404.
pub fn probe_ipxe_script(url_template: &str, mac: &str) -> IpxeProbeOutcome {
    let url = expand_boot_url(url_template, mac, std::env::consts::ARCH);
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(SMEE_PROBE_CONNECT_TIMEOUT_SECS))
        .timeout_read(Duration::from_secs(SMEE_PROBE_READ_TIMEOUT_SECS))
        .timeout_write(Duration::from_secs(SMEE_PROBE_READ_TIMEOUT_SECS))
        .build();

    let mut last_reason = String::new();
    for attempt in 1..=SMEE_PROBE_MAX_ATTEMPTS {
        match agent.get(&url).call() {
            Ok(resp) => {
                let mut reader = resp.into_reader().take(1024 * 1024);
                let mut bytes = Vec::new();
                match reader.read_to_end(&mut bytes) {
                    Ok(_) => match String::from_utf8(bytes) {
                        Ok(body) => return IpxeProbeOutcome::Script { url, body },
                        Err(e) => {
                            return IpxeProbeOutcome::Unreachable {
                                url,
                                reason: format!("invalid UTF-8 from {e}"),
                            };
                        }
                    },
                    Err(e) => {
                        last_reason = format!(
                            "read error (attempt {attempt}/{SMEE_PROBE_MAX_ATTEMPTS}): {e}"
                        );
                    }
                }
            }
            Err(ureq::Error::Status(code @ (403 | 404), _)) => {
                return IpxeProbeOutcome::NotAllowed { url, status: code };
            }
            Err(ureq::Error::Status(code, _)) if (400..500).contains(&code) => {
                return IpxeProbeOutcome::Unreachable {
                    url,
                    reason: format!("HTTP {code}"),
                };
            }
            Err(e) => {
                last_reason = format!("attempt {attempt}/{SMEE_PROBE_MAX_ATTEMPTS} failed: {e}");
            }
        }
        if attempt < SMEE_PROBE_MAX_ATTEMPTS {
            thread::sleep(Duration::from_millis(500));
        }
    }
    IpxeProbeOutcome::Unreachable {
        url,
        reason: last_reason,
    }
}

pub fn resolve_ipxe_chain(
    initial_url: &str,
    mac: &str,
    overall_timeout: Duration,
) -> Result<Option<BootSpec>, String> {
    let expanded = expand_boot_url(initial_url, mac, std::env::consts::ARCH);
    let script = http_get_text_streaming(&expanded, overall_timeout)?;
    resolve_ipxe_chain_from_initial(&expanded, &script, mac, overall_timeout)
}

pub fn resolve_ipxe_chain_from_initial(
    initial_url: &str,
    initial_script: &str,
    mac: &str,
    overall_timeout: Duration,
) -> Result<Option<BootSpec>, String> {
    let ctx = EvalContext::default()
        .with_var("mac", mac.to_string())
        .with_var("arch", std::env::consts::ARCH);

    let mut current_url = initial_url.to_string();
    let mut current_script = Some(initial_script.to_string());
    let mut hops = 0usize;

    loop {
        hops += 1;
        if hops > 8 {
            return Err("exceeded maximum iPXE chain hops (8)".to_string());
        }
        let script = match current_script.take() {
            Some(s) => s,
            None => {
                println!("[LIFERAFT] IPXE_FETCH url={current_url} mac={mac}");
                http_get_text_streaming(&current_url, overall_timeout)?
            }
        };
        match evaluate(&script, &ctx).map_err(|e| format!("iPXE eval error: {e}"))? {
            IpxeAction::Chain { url, .. } => {
                let next_url = expand_boot_url(&url, mac, std::env::consts::ARCH);
                println!("[LIFERAFT] IPXE_CHAIN next={next_url}");
                current_url = next_url;
            }
            IpxeAction::Boot(spec) => {
                for line in &spec.echo_log {
                    println!("[LIFERAFT] IPXE_ECHO {line}");
                }
                return Ok(Some(spec));
            }
            IpxeAction::Exit => {
                println!(
                    "[LIFERAFT] IPXE_HOLD (script requested exit; staying in BMC control mode)"
                );
                return Ok(None);
            }
        }
    }
}

pub fn resolve_local_from_boot_entry(
    entry: &BootTargetEntry,
    cfg: &BootRuntimeConfig,
) -> Result<ResolvedLocalKexec, String> {
    let default_src = cfg
        .default_local_source
        .clone()
        .unwrap_or_else(|| BootTargetSource {
            part_label: Some(DEFAULT_LOCAL_BOOT_PART_LABEL.to_string()),
            ..Default::default()
        });
    let req_local = LocalBootRequest {
        source: Some(entry.effective_local_source(&default_src)),
        expected_manifest_sha256: entry.expected_manifest_sha256.clone(),
    };
    resolve_local_spec(Some(&req_local), cfg)
}

pub fn prepare_kexec_initrds_and_cmdline_with_meta(
    mut initrds: Vec<Vec<u8>>,
    cmdline: &str,
    host: Option<&str>,
    target: Option<&str>,
    mac: Option<&str>,
) -> (Vec<Vec<u8>>, String) {
    let mut final_cmdline = cmdline.to_string();
    let has_crashkernel = final_cmdline
        .split_whitespace()
        .any(|t| t.starts_with("crashkernel="));
    let has_rdinit = final_cmdline
        .split_whitespace()
        .any(|t| t.starts_with("rdinit="));
    let is_generic_test = final_cmdline
        .split_whitespace()
        .any(|t| t == "liferaft.target=generic-linux");

    if has_crashkernel && !has_rdinit && !is_generic_test {
        if let Ok(loader_bin) = std::fs::read("/sbin/liferaft-crashloader") {
            let mut files = vec![CpioFile {
                path: "liferaft-preinit",
                mode: 0o755,
                data: &loader_bin,
            }];
            let uki_bytes =
                match liferaft_core::esp::read_local_esp_uki(Path::new("/run/liferaft-esp")) {
                    Ok((p, bytes)) => {
                        println!(
                            "[LIFERAFT] EMBED_CRASH_UKI path={} bytes={}",
                            p.display(),
                            bytes.len()
                        );
                        Some(bytes)
                    }
                    Err(e) => {
                        eprintln!(
                            "[LIFERAFT] WARN could not read local ESP UKI for preinit overlay: {e}"
                        );
                        None
                    }
                };
            if let Some(ref uki) = uki_bytes {
                files.push(CpioFile {
                    path: "liferaft-crash.efi",
                    mode: 0o644,
                    data: uki,
                });
            }
            let boot_meta_bytes = if host.is_some() || target.is_some() || mac.is_some() {
                let mut obj = serde_json::Map::new();
                if let Some(h) = host.filter(|s| !s.trim().is_empty()) {
                    obj.insert("host".to_string(), serde_json::Value::String(h.to_string()));
                }
                if let Some(t) = target.filter(|s| !s.trim().is_empty()) {
                    obj.insert(
                        "target".to_string(),
                        serde_json::Value::String(t.to_string()),
                    );
                }
                if let Some(m) = mac.filter(|s| !s.trim().is_empty()) {
                    obj.insert("mac".to_string(), serde_json::Value::String(m.to_string()));
                }
                if !obj.is_empty() {
                    serde_json::to_vec(&serde_json::Value::Object(obj)).ok()
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(ref meta) = boot_meta_bytes {
                files.push(CpioFile {
                    path: "liferaft-boot-meta.json",
                    mode: 0o644,
                    data: meta,
                });
            }
            let overlay = build_newc_archive(&files);
            println!(
                "[LIFERAFT] INJECT_PREINIT rdinit=/liferaft-preinit overlay_bytes={}",
                overlay.len()
            );
            initrds.push(overlay);
            final_cmdline.push_str(" rdinit=/liferaft-preinit");
        }
    }
    (initrds, final_cmdline)
}

pub fn execute_ipxe_kexec_with_spec(
    boot_spec: &BootSpec,
    cfg: &BootRuntimeConfig,
    on_progress: &mut dyn FnMut(&str, u64),
) -> Result<IpxeRunOutcome, String> {
    execute_ipxe_kexec_with_spec_and_dtb(boot_spec, None, cfg, on_progress)
}

pub fn execute_ipxe_kexec_with_spec_and_dtb(
    boot_spec: &BootSpec,
    dtb_url: Option<&str>,
    cfg: &BootRuntimeConfig,
    on_progress: &mut dyn FnMut(&str, u64),
) -> Result<IpxeRunOutcome, String> {
    println!("[LIFERAFT] IPXE_RESOLVED {boot_spec}");

    println!("[LIFERAFT] DOWNLOAD_KERNEL url={}", boot_spec.kernel_url);
    let kernel_bytes = http_get_bytes_streaming(
        &boot_spec.kernel_url,
        cfg.download_timeout,
        cfg.max_artifact_bytes,
        |n| on_progress("fetching", n),
    )?;
    println!("[LIFERAFT] DOWNLOADED_KERNEL bytes={}", kernel_bytes.len());

    let mut initrds = Vec::with_capacity(boot_spec.initrd_urls.len());
    for url in &boot_spec.initrd_urls {
        println!("[LIFERAFT] DOWNLOAD_INITRD url={url}");
        let blob =
            http_get_bytes_streaming(url, cfg.download_timeout, cfg.max_artifact_bytes, |n| {
                on_progress("fetching", n)
            })?;
        println!("[LIFERAFT] DOWNLOADED_INITRD bytes={}", blob.len());
        initrds.push(blob);
    }

    let dtb_bytes = if let Some(url) = dtb_url {
        println!("[LIFERAFT] DOWNLOAD_DTB url={url}");
        let blob =
            http_get_bytes_streaming(url, cfg.download_timeout, cfg.max_artifact_bytes, |n| {
                on_progress("fetching", n)
            })?;
        println!("[LIFERAFT] DOWNLOADED_DTB bytes={}", blob.len());
        Some(blob)
    } else {
        None
    };

    on_progress("loading", 0);
    let primary_mac = crate::network::detect_primary_mac();
    let (final_initrds, final_cmdline) = prepare_kexec_initrds_and_cmdline_with_meta(
        initrds,
        &boot_spec.cmdline,
        cfg.node_name.as_deref(),
        Some(&boot_spec.kernel_url),
        primary_mac.as_deref(),
    );
    println!(
        "[LIFERAFT] KEXEC_LOAD mode=ipxe kernel_bytes={} initrd_count={} dtb_bytes={} cmdline={}",
        kernel_bytes.len(),
        final_initrds.len(),
        dtb_bytes.as_ref().map_or(0, Vec::len),
        final_cmdline
    );

    on_progress("booting", 0);
    if let Some(ref dtb) = dtb_bytes {
        kexec_load_with_dtb_and_boot(kernel_bytes, &final_initrds, dtb, &final_cmdline)
            .map_err(|e| format!("kexec with dtb failed: {e}"))?;
    } else {
        kexec_file_load_and_boot(kernel_bytes, &final_initrds, &final_cmdline)
            .map_err(|e| format!("kexec failed: {e}"))?;
    }
    Ok(IpxeRunOutcome::Booted)
}

pub fn execute_ipxe_kexec(
    initial_url: &str,
    dtb_url: Option<&str>,
    mac: &str,
    cfg: &BootRuntimeConfig,
    on_progress: &mut dyn FnMut(&str, u64),
) -> Result<IpxeRunOutcome, String> {
    on_progress("fetching", 0);
    let Some(boot_spec) = resolve_ipxe_chain(initial_url, mac, cfg.download_timeout)? else {
        return Ok(IpxeRunOutcome::Held);
    };
    execute_ipxe_kexec_with_spec_and_dtb(&boot_spec, dtb_url, cfg, on_progress)
}

pub fn execute_local_kexec(
    spec: &ResolvedLocalKexec,
    boot_media: &BootMediaStatus,
    storage_policy: &StoragePolicy,
    cfg: &BootRuntimeConfig,
    on_phase: &mut dyn FnMut(&str, Option<String>),
) -> Result<(), String> {
    on_phase("verifying", None);
    let state = inspect_storage()?;
    let resolved = resolve_local_boot_source(&spec.source, &state, boot_media, storage_policy)
        .map_err(|e| e.to_string())?;

    let mut activated_vg: Option<String> = None;
    if let (Some(ref vg), Some(ref lv_name)) = (&resolved.lv_vg, &resolved.lv_name) {
        let already_active = state
            .lvs
            .iter()
            .find(|l| l.vg_name == *vg && l.lv_name == *lv_name)
            .is_some_and(|l| l.active);
        if !already_active {
            activate_scoped_vg(vg)?;
            activated_vg = Some(vg.clone());
        }
    }

    let mount_dir = Path::new("/run/liferaft-local-boot");
    let load_result = (|| -> Result<_, String> {
        let fs_type =
            mount_boot_source(&resolved.device_path, mount_dir, true).map_err(|e| e.to_string())?;
        println!(
            "[LIFERAFT] LOCAL_BOOT_MOUNTED dev={} fs={fs_type} ro=true",
            resolved.device_path.display()
        );

        let verify_cb = |msg: &[u8], sig: &[u8]| -> Result<(), String> {
            let pk = cfg
                .boot_signing_pubkey
                .as_deref()
                .ok_or_else(|| "boot signing public key not configured".to_string())?;
            verify_ed25519_signature(pk, msg, sig)
        };

        let trust = if let Some(ref pinned) = spec.expected_manifest_sha256 {
            LocalBootTrustAnchor::PinnedSha256(pinned.clone())
        } else if cfg.boot_signing_pubkey.is_some() {
            LocalBootTrustAnchor::SignatureVerifier(&verify_cb)
        } else if cfg.allow_unsigned_dev && cfg.profile != "prod" {
            LocalBootTrustAnchor::AllowUnsignedDev
        } else {
            return Err("no valid trust anchor for local boot verification".to_string());
        };

        let payload = load_verified_local_boot_from_dir(
            mount_dir,
            std::env::consts::ARCH,
            &trust,
            cfg.max_artifact_bytes,
        )
        .map_err(|e| e.to_string())?;
        Ok(payload)
    })();

    let _ = unmount_boot_source(mount_dir);
    if let Some(ref vg) = activated_vg {
        let _ = deactivate_scoped_vg(vg);
    }

    let payload = load_result?;
    println!(
        "[LIFERAFT] LOCAL_BOOT_VERIFIED name={} manifest_sha256={} kernel_bytes={} initrd_count={} dtb_bytes={}",
        payload.manifest.name,
        payload.manifest_sha256,
        payload.kernel.len(),
        payload.initrds.len(),
        payload.dtb.as_ref().map_or(0, Vec::len)
    );

    on_phase("loading", Some(payload.manifest_sha256.clone()));
    let primary_mac = crate::network::detect_primary_mac();
    let (final_initrds, final_cmdline) = prepare_kexec_initrds_and_cmdline_with_meta(
        payload.initrds,
        &payload.cmdline,
        cfg.node_name.as_deref(),
        Some(&payload.manifest.name),
        primary_mac.as_deref(),
    );
    println!(
        "[LIFERAFT] KEXEC_LOAD mode=local name={} kernel_bytes={} initrd_count={} dtb_bytes={} cmdline={}",
        payload.manifest.name,
        payload.kernel.len(),
        final_initrds.len(),
        payload.dtb.as_ref().map_or(0, Vec::len),
        final_cmdline
    );

    on_phase("booting", Some(payload.manifest_sha256));
    if let Some(ref dtb) = payload.dtb {
        kexec_load_with_dtb_and_boot(payload.kernel, &final_initrds, dtb, &final_cmdline)
            .map_err(|e| format!("local kexec with dtb failed: {e}"))
    } else {
        kexec_file_load_and_boot(payload.kernel, &final_initrds, &final_cmdline)
            .map_err(|e| format!("local kexec failed: {e}"))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StageBootTargetRequest {
    pub source: BootTargetSource,
    pub name: String,
    #[serde(default)]
    pub ipxe_url: Option<String>,
    #[serde(default)]
    pub uki_url: Option<String>,
    #[serde(default)]
    pub kernel_url: Option<String>,
    #[serde(default)]
    pub initrd_urls: Vec<String>,
    #[serde(default)]
    pub dtb_url: Option<String>,
    #[serde(default)]
    pub cmdline: Option<String>,
    #[serde(default)]
    pub extra_cmdline: Option<String>,
    #[serde(default)]
    pub expected_kernel_sha256: Option<String>,
    #[serde(default)]
    pub expected_uki_sha256: Option<String>,
    #[serde(default)]
    pub expected_dtb_sha256: Option<String>,
    #[serde(default)]
    pub signature_base64: Option<String>,
    #[serde(default)]
    pub update_boot_config: bool,
}

impl StageBootTargetRequest {
    pub fn validate(&self) -> Result<(), String> {
        self.source.validate().map_err(|e| e.to_string())?;
        if self.name.trim().is_empty()
            || !self
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(format!("invalid target name '{}'", self.name));
        }
        let modes = usize::from(self.ipxe_url.is_some())
            + usize::from(self.uki_url.is_some())
            + usize::from(self.kernel_url.is_some());
        if modes != 1 {
            return Err(
                "must specify exactly one of 'ipxeUrl', 'ukiUrl', or 'kernelUrl'".to_string(),
            );
        }
        if let Some(ref u) = self.ipxe_url {
            validate_http_url(u, "ipxeUrl")?;
        }
        if let Some(ref u) = self.uki_url {
            validate_http_url(u, "ukiUrl")?;
            if !self.initrd_urls.is_empty() {
                return Err("cannot specify 'initrdUrls' with 'ukiUrl'".to_string());
            }
        }
        if let Some(ref u) = self.kernel_url {
            validate_http_url(u, "kernelUrl")?;
            for (i, iu) in self.initrd_urls.iter().enumerate() {
                validate_http_url(iu, &format!("initrdUrls[{i}]"))?;
            }
        }
        if let Some(ref sha) = self.expected_kernel_sha256 {
            validate_sha256_hex(sha, "expectedKernelSha256").map_err(|e| e.to_string())?;
        }
        if let Some(ref u) = self.dtb_url {
            validate_http_url(u, "dtbUrl")?;
        }
        if let Some(ref sha) = self.expected_uki_sha256 {
            validate_sha256_hex(sha, "expectedUkiSha256").map_err(|e| e.to_string())?;
        }
        if let Some(ref sha) = self.expected_dtb_sha256 {
            validate_sha256_hex(sha, "expectedDtbSha256").map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

pub struct StageResult {
    pub manifest: BootTargetManifest,
    pub manifest_sha256: String,
    pub source: ResolvedLocalBootSource,
}

fn map_boot_target_err(e: BootTargetError) -> (&'static str, &'static str, String) {
    let (status, code) = match e {
        BootTargetError::Schema(_) => ("HTTP/1.1 400 Bad Request", "schema_error"),
        BootTargetError::NotFound(_) => ("HTTP/1.1 422 Unprocessable Entity", "planner_error"),
        BootTargetError::BootMediaUnproven(_) => {
            ("HTTP/1.1 422 Unprocessable Entity", "boot_media_unproven")
        }
        BootTargetError::BootedUsbProtected(_) => {
            ("HTTP/1.1 422 Unprocessable Entity", "booted_usb_protected")
        }
        BootTargetError::EspProtected(_) | BootTargetError::PolicyViolation(_) => {
            ("HTTP/1.1 422 Unprocessable Entity", "policy_violation")
        }
        BootTargetError::VerificationFailed(_) => {
            ("HTTP/1.1 422 Unprocessable Entity", "verification_failed")
        }
        BootTargetError::Io(_) => ("HTTP/1.1 500 Internal Server Error", "internal_error"),
    };
    (status, code, e.to_string())
}

pub struct StageBootContext<'a> {
    pub mac: &'a str,
    pub boot_media: &'a BootMediaStatus,
    pub storage_policy: &'a StoragePolicy,
    pub storage_lock: &'a Arc<Mutex<()>>,
    pub expected_state_digest: Option<&'a str>,
    pub commit: bool,
    pub cfg: &'a BootRuntimeConfig,
}

pub fn stage_boot_target_live(
    req: &StageBootTargetRequest,
    ctx: &StageBootContext<'_>,
) -> Result<(serde_json::Value, &'static str), (&'static str, &'static str, String)> {
    req.validate()
        .map_err(|e| ("HTTP/1.1 400 Bad Request", "invalid_request", e))?;

    let pre_state = inspect_storage()
        .map_err(|e| ("HTTP/1.1 500 Internal Server Error", "internal_error", e))?;
    let pre_digest = pre_state.state_digest();
    let resolved =
        resolve_local_boot_source(&req.source, &pre_state, ctx.boot_media, ctx.storage_policy)
            .map_err(map_boot_target_err)?;

    if !ctx.commit {
        return Ok((
            serde_json::json!({
                "outcome": "preview",
                "stateDigest": pre_digest,
                "source": resolved,
                "name": req.name,
                "espPreserved": true,
            }),
            "HTTP/1.1 200 OK",
        ));
    }

    let _guard = ctx.storage_lock.try_lock().map_err(|_| {
        (
            "HTTP/1.1 409 Conflict",
            "mutation_in_progress",
            "another storage mutation is already in progress".to_string(),
        )
    })?;

    let live_state = inspect_storage()
        .map_err(|e| ("HTTP/1.1 500 Internal Server Error", "internal_error", e))?;
    let live_digest = live_state.state_digest();
    if let Some(exp) = ctx.expected_state_digest {
        if exp != live_digest {
            return Err((
                "HTTP/1.1 409 Conflict",
                "state_drift",
                format!(
                    "storage state drifted before staging boot target (expected {exp}, actual {live_digest})"
                ),
            ));
        }
    }
    let resolved =
        resolve_local_boot_source(&req.source, &live_state, ctx.boot_media, ctx.storage_policy)
            .map_err(map_boot_target_err)?;

    // Download artifacts before touching the target filesystem.
    let stage = download_and_stage_artifacts(req, ctx.mac, &resolved, &live_state, ctx.cfg)
        .map_err(|(st, msg)| {
            let code = if st.starts_with("HTTP/1.1 400") {
                "invalid_request"
            } else if st.starts_with("HTTP/1.1 422") {
                "verification_failed"
            } else {
                "internal_error"
            };
            (st, code, msg)
        })?;
    Ok((
        serde_json::json!({
            "outcome": "committed",
            "stateDigest": live_digest,
            "manifestSha256": stage.manifest_sha256,
            "manifest": stage.manifest,
            "source": stage.source,
            "espPreserved": true,
        }),
        "HTTP/1.1 200 OK",
    ))
}

fn download_and_stage_artifacts(
    req: &StageBootTargetRequest,
    mac: &str,
    resolved: &ResolvedLocalBootSource,
    live_state: &liferaft_core::storage::StorageState,
    cfg: &BootRuntimeConfig,
) -> Result<StageResult, (&'static str, String)> {
    let mut owned_artifacts: Vec<(String, Vec<u8>)> = Vec::new();

    let dtb_ref = if let Some(ref dtb_url) = req.dtb_url {
        let dtb_bytes = http_get_bytes_streaming(
            dtb_url,
            cfg.download_timeout,
            cfg.max_artifact_bytes,
            |_| {},
        )
        .map_err(|e| ("HTTP/1.1 502 Bad Gateway", e))?;
        let dtb_sha = sha256_hex(&dtb_bytes);
        if let Some(ref exp) = req.expected_dtb_sha256 {
            if !dtb_sha.eq_ignore_ascii_case(exp) {
                return Err((
                    "HTTP/1.1 422 Unprocessable Entity",
                    format!("downloaded DTB SHA-256 mismatch: expected {exp}, got {dtb_sha}"),
                ));
            }
        }
        owned_artifacts.push(("board.dtb".to_string(), dtb_bytes));
        Some(BootArtifactRef {
            path: "board.dtb".to_string(),
            sha256: dtb_sha,
        })
    } else {
        None
    };

    let manifest = if let Some(ref uki_url) = req.uki_url {
        let uki_bytes = http_get_bytes_streaming(
            uki_url,
            cfg.download_timeout,
            cfg.max_artifact_bytes,
            |_| {},
        )
        .map_err(|e| ("HTTP/1.1 502 Bad Gateway", e))?;
        let sha = sha256_hex(&uki_bytes);
        if let Some(ref exp) = req.expected_uki_sha256 {
            if !sha.eq_ignore_ascii_case(exp) {
                return Err((
                    "HTTP/1.1 422 Unprocessable Entity",
                    format!("downloaded UKI SHA-256 mismatch: expected {exp}, got {sha}"),
                ));
            }
        }
        owned_artifacts.push(("workload.efi".to_string(), uki_bytes));
        BootTargetManifest {
            api_version: BOOT_TARGET_API_VERSION.to_string(),
            kind: BOOT_TARGET_KIND.to_string(),
            name: req.name.clone(),
            arch: std::env::consts::ARCH.to_string(),
            uki: Some(BootArtifactRef {
                path: "workload.efi".to_string(),
                sha256: sha,
            }),
            kernel: None,
            initrds: Vec::new(),
            dtb: dtb_ref,
            cmdline: None,
            extra_cmdline: req.extra_cmdline.clone(),
        }
    } else {
        let (kernel_url, initrd_urls, cmdline) = if let Some(ref ipxe_url) = req.ipxe_url {
            let Some(spec) = resolve_ipxe_chain(ipxe_url, mac, cfg.download_timeout)
                .map_err(|e| ("HTTP/1.1 502 Bad Gateway", e))?
            else {
                return Err((
                    "HTTP/1.1 422 Unprocessable Entity",
                    "iPXE script requested exit; no boot artifacts to stage".to_string(),
                ));
            };
            (spec.kernel_url, spec.initrd_urls, Some(spec.cmdline))
        } else {
            let Some(kernel_url) = req.kernel_url.clone() else {
                return Err((
                    "HTTP/1.1 400 Bad Request",
                    "either kernelUrl or ipxeUrl is required".to_string(),
                ));
            };
            (kernel_url, req.initrd_urls.clone(), req.cmdline.clone())
        };

        let kernel_bytes = http_get_bytes_streaming(
            &kernel_url,
            cfg.download_timeout,
            cfg.max_artifact_bytes,
            |_| {},
        )
        .map_err(|e| ("HTTP/1.1 502 Bad Gateway", e))?;
        let kernel_sha = sha256_hex(&kernel_bytes);
        if let Some(ref exp) = req.expected_kernel_sha256 {
            if !kernel_sha.eq_ignore_ascii_case(exp) {
                return Err((
                    "HTTP/1.1 422 Unprocessable Entity",
                    format!("downloaded kernel SHA-256 mismatch: expected {exp}, got {kernel_sha}"),
                ));
            }
        }
        owned_artifacts.push(("vmlinuz".to_string(), kernel_bytes));

        let mut initrd_refs = Vec::with_capacity(initrd_urls.len());
        for (idx, url) in initrd_urls.iter().enumerate() {
            let blob =
                http_get_bytes_streaming(url, cfg.download_timeout, cfg.max_artifact_bytes, |_| {})
                    .map_err(|e| ("HTTP/1.1 502 Bad Gateway", e))?;
            let sha = sha256_hex(&blob);
            let rel = format!("initrd-{idx}.img");
            owned_artifacts.push((rel.clone(), blob));
            initrd_refs.push(BootArtifactRef {
                path: rel,
                sha256: sha,
            });
        }

        BootTargetManifest {
            api_version: BOOT_TARGET_API_VERSION.to_string(),
            kind: BOOT_TARGET_KIND.to_string(),
            name: req.name.clone(),
            arch: std::env::consts::ARCH.to_string(),
            uki: None,
            kernel: Some(BootArtifactRef {
                path: "vmlinuz".to_string(),
                sha256: kernel_sha,
            }),
            initrds: initrd_refs,
            dtb: dtb_ref,
            cmdline,
            extra_cmdline: req.extra_cmdline.clone(),
        }
    };

    let sig_bytes = match req.signature_base64 {
        Some(ref b64) => Some(
            base64::engine::general_purpose::STANDARD
                .decode(b64.trim())
                .map_err(|e| {
                    (
                        "HTTP/1.1 400 Bad Request",
                        format!("invalid signatureBase64: {e}"),
                    )
                })?,
        ),
        None => None,
    };

    let mut activated_vg: Option<String> = None;
    if let (Some(ref vg), Some(ref lv_name)) = (&resolved.lv_vg, &resolved.lv_name) {
        let already_active = live_state
            .lvs
            .iter()
            .find(|l| l.vg_name == *vg && l.lv_name == *lv_name)
            .is_some_and(|l| l.active);
        if !already_active {
            activate_scoped_vg(vg).map_err(|e| ("HTTP/1.1 500 Internal Server Error", e))?;
            activated_vg = Some(vg.clone());
        }
    }

    let mount_dir = Path::new("/run/liferaft-stage-boot");
    let stage_res = (|| -> Result<String, String> {
        let _ = mount_boot_source(&resolved.device_path, mount_dir, false)
            .map_err(|e| e.to_string())?;
        let artifact_slices: Vec<(&str, &[u8])> = owned_artifacts
            .iter()
            .map(|(p, b)| (p.as_str(), b.as_slice()))
            .collect();
        let sha = write_staged_local_boot_to_dir_with_limit(
            mount_dir,
            std::env::consts::ARCH,
            &manifest,
            &artifact_slices,
            sig_bytes.as_deref(),
            cfg.max_artifact_bytes,
        )
        .map_err(|e| e.to_string())?;
        Ok(sha)
    })();

    let _ = unmount_boot_source(mount_dir);
    if let Some(ref vg) = activated_vg {
        let _ = deactivate_scoped_vg(vg);
    }

    let manifest_sha256 = stage_res.map_err(|e| ("HTTP/1.1 500 Internal Server Error", e))?;
    Ok(StageResult {
        manifest,
        manifest_sha256,
        source: resolved.clone(),
    })
}

/// Passively scan non-ESP, non-USB internal partitions and active LVs for staged
/// `liferaft-boot/manifest.json` boot targets (mounting read-only briefly and
/// unmounting immediately).
pub fn list_staged_local_targets(
    boot_media: &BootMediaStatus,
    storage_policy: &StoragePolicy,
    cfg: &BootRuntimeConfig,
    expected_manifest_sha256: Option<&str>,
) -> Result<Vec<InspectedBootTarget>, String> {
    let state = inspect_storage()?;
    let mut results = Vec::new();
    let mount_dir = Path::new("/run/liferaft-inspect-target");

    let verify_cb = |msg: &[u8], sig: &[u8]| -> Result<(), String> {
        let pk = cfg
            .boot_signing_pubkey
            .as_deref()
            .ok_or_else(|| "boot signing public key not configured".to_string())?;
        verify_ed25519_signature(pk, msg, sig)
    };
    let verifier: Option<liferaft_core::boot_target::ManifestSignatureVerifier<'_>> =
        if cfg.boot_signing_pubkey.is_some() {
            Some(&verify_cb)
        } else {
            None
        };
    let allow_unsigned = cfg.allow_unsigned_dev && cfg.profile != "prod";
    let pinned = expected_manifest_sha256.or(cfg.default_local_manifest_sha256.as_deref());

    let booted_usb_disk = boot_media
        .proven_esp()
        .filter(|e| e.is_usb_bootstrap)
        .map(|e| e.disk_path.to_string_lossy().into_owned());

    // 1. Scan non-ESP GPT partitions on internal non-USB disks.
    for disk in &state.disks {
        if disk.transport == DiskTransport::Usb {
            continue;
        }
        if booted_usb_disk.as_deref() == Some(disk.path.as_str()) {
            continue;
        }
        if storage_policy
            .protected_disks
            .iter()
            .any(|p| p == &disk.path)
        {
            continue;
        }
        for part in &disk.partitions {
            if part.number == 1 || part.type_guid.eq_ignore_ascii_case(GPT_ESP_TYPE_GUID_STR) {
                continue;
            }
            let fs_ok = matches!(
                part.detected_fs
                    .as_deref()
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("ext4" | "ext3" | "ext2" | "xfs" | "vfat" | "fat32" | "fat16")
            ) || part
                .name
                .eq_ignore_ascii_case(DEFAULT_LOCAL_BOOT_PART_LABEL);
            if !fs_ok {
                continue;
            }
            let dev_path = Path::new(&part.path);
            if let Ok(fs_type) = mount_boot_source(dev_path, mount_dir, true) {
                let source = if !part.name.is_empty() {
                    BootTargetSource {
                        part_label: Some(part.name.clone()),
                        ..Default::default()
                    }
                } else if !part.part_uuid.is_empty() {
                    BootTargetSource {
                        part_uuid: Some(part.part_uuid.clone()),
                        ..Default::default()
                    }
                } else {
                    BootTargetSource {
                        device: Some(part.path.clone()),
                        ..Default::default()
                    }
                };
                let inspect_opts = InspectBootTargetOptions {
                    expected_arch: std::env::consts::ARCH,
                    expected_manifest_sha256: pinned,
                    signature_verifier: verifier,
                    allow_unsigned_dev: allow_unsigned,
                };
                if let Some(item) = inspect_boot_target_from_dir(
                    mount_dir,
                    source,
                    part.path.clone(),
                    fs_type.to_string(),
                    &inspect_opts,
                ) {
                    results.push(item);
                }
                let _ = unmount_boot_source(mount_dir);
            }
        }
    }

    // 2. Scan active non-protected LVs.
    for lv in &state.lvs {
        if !lv.active {
            continue;
        }
        if storage_policy
            .protected_vgs
            .iter()
            .any(|v| v == &lv.vg_name)
        {
            continue;
        }
        let dev_str = if !lv.path.is_empty() {
            lv.path.clone()
        } else {
            format!("/dev/{}/{}", lv.vg_name, lv.lv_name)
        };
        if let Ok(fs_type) = mount_boot_source(Path::new(&dev_str), mount_dir, true) {
            let source = BootTargetSource {
                lv: Some(format!("{}/{}", lv.vg_name, lv.lv_name)),
                ..Default::default()
            };
            let inspect_opts = InspectBootTargetOptions {
                expected_arch: std::env::consts::ARCH,
                expected_manifest_sha256: pinned,
                signature_verifier: verifier,
                allow_unsigned_dev: allow_unsigned,
            };
            if let Some(item) = inspect_boot_target_from_dir(
                mount_dir,
                source,
                dev_str,
                fs_type.to_string(),
                &inspect_opts,
            ) {
                results.push(item);
            }
            let _ = unmount_boot_source(mount_dir);
        }
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use std::io::Write;
    use std::net::TcpListener;

    fn sample_cfg() -> BootRuntimeConfig {
        BootRuntimeConfig {
            profile: "prod".to_string(),
            download_timeout: Duration::from_secs(600),
            max_artifact_bytes: 512 * 1024 * 1024,
            local_boot_fallback: false,
            default_local_source: Some(BootTargetSource {
                part_label: Some("LIFERAFT-BOOT".to_string()),
                ..Default::default()
            }),
            default_local_manifest_sha256: Some("a".repeat(64)),
            boot_signing_pubkey: None,
            allow_unsigned_dev: false,
            node_name: None,
        }
    }

    #[test]
    fn kexec_request_rejects_empty_malformed_and_unknown_fields() {
        let cfg = sample_cfg();
        let def = Some("http://10.0.2.2:8080/auto.ipxe");

        // Empty body must fail with error (never silently fall back!)
        assert!(resolve_kexec_request("", def, &cfg).is_err());
        assert!(resolve_kexec_request("   ", def, &cfg).is_err());

        // Malformed JSON must fail (never silently fall back!)
        assert!(resolve_kexec_request("{bad-json", def, &cfg).is_err());

        // Unknown fields must fail
        assert!(resolve_kexec_request(
            r#"{"ipxeUrl":"http://10.0.2.2/a.ipxe","bogus":1}"#,
            def,
            &cfg
        )
        .is_err());

        // Empty JSON object without useDefaultIpxeUrl must fail
        assert!(resolve_kexec_request("{}", def, &cfg).is_err());

        // Explicit useDefaultIpxeUrl succeeds
        let resolved = resolve_kexec_request(r#"{"useDefaultIpxeUrl":true}"#, def, &cfg).unwrap();
        assert_eq!(
            resolved,
            ResolvedKexecPlan::Ipxe {
                url: "http://10.0.2.2:8080/auto.ipxe".to_string(),
                dtb_url: None,
                fallback_local: None,
            }
        );

        // Explicit local mode succeeds when trust anchor present
        let local_res = resolve_kexec_request(r#"{"mode":"local"}"#, def, &cfg).unwrap();
        assert!(matches!(local_res, ResolvedKexecPlan::Local(_)));

        // Local mode without trust anchor fails closed
        let mut untrusted_cfg = sample_cfg();
        untrusted_cfg.default_local_manifest_sha256 = None;
        assert!(resolve_kexec_request(r#"{"mode":"local"}"#, def, &untrusted_cfg).is_err());
    }

    #[test]
    fn ed25519_sign_and_verify_roundtrip() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let pub_b64 = base64::engine::general_purpose::STANDARD.encode(kp.public_key().as_ref());
        let parsed_pub = parse_ed25519_public_key(&pub_b64).unwrap();

        let msg = br#"{"apiVersion":"liferaft.io/v1alpha1","kind":"BootTarget"}"#;
        let sig = kp.sign(msg);
        let sig_b64 = base64::engine::general_purpose::STANDARD.encode(sig.as_ref());
        verify_ed25519_signature(&parsed_pub, msg, sig_b64.as_bytes()).unwrap();
        assert!(verify_ed25519_signature(&parsed_pub, b"tampered", sig_b64.as_bytes()).is_err());
    }

    #[test]
    fn streaming_download_enforces_size_limit_and_reports_progress() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut req_buf = [0u8; 512];
                    let _ = stream.read(&mut req_buf);
                    let body = vec![b'X'; 4096];
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(&body);
                }
            }
        });

        let url = format!("http://127.0.0.1:{port}/blob");
        let mut reported = 0u64;
        let data = http_get_bytes_streaming(&url, Duration::from_secs(10), 8192, |n| {
            reported += n;
        })
        .unwrap();
        assert_eq!(data.len(), 4096);
        assert_eq!(reported, 4096);

        // Size cap enforcement
        let err =
            http_get_bytes_streaming(&url, Duration::from_secs(10), 1024, |_| {}).unwrap_err();
        assert!(err.contains("exceeds limit"));

        let _ = server.join();
    }

    #[test]
    fn smee_probe_distinguishes_200_403_404_and_unreachable_with_mac_expansion() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            for _ in 0..4 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 1024];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let (status, body) = if path == "/ipxe/script/aa:bb:cc:dd:ee:ff/auto.ipxe" {
                        ("HTTP/1.1 200 OK", "#!ipxe\nkernel http://x/vmlinuz\nboot\n")
                    } else if path.starts_with("/denied") {
                        ("HTTP/1.1 403 Forbidden", "allowPXE=false")
                    } else if path.starts_with("/missing") {
                        ("HTTP/1.1 404 Not Found", "unknown mac")
                    } else {
                        ("HTTP/1.1 503 Service Unavailable", "smee down")
                    };
                    let resp = format!(
                        "{status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });

        // 1. HTTP 200 with ${mac} expansion
        let ok = probe_ipxe_script(
            &format!("http://127.0.0.1:{port}/ipxe/script/${{mac}}/auto.ipxe"),
            "AA:BB:CC:DD:EE:FF",
        );
        match ok {
            IpxeProbeOutcome::Script { url, body } => {
                assert!(url.ends_with("/ipxe/script/aa:bb:cc:dd:ee:ff/auto.ipxe"));
                assert!(body.starts_with("#!ipxe"));
            }
            other => panic!("expected Script, got {other:?}"),
        }

        // 2. HTTP 403 -> instant NotAllowed (0 retries)
        let denied = probe_ipxe_script(
            &format!("http://127.0.0.1:{port}/denied/${{mac}}"),
            "aa:bb:cc:dd:ee:ff",
        );
        assert!(matches!(
            denied,
            IpxeProbeOutcome::NotAllowed { status: 403, .. }
        ));

        // 3. HTTP 404 -> instant NotAllowed (0 retries)
        let missing = probe_ipxe_script(
            &format!("http://127.0.0.1:{port}/missing/${{mac}}"),
            "aa:bb:cc:dd:ee:ff",
        );
        assert!(matches!(
            missing,
            IpxeProbeOutcome::NotAllowed { status: 404, .. }
        ));

        // 4. Connection refused -> Unreachable
        let unused_port = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let down = probe_ipxe_script(
            &format!("http://127.0.0.1:{unused_port}/ipxe/script/${{mac}}/auto.ipxe"),
            "aa:bb:cc:dd:ee:ff",
        );
        assert!(matches!(down, IpxeProbeOutcome::Unreachable { .. }));

        drop(server);
    }

    #[test]
    fn countdown_control_tracks_generations_and_cancellation() {
        let ctrl = CountdownControl::new();
        assert!(!ctrl.is_active());
        let g1 = ctrl.begin();
        assert!(ctrl.is_active());
        assert!(!ctrl.is_cancelled(g1));
        assert!(ctrl.cancel());
        assert!(!ctrl.is_active());
        assert!(ctrl.is_cancelled(g1));
        assert!(!ctrl.cancel());
        let g2 = ctrl.begin();
        assert!(g2 > g1);
        assert!(!ctrl.is_cancelled(g2));
        ctrl.finish(g2);
        assert!(!ctrl.is_active());
    }
}
