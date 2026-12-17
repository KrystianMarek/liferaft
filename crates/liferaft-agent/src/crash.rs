use crate::state::{lock_or_recover, trigger_power_reset, AgentContext, CrashReport};
use crate::tls::ring_crypto_provider;
use liferaft_core::crash::{
    drain_harvested_pstore_entries, extract_vmcoreinfo_from_path, is_makedumpfile_flattened_stream,
    read_pstore_entries, resolve_collector_endpoint, resolve_crash_host, CrashAutoRebootPolicy,
    CrashCollectorConfig, Tier1CrashPayload, Tier1CrashResponse, MAKEDUMPFILE_FLATTENED_MAGIC,
};
use rustls::RootCertStore;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::CertificateDer;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Maximum bytes kept from `makedumpfile --dump-dmesg` (keeps the tail where panic traces live).
pub(crate) const MAX_VMCORE_DMESG_BYTES: usize = 2 * 1024 * 1024;

/// Maximum bytes kept from the crash kernel's own `dmesg`.
pub(crate) const MAX_CRASH_KERNEL_DMESG_BYTES: usize = 512 * 1024;

const TIER1_CONNECT_TIMEOUT_SECS: u64 = 15;
const TIER1_READ_TIMEOUT_SECS: u64 = 60;
const TIER1_WRITE_TIMEOUT_SECS: u64 = 30;
const TIER2_TIMEOUT_SECS: u64 = 600;
const NETWORK_WAIT_MAX_SECS: u64 = 60;

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CrashUploadStatus {
    pub(crate) state: String,
    pub(crate) collector_configured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) crash_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) panic_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) recommended_action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) report_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) victorialogs_shipped: Option<bool>,
    pub(crate) tier1_sent: bool,
    pub(crate) tier2_enabled: bool,
    pub(crate) tier2_bytes_sent: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tier2_sha256: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) pstore_drained: Vec<String>,
    pub(crate) auto_reboot_policy: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) auto_reboot_scheduled_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) auto_reboot_blocked_reason: Option<String>,
    pub(crate) attempts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_error: Option<String>,
    pub(crate) updated_at_unix: u64,
}

impl CrashUploadStatus {
    pub(crate) fn initial(cfg: &CrashCollectorConfig) -> Self {
        let configured = cfg.is_configured();
        Self {
            state: if configured { "idle" } else { "disabled" }.to_string(),
            collector_configured: configured,
            crash_id: None,
            fingerprint: None,
            panic_type: None,
            recommended_action: None,
            report_url: None,
            victorialogs_shipped: None,
            tier1_sent: false,
            tier2_enabled: cfg.upload_tier2,
            tier2_bytes_sent: 0,
            tier2_sha256: None,
            pstore_drained: Vec::new(),
            auto_reboot_policy: cfg.auto_reboot.as_str().to_string(),
            auto_reboot_scheduled_secs: None,
            auto_reboot_blocked_reason: None,
            attempts: 0,
            last_error: None,
            updated_at_unix: now_unix(),
        }
    }
}

pub(crate) struct CrashUploadController {
    pub(crate) config: CrashCollectorConfig,
    pub(crate) in_flight: AtomicBool,
    pub(crate) bytes_sent: Arc<AtomicU64>,
    pub(crate) auto_reboot_cancelled: AtomicBool,
    pub(crate) status: Mutex<CrashUploadStatus>,
}

impl CrashUploadController {
    pub(crate) fn new(config: CrashCollectorConfig) -> Self {
        let initial = CrashUploadStatus::initial(&config);
        Self {
            config,
            in_flight: AtomicBool::new(false),
            bytes_sent: Arc::new(AtomicU64::new(0)),
            auto_reboot_cancelled: AtomicBool::new(false),
            status: Mutex::new(initial),
        }
    }

    pub(crate) fn snapshot(&self) -> CrashUploadStatus {
        let mut s = lock_or_recover(&self.status).clone();
        let live_bytes = self.bytes_sent.load(Ordering::Relaxed);
        if live_bytes > s.tier2_bytes_sent {
            s.tier2_bytes_sent = live_bytes;
        }
        s
    }

    pub(crate) fn cancel_auto_reboot(&self) -> bool {
        let was_cancelled = self.auto_reboot_cancelled.swap(true, Ordering::SeqCst);
        let mut s = lock_or_recover(&self.status);
        let had_schedule = s.auto_reboot_scheduled_secs.take().is_some();
        if s.auto_reboot_policy == CrashAutoRebootPolicy::OnSuccess.as_str()
            && s.auto_reboot_blocked_reason.is_none()
        {
            s.auto_reboot_blocked_reason = Some("held by operator (/v1/boot/hold)".to_string());
            s.updated_at_unix = now_unix();
        }
        !was_cancelled && had_schedule
    }

    fn update_status(
        &self,
        agent_status: &Arc<Mutex<crate::state::AgentStatus>>,
        f: impl FnOnce(&mut CrashUploadStatus),
    ) {
        let snapshot = {
            let mut s = lock_or_recover(&self.status);
            f(&mut s);
            s.updated_at_unix = now_unix();
            let live_bytes = self.bytes_sent.load(Ordering::Relaxed);
            if live_bytes > s.tier2_bytes_sent {
                s.tier2_bytes_sent = live_bytes;
            }
            s.clone()
        };
        let mut st = lock_or_recover(agent_status);
        st.crash_upload = Some(snapshot);
    }
}

/// Locate the bundled `makedumpfile` binary in initramfs or standard Linux paths.
pub(crate) fn find_makedumpfile_bin() -> Option<PathBuf> {
    for candidate in [
        "/sbin/makedumpfile",
        "/usr/sbin/makedumpfile",
        "/usr/bin/makedumpfile",
        "/bin/makedumpfile",
    ] {
        let p = Path::new(candidate);
        if p.exists() {
            return Some(p.to_path_buf());
        }
    }
    None
}

/// Truncate UTF-8 text to at most `max_bytes`, keeping the tail (where kernel
/// panic traces appear) on a valid UTF-8 boundary.
pub(crate) fn keep_tail_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_string()
}

/// Extract crashed-kernel `dmesg` via `makedumpfile --dump-dmesg /proc/vmcore <tmp>`,
/// keeping at most `MAX_VMCORE_DMESG_BYTES` (tail) and unlinking the temp file immediately.
pub(crate) fn extract_vmcore_dmesg(vmcore_path: &Path) -> Result<String, String> {
    let bin = find_makedumpfile_bin()
        .ok_or_else(|| "makedumpfile binary not found in initramfs".to_string())?;
    if !vmcore_path.exists() {
        return Err(format!("{} does not exist", vmcore_path.display()));
    }

    let tmp_path = PathBuf::from(format!(
        "/tmp/liferaft-vmcore-dmesg-{}.txt",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp_path);

    let output = Command::new(&bin)
        .arg("--dump-dmesg")
        .arg(vmcore_path)
        .arg(&tmp_path)
        .output()
        .map_err(|e| format!("failed to spawn {} --dump-dmesg: {e}", bin.display()))?;

    let read_res = std::fs::read(&tmp_path);
    let _ = std::fs::remove_file(&tmp_path);

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!(
            "makedumpfile --dump-dmesg exited with {}: {}",
            output.status,
            if stderr.is_empty() {
                "no stderr"
            } else {
                &stderr
            }
        ));
    }

    let bytes = read_res.map_err(|e| format!("failed to read dumped vmcore dmesg: {e}"))?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(keep_tail_utf8(&text, MAX_VMCORE_DMESG_BYTES))
}

/// Collect the full crash-kernel dmesg buffer (bounded to `MAX_CRASH_KERNEL_DMESG_BYTES`).
pub(crate) fn collect_crash_kernel_dmesg() -> String {
    Command::new("/bin/busybox")
        .arg("dmesg")
        .output()
        .ok()
        .map(|o| {
            let text = String::from_utf8_lossy(&o.stdout);
            keep_tail_utf8(&text, MAX_CRASH_KERNEL_DMESG_BYTES)
        })
        .unwrap_or_default()
}

/// Build a `ureq::Agent` configured with `webpki-roots` (for public CAs such as
/// Let's Encrypt on `https://liferaft-crash-analyzer.gocy.org`) plus optional
/// custom CA certificates from `LIFERAFT_CRASH_COLLECTOR_CA_CERT`.
pub(crate) fn build_collector_http_agent(
    ca_cert_pem: Option<&str>,
    connect_timeout: Duration,
    read_timeout: Duration,
    write_timeout: Duration,
) -> Result<ureq::Agent, String> {
    let mut root_store = RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    if let Some(pem) = ca_cert_pem.map(str::trim).filter(|s| !s.is_empty()) {
        let mut added = 0usize;
        for cert in CertificateDer::pem_slice_iter(pem.as_bytes()) {
            let der = cert.map_err(|e| format!("invalid crash-collector CA PEM: {e}"))?;
            root_store
                .add(der)
                .map_err(|e| format!("failed to trust crash-collector CA cert: {e}"))?;
            added += 1;
        }
        if added == 0 {
            return Err("crash-collector CA PEM contained no valid certificates".to_string());
        }
    }

    let tls_cfg = rustls::ClientConfig::builder_with_provider(ring_crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("failed to configure TLS protocol versions: {e}"))?
        .with_root_certificates(root_store)
        .with_no_client_auth();

    Ok(ureq::AgentBuilder::new()
        .tls_config(Arc::new(tls_cfg))
        .timeout_connect(connect_timeout)
        .timeout_read(read_timeout)
        .timeout_write(write_timeout)
        .build())
}

/// Zero-disk streaming `Read` wrapper that computes SHA-256, updates a live
/// atomic byte counter, and captures the leading 16 bytes for magic verification.
pub(crate) struct Sha256CountingReader<R: Read> {
    inner: R,
    hasher: Sha256,
    counter: Arc<AtomicU64>,
    total: u64,
    prefix: Vec<u8>,
}

impl<R: Read> Sha256CountingReader<R> {
    pub(crate) fn new(inner: R, counter: Arc<AtomicU64>) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            counter,
            total: 0,
            prefix: Vec::with_capacity(MAKEDUMPFILE_FLATTENED_MAGIC.len()),
        }
    }

    pub(crate) fn finish(self) -> (u64, String, Vec<u8>) {
        let digest = self.hasher.finalize();
        let mut hex = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{b:02x}");
        }
        (self.total, hex, self.prefix)
    }
}

impl<R: Read> Read for Sha256CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            let chunk = &buf[..n];
            self.hasher.update(chunk);
            self.total = self.total.saturating_add(n as u64);
            self.counter.store(self.total, Ordering::Relaxed);
            if self.prefix.len() < MAKEDUMPFILE_FLATTENED_MAGIC.len() {
                let need = MAKEDUMPFILE_FLATTENED_MAGIC.len() - self.prefix.len();
                let take = need.min(n);
                self.prefix.extend_from_slice(&chunk[..take]);
            }
        }
        Ok(n)
    }
}

/// Evaluate whether auto-reboot should proceed, block, or remain disabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AutoRebootDecision {
    Disabled,
    Blocked(String),
    ScheduleAfter(u64),
    FallbackAfterMaxHold(u64),
}

pub(crate) fn decide_auto_reboot(
    cfg: &CrashCollectorConfig,
    upload_succeeded: bool,
    recommended_action: Option<&str>,
    operator_held: bool,
) -> AutoRebootDecision {
    if cfg.auto_reboot != CrashAutoRebootPolicy::OnSuccess {
        return AutoRebootDecision::Disabled;
    }
    if operator_held {
        return AutoRebootDecision::Blocked("held by operator (/v1/boot/hold)".to_string());
    }
    if recommended_action
        .map(|a| a.trim().eq_ignore_ascii_case("hold"))
        .unwrap_or(false)
    {
        return AutoRebootDecision::Blocked("collector recommended hold".to_string());
    }
    if upload_succeeded {
        return AutoRebootDecision::ScheduleAfter(cfg.auto_reboot_delay_secs);
    }
    if cfg.max_hold_secs > 0 {
        return AutoRebootDecision::FallbackAfterMaxHold(cfg.max_hold_secs);
    }
    AutoRebootDecision::Disabled
}

fn build_enriched_crash_context(
    cfg: &CrashCollectorConfig,
    boot_mode: &str,
    mac: Option<&str>,
    report: Option<&CrashReport>,
) -> serde_json::Value {
    let mut map = match report.and_then(|r| r.crash_context.as_ref()) {
        Some(serde_json::Value::Object(obj)) => obj.clone(),
        _ => serde_json::Map::new(),
    };

    let kernel_hostname = std::fs::read_to_string("/proc/sys/kernel/hostname").ok();
    let host = resolve_crash_host(
        cfg.node_name.as_deref(),
        report.and_then(|r| r.crash_context.as_ref()),
        kernel_hostname.as_deref(),
        mac,
    );
    map.insert("host".to_string(), serde_json::Value::String(host));
    if let Some(m) = mac {
        map.entry("mac".to_string())
            .or_insert_with(|| serde_json::Value::String(m.to_string()));
    }
    map.entry("arch".to_string())
        .or_insert_with(|| serde_json::Value::String(std::env::consts::ARCH.to_string()));
    map.insert(
        "boot_mode".to_string(),
        serde_json::Value::String(boot_mode.to_string()),
    );
    map.insert(
        "liferaft_version".to_string(),
        serde_json::Value::String(env!("CARGO_PKG_VERSION").to_string()),
    );
    map.insert(
        "soft_bmc_version".to_string(),
        serde_json::Value::String(env!("CARGO_PKG_VERSION").to_string()),
    );
    if let Some(r) = report {
        map.insert(
            "vmcore_bytes".to_string(),
            serde_json::Value::from(r.vmcore_bytes),
        );
        map.insert(
            "vmcore_elf_valid".to_string(),
            serde_json::Value::from(r.vmcore_elf_valid),
        );
    }

    serde_json::Value::Object(map)
}

fn post_tier1_payload(
    agent: &ureq::Agent,
    base_url: &str,
    token: Option<&str>,
    payload: &Tier1CrashPayload,
) -> Result<Tier1CrashResponse, String> {
    let url = resolve_collector_endpoint(base_url, "/v1/crashes");
    let mut req = agent.post(&url).set("Content-Type", "application/json");
    if let Some(tok) = token {
        req = req.set("Authorization", &format!("Bearer {tok}"));
    }
    let body = serde_json::to_string(payload)
        .map_err(|e| format!("failed to serialize Tier 1 crash JSON: {e}"))?;

    let resp = match req.send_string(&body) {
        Ok(r) => r,
        Err(ureq::Error::Status(code, r)) => {
            let err_body = r.into_string().unwrap_or_default();
            return Err(format!("POST {url} returned HTTP {code}: {err_body}"));
        }
        Err(ureq::Error::Transport(t)) => {
            return Err(format!("POST {url} transport error: {t}"));
        }
    };

    let status_code = resp.status();
    let resp_text = resp
        .into_string()
        .map_err(|e| format!("failed to read Tier 1 response body: {e}"))?;
    if !(200..300).contains(&status_code) {
        return Err(format!(
            "POST {url} returned HTTP {status_code}: {resp_text}"
        ));
    }

    serde_json::from_str::<Tier1CrashResponse>(&resp_text)
        .map_err(|e| format!("invalid Tier 1 response JSON from {url}: {e} (body={resp_text})"))
}

fn stream_tier2_reader_and_commit<R: Read>(
    agent: &ureq::Agent,
    base_url: &str,
    token: Option<&str>,
    tier1: &Tier1CrashResponse,
    reader: R,
    bytes_counter: Arc<AtomicU64>,
) -> Result<(u64, String), String> {
    let upload_path = tier1
        .vmcore_upload_url
        .clone()
        .unwrap_or_else(|| format!("/v1/crashes/{}/vmcore", tier1.crash_id));
    let commit_path = tier1
        .vmcore_commit_url
        .clone()
        .unwrap_or_else(|| format!("/v1/crashes/{}/vmcore/commit", tier1.crash_id));
    let upload_url = resolve_collector_endpoint(base_url, &upload_path);
    let commit_url = resolve_collector_endpoint(base_url, &commit_path);

    let mut counting = Sha256CountingReader::new(reader, bytes_counter);
    let mut put_req = agent
        .put(&upload_url)
        .set("Content-Type", "application/octet-stream");
    if let Some(tok) = token {
        put_req = put_req.set("Authorization", &format!("Bearer {tok}"));
    }

    let put_resp = match put_req.send(&mut counting) {
        Ok(r) => r,
        Err(ureq::Error::Status(code, r)) => {
            let err_body = r.into_string().unwrap_or_default();
            return Err(format!("PUT {upload_url} returned HTTP {code}: {err_body}"));
        }
        Err(ureq::Error::Transport(t)) => {
            return Err(format!("PUT {upload_url} transport error: {t}"));
        }
    };
    let put_code = put_resp.status();
    if !(200..300).contains(&put_code) {
        let err_body = put_resp.into_string().unwrap_or_default();
        return Err(format!(
            "PUT {upload_url} returned HTTP {put_code}: {err_body}"
        ));
    }

    let (total_bytes, sha256_hex, prefix) = counting.finish();
    if total_bytes == 0 {
        return Err("Tier 2 vmcore stream produced 0 bytes".to_string());
    }
    if !is_makedumpfile_flattened_stream(&prefix) {
        return Err(format!(
            "Tier 2 stream did not start with makedumpfile flattened magic (got {:02x?})",
            &prefix[..prefix.len().min(16)]
        ));
    }

    let mut commit_req = agent
        .post(&commit_url)
        .set("Content-Type", "application/json");
    if let Some(tok) = token {
        commit_req = commit_req.set("Authorization", &format!("Bearer {tok}"));
    }
    let commit_body = serde_json::json!({ "sha256": sha256_hex }).to_string();
    let commit_resp = match commit_req.send_string(&commit_body) {
        Ok(r) => r,
        Err(ureq::Error::Status(code, r)) => {
            let err_body = r.into_string().unwrap_or_default();
            return Err(format!(
                "POST {commit_url} returned HTTP {code}: {err_body}"
            ));
        }
        Err(ureq::Error::Transport(t)) => {
            return Err(format!("POST {commit_url} transport error: {t}"));
        }
    };
    let commit_code = commit_resp.status();
    if !(200..300).contains(&commit_code) {
        let err_body = commit_resp.into_string().unwrap_or_default();
        return Err(format!(
            "POST {commit_url} returned HTTP {commit_code}: {err_body}"
        ));
    }

    Ok((total_bytes, sha256_hex))
}

fn stream_makedumpfile_tier2(
    agent: &ureq::Agent,
    base_url: &str,
    token: Option<&str>,
    tier1: &Tier1CrashResponse,
    vmcore_path: &Path,
    bytes_counter: Arc<AtomicU64>,
) -> Result<(u64, String), String> {
    let bin = find_makedumpfile_bin()
        .ok_or_else(|| "makedumpfile binary not found for Tier 2 streaming".to_string())?;

    let mut child = Command::new(&bin)
        .args(["-d", "31", "-z", "-F"])
        .arg(vmcore_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn {} -d 31 -z -F: {e}", bin.display()))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "failed to capture makedumpfile stdout".to_string())?;
    let mut stderr = child.stderr.take();

    // Drain stderr concurrently on a tiny thread so makedumpfile progress output never blocks its pipe.
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut s) = stderr {
            let _ = s.take(32 * 1024).read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).trim().to_string()
    });

    let stream_res =
        stream_tier2_reader_and_commit(agent, base_url, token, tier1, stdout, bytes_counter);

    let exit_status = child
        .wait()
        .map_err(|e| format!("failed waiting on makedumpfile child: {e}"))?;
    let stderr_text = stderr_handle.join().unwrap_or_default();

    if !exit_status.success() {
        let detail = if stderr_text.is_empty() {
            "no stderr".to_string()
        } else {
            stderr_text
        };
        return Err(format!(
            "makedumpfile -d 31 -z -F exited with {exit_status}: {detail} (stream={stream_res:?})"
        ));
    }

    stream_res
}

fn execute_single_upload_attempt(
    ctx: &AgentContext,
    pstore_dir: &Path,
    vmcore_path: &Path,
) -> Result<(), String> {
    let cfg = &ctx.crash_ctrl.config;
    let base_url = cfg
        .url
        .as_deref()
        .ok_or_else(|| "LIFERAFT_CRASH_COLLECTOR_URL is not configured".to_string())?;

    let (boot_mode, mac, report) = {
        let s = lock_or_recover(&ctx.status);
        (
            s.boot_mode.clone(),
            s.network.mac.clone(),
            s.crash_report.clone(),
        )
    };
    let is_crash_mode = boot_mode == "crash";

    ctx.crash_ctrl.bytes_sent.store(0, Ordering::Relaxed);
    ctx.crash_ctrl.update_status(&ctx.status, |st| {
        st.state = "extracting".to_string();
        st.attempts = st.attempts.saturating_add(1);
        st.last_error = None;
    });

    let vmcore_elf_valid = report.as_ref().map(|r| r.vmcore_elf_valid).unwrap_or(false);
    let vmcoreinfo = report
        .as_ref()
        .and_then(|r| r.vmcoreinfo.clone())
        .or_else(|| {
            if vmcore_elf_valid {
                extract_vmcoreinfo_from_path(vmcore_path).ok().flatten()
            } else {
                None
            }
        })
        .unwrap_or_default();

    let dmesg_crashed = report
        .as_ref()
        .and_then(|r| r.vmcore_dmesg.clone())
        .or_else(|| {
            if vmcore_elf_valid {
                extract_vmcore_dmesg(vmcore_path).ok()
            } else {
                None
            }
        })
        .unwrap_or_default();

    let dmesg_crash_kernel = collect_crash_kernel_dmesg();
    let pstore_entries = read_pstore_entries(pstore_dir);
    let pstore_names: Vec<String> = pstore_entries.iter().map(|e| e.name.clone()).collect();

    if !is_crash_mode && pstore_entries.is_empty() {
        return Err("not in crash mode and no /sys/fs/pstore entries to upload".to_string());
    }

    let expect_tier2 =
        is_crash_mode && cfg.upload_tier2 && vmcore_elf_valid && find_makedumpfile_bin().is_some();

    let crash_context =
        build_enriched_crash_context(cfg, &boot_mode, mac.as_deref(), report.as_ref());

    let tier1_payload = Tier1CrashPayload {
        crash_context,
        vmcoreinfo,
        dmesg_crashed,
        dmesg_crash_kernel,
        pstore: pstore_entries,
        expect_tier2,
    };

    ctx.crash_ctrl.update_status(&ctx.status, |st| {
        st.state = "uploading-tier1".to_string();
        st.tier2_enabled = expect_tier2;
    });

    let tier1_agent = build_collector_http_agent(
        cfg.ca_cert_pem.as_deref(),
        Duration::from_secs(TIER1_CONNECT_TIMEOUT_SECS),
        Duration::from_secs(TIER1_READ_TIMEOUT_SECS),
        Duration::from_secs(TIER1_WRITE_TIMEOUT_SECS),
    )?;

    let tier1_resp =
        post_tier1_payload(&tier1_agent, base_url, cfg.token.as_deref(), &tier1_payload)?;

    println!(
        "[LIFERAFT] CRASH_TIER1_UPLOADED crash_id={} panic_type={} fingerprint={} recommended_action={} expect_tier2={}",
        tier1_resp.crash_id,
        tier1_resp.panic_type.as_deref().unwrap_or("unknown"),
        tier1_resp.fingerprint.as_deref().unwrap_or("none"),
        tier1_resp.recommended_action.as_deref().unwrap_or("none"),
        expect_tier2
    );

    // Unlink harvested pstore files ONLY after confirmed 2xx Tier 1 upload.
    let drained = if !pstore_names.is_empty() {
        let removed = drain_harvested_pstore_entries(pstore_dir, &pstore_names);
        if !removed.is_empty() {
            println!(
                "[LIFERAFT] CRASH_PSTORE_DRAINED count={} files={}",
                removed.len(),
                removed.join(",")
            );
        }
        removed
    } else {
        Vec::new()
    };

    ctx.crash_ctrl.update_status(&ctx.status, |st| {
        st.crash_id = Some(tier1_resp.crash_id.clone());
        st.fingerprint = tier1_resp.fingerprint.clone();
        st.panic_type = tier1_resp.panic_type.clone();
        st.recommended_action = tier1_resp.recommended_action.clone();
        st.report_url = tier1_resp.report_url.clone();
        st.victorialogs_shipped = tier1_resp.victorialogs_shipped;
        st.tier1_sent = true;
        st.pstore_drained = drained;
        st.state = if expect_tier2 {
            "uploading-tier2".to_string()
        } else {
            "uploaded".to_string()
        };
    });

    if expect_tier2 {
        let tier2_agent = build_collector_http_agent(
            cfg.ca_cert_pem.as_deref(),
            Duration::from_secs(TIER1_CONNECT_TIMEOUT_SECS),
            Duration::from_secs(TIER2_TIMEOUT_SECS),
            Duration::from_secs(TIER2_TIMEOUT_SECS),
        )?;

        let (bytes_sent, sha256_hex) = stream_makedumpfile_tier2(
            &tier2_agent,
            base_url,
            cfg.token.as_deref(),
            &tier1_resp,
            vmcore_path,
            Arc::clone(&ctx.crash_ctrl.bytes_sent),
        )?;

        println!(
            "[LIFERAFT] CRASH_TIER2_UPLOADED crash_id={} bytes={} sha256={}",
            tier1_resp.crash_id, bytes_sent, sha256_hex
        );

        ctx.crash_ctrl.update_status(&ctx.status, |st| {
            st.tier2_bytes_sent = bytes_sent;
            st.tier2_sha256 = Some(sha256_hex);
            st.state = "uploaded".to_string();
        });
    }

    Ok(())
}

fn wait_for_ipv4(ctx: &AgentContext, max_secs: u64) -> bool {
    let start = Instant::now();
    loop {
        let has_ip = lock_or_recover(&ctx.status).network.ipv4.is_some();
        if has_ip {
            return true;
        }
        if start.elapsed() >= Duration::from_secs(max_secs) {
            return false;
        }
        thread::sleep(Duration::from_secs(1));
    }
}

fn run_cancellable_reboot_countdown(ctx: &AgentContext, secs: u64, reason_label: &str) {
    println!("[LIFERAFT] CRASH_AUTO_REBOOT_SCHEDULED delay_secs={secs} reason={reason_label}");
    for remaining in (1..=secs).rev() {
        if ctx.crash_ctrl.auto_reboot_cancelled.load(Ordering::SeqCst) {
            println!("[LIFERAFT] CRASH_AUTO_REBOOT_CANCELLED remaining_secs={remaining}");
            return;
        }
        ctx.crash_ctrl.update_status(&ctx.status, |st| {
            st.auto_reboot_scheduled_secs = Some(remaining);
        });
        thread::sleep(Duration::from_secs(1));
    }
    if ctx.crash_ctrl.auto_reboot_cancelled.load(Ordering::SeqCst) {
        println!("[LIFERAFT] CRASH_AUTO_REBOOT_CANCELLED remaining_secs=0");
        return;
    }
    ctx.crash_ctrl.update_status(&ctx.status, |st| {
        st.auto_reboot_scheduled_secs = Some(0);
    });
    println!("[LIFERAFT] CRASH_AUTO_REBOOT_EXECUTING reason={reason_label}");
    trigger_power_reset("reboot");
}

fn maybe_run_auto_reboot(ctx: &AgentContext, upload_succeeded: bool, boot_start: Instant) {
    let snapshot = ctx.crash_ctrl.snapshot();
    let operator_held = ctx.crash_ctrl.auto_reboot_cancelled.load(Ordering::SeqCst);
    match decide_auto_reboot(
        &ctx.crash_ctrl.config,
        upload_succeeded,
        snapshot.recommended_action.as_deref(),
        operator_held,
    ) {
        AutoRebootDecision::Disabled => {}
        AutoRebootDecision::Blocked(reason) => {
            println!("[LIFERAFT] CRASH_AUTO_REBOOT_BLOCKED reason={reason}");
            ctx.crash_ctrl.update_status(&ctx.status, |st| {
                st.auto_reboot_blocked_reason = Some(reason);
                st.auto_reboot_scheduled_secs = None;
            });
        }
        AutoRebootDecision::ScheduleAfter(delay) => {
            run_cancellable_reboot_countdown(ctx, delay, "upload-success");
        }
        AutoRebootDecision::FallbackAfterMaxHold(max_hold) => {
            let elapsed = boot_start.elapsed().as_secs();
            let remaining = max_hold.saturating_sub(elapsed);
            run_cancellable_reboot_countdown(ctx, remaining, "max-hold-expired");
        }
    }
}

/// Spawn the background crash-mode uploader and bounded auto-reboot controller.
pub(crate) fn spawn_crash_upload_and_autoreboot(ctx: AgentContext) {
    let boot_start = Instant::now();
    let configured = ctx.crash_ctrl.config.is_configured();
    let auto_reboot = ctx.crash_ctrl.config.auto_reboot;
    let max_hold = ctx.crash_ctrl.config.max_hold_secs;

    // Publish initial crash_upload state into AgentStatus immediately.
    ctx.crash_ctrl.update_status(&ctx.status, |_| {});

    if !configured && (auto_reboot != CrashAutoRebootPolicy::OnSuccess || max_hold == 0) {
        return;
    }

    if ctx
        .crash_ctrl
        .in_flight
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    let _ = thread::Builder::new()
        .name("crash-upload".to_string())
        .spawn(move || {
            let mut succeeded = false;
            if configured {
                ctx.crash_ctrl.update_status(&ctx.status, |st| {
                    st.state = "waiting-network".to_string();
                });

                if !wait_for_ipv4(&ctx, NETWORK_WAIT_MAX_SECS) {
                    let msg = format!(
                        "no IPv4 address acquired within {NETWORK_WAIT_MAX_SECS}s for crash upload"
                    );
                    eprintln!("[LIFERAFT] WARN CRASH_UPLOAD_FAILED err={msg}");
                    ctx.crash_ctrl.update_status(&ctx.status, |st| {
                        st.state = "failed".to_string();
                        st.last_error = Some(msg);
                    });
                } else {
                    let backoffs = [2u64, 10, 30];
                    for (idx, delay) in backoffs.iter().enumerate() {
                        match execute_single_upload_attempt(
                            &ctx,
                            Path::new("/sys/fs/pstore"),
                            Path::new("/proc/vmcore"),
                        ) {
                            Ok(()) => {
                                succeeded = true;
                                break;
                            }
                            Err(err) => {
                                eprintln!(
                                    "[LIFERAFT] WARN CRASH_UPLOAD_ATTEMPT_FAILED attempt={} err={err}",
                                    idx + 1
                                );
                                ctx.crash_ctrl.update_status(&ctx.status, |st| {
                                    st.state = "failed".to_string();
                                    st.last_error = Some(err);
                                });
                                if idx + 1 < backoffs.len() {
                                    thread::sleep(Duration::from_secs(*delay));
                                }
                            }
                        }
                    }
                }
            }

            ctx.crash_ctrl.in_flight.store(false, Ordering::SeqCst);
            maybe_run_auto_reboot(&ctx, succeeded, boot_start);
        });
}

/// Spawn a non-blocking Tier 1 pstore-only harvest in `mode=normal` when
/// `/sys/fs/pstore/*` is non-empty (e.g. after a hardware watchdog reset).
pub(crate) fn spawn_normal_pstore_harvest(ctx: AgentContext) {
    if !ctx.crash_ctrl.config.is_configured() {
        return;
    }
    let pstore = read_pstore_entries(Path::new("/sys/fs/pstore"));
    if pstore.is_empty() {
        return;
    }
    if ctx
        .crash_ctrl
        .in_flight
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    println!(
        "[LIFERAFT] NORMAL_PSTORE_HARVEST_START entries={}",
        pstore.len()
    );
    let _ = thread::Builder::new()
        .name("pstore-harvest".to_string())
        .spawn(move || {
            if wait_for_ipv4(&ctx, 15) {
                if let Err(err) = execute_single_upload_attempt(
                    &ctx,
                    Path::new("/sys/fs/pstore"),
                    Path::new("/proc/vmcore"),
                ) {
                    eprintln!("[LIFERAFT] WARN NORMAL_PSTORE_HARVEST_FAILED err={err}");
                    ctx.crash_ctrl.update_status(&ctx.status, |st| {
                        st.state = "failed".to_string();
                        st.last_error = Some(err);
                    });
                }
            }
            ctx.crash_ctrl.in_flight.store(false, Ordering::SeqCst);
        });
}

/// Trigger a manual/retry background crash upload from `POST /v1/crash/upload`.
pub(crate) fn trigger_manual_crash_upload(
    ctx: &AgentContext,
) -> Result<CrashUploadStatus, (&'static str, &'static str, String)> {
    if !ctx.crash_ctrl.config.is_configured() {
        return Err((
            "HTTP/1.1 422 Unprocessable Entity",
            "policy_violation",
            "LIFERAFT_CRASH_COLLECTOR_URL is not configured".to_string(),
        ));
    }

    let is_crash = lock_or_recover(&ctx.status).boot_mode == "crash";
    let has_pstore = !read_pstore_entries(Path::new("/sys/fs/pstore")).is_empty();
    if !is_crash && !has_pstore {
        return Err((
            "HTTP/1.1 404 Not Found",
            "not_found",
            "node is not in crash recovery mode and /sys/fs/pstore is empty".to_string(),
        ));
    }

    if ctx
        .crash_ctrl
        .in_flight
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err((
            "HTTP/1.1 409 Conflict",
            "conflict",
            "crash upload is already in progress".to_string(),
        ));
    }

    ctx.crash_ctrl.update_status(&ctx.status, |st| {
        st.state = "extracting".to_string();
        st.last_error = None;
    });
    let snapshot = ctx.crash_ctrl.snapshot();

    let ctx_bg = ctx.clone();
    let _ = thread::Builder::new()
        .name("crash-upload-manual".to_string())
        .spawn(move || {
            if let Err(err) = execute_single_upload_attempt(
                &ctx_bg,
                Path::new("/sys/fs/pstore"),
                Path::new("/proc/vmcore"),
            ) {
                eprintln!("[LIFERAFT] WARN MANUAL_CRASH_UPLOAD_FAILED err={err}");
                ctx_bg.crash_ctrl.update_status(&ctx_bg.status, |st| {
                    st.state = "failed".to_string();
                    st.last_error = Some(err);
                });
            }
            ctx_bg.crash_ctrl.in_flight.store(false, Ordering::SeqCst);
        });

    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Cursor, Write};
    use std::net::TcpListener;

    #[test]
    fn auto_reboot_policy_matrix_honors_recommended_action_hold_and_max_hold() {
        let never = CrashCollectorConfig::default();
        assert_eq!(
            decide_auto_reboot(&never, true, Some("reboot"), false),
            AutoRebootDecision::Disabled
        );

        let on_success = CrashCollectorConfig {
            auto_reboot: CrashAutoRebootPolicy::OnSuccess,
            auto_reboot_delay_secs: 25,
            max_hold_secs: 600,
            ..CrashCollectorConfig::default()
        };
        assert_eq!(
            decide_auto_reboot(&on_success, true, Some("reboot"), false),
            AutoRebootDecision::ScheduleAfter(25)
        );
        assert_eq!(
            decide_auto_reboot(&on_success, true, Some("hold"), false),
            AutoRebootDecision::Blocked("collector recommended hold".to_string())
        );
        assert_eq!(
            decide_auto_reboot(&on_success, true, Some("reboot"), true),
            AutoRebootDecision::Blocked("held by operator (/v1/boot/hold)".to_string())
        );
        assert_eq!(
            decide_auto_reboot(&on_success, false, None, false),
            AutoRebootDecision::FallbackAfterMaxHold(600)
        );
    }

    #[test]
    fn keep_tail_utf8_preserves_multibyte_boundaries() {
        let s = "prefix-🎉-tail-panic";
        let tail = keep_tail_utf8(s, 11);
        assert!(tail.ends_with("tail-panic"));
        assert!(tail.len() <= 11);
    }

    fn read_http_request_raw(stream: &mut std::net::TcpStream) -> (String, Vec<String>, Vec<u8>) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut req_line = String::new();
        reader.read_line(&mut req_line).unwrap();
        let mut headers = Vec::new();
        let mut content_length: Option<usize> = None;
        let mut chunked = false;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_string();
            if trimmed.is_empty() {
                break;
            }
            let lower = trimmed.to_ascii_lowercase();
            if let Some(v) = lower.strip_prefix("content-length:") {
                content_length = v.trim().parse::<usize>().ok();
            }
            if lower.starts_with("transfer-encoding:") && lower.contains("chunked") {
                chunked = true;
            }
            headers.push(trimmed);
        }
        let mut body = Vec::new();
        if chunked {
            loop {
                let mut sz_line = String::new();
                reader.read_line(&mut sz_line).unwrap();
                let sz = usize::from_str_radix(sz_line.trim(), 16).unwrap();
                if sz == 0 {
                    let mut crlf = String::new();
                    let _ = reader.read_line(&mut crlf);
                    break;
                }
                let mut chunk = vec![0u8; sz];
                reader.read_exact(&mut chunk).unwrap();
                body.extend_from_slice(&chunk);
                let mut crlf = [0u8; 2];
                reader.read_exact(&mut crlf).unwrap();
            }
        } else if let Some(len) = content_length {
            body.resize(len, 0);
            reader.read_exact(&mut body).unwrap();
        }
        (req_line.trim().to_string(), headers, body)
    }

    #[test]
    fn tier1_and_streaming_tier2_roundtrip_verifies_bearer_magic_and_sha256() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            // 1) Tier 1 POST /v1/crashes
            let (mut s1, _) = listener.accept().unwrap();
            let (line1, hdrs1, body1) = read_http_request_raw(&mut s1);
            assert!(line1.starts_with("POST /v1/crashes "));
            assert!(hdrs1
                .iter()
                .any(|h| h.eq_ignore_ascii_case("authorization: bearer test-ingest-token")));
            let t1_json: serde_json::Value = serde_json::from_slice(&body1).unwrap();
            assert_eq!(t1_json["crash_context"]["host"], "thinkpad-t490s");
            assert_eq!(t1_json["expect_tier2"], true);
            assert!(t1_json["vmcoreinfo"]
                .as_str()
                .unwrap()
                .contains("OSRELEASE=6.18.65-talos"));

            let t1_resp = serde_json::json!({
                "crashId": "crash-99",
                "status": "awaiting_vmcore",
                "fingerprint": "fp-abc",
                "panicType": "sysrq",
                "vmcoreUploadUrl": "/v1/crashes/crash-99/vmcore",
                "vmcoreCommitUrl": "/v1/crashes/crash-99/vmcore/commit",
                "reportUrl": "/v1/crashes/crash-99",
                "recommendedAction": "reboot",
                "victorialogsShipped": true
            })
            .to_string();
            write!(
                s1,
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                t1_resp.len(),
                t1_resp
            )
            .unwrap();

            // 2) Tier 2 chunked PUT /v1/crashes/crash-99/vmcore
            let (mut s2, _) = listener.accept().unwrap();
            let (line2, hdrs2, body2) = read_http_request_raw(&mut s2);
            assert!(line2.starts_with("PUT /v1/crashes/crash-99/vmcore "));
            assert!(hdrs2
                .iter()
                .any(|h| h.eq_ignore_ascii_case("authorization: bearer test-ingest-token")));
            assert!(is_makedumpfile_flattened_stream(&body2));
            let expected_sha = {
                let d = Sha256::digest(&body2);
                let mut h = String::new();
                for b in d {
                    use std::fmt::Write;
                    let _ = write!(&mut h, "{b:02x}");
                }
                h
            };
            write!(
                s2,
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
            )
            .unwrap();

            // 3) Commit POST /v1/crashes/crash-99/vmcore/commit
            let (mut s3, _) = listener.accept().unwrap();
            let (line3, _, body3) = read_http_request_raw(&mut s3);
            assert!(line3.starts_with("POST /v1/crashes/crash-99/vmcore/commit "));
            let commit_json: serde_json::Value = serde_json::from_slice(&body3).unwrap();
            assert_eq!(commit_json["sha256"], expected_sha);
            write!(
                s3,
                "HTTP/1.1 202 Accepted\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
            )
            .unwrap();
            expected_sha
        });

        let base_url = format!("http://{addr}");
        let agent = build_collector_http_agent(
            None,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .unwrap();

        let payload = Tier1CrashPayload {
            crash_context: serde_json::json!({ "host": "thinkpad-t490s" }),
            vmcoreinfo: "OSRELEASE=6.18.65-talos\n".to_string(),
            dmesg_crashed: "[  12.3] Kernel panic - sysrq\n".to_string(),
            dmesg_crash_kernel: "[   0.1] Linux version 6.18\n".to_string(),
            pstore: Vec::new(),
            expect_tier2: true,
        };
        let t1 =
            post_tier1_payload(&agent, &base_url, Some("test-ingest-token"), &payload).unwrap();
        assert_eq!(t1.crash_id, "crash-99");
        assert_eq!(t1.recommended_action.as_deref(), Some("reboot"));

        let mut fake_flat = Vec::from(&MAKEDUMPFILE_FLATTENED_MAGIC[..]);
        fake_flat.extend_from_slice(&[0x42u8; 4096]);
        let counter = Arc::new(AtomicU64::new(0));
        let (sent_bytes, sent_sha) = stream_tier2_reader_and_commit(
            &agent,
            &base_url,
            Some("test-ingest-token"),
            &t1,
            Cursor::new(fake_flat.clone()),
            Arc::clone(&counter),
        )
        .unwrap();
        let expected_sha = server.join().unwrap();
        assert_eq!(sent_bytes, fake_flat.len() as u64);
        assert_eq!(counter.load(Ordering::Relaxed), fake_flat.len() as u64);
        assert_eq!(sent_sha, expected_sha);
    }
}
