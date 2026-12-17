use crate::boot_target::{validate_sha256_hex, BootTargetSource, DEFAULT_LOCAL_BOOT_PART_LABEL};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

pub const BOOT_CONFIG_REL: &str = "liferaft/boot-config.json";
pub const DEFAULT_AUTO_BOOT_TIMEOUT_SECS: u64 = 30;
pub const MAX_AUTO_BOOT_TIMEOUT_SECS: u64 = 3600;
pub const MAX_BOOT_CONFIG_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BootTargetMode {
    #[default]
    None,
    Local,
    Ipxe,
}

impl BootTargetMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            BootTargetMode::None => "none",
            BootTargetMode::Local => "local",
            BootTargetMode::Ipxe => "ipxe",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BootTargetEntry {
    pub mode: BootTargetMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<BootTargetSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipxe_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_to_local: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_manifest_sha256: Option<String>,
}

impl BootTargetEntry {
    pub fn validate(&self, field_prefix: &str, allow_none: bool) -> Result<(), String> {
        match self.mode {
            BootTargetMode::None => {
                if !allow_none {
                    return Err(format!(
                        "{field_prefix}.mode cannot be 'none' (use null to clear {field_prefix})"
                    ));
                }
                if self.source.is_some()
                    || self.ipxe_url.is_some()
                    || self.fallback_to_local == Some(true)
                    || self.expected_manifest_sha256.is_some()
                {
                    return Err(format!(
                        "{field_prefix} with mode 'none' cannot specify source, ipxeUrl, fallbackToLocal=true, or expectedManifestSha256"
                    ));
                }
                Ok(())
            }
            BootTargetMode::Local => {
                if self.ipxe_url.is_some() {
                    return Err(format!(
                        "{field_prefix}.ipxeUrl is not allowed when mode is 'local'"
                    ));
                }
                if self.fallback_to_local.is_some() {
                    return Err(format!(
                        "{field_prefix}.fallbackToLocal is only valid when mode is 'ipxe'"
                    ));
                }
                if let Some(ref src) = self.source {
                    src.validate()
                        .map_err(|e| format!("{field_prefix}.source: {e}"))?;
                }
                if let Some(ref sha) = self.expected_manifest_sha256 {
                    validate_sha256_hex(sha, &format!("{field_prefix}.expectedManifestSha256"))
                        .map_err(|e| e.to_string())?;
                }
                Ok(())
            }
            BootTargetMode::Ipxe => {
                let url = self.ipxe_url.as_deref().ok_or_else(|| {
                    format!("{field_prefix}.ipxeUrl is required when mode is 'ipxe'")
                })?;
                validate_boot_http_url(url, &format!("{field_prefix}.ipxeUrl"))?;
                let fallback = self.fallback_to_local.unwrap_or(false);
                if !fallback && (self.source.is_some() || self.expected_manifest_sha256.is_some()) {
                    return Err(format!(
                        "{field_prefix}.source and expectedManifestSha256 require fallbackToLocal=true when mode is 'ipxe'"
                    ));
                }
                if let Some(ref src) = self.source {
                    src.validate()
                        .map_err(|e| format!("{field_prefix}.source: {e}"))?;
                }
                if let Some(ref sha) = self.expected_manifest_sha256 {
                    validate_sha256_hex(sha, &format!("{field_prefix}.expectedManifestSha256"))
                        .map_err(|e| e.to_string())?;
                }
                Ok(())
            }
        }
    }

    pub fn effective_local_source(&self, default_source: &BootTargetSource) -> BootTargetSource {
        self.source
            .clone()
            .unwrap_or_else(|| default_source.clone())
    }

    pub fn describe(&self, mac: &str, arch: &str) -> String {
        match self.mode {
            BootTargetMode::None => "none".to_string(),
            BootTargetMode::Local => {
                let src = self.source.clone().unwrap_or_else(|| BootTargetSource {
                    part_label: Some(DEFAULT_LOCAL_BOOT_PART_LABEL.to_string()),
                    ..Default::default()
                });
                format!("local:{}", src.describe())
            }
            BootTargetMode::Ipxe => {
                let url = self
                    .ipxe_url
                    .as_deref()
                    .map(|u| expand_boot_url(u, mac, arch))
                    .unwrap_or_default();
                if self.fallback_to_local.unwrap_or(false) {
                    format!("ipxe:{url} (fallback:local)")
                } else {
                    format!("ipxe:{url}")
                }
            }
        }
    }
}

fn default_auto_boot_timeout() -> Option<u64> {
    Some(DEFAULT_AUTO_BOOT_TIMEOUT_SECS)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BootConfig {
    #[serde(default)]
    pub default_target: BootTargetEntry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_boot: Option<BootTargetEntry>,
    /// Seconds to wait before auto-booting on offline/local fallback.
    /// Defaults to `30` when omitted. `0` = immediate, `null` = hold indefinitely.
    #[serde(default = "default_auto_boot_timeout")]
    pub auto_boot_timeout_secs: Option<u64>,
    /// Optional per-node override for maximum single boot artifact size in bytes
    /// (`16 MiB`..=`2 GiB`). Defaults to `512 MiB` when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_artifact_bytes: Option<u64>,
}

impl Default for BootConfig {
    fn default() -> Self {
        Self {
            default_target: BootTargetEntry::default(),
            next_boot: None,
            auto_boot_timeout_secs: Some(DEFAULT_AUTO_BOOT_TIMEOUT_SECS),
            max_artifact_bytes: None,
        }
    }
}

impl BootConfig {
    pub fn validate(&self) -> Result<(), String> {
        self.default_target.validate("defaultTarget", true)?;
        if let Some(ref next) = self.next_boot {
            next.validate("nextBoot", false)?;
        }
        if let Some(secs) = self.auto_boot_timeout_secs {
            if secs > MAX_AUTO_BOOT_TIMEOUT_SECS {
                return Err(format!(
                    "autoBootTimeoutSecs ({secs}) exceeds maximum ({MAX_AUTO_BOOT_TIMEOUT_SECS})"
                ));
            }
        }
        if let Some(bytes) = self.max_artifact_bytes {
            crate::boot_target::validate_max_boot_artifact_bytes(bytes)?;
        }
        Ok(())
    }

    pub fn parse_json(raw: &str) -> Result<Self, String> {
        if raw.len() > MAX_BOOT_CONFIG_BYTES {
            return Err(format!(
                "boot-config.json exceeds maximum size ({MAX_BOOT_CONFIG_BYTES} bytes)"
            ));
        }
        let cfg: Self =
            serde_json::from_str(raw).map_err(|e| format!("invalid boot-config.json: {e}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn to_json_pretty(&self) -> Result<String, String> {
        self.validate()?;
        let mut s = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize boot-config.json: {e}"))?;
        s.push('\n');
        Ok(s)
    }
}

/// Validate an HTTP(S) boot URL template (may contain `${mac}` / `${arch}` placeholders).
pub fn validate_boot_http_url(url: &str, field: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} cannot be empty"));
    }
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(format!("{field} must start with http:// or https://"));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(format!("{field} must not contain whitespace"));
    }
    if trimmed.len() > 2048 {
        return Err(format!("{field} exceeds maximum length (2048)"));
    }
    Ok(())
}

/// Expand `${mac}` (lowercase colon-delimited MAC) and `${arch}` (`x86_64` / `aarch64`)
/// placeholders in a boot URL template.
pub fn expand_boot_url(template: &str, mac: &str, arch: &str) -> String {
    let mac_lower = mac.trim().to_ascii_lowercase();
    let arch_norm = match arch.trim() {
        "" => std::env::consts::ARCH,
        other => other,
    };
    template
        .replace("${mac}", &mac_lower)
        .replace("${arch}", arch_norm)
}

/// Read `/liferaft/boot-config.json` from an already-mounted ESP root (or directory).
pub fn read_boot_config_from_esp_root(esp_root: &Path) -> Result<Option<BootConfig>, String> {
    let path = esp_root.join(BOOT_CONFIG_REL);
    if !path.exists() {
        return Ok(None);
    }
    let raw =
        fs::read_to_string(&path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    BootConfig::parse_json(&raw).map(Some)
}

/// Atomically write `/liferaft/boot-config.json` inside an already-mounted RW ESP root:
/// write temp file -> `sync_all()` -> rename over destination.
pub fn write_boot_config_to_esp_root(esp_root: &Path, cfg: &BootConfig) -> Result<(), String> {
    let json = cfg.to_json_pretty()?;
    let liferaft_dir = esp_root.join("liferaft");
    fs::create_dir_all(&liferaft_dir)
        .map_err(|e| format!("failed to create {}: {e}", liferaft_dir.display()))?;
    let dest = liferaft_dir.join("boot-config.json");
    let tmp = liferaft_dir.join("boot-config.json.tmp");

    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| format!("failed to open {}: {e}", tmp.display()))?;
        f.write_all(json.as_bytes())
            .map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
        f.sync_all()
            .map_err(|e| format!("failed to fsync {}: {e}", tmp.display()))?;
    }

    fs::rename(&tmp, &dest).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!(
            "failed to rename {} -> {}: {e}",
            tmp.display(),
            dest.display()
        )
    })?;

    #[cfg(target_os = "linux")]
    {
        if let Ok(dir_fd) = fs::File::open(&liferaft_dir) {
            let _ = dir_fd.sync_all();
        }
        crate::sys::sync_filesystems();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_omitted_defaults_to_30_and_null_holds_indefinitely() {
        let omitted = BootConfig::parse_json(r#"{"defaultTarget":{"mode":"local"}}"#).unwrap();
        assert_eq!(omitted.auto_boot_timeout_secs, Some(30));

        let null_hold = BootConfig::parse_json(
            r#"{"defaultTarget":{"mode":"local"},"autoBootTimeoutSecs":null}"#,
        )
        .unwrap();
        assert_eq!(null_hold.auto_boot_timeout_secs, None);

        let immediate =
            BootConfig::parse_json(r#"{"defaultTarget":{"mode":"local"},"autoBootTimeoutSecs":0}"#)
                .unwrap();
        assert_eq!(immediate.auto_boot_timeout_secs, Some(0));
    }

    #[test]
    fn expands_mac_and_arch_in_boot_url() {
        let expanded = expand_boot_url(
            "http://10.0.0.10:7080/ipxe/script/${mac}/auto.ipxe?arch=${arch}&m=${mac}",
            "AA:BB:CC:DD:EE:FF",
            "x86_64",
        );
        assert_eq!(
            expanded,
            "http://10.0.0.10:7080/ipxe/script/aa:bb:cc:dd:ee:ff/auto.ipxe?arch=x86_64&m=aa:bb:cc:dd:ee:ff"
        );
    }

    #[test]
    fn validates_ipxe_and_fallback_rules() {
        let ok = BootConfig::parse_json(
            r#"{
              "defaultTarget": {
                "mode": "ipxe",
                "ipxeUrl": "http://10.0.0.10:7080/ipxe/script/${mac}/auto.ipxe",
                "fallbackToLocal": true,
                "source": { "partLabel": "LIFERAFT-BOOT" }
              },
              "nextBoot": {
                "mode": "local"
              },
              "autoBootTimeoutSecs": 30
            }"#,
        )
        .unwrap();
        assert_eq!(ok.default_target.mode, BootTargetMode::Ipxe);
        assert_eq!(ok.default_target.fallback_to_local, Some(true));
        assert!(ok.next_boot.is_some());

        // Reject missing ipxeUrl
        assert!(BootConfig::parse_json(r#"{"defaultTarget":{"mode":"ipxe"}}"#).is_err());
        // Reject nextBoot mode=none
        assert!(BootConfig::parse_json(
            r#"{"defaultTarget":{"mode":"none"},"nextBoot":{"mode":"none"}}"#
        )
        .is_err());
        // Reject unknown fields
        assert!(
            BootConfig::parse_json(r#"{"defaultTarget":{"mode":"local"},"extraField":123}"#)
                .is_err()
        );
        // Reject timeout > 3600
        assert!(BootConfig::parse_json(
            r#"{"defaultTarget":{"mode":"local"},"autoBootTimeoutSecs":9999}"#
        )
        .is_err());
    }

    #[test]
    fn atomic_esp_boot_config_roundtrip() {
        let dir =
            std::env::temp_dir().join(format!("liferaft-boot-config-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(read_boot_config_from_esp_root(&dir).unwrap(), None);

        let cfg = BootConfig {
            default_target: BootTargetEntry {
                mode: BootTargetMode::Ipxe,
                ipxe_url: Some("http://smee.local:7080/ipxe/script/${mac}/auto.ipxe".to_string()),
                fallback_to_local: Some(true),
                source: Some(BootTargetSource {
                    part_label: Some("LIFERAFT-BOOT".to_string()),
                    ..Default::default()
                }),
                expected_manifest_sha256: None,
            },
            next_boot: Some(BootTargetEntry {
                mode: BootTargetMode::Local,
                ..Default::default()
            }),
            auto_boot_timeout_secs: Some(30),
            max_artifact_bytes: Some(1024 * 1024 * 1024),
        };
        write_boot_config_to_esp_root(&dir, &cfg).unwrap();
        let loaded = read_boot_config_from_esp_root(&dir)
            .unwrap()
            .expect("boot-config.json should exist");
        assert_eq!(loaded, cfg);
        assert!(!dir.join("liferaft/boot-config.json.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unit_boot_config_validates_max_artifact_bytes_bounds() {
        let valid_json = r#"{"defaultTarget":{"mode":"none"},"maxArtifactBytes":1073741824}"#;
        let parsed = BootConfig::parse_json(valid_json).unwrap();
        assert_eq!(parsed.max_artifact_bytes, Some(1024 * 1024 * 1024));

        let too_small = r#"{"defaultTarget":{"mode":"none"},"maxArtifactBytes":1024}"#;
        assert!(BootConfig::parse_json(too_small).is_err());

        let too_large = r#"{"defaultTarget":{"mode":"none"},"maxArtifactBytes":4294967296}"#;
        assert!(BootConfig::parse_json(too_large).is_err());
    }
}
