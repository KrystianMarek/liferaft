use crate::boot::{BootRuntimeConfig, BootStatus, CountdownControl};
use crate::crash::{extract_vmcore_dmesg, CrashUploadController, CrashUploadStatus};
use liferaft_core::boot_config::{
    BootConfig, BootTargetEntry, BootTargetMode, DEFAULT_AUTO_BOOT_TIMEOUT_SECS,
};
use liferaft_core::crash::extract_vmcoreinfo_from_path;
use liferaft_core::esp::{write_esp_boot_config, BootMediaStatus, EspBootstrapConfig};
use liferaft_core::preflight::{
    LiveNetworkSummary, PreflightConfig, PreflightReport, PreflightSummary,
};
use liferaft_core::storage::StoragePolicy;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};

/// Acquire a mutex without panicking PID 1 if another thread panicked while
/// holding it. Logs a warning and recovers the inner state.
pub(crate) fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| {
        eprintln!("[LIFERAFT] WARN recovering poisoned mutex in PID 1 agent");
        poisoned.into_inner()
    })
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct CrashReport {
    pub(crate) vmcore_present: bool,
    pub(crate) vmcore_bytes: u64,
    pub(crate) vmcore_elf_valid: bool,
    pub(crate) pstore_files: Vec<String>,
    pub(crate) crash_context: Option<serde_json::Value>,
    pub(crate) cmdline: String,
    pub(crate) dmesg_tail: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) vmcoreinfo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) vmcore_dmesg: Option<String>,
}

impl CrashReport {
    /// Return a lightweight copy for `GET /v1/status` without the multi-kilobyte
    /// `vmcore_dmesg` and `vmcoreinfo` fields (which remain available in full on
    /// `GET /v1/diagnostics/crash` and `GET /v1/crash`).
    pub(crate) fn without_large_payloads(&self) -> Self {
        let mut slim = self.clone();
        slim.vmcoreinfo = None;
        slim.vmcore_dmesg = None;
        slim
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NetworkStatus {
    pub(crate) iface: Option<String>,
    pub(crate) mac: Option<String>,
    pub(crate) ipv4: Option<String>,
    pub(crate) mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) wifi_ssid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) wifi_detail: Option<String>,
}

impl NetworkStatus {
    pub(crate) fn to_live_summary(&self) -> LiveNetworkSummary {
        LiveNetworkSummary {
            iface: self.iface.clone(),
            mac: self.mac.clone(),
            ipv4: self.ipv4.clone(),
            mode: self.mode.clone(),
            wifi_ssid: self.wifi_ssid.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedWifi {
    pub(crate) conf_path: String,
    pub(crate) ssid_label: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct AgentStatus {
    pub(crate) name: &'static str,
    pub(crate) version: &'static str,
    pub(crate) arch: &'static str,
    pub(crate) profile: String,
    pub(crate) boot_mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) booted_disk: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) booted_esp: Option<String>,
    pub(crate) boot_media: BootMediaStatus,
    pub(crate) api_mode: String,
    pub(crate) ssh_mode: String,
    pub(crate) network: NetworkStatus,
    pub(crate) ipxe_url: Option<String>,
    pub(crate) state: String,
    pub(crate) boot: BootStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) crash_report: Option<CrashReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) crash_upload: Option<CrashUploadStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) preflight: Option<PreflightSummary>,
}

pub(crate) struct BootController {
    pub(crate) config: Mutex<BootConfig>,
    pub(crate) persisted: AtomicBool,
    pub(crate) countdown: CountdownControl,
}

impl BootController {
    pub(crate) fn new(cfg: BootConfig, persisted: bool) -> Self {
        Self {
            config: Mutex::new(cfg),
            persisted: AtomicBool::new(persisted),
            countdown: CountdownControl::new(),
        }
    }
}

/// Shared runtime handles passed across the HTTP server, route handlers, and
/// startup boot orchestrator.
#[derive(Clone)]
pub(crate) struct AgentContext {
    pub(crate) status: Arc<Mutex<AgentStatus>>,
    pub(crate) boot_media: BootMediaStatus,
    pub(crate) storage_policy: StoragePolicy,
    pub(crate) storage_lock: Arc<Mutex<()>>,
    pub(crate) boot_cfg: BootRuntimeConfig,
    pub(crate) boot_ctrl: Arc<BootController>,
    pub(crate) boot_in_flight: Arc<AtomicBool>,
    pub(crate) preflight_cfg: PreflightConfig,
    pub(crate) preflight_report: Arc<Mutex<Option<PreflightReport>>>,
    pub(crate) crash_ctrl: Arc<CrashUploadController>,
}

impl AgentContext {
    /// Resolve the effective [`BootRuntimeConfig`], reflecting any live
    /// `maxArtifactBytes` override applied via `PUT /v1/boot/config`.
    pub(crate) fn effective_boot_cfg(&self) -> BootRuntimeConfig {
        let mut cfg = self.boot_cfg.clone();
        if let Some(limit) = lock_or_recover(&self.boot_ctrl.config).max_artifact_bytes {
            if let Ok(validated) =
                liferaft_core::boot_target::validate_max_boot_artifact_bytes(limit)
            {
                cfg.max_artifact_bytes = validated;
            }
        }
        cfg
    }
}

pub(crate) fn synthesize_initial_boot_config(
    esp_cfg: &EspBootstrapConfig,
    ipxe_url: Option<&str>,
    wait_only: bool,
    boot_cfg: &BootRuntimeConfig,
) -> (BootConfig, bool) {
    if let Some(ref persisted) = esp_cfg.boot_config {
        return (persisted.clone(), true);
    }
    if wait_only {
        return (BootConfig::default(), false);
    }
    if let Some(url) = ipxe_url {
        let cfg = BootConfig {
            default_target: BootTargetEntry {
                mode: BootTargetMode::Ipxe,
                ipxe_url: Some(url.to_string()),
                fallback_to_local: Some(boot_cfg.local_boot_fallback),
                source: if boot_cfg.local_boot_fallback {
                    boot_cfg.default_local_source.clone()
                } else {
                    None
                },
                expected_manifest_sha256: if boot_cfg.local_boot_fallback {
                    boot_cfg.default_local_manifest_sha256.clone()
                } else {
                    None
                },
            },
            next_boot: None,
            auto_boot_timeout_secs: Some(0),
            max_artifact_bytes: None,
        };
        return (cfg, false);
    }
    if boot_cfg.local_boot_fallback {
        let cfg = BootConfig {
            default_target: BootTargetEntry {
                mode: BootTargetMode::Local,
                source: boot_cfg.default_local_source.clone(),
                ipxe_url: None,
                fallback_to_local: None,
                expected_manifest_sha256: boot_cfg.default_local_manifest_sha256.clone(),
            },
            next_boot: None,
            auto_boot_timeout_secs: Some(0),
            max_artifact_bytes: None,
        };
        return (cfg, false);
    }
    (
        BootConfig {
            default_target: BootTargetEntry::default(),
            next_boot: None,
            auto_boot_timeout_secs: Some(DEFAULT_AUTO_BOOT_TIMEOUT_SECS),
            max_artifact_bytes: None,
        },
        false,
    )
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PowerResetRequest {
    #[serde(default)]
    pub(crate) action: Option<String>,
}

pub(crate) fn parse_power_reset_action(body: &str) -> Result<&'static str, String> {
    if body.trim().is_empty() {
        return Ok("reboot");
    }
    let req: PowerResetRequest = serde_json::from_str(body)
        .map_err(|e| format!("invalid POST /v1/power/reset JSON: {e}"))?;
    match req.action.as_deref().unwrap_or("reboot") {
        "reboot" => Ok("reboot"),
        "poweroff" => Ok("poweroff"),
        other => Err(format!(
            "unsupported power reset action '{other}' (expected 'reboot' or 'poweroff')"
        )),
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn trigger_power_reset(action: &str) {
    let cmd = if action == "poweroff" {
        liferaft_core::sys::RebootCommand::PowerOff
    } else {
        liferaft_core::sys::RebootCommand::Restart
    };
    if let Err(err) = liferaft_core::sys::sync_and_reboot(cmd) {
        eprintln!("[LIFERAFT] WARN reboot({action}) syscall failed: {err}");
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn trigger_power_reset(action: &str) {
    println!("[LIFERAFT] POWER_RESET_SIMULATED action={action}");
}

pub(crate) fn persist_boot_config_live(
    boot_media: &BootMediaStatus,
    cfg: &BootConfig,
) -> Result<(), (&'static str, &'static str, String)> {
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
                "refusing to write boot-config.json onto USB bootstrap disk {}",
                esp.disk_path.display()
            ),
        ));
    }
    write_esp_boot_config(&esp.part_path, Path::new("/run/liferaft-esp-rw"), cfg).map_err(|e| {
        (
            "HTTP/1.1 500 Internal Server Error",
            "internal_error",
            format!("failed to persist /liferaft/boot-config.json to ESP: {e}"),
        )
    })
}

pub(crate) fn build_storage_policy(
    boot_media: &BootMediaStatus,
    esp_cfg: &EspBootstrapConfig,
    params: &HashMap<String, String>,
) -> StoragePolicy {
    let mut policy = StoragePolicy::default();
    if let Some(esp) = boot_media.proven_esp() {
        if esp.is_usb_bootstrap {
            policy
                .protected_disks
                .insert(esp.disk_path.to_string_lossy().into_owned());
        }
    }
    for vg in &esp_cfg.protected_vgs {
        policy.protected_vgs.insert(vg.clone());
    }
    for lbl in &esp_cfg.protected_part_labels {
        policy.protected_part_labels.insert(lbl.clone());
    }
    if let Some(csv) = params.get("liferaft.protected_vgs") {
        for item in csv.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            policy.protected_vgs.insert(item.to_string());
        }
    }
    if let Some(csv) = params.get("liferaft.protected_part_labels") {
        for item in csv.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            policy.protected_part_labels.insert(item.to_string());
        }
    }
    policy
}

pub(crate) fn collect_crash_report() -> CrashReport {
    let vmcore_path = Path::new("/proc/vmcore");
    let vmcore_present = vmcore_path.exists();
    let vmcore_bytes = std::fs::metadata(vmcore_path).map(|m| m.len()).unwrap_or(0);
    let vmcore_elf_valid = if vmcore_present {
        std::fs::File::open(vmcore_path)
            .and_then(|mut f| {
                let mut magic = [0u8; 4];
                f.read_exact(&mut magic)?;
                Ok(magic == [0x7f, b'E', b'L', b'F'])
            })
            .unwrap_or(false)
    } else {
        false
    };

    let mut pstore_files = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/sys/fs/pstore") {
        for entry in entries.flatten() {
            if let Ok(name) = entry.file_name().into_string() {
                pstore_files.push(name);
            }
        }
        pstore_files.sort();
    }

    let crash_context = std::fs::read_to_string("/etc/liferaft/crash-context.json")
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());

    let cmdline = std::fs::read_to_string("/proc/cmdline")
        .unwrap_or_default()
        .trim()
        .to_string();

    let dmesg_tail = Command::new("/bin/busybox")
        .arg("dmesg")
        .output()
        .ok()
        .map(|o| {
            let text = String::from_utf8_lossy(&o.stdout);
            let lines: Vec<String> = text.lines().map(ToString::to_string).collect();
            let start = lines.len().saturating_sub(30);
            lines[start..].to_vec()
        })
        .unwrap_or_default();

    let vmcoreinfo = if vmcore_elf_valid {
        match extract_vmcoreinfo_from_path(vmcore_path) {
            Ok(val) => val,
            Err(err) => {
                eprintln!("[LIFERAFT] WARN failed to parse VMCOREINFO from /proc/vmcore: {err}");
                None
            }
        }
    } else {
        None
    };

    let vmcore_dmesg = if vmcore_elf_valid {
        match extract_vmcore_dmesg(vmcore_path) {
            Ok(text) if !text.is_empty() => Some(text),
            Ok(_) => None,
            Err(err) => {
                eprintln!("[LIFERAFT] WARN failed to extract vmcore dmesg: {err}");
                None
            }
        }
    } else {
        None
    };

    CrashReport {
        vmcore_present,
        vmcore_bytes,
        vmcore_elf_valid,
        pstore_files,
        crash_context,
        cmdline,
        dmesg_tail,
        vmcoreinfo,
        vmcore_dmesg,
    }
}
