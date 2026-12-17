use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Magic header emitted at offset 0 of `makedumpfile -F` flattened kdump streams.
pub const MAKEDUMPFILE_FLATTENED_MAGIC: &[u8; 16] = b"makedumpfile\0\0\0\0";

/// Maximum raw VMCOREINFO ELF note payload read from `/proc/vmcore`.
pub const MAX_VMCOREINFO_BYTES: usize = 64 * 1024;

/// Maximum bytes scanned from a single `PT_NOTE` segment in `/proc/vmcore`.
const MAX_PT_NOTE_SEGMENT_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum raw bytes read from a single `/sys/fs/pstore/*` entry.
pub const MAX_PSTORE_ENTRY_BYTES: usize = 64 * 1024;

/// Maximum cumulative raw bytes read across all `/sys/fs/pstore/*` entries.
pub const MAX_PSTORE_TOTAL_BYTES: usize = 512 * 1024;

/// Default grace delay before auto-reboot once crash upload succeeds.
pub const DEFAULT_CRASH_AUTO_REBOOT_DELAY_SECS: u64 = 30;

/// Maximum permitted auto-reboot grace delay (1 hour).
pub const MAX_CRASH_AUTO_REBOOT_DELAY_SECS: u64 = 3600;

/// Policy governing whether `liferaft` automatically reboots out of crash mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CrashAutoRebootPolicy {
    #[default]
    Never,
    OnSuccess,
}

impl CrashAutoRebootPolicy {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "never" | "0" | "false" | "off" => Some(Self::Never),
            "on-success" | "on_success" | "onsuccess" => Some(Self::OnSuccess),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::OnSuccess => "on-success",
        }
    }
}

/// Runtime crash-collector configuration assembled from ESP `/liferaft/` files
/// and kernel command-line fallbacks. Secrets are redacted in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct CrashCollectorConfig {
    pub url: Option<String>,
    pub token: Option<String>,
    pub ca_cert_pem: Option<String>,
    pub upload_tier2: bool,
    pub auto_reboot: CrashAutoRebootPolicy,
    pub auto_reboot_delay_secs: u64,
    pub max_hold_secs: u64,
    pub node_name: Option<String>,
}

impl Default for CrashCollectorConfig {
    fn default() -> Self {
        Self {
            url: None,
            token: None,
            ca_cert_pem: None,
            upload_tier2: true,
            auto_reboot: CrashAutoRebootPolicy::Never,
            auto_reboot_delay_secs: DEFAULT_CRASH_AUTO_REBOOT_DELAY_SECS,
            max_hold_secs: 0,
            node_name: None,
        }
    }
}

impl std::fmt::Debug for CrashCollectorConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CrashCollectorConfig")
            .field("url", &self.url)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("ca_cert_pem_present", &self.ca_cert_pem.is_some())
            .field("upload_tier2", &self.upload_tier2)
            .field("auto_reboot", &self.auto_reboot)
            .field("auto_reboot_delay_secs", &self.auto_reboot_delay_secs)
            .field("max_hold_secs", &self.max_hold_secs)
            .field("node_name", &self.node_name)
            .finish()
    }
}

impl CrashCollectorConfig {
    pub fn is_configured(&self) -> bool {
        self.url
            .as_deref()
            .map(|u| !u.trim().is_empty())
            .unwrap_or(false)
    }

    pub fn from_esp_and_cmdline(
        esp: &crate::esp::EspBootstrapConfig,
        params: &HashMap<String, String>,
    ) -> Self {
        let url = esp
            .crash_collector_url
            .clone()
            .or_else(|| params.get("liferaft.crash_collector_url").cloned())
            .map(|u| u.trim().trim_end_matches('/').to_string())
            .filter(|u| !u.is_empty());

        let token = esp
            .crash_collector_token
            .clone()
            .or_else(|| params.get("liferaft.crash_collector_token").cloned())
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());

        let ca_cert_pem = esp
            .crash_collector_ca_pem
            .clone()
            .filter(|s| !s.trim().is_empty());

        let upload_tier2 = esp.crash_upload_tier2.unwrap_or_else(|| {
            params
                .get("liferaft.crash_upload_tier2")
                .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
                .unwrap_or(true)
        });

        let auto_reboot = esp
            .crash_auto_reboot
            .or_else(|| {
                params
                    .get("liferaft.crash_auto_reboot")
                    .and_then(|v| CrashAutoRebootPolicy::parse(v))
            })
            .unwrap_or(CrashAutoRebootPolicy::Never);

        let auto_reboot_delay_secs = esp
            .crash_auto_reboot_delay_secs
            .or_else(|| {
                params
                    .get("liferaft.crash_auto_reboot_delay_secs")
                    .and_then(|v| v.parse::<u64>().ok())
            })
            .unwrap_or(DEFAULT_CRASH_AUTO_REBOOT_DELAY_SECS)
            .min(MAX_CRASH_AUTO_REBOOT_DELAY_SECS);

        let max_hold_secs = esp
            .crash_max_hold_secs
            .or_else(|| {
                params
                    .get("liferaft.crash_max_hold_secs")
                    .and_then(|v| v.parse::<u64>().ok())
            })
            .unwrap_or(0);

        let node_name = esp
            .node_name
            .clone()
            .or_else(|| params.get("liferaft.node_name").cloned())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        Self {
            url,
            token,
            ca_cert_pem,
            upload_tier2,
            auto_reboot,
            auto_reboot_delay_secs,
            max_hold_secs,
            node_name,
        }
    }
}

/// Single `/sys/fs/pstore/*` entry formatted for `liferaft-crash-analyzer` Tier 1 JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PstoreEntry {
    pub name: String,
    pub content_b64: String,
}

/// Tier 1 JSON payload accepted by `POST /v1/crashes` on `liferaft-crash-analyzer`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tier1CrashPayload {
    pub crash_context: serde_json::Value,
    pub vmcoreinfo: String,
    pub dmesg_crashed: String,
    pub dmesg_crash_kernel: String,
    pub pstore: Vec<PstoreEntry>,
    pub expect_tier2: bool,
}

/// Response returned by `POST /v1/crashes` on `liferaft-crash-analyzer` v0.1.1.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tier1CrashResponse {
    pub crash_id: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub fingerprint: Option<String>,
    #[serde(default)]
    pub panic_type: Option<String>,
    #[serde(default)]
    pub vmcore_upload_url: Option<String>,
    #[serde(default)]
    pub vmcore_commit_url: Option<String>,
    #[serde(default)]
    pub report_url: Option<String>,
    #[serde(default)]
    pub recommended_action: Option<String>,
    #[serde(default)]
    pub victorialogs_shipped: Option<bool>,
}

/// Check whether the given leading bytes match a `makedumpfile -F` flattened kdump stream.
pub fn is_makedumpfile_flattened_stream(prefix: &[u8]) -> bool {
    prefix.len() >= MAKEDUMPFILE_FLATTENED_MAGIC.len()
        && &prefix[..MAKEDUMPFILE_FLATTENED_MAGIC.len()] == MAKEDUMPFILE_FLATTENED_MAGIC
}

/// Resolve an absolute or collector-relative URL path against `base_url`.
pub fn resolve_collector_endpoint(base_url: &str, path_or_url: &str) -> String {
    let trimmed = path_or_url.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_string();
    }
    let base = base_url.trim().trim_end_matches('/');
    if trimmed.starts_with('/') {
        format!("{base}{trimmed}")
    } else {
        format!("{base}/{trimmed}")
    }
}

/// Determine a deterministic non-empty `crash_context.host` value.
pub fn resolve_crash_host(
    node_name: Option<&str>,
    crash_context: Option<&serde_json::Value>,
    kernel_hostname: Option<&str>,
    mac: Option<&str>,
) -> String {
    if let Some(n) = node_name.map(str::trim).filter(|s| !s.is_empty()) {
        return n.to_string();
    }
    if let Some(h) = crash_context
        .and_then(|v| v.get("host"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return h.to_string();
    }
    if let Some(h) = kernel_hostname
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "(none)" && !s.eq_ignore_ascii_case("localhost"))
    {
        return h.to_string();
    }
    if let Some(m) = mac.map(str::trim).filter(|s| !s.is_empty()) {
        return format!("mac-{}", m.replace(':', "-"));
    }
    "liferaft-unknown".to_string()
}

fn read_u16_endian(bytes: &[u8], little_endian: bool) -> u16 {
    let arr = [bytes[0], bytes[1]];
    if little_endian {
        u16::from_le_bytes(arr)
    } else {
        u16::from_be_bytes(arr)
    }
}

fn read_u32_endian(bytes: &[u8], little_endian: bool) -> u32 {
    let arr = [bytes[0], bytes[1], bytes[2], bytes[3]];
    if little_endian {
        u32::from_le_bytes(arr)
    } else {
        u32::from_be_bytes(arr)
    }
}

fn read_u64_endian(bytes: &[u8], little_endian: bool) -> u64 {
    let arr = [
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ];
    if little_endian {
        u64::from_le_bytes(arr)
    } else {
        u64::from_be_bytes(arr)
    }
}

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

/// Extract the raw `VMCOREINFO` ELF note payload from an ELF64 `/proc/vmcore` stream.
pub fn extract_vmcoreinfo_from_reader<R: Read + Seek>(
    reader: &mut R,
) -> Result<Option<String>, String> {
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|e| format!("seek ELF header failed: {e}"))?;
    let mut ehdr = [0u8; 64];
    reader
        .read_exact(&mut ehdr)
        .map_err(|e| format!("read ELF64 header failed: {e}"))?;

    if &ehdr[0..4] != b"\x7fELF" {
        return Err("invalid ELF magic".to_string());
    }
    if ehdr[4] != 2 {
        return Err(format!(
            "unsupported ELF class {} (expected ELF64)",
            ehdr[4]
        ));
    }
    let little_endian = match ehdr[5] {
        1 => true,
        2 => false,
        other => return Err(format!("unsupported ELF data encoding {other}")),
    };

    let e_phoff = read_u64_endian(&ehdr[32..40], little_endian);
    let e_phentsize = read_u16_endian(&ehdr[54..56], little_endian) as u64;
    let e_phnum = read_u16_endian(&ehdr[56..58], little_endian) as u64;

    if e_phoff == 0 || e_phentsize < 56 || e_phnum == 0 {
        return Ok(None);
    }

    let mut note_segments: Vec<(u64, u64)> = Vec::new();
    let capped_phnum = e_phnum.min(4096);
    for idx in 0..capped_phnum {
        let ph_off = e_phoff
            .checked_add(idx.checked_mul(e_phentsize).ok_or("phdr offset overflow")?)
            .ok_or("phdr offset overflow")?;
        reader
            .seek(SeekFrom::Start(ph_off))
            .map_err(|e| format!("seek phdr {idx} failed: {e}"))?;
        let mut phdr = [0u8; 56];
        reader
            .read_exact(&mut phdr)
            .map_err(|e| format!("read phdr {idx} failed: {e}"))?;

        let p_type = read_u32_endian(&phdr[0..4], little_endian);
        const PT_NOTE: u32 = 4;
        if p_type == PT_NOTE {
            let p_offset = read_u64_endian(&phdr[8..16], little_endian);
            let p_filesz = read_u64_endian(&phdr[32..40], little_endian);
            if p_filesz > 0 {
                note_segments.push((p_offset, p_filesz.min(MAX_PT_NOTE_SEGMENT_BYTES)));
            }
        }
    }

    for (seg_off, seg_len) in note_segments {
        reader
            .seek(SeekFrom::Start(seg_off))
            .map_err(|e| format!("seek PT_NOTE at {seg_off:#x} failed: {e}"))?;
        let mut buf = vec![0u8; seg_len as usize];
        reader
            .read_exact(&mut buf)
            .map_err(|e| format!("read PT_NOTE at {seg_off:#x} failed: {e}"))?;

        let mut cursor = 0usize;
        while cursor + 12 <= buf.len() {
            let namesz = read_u32_endian(&buf[cursor..cursor + 4], little_endian) as usize;
            let descsz = read_u32_endian(&buf[cursor + 4..cursor + 8], little_endian) as usize;
            // n_type is at cursor + 8..cursor + 12
            let name_start = cursor + 12;
            let name_end = match name_start.checked_add(namesz) {
                Some(v) if v <= buf.len() => v,
                _ => break,
            };
            let desc_start = match name_start.checked_add(align4(namesz)) {
                Some(v) if v <= buf.len() => v,
                _ => break,
            };
            let _desc_end = match desc_start.checked_add(descsz) {
                Some(v) if v <= buf.len() => v,
                _ => break,
            };

            let raw_name = &buf[name_start..name_end];
            let trimmed_name = raw_name.strip_suffix(&[0]).unwrap_or(raw_name);
            if trimmed_name == b"VMCOREINFO" {
                let capped_end = desc_start + descsz.min(MAX_VMCOREINFO_BYTES);
                let text = String::from_utf8_lossy(&buf[desc_start..capped_end])
                    .trim_end_matches('\0')
                    .to_string();
                return Ok(Some(text));
            }

            let Some(next) = desc_start.checked_add(align4(descsz)) else {
                break;
            };
            if next <= cursor {
                break;
            }
            cursor = next;
        }
    }

    Ok(None)
}

/// Extract the raw `VMCOREINFO` ELF note payload from an ELF64 `/proc/vmcore` file.
pub fn extract_vmcoreinfo_from_path(path: &Path) -> Result<Option<String>, String> {
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    extract_vmcoreinfo_from_reader(&mut file)
}

/// Read bounded `/sys/fs/pstore/*` entries sorted by filename for Tier 1 upload.
pub fn read_pstore_entries(dir: &Path) -> Vec<PstoreEntry> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter_map(|e| {
            let ft = e.file_type().ok()?;
            if !ft.is_file() {
                return None;
            }
            e.file_name().into_string().ok()
        })
        .collect();
    names.sort();

    let mut out = Vec::new();
    let mut total_bytes = 0usize;
    for name in names {
        if total_bytes >= MAX_PSTORE_TOTAL_BYTES {
            break;
        }
        let path = dir.join(&name);
        let Ok(f) = std::fs::File::open(&path) else {
            continue;
        };
        let remaining = MAX_PSTORE_TOTAL_BYTES - total_bytes;
        let cap = MAX_PSTORE_ENTRY_BYTES.min(remaining);
        let mut buf = Vec::new();
        if f.take(cap as u64).read_to_end(&mut buf).is_err() || buf.is_empty() {
            continue;
        }
        total_bytes += buf.len();
        let content_b64 = base64::engine::general_purpose::STANDARD.encode(&buf);
        out.push(PstoreEntry { name, content_b64 });
    }
    out
}

/// Unlink previously harvested `/sys/fs/pstore/*` files ONLY after a confirmed
/// 2xx Tier 1 upload so UEFI NVRAM does not fill up across repeated crashes.
pub fn drain_harvested_pstore_entries(dir: &Path, harvested_names: &[String]) -> Vec<String> {
    let mut removed = Vec::new();
    for name in harvested_names {
        if name.is_empty()
            || name.contains('/')
            || name.contains('\\')
            || name == "."
            || name == ".."
        {
            continue;
        }
        let path = dir.join(name);
        if std::fs::remove_file(&path).is_ok() {
            removed.push(name.clone());
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn build_synthetic_elf64_vmcore(notes: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut note_bytes = Vec::new();
        for (name, desc) in notes {
            note_bytes.extend_from_slice(&(name.len() as u32).to_le_bytes());
            note_bytes.extend_from_slice(&(desc.len() as u32).to_le_bytes());
            note_bytes.extend_from_slice(&0u32.to_le_bytes());
            note_bytes.extend_from_slice(name);
            while note_bytes.len() % 4 != 0 {
                note_bytes.push(0);
            }
            note_bytes.extend_from_slice(desc);
            while note_bytes.len() % 4 != 0 {
                note_bytes.push(0);
            }
        }

        let ehdr_len = 64usize;
        let phdr_len = 56usize;
        let note_offset = (ehdr_len + phdr_len) as u64;

        let mut ehdr = [0u8; 64];
        ehdr[0..4].copy_from_slice(b"\x7fELF");
        ehdr[4] = 2; // ELF64
        ehdr[5] = 1; // Little-endian
        ehdr[6] = 1; // EV_CURRENT
        ehdr[32..40].copy_from_slice(&(ehdr_len as u64).to_le_bytes()); // e_phoff
        ehdr[54..56].copy_from_slice(&(phdr_len as u16).to_le_bytes()); // e_phentsize
        ehdr[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum

        let mut phdr = [0u8; 56];
        phdr[0..4].copy_from_slice(&4u32.to_le_bytes()); // PT_NOTE
        phdr[8..16].copy_from_slice(&note_offset.to_le_bytes()); // p_offset
        phdr[32..40].copy_from_slice(&(note_bytes.len() as u64).to_le_bytes()); // p_filesz

        let mut out = Vec::with_capacity(ehdr_len + phdr_len + note_bytes.len());
        out.extend_from_slice(&ehdr);
        out.extend_from_slice(&phdr);
        out.extend_from_slice(&note_bytes);
        out
    }

    #[test]
    fn extracts_vmcoreinfo_note_from_elf64_pt_note() {
        let vmcoreinfo_body =
            b"OSRELEASE=6.18.65-talos\nPAGESIZE=4096\nSYMBOL(_stext)=ffffffff81000000\n\0";
        let elf = build_synthetic_elf64_vmcore(&[
            (b"CORE\0", &[0xde, 0xad, 0xbe, 0xef]),
            (b"VMCOREINFO\0", vmcoreinfo_body),
        ]);
        let mut cursor = Cursor::new(elf);
        let parsed = extract_vmcoreinfo_from_reader(&mut cursor)
            .expect("parse should succeed")
            .expect("VMCOREINFO note should be found");
        assert!(parsed.contains("OSRELEASE=6.18.65-talos"));
        assert!(parsed.contains("PAGESIZE=4096"));
        assert!(!parsed.ends_with('\0'));
    }

    #[test]
    fn rejects_non_elf_vmcore_and_handles_missing_vmcoreinfo_note() {
        let mut bad = Cursor::new(
            b"not-an-elf-file-at-all-padded-to-64-bytes-012345678901234567890123456789".to_vec(),
        );
        assert!(extract_vmcoreinfo_from_reader(&mut bad).is_err());

        let elf_no_info = build_synthetic_elf64_vmcore(&[(b"CORE\0", &[1, 2, 3, 4])]);
        let mut cur = Cursor::new(elf_no_info);
        assert_eq!(extract_vmcoreinfo_from_reader(&mut cur).unwrap(), None);
    }

    #[test]
    fn reads_and_drains_pstore_entries_safely() {
        let dir = std::env::temp_dir().join(format!("liferaft-pstore-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("dmesg-efi-1"), b"Kernel panic - not syncing").unwrap();
        std::fs::write(dir.join("dmesg-efi-2"), b"BUG: unable to handle").unwrap();
        std::fs::write(dir.join("empty"), b"").unwrap();

        let entries = read_pstore_entries(&dir);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "dmesg-efi-1");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&entries[0].content_b64)
                .unwrap(),
            b"Kernel panic - not syncing"
        );

        let removed = drain_harvested_pstore_entries(
            &dir,
            &[
                "dmesg-efi-1".to_string(),
                "../escape".to_string(),
                "missing".to_string(),
            ],
        );
        assert_eq!(removed, vec!["dmesg-efi-1".to_string()]);
        assert!(!dir.join("dmesg-efi-1").exists());
        assert!(dir.join("dmesg-efi-2").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_endpoints_hosts_and_auto_reboot_policy() {
        assert_eq!(
            resolve_collector_endpoint("https://crash.gocy.org/", "/v1/crashes/42/vmcore"),
            "https://crash.gocy.org/v1/crashes/42/vmcore"
        );
        assert_eq!(
            resolve_collector_endpoint("https://crash.gocy.org", "https://alt.gocy.org/upload"),
            "https://alt.gocy.org/upload"
        );
        assert_eq!(
            resolve_crash_host(
                Some("thinkpad-t490s"),
                None,
                Some("localhost"),
                Some("aa:bb:cc:dd:ee:ff")
            ),
            "thinkpad-t490s"
        );
        let ctx = serde_json::json!({"host": "spark-f65e"});
        assert_eq!(
            resolve_crash_host(None, Some(&ctx), Some("(none)"), Some("aa:bb:cc:dd:ee:ff")),
            "spark-f65e"
        );
        assert_eq!(
            resolve_crash_host(None, None, Some("(none)"), Some("aa:bb:cc:dd:ee:ff")),
            "mac-aa-bb-cc-dd-ee-ff"
        );
        assert_eq!(
            CrashAutoRebootPolicy::parse("on-success"),
            Some(CrashAutoRebootPolicy::OnSuccess)
        );
        assert_eq!(
            CrashAutoRebootPolicy::parse("never"),
            Some(CrashAutoRebootPolicy::Never)
        );
        assert_eq!(CrashAutoRebootPolicy::parse("invalid"), None);
        assert!(is_makedumpfile_flattened_stream(
            b"makedumpfile\0\0\0\0extra"
        ));
        assert!(!is_makedumpfile_flattened_stream(
            b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00"
        ));
    }

    #[test]
    fn debug_redacts_crash_collector_token() {
        let cfg = CrashCollectorConfig {
            url: Some("https://crash.gocy.org".to_string()),
            token: Some("super-secret-ingest-token".to_string()),
            ..CrashCollectorConfig::default()
        };
        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("super-secret-ingest-token"));
        assert!(rendered.contains("<redacted>"));
    }
}
