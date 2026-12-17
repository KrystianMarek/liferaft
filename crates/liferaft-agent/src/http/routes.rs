use crate::boot::{
    list_staged_local_targets, resolve_kexec_request, stage_boot_target_live, BootInFlightGuard,
    ResolvedKexecPlan, StageBootContext, StageBootTargetRequest,
};
use crate::console::write_console;
use crate::crash::{trigger_manual_crash_upload, CrashUploadStatus};
use crate::http::auth::{authorize_request, request_wants_storage_commit, RequestAuth};
use crate::http::parser::{
    parse_storage_apply_intent, HttpRequest, MAX_CONCURRENT_API_CONNS, MAX_HTTP_BODY_BYTES,
    MAX_HTTP_HEADER_BYTES,
};
use crate::network::detect_primary_mac;
use crate::orchestrator::run_boot_plan;
use crate::state::{
    parse_power_reset_action, persist_boot_config_live, trigger_power_reset, AgentContext,
    AgentStatus, BootController, CrashReport,
};
use crate::uki_upgrade::{
    uki_rollback_live, uki_upgrade_live, UkiRollbackRequest, UkiUpgradeRequest,
};
use liferaft_core::boot_config::{BootConfig, BootTargetMode};
use liferaft_core::esp::BootMediaStatus;
use liferaft_core::storage::{
    apply_plan_detailed, inspect_storage, plan_storage_with_policy, ApplyOutcome, ApplyReport,
    StoragePlan, StoragePolicy, StorageState, StorageTemplate,
};
use serde::Serialize;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub(crate) const API_ERROR_CODES: &[&str] = &[
    "invalid_request",
    "schema_error",
    "payload_too_large",
    "headers_too_large",
    "method_not_allowed",
    "not_found",
    "unauthorized",
    "forbidden",
    "booted_usb_protected",
    "boot_media_unproven",
    "policy_violation",
    "planner_error",
    "verification_failed",
    "conflict",
    "mutation_in_progress",
    "state_drift",
    "boot_in_progress",
    "overloaded",
    "internal_error",
];

pub(crate) fn api_error(code: &str, msg: impl Into<String>) -> String {
    serde_json::json!({
        "code": code,
        "error": msg.into(),
        "details": {},
    })
    .to_string()
}

pub(crate) fn api_error_details(
    code: &str,
    msg: impl Into<String>,
    details: serde_json::Value,
) -> String {
    serde_json::json!({
        "code": code,
        "error": msg.into(),
        "details": details,
    })
    .to_string()
}

pub(crate) fn build_capabilities_response(status: &AgentStatus) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "v1",
        "contractVersion": "1.0.0",
        "agent": {
            "name": status.name,
            "version": status.version,
            "arch": status.arch,
            "profile": status.profile,
        },
        "schemaVersions": {
            "storageTemplate": "liferaft.io/v1alpha1",
            "bootTarget": "liferaft.io/v1alpha1",
            "ukiRelease": "liferaft.io/v1alpha1",
        },
        "limits": {
            "maxHeaderBytes": MAX_HTTP_HEADER_BYTES,
            "maxBodyBytes": MAX_HTTP_BODY_BYTES,
            "maxConcurrentConnections": MAX_CONCURRENT_API_CONNS,
        },
        "auth": {
            "mode": status.api_mode,
            "roles": ["readonly", "bmc-automation", "admin"],
        },
        "features": {
            "storageInspectPassive": true,
            "storageApplyWriteIntent": true,
            "bootTargetLocalVerified": true,
            "bootTargetStage": true,
            "bootConfigPersistent": true,
            "smeeDirectPull": true,
            "autoBootCountdown": true,
            "ukiUpgrade": true,
            "hardwareDiscovery": true,
            "usbPreflight": true,
            "crashUpload": true,
            "typedErrors": true,
        },
        "endpoints": [
            { "method": "GET", "path": "/v1/healthz", "role": "readonly" },
            { "method": "GET", "path": "/v1/capabilities", "role": "readonly" },
            { "method": "GET", "path": "/v1/status", "role": "readonly" },
            { "method": "GET", "path": "/v1/boot/status", "role": "readonly" },
            { "method": "GET", "path": "/v1/boot/config", "role": "readonly" },
            { "method": "PUT", "path": "/v1/boot/config", "role": "admin" },
            { "method": "GET", "path": "/v1/boot/targets", "role": "readonly" },
            { "method": "POST", "path": "/v1/boot/hold", "role": "bmc-automation" },
            { "method": "GET", "path": "/v1/crash", "role": "readonly" },
            { "method": "POST", "path": "/v1/crash/upload", "role": "bmc-automation" },
            { "method": "GET", "path": "/v1/diagnostics/crash", "role": "readonly" },
            { "method": "GET", "path": "/v1/diagnostics/hardware", "role": "readonly" },
            { "method": "GET", "path": "/v1/storage/inspect", "role": "readonly" },
            { "method": "POST", "path": "/v1/storage/plan", "role": "readonly" },
            { "method": "POST", "path": "/v1/storage/apply", "role": "readonly (preview) / admin (confirm=true)" },
            { "method": "POST", "path": "/v1/boot/target/stage", "role": "readonly (preview) / admin (confirm=true)" },
            { "method": "POST", "path": "/v1/boot/kexec", "role": "bmc-automation" },
            { "method": "POST", "path": "/v1/power/reset", "role": "bmc-automation" },
            { "method": "POST", "path": "/v1/uki/upgrade", "role": "admin (preview default, confirm=true to apply)" },
            { "method": "POST", "path": "/v1/uki/rollback", "role": "admin (preview default, confirm=true to apply)" },
        ],
        "errorCodes": API_ERROR_CODES,
    })
}

pub(crate) fn check_boot_media_allows_target(
    boot_media: &BootMediaStatus,
    target_disk: Option<&str>,
) -> Result<(), (&'static str, String)> {
    if let Some(reason) = boot_media.mutation_refusal_reason() {
        return Err(("boot_media_unproven", reason));
    }
    if let Some(esp) = boot_media.proven_esp() {
        if esp.is_usb_bootstrap {
            let usb_disk = esp.disk_path.to_string_lossy();
            if target_disk == Some(usb_disk.as_ref()) {
                return Err((
                    "booted_usb_protected",
                    format!("refusing to modify booted USB bootstrap disk {usb_disk}"),
                ));
            }
        }
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StorageInspectResponse {
    state_digest: String,
    #[serde(flatten)]
    state: StorageState,
}

pub(crate) fn handle_put_boot_config_with_writer<W>(
    body: &str,
    boot_media: &BootMediaStatus,
    storage_lock: &Arc<Mutex<()>>,
    boot_ctrl: &Arc<BootController>,
    status: &Arc<Mutex<AgentStatus>>,
    persist_fn: W,
) -> (&'static str, String)
where
    W: FnOnce(&BootMediaStatus, &BootConfig) -> Result<(), (&'static str, &'static str, String)>,
{
    let new_cfg = match BootConfig::parse_json(body) {
        Ok(c) => c,
        Err(e) => return ("HTTP/1.1 400 Bad Request", api_error("invalid_request", e)),
    };
    let Ok(_guard) = storage_lock.try_lock() else {
        return (
            "HTTP/1.1 409 Conflict",
            api_error(
                "mutation_in_progress",
                "another storage or ESP mutation is already in progress",
            ),
        );
    };
    if let Err((status_line, code, msg)) = persist_fn(boot_media, &new_cfg) {
        return (status_line, api_error(code, msg));
    }

    let cancelled_countdown = boot_ctrl.countdown.cancel();
    {
        let mut cfg = crate::state::lock_or_recover(&boot_ctrl.config);
        *cfg = new_cfg.clone();
    }
    boot_ctrl.persisted.store(true, Ordering::Release);
    {
        let mut s = crate::state::lock_or_recover(status);
        s.ipxe_url = if new_cfg.default_target.mode == BootTargetMode::Ipxe {
            new_cfg.default_target.ipxe_url.clone()
        } else {
            None
        };
        if cancelled_countdown {
            s.boot.mark_held();
            s.state = "ready".to_string();
        }
    }

    let resp = serde_json::json!({
        "persisted": true,
        "persistedTo": "/liferaft/boot-config.json",
        "cancelledCountdown": cancelled_countdown,
        "bootConfig": new_cfg,
    });
    (
        "HTTP/1.1 200 OK",
        serde_json::to_string_pretty(&resp).unwrap_or_else(|_| "{}".to_string()),
    )
}

fn handle_get_healthz(ctx: &AgentContext) -> (&'static str, String) {
    let s = crate::state::lock_or_recover(&ctx.status);
    let body = serde_json::json!({
        "status": "ok",
        "name": s.name,
        "version": s.version,
        "arch": s.arch,
        "profile": s.profile,
        "apiVersion": "v1",
    });
    ("HTTP/1.1 200 OK", body.to_string())
}

fn handle_get_capabilities(ctx: &AgentContext) -> (&'static str, String) {
    let s = crate::state::lock_or_recover(&ctx.status);
    let body = build_capabilities_response(&s);
    (
        "HTTP/1.1 200 OK",
        serde_json::to_string_pretty(&body).unwrap_or_else(|_| "{}".to_string()),
    )
}

fn handle_get_status(ctx: &AgentContext) -> (&'static str, String) {
    let mut status = crate::state::lock_or_recover(&ctx.status).clone();
    if let Some(ref report) = status.crash_report {
        status.crash_report = Some(report.without_large_payloads());
    }
    (
        "HTTP/1.1 200 OK",
        serde_json::to_string_pretty(&status).unwrap_or_else(|_| "{}".to_string()),
    )
}

#[derive(Serialize)]
struct CrashDiagnosticsResponse<'a> {
    #[serde(flatten)]
    report: &'a CrashReport,
    upload: CrashUploadStatus,
}

fn handle_get_crash_diagnostics(ctx: &AgentContext) -> (&'static str, String) {
    let s = crate::state::lock_or_recover(&ctx.status);
    match &s.crash_report {
        Some(report) => {
            let payload = CrashDiagnosticsResponse {
                report,
                upload: ctx.crash_ctrl.snapshot(),
            };
            (
                "HTTP/1.1 200 OK",
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string()),
            )
        }
        None => (
            "HTTP/1.1 404 Not Found",
            api_error("not_found", "node is not in crash recovery mode"),
        ),
    }
}

fn handle_get_crash(ctx: &AgentContext) -> (&'static str, String) {
    let s = crate::state::lock_or_recover(&ctx.status);
    if s.crash_report.is_none() && s.crash_upload.is_none() {
        return (
            "HTTP/1.1 404 Not Found",
            api_error("not_found", "no crash report or upload status available"),
        );
    }
    let payload = serde_json::json!({
        "bootMode": s.boot_mode,
        "report": s.crash_report,
        "upload": ctx.crash_ctrl.snapshot(),
    });
    (
        "HTTP/1.1 200 OK",
        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string()),
    )
}

fn handle_post_crash_upload(ctx: &AgentContext) -> (&'static str, String) {
    match trigger_manual_crash_upload(ctx) {
        Ok(snapshot) => (
            "HTTP/1.1 202 Accepted",
            serde_json::to_string_pretty(&snapshot).unwrap_or_else(|_| "{}".to_string()),
        ),
        Err((status_line, code, msg)) => (status_line, api_error(code, msg)),
    }
}

fn handle_get_hardware_diagnostics(ctx: &AgentContext) -> (&'static str, String) {
    let (boot_mode, live_net) = {
        let s = crate::state::lock_or_recover(&ctx.status);
        (s.boot_mode.clone(), s.network.to_live_summary())
    };
    let mut live_ips = std::collections::HashMap::new();
    if let (Some(ref iface), Some(ref ip)) = (&live_net.iface, &live_net.ipv4) {
        live_ips.insert(iface.clone(), ip.clone());
    }
    let storage = inspect_storage().ok();
    let inventory = liferaft_core::preflight::collect_hardware_inventory(
        storage.as_ref(),
        &ctx.boot_media,
        &live_ips,
    );
    let stored_preflight = crate::state::lock_or_recover(&ctx.preflight_report).clone();
    let preflight = stored_preflight.or_else(|| {
        if ctx
            .boot_media
            .proven_esp()
            .is_some_and(|e| e.is_usb_bootstrap)
        {
            Some(liferaft_core::preflight::evaluate_preflight(
                &ctx.preflight_cfg,
                &inventory,
                storage.as_ref(),
                &ctx.boot_media,
                &live_net,
                None,
            ))
        } else {
            None
        }
    });
    let payload = serde_json::json!({
        "bootMode": boot_mode,
        "inventory": inventory,
        "preflight": preflight,
    });
    (
        "HTTP/1.1 200 OK",
        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string()),
    )
}

fn handle_storage_inspect() -> (&'static str, String) {
    match inspect_storage() {
        Ok(state) => {
            let resp = StorageInspectResponse {
                state_digest: state.state_digest(),
                state,
            };
            (
                "HTTP/1.1 200 OK",
                serde_json::to_string_pretty(&resp).unwrap_or_else(|_| "{}".to_string()),
            )
        }
        Err(e) => (
            "HTTP/1.1 500 Internal Server Error",
            api_error("internal_error", e),
        ),
    }
}

fn handle_storage_plan(req: &HttpRequest, ctx: &AgentContext) -> (&'static str, String) {
    let tpl = match StorageTemplate::parse_str(&req.body) {
        Ok(t) => t,
        Err(e) => {
            return (
                "HTTP/1.1 400 Bad Request",
                api_error("schema_error", e.to_string()),
            );
        }
    };
    if let Err((code, reason)) =
        check_boot_media_allows_target(&ctx.boot_media, tpl.spec.disk.by_path.as_deref())
    {
        return ("HTTP/1.1 422 Unprocessable Entity", api_error(code, reason));
    }
    let state = match inspect_storage() {
        Ok(s) => s,
        Err(e) => {
            return (
                "HTTP/1.1 500 Internal Server Error",
                api_error("internal_error", e),
            );
        }
    };
    match plan_storage_with_policy(&tpl, &state, &ctx.storage_policy) {
        Ok(plan) => {
            if let Err((code, reason)) =
                check_boot_media_allows_target(&ctx.boot_media, Some(&plan.target_disk))
            {
                return ("HTTP/1.1 422 Unprocessable Entity", api_error(code, reason));
            }
            (
                "HTTP/1.1 200 OK",
                serde_json::to_string_pretty(&plan).unwrap_or_else(|_| "{}".to_string()),
            )
        }
        Err(e) => (
            "HTTP/1.1 422 Unprocessable Entity",
            api_error(e.error_code(), e.to_string()),
        ),
    }
}

fn handle_get_boot_targets(ctx: &AgentContext) -> (&'static str, String) {
    let expected_sha = crate::state::lock_or_recover(&ctx.boot_ctrl.config)
        .default_target
        .expected_manifest_sha256
        .clone();
    let boot_cfg = ctx.effective_boot_cfg();
    match list_staged_local_targets(
        &ctx.boot_media,
        &ctx.storage_policy,
        &boot_cfg,
        expected_sha.as_deref(),
    ) {
        Ok(targets) => {
            let resp = serde_json::json!({ "targets": targets });
            (
                "HTTP/1.1 200 OK",
                serde_json::to_string_pretty(&resp).unwrap_or_else(|_| "{}".to_string()),
            )
        }
        Err(e) => (
            "HTTP/1.1 500 Internal Server Error",
            api_error("internal_error", e),
        ),
    }
}

fn handle_post_boot_hold(ctx: &AgentContext) -> (&'static str, String) {
    let cancelled = ctx.boot_ctrl.countdown.cancel();
    let cancelled_crash_auto_reboot = ctx.crash_ctrl.cancel_auto_reboot();
    let boot_snapshot = {
        let mut s = crate::state::lock_or_recover(&ctx.status);
        s.state = "held".to_string();
        s.boot.mark_held();
        if s.boot_mode == "crash" || s.crash_upload.is_some() {
            s.crash_upload = Some(ctx.crash_ctrl.snapshot());
        }
        s.boot.clone()
    };
    println!(
        "[LIFERAFT] BOOT_HELD cancelled_countdown={cancelled} cancelled_crash_auto_reboot={cancelled_crash_auto_reboot}"
    );
    let resp = serde_json::json!({
        "status": "held",
        "cancelledCountdown": cancelled,
        "cancelledCrashAutoReboot": cancelled_crash_auto_reboot,
        "boot": boot_snapshot,
    });
    (
        "HTTP/1.1 200 OK",
        serde_json::to_string_pretty(&resp).unwrap_or_else(|_| "{}".to_string()),
    )
}

fn handle_post_boot_target_stage(req: &HttpRequest, ctx: &AgentContext) -> (&'static str, String) {
    let intent = match parse_storage_apply_intent(&req.query, &req.headers) {
        Ok(i) => i,
        Err(e) => return ("HTTP/1.1 400 Bad Request", api_error("invalid_request", e)),
    };
    let stage_req: StageBootTargetRequest = match serde_json::from_str(&req.body) {
        Ok(r) => r,
        Err(e) => {
            return (
                "HTTP/1.1 400 Bad Request",
                api_error(
                    "invalid_request",
                    format!("invalid POST /v1/boot/target/stage JSON: {e}"),
                ),
            );
        }
    };
    let mac = crate::state::lock_or_recover(&ctx.status)
        .network
        .mac
        .clone()
        .or_else(detect_primary_mac)
        .unwrap_or_else(|| "52:54:00:12:34:56".to_string());
    let boot_cfg = ctx.effective_boot_cfg();
    let stage_ctx = StageBootContext {
        mac: &mac,
        boot_media: &ctx.boot_media,
        storage_policy: &ctx.storage_policy,
        storage_lock: &ctx.storage_lock,
        expected_state_digest: intent.state_digest.as_deref(),
        commit: intent.commit,
        cfg: &boot_cfg,
    };
    match stage_boot_target_live(&stage_req, &stage_ctx) {
        Ok((mut val, status_line)) => {
            if intent.commit && stage_req.update_boot_config {
                if let Some(sha) = val.get("manifestSha256").and_then(|v| v.as_str()) {
                    let updated_cfg = {
                        let mut cfg = crate::state::lock_or_recover(&ctx.boot_ctrl.config);
                        match cfg.default_target.mode {
                            BootTargetMode::Local => {
                                cfg.default_target.expected_manifest_sha256 = Some(sha.to_string());
                                Some(cfg.clone())
                            }
                            BootTargetMode::Ipxe
                                if cfg.default_target.fallback_to_local == Some(true) =>
                            {
                                cfg.default_target.expected_manifest_sha256 = Some(sha.to_string());
                                Some(cfg.clone())
                            }
                            _ => None,
                        }
                    };
                    if let Some(cfg) = updated_cfg {
                        match persist_boot_config_live(&ctx.boot_media, &cfg) {
                            Ok(()) => {
                                ctx.boot_ctrl.persisted.store(true, Ordering::Release);
                                if let Some(obj) = val.as_object_mut() {
                                    obj.insert(
                                        "bootConfigUpdated".to_string(),
                                        serde_json::Value::Bool(true),
                                    );
                                }
                            }
                            Err((st, code, msg)) => {
                                return (st, api_error(code, msg));
                            }
                        }
                    }
                }
            }
            (
                status_line,
                serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".to_string()),
            )
        }
        Err((status_line, err_code, msg)) => (status_line, api_error(err_code, msg)),
    }
}

fn handle_post_boot_kexec(req: &HttpRequest, ctx: &AgentContext) -> (&'static str, String) {
    let default_ipxe = crate::state::lock_or_recover(&ctx.status).ipxe_url.clone();
    let boot_cfg = ctx.effective_boot_cfg();
    let plan = match resolve_kexec_request(&req.body, default_ipxe.as_deref(), &boot_cfg) {
        Ok(p) => p,
        Err(e) => return ("HTTP/1.1 400 Bad Request", api_error("invalid_request", e)),
    };
    let _ = ctx.boot_ctrl.countdown.cancel();
    let Some(guard) = BootInFlightGuard::try_acquire(&ctx.boot_in_flight) else {
        return (
            "HTTP/1.1 409 Conflict",
            api_error(
                "boot_in_progress",
                "a boot/kexec transition is already in progress",
            ),
        );
    };
    let (mode_str, target_str, resp_payload) = match &plan {
        ResolvedKexecPlan::Ipxe {
            url,
            dtb_url: _,
            fallback_local,
        } => (
            "ipxe",
            url.clone(),
            serde_json::json!({
                "status": "kexec-scheduled",
                "mode": "ipxe",
                "ipxeUrl": url,
                "fallbackToLocal": fallback_local.is_some(),
            }),
        ),
        ResolvedKexecPlan::Local(local) => (
            "local",
            local.source.describe(),
            serde_json::json!({
                "status": "kexec-scheduled",
                "mode": "local",
                "source": local.source,
            }),
        ),
    };
    {
        let mut s = crate::state::lock_or_recover(&ctx.status);
        s.state = format!("kexec-scheduled:{target_str}");
        s.boot.mark_scheduled(mode_str, &target_str);
    }
    let ctx_clone = ctx.clone();
    let mac = detect_primary_mac().unwrap_or_else(|| "52:54:00:12:34:56".to_string());
    thread::spawn(move || {
        let _guard = guard;
        thread::sleep(Duration::from_millis(250));
        run_boot_plan(plan, &mac, &ctx_clone);
    });
    ("HTTP/1.1 202 Accepted", resp_payload.to_string())
}

fn handle_post_power_reset(req: &HttpRequest, ctx: &AgentContext) -> (&'static str, String) {
    let action = match parse_power_reset_action(&req.body) {
        Ok(a) => a,
        Err(e) => return ("HTTP/1.1 400 Bad Request", api_error("invalid_request", e)),
    };
    let _ = ctx.boot_ctrl.countdown.cancel();
    let Some(guard) = BootInFlightGuard::try_acquire(&ctx.boot_in_flight) else {
        return (
            "HTTP/1.1 409 Conflict",
            api_error(
                "boot_in_progress",
                "a boot or power transition is already in progress",
            ),
        );
    };
    let state_label = if action == "poweroff" {
        "poweroff-scheduled"
    } else {
        "reboot-scheduled"
    };
    {
        let mut s = crate::state::lock_or_recover(&ctx.status);
        s.state = state_label.to_string();
        s.boot.mark_held();
    }
    thread::spawn(move || {
        let _guard = guard;
        thread::sleep(Duration::from_millis(250));
        write_console(&format!("\n[LIFERAFT] POWER_RESET action={action}\n"));
        trigger_power_reset(action);
    });
    let resp = serde_json::json!({
        "status": state_label,
        "action": action,
    });
    ("HTTP/1.1 202 Accepted", resp.to_string())
}

fn handle_post_uki_upgrade(req: &HttpRequest, ctx: &AgentContext) -> (&'static str, String) {
    let uki_req: UkiUpgradeRequest = match serde_json::from_str(&req.body) {
        Ok(r) => r,
        Err(e) => {
            return (
                "HTTP/1.1 400 Bad Request",
                api_error(
                    "invalid_request",
                    format!("invalid POST /v1/uki/upgrade JSON: {e}"),
                ),
            );
        }
    };
    let commit = request_wants_storage_commit(req);
    let Ok(_guard) = ctx.storage_lock.try_lock() else {
        return (
            "HTTP/1.1 409 Conflict",
            api_error(
                "mutation_in_progress",
                "another storage or ESP mutation is already in progress",
            ),
        );
    };
    match uki_upgrade_live(&ctx.boot_media, &uki_req, &ctx.boot_cfg, commit) {
        Ok(res) => (
            "HTTP/1.1 200 OK",
            serde_json::to_string_pretty(&res).unwrap_or_else(|_| "{}".to_string()),
        ),
        Err((status_line, code, msg)) => (status_line, api_error(code, msg)),
    }
}

fn handle_post_uki_rollback(req: &HttpRequest, ctx: &AgentContext) -> (&'static str, String) {
    if !req.body.trim().is_empty() {
        if let Err(e) = serde_json::from_str::<UkiRollbackRequest>(&req.body) {
            return (
                "HTTP/1.1 400 Bad Request",
                api_error(
                    "invalid_request",
                    format!("invalid POST /v1/uki/rollback JSON: {e}"),
                ),
            );
        }
    }
    let commit = request_wants_storage_commit(req);
    let Ok(_guard) = ctx.storage_lock.try_lock() else {
        return (
            "HTTP/1.1 409 Conflict",
            api_error(
                "mutation_in_progress",
                "another storage or ESP mutation is already in progress",
            ),
        );
    };
    match uki_rollback_live(&ctx.boot_media, commit) {
        Ok(res) => (
            "HTTP/1.1 200 OK",
            serde_json::to_string_pretty(&res).unwrap_or_else(|_| "{}".to_string()),
        ),
        Err((status_line, code, msg)) => (status_line, api_error(code, msg)),
    }
}

pub(crate) fn handle_http_request(
    req: &HttpRequest,
    ctx: &AgentContext,
    auth: &RequestAuth,
) -> (&'static str, String) {
    if let Err(resp) = authorize_request(req, auth) {
        return resp;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/healthz") => handle_get_healthz(ctx),
        ("GET", "/v1/capabilities") => handle_get_capabilities(ctx),
        ("GET", "/") | ("GET", "/v1/status") => handle_get_status(ctx),
        ("GET", "/v1/crash") => handle_get_crash(ctx),
        ("POST", "/v1/crash/upload") => handle_post_crash_upload(ctx),
        ("GET", "/v1/diagnostics/crash") => handle_get_crash_diagnostics(ctx),
        ("GET", "/v1/diagnostics/hardware") => handle_get_hardware_diagnostics(ctx),
        ("GET", "/v1/storage/inspect") => handle_storage_inspect(),
        ("POST", "/v1/storage/plan") => handle_storage_plan(req, ctx),
        ("POST", "/v1/storage/apply") => handle_storage_apply(
            req,
            &ctx.boot_media,
            &ctx.storage_policy,
            &ctx.storage_lock,
            inspect_storage,
            apply_plan_detailed,
        ),
        ("GET", "/v1/boot/status") => {
            let s = crate::state::lock_or_recover(&ctx.status);
            (
                "HTTP/1.1 200 OK",
                serde_json::to_string_pretty(&s.boot).unwrap_or_else(|_| "{}".to_string()),
            )
        }
        ("GET", "/v1/boot/config") => {
            let cfg = crate::state::lock_or_recover(&ctx.boot_ctrl.config).clone();
            let resp = serde_json::json!({
                "persisted": ctx.boot_ctrl.persisted.load(Ordering::Acquire),
                "bootConfig": cfg,
            });
            (
                "HTTP/1.1 200 OK",
                serde_json::to_string_pretty(&resp).unwrap_or_else(|_| "{}".to_string()),
            )
        }
        ("PUT", "/v1/boot/config") => handle_put_boot_config_with_writer(
            &req.body,
            &ctx.boot_media,
            &ctx.storage_lock,
            &ctx.boot_ctrl,
            &ctx.status,
            persist_boot_config_live,
        ),
        ("GET", "/v1/boot/targets") => handle_get_boot_targets(ctx),
        ("POST", "/v1/boot/hold") => handle_post_boot_hold(ctx),
        ("POST", "/v1/boot/target/stage") => handle_post_boot_target_stage(req, ctx),
        ("POST", "/v1/boot/kexec") => handle_post_boot_kexec(req, ctx),
        ("POST", "/v1/power/reset") => handle_post_power_reset(req, ctx),
        ("POST", "/v1/uki/upgrade") => handle_post_uki_upgrade(req, ctx),
        ("POST", "/v1/uki/rollback") => handle_post_uki_rollback(req, ctx),
        _ => (
            "HTTP/1.1 404 Not Found",
            api_error(
                "not_found",
                format!("unknown endpoint: {} {}", req.method, req.path),
            ),
        ),
    }
}

pub(crate) fn handle_storage_apply<FInspect, FApply>(
    req: &HttpRequest,
    boot_media: &BootMediaStatus,
    storage_policy: &StoragePolicy,
    storage_lock: &Arc<Mutex<()>>,
    mut inspect_fn: FInspect,
    mut apply_fn: FApply,
) -> (&'static str, String)
where
    FInspect: FnMut() -> Result<StorageState, String>,
    FApply: FnMut(&StoragePlan, bool) -> ApplyReport,
{
    let intent = match parse_storage_apply_intent(&req.query, &req.headers) {
        Ok(i) => i,
        Err(e) => return ("HTTP/1.1 400 Bad Request", api_error("invalid_request", e)),
    };
    let tpl = match StorageTemplate::parse_str(&req.body) {
        Ok(t) => t,
        Err(e) => {
            return (
                "HTTP/1.1 400 Bad Request",
                api_error("schema_error", e.to_string()),
            );
        }
    };
    if let Err((code, reason)) =
        check_boot_media_allows_target(boot_media, tpl.spec.disk.by_path.as_deref())
    {
        return ("HTTP/1.1 422 Unprocessable Entity", api_error(code, reason));
    }

    if !intent.commit {
        let state = match inspect_fn() {
            Ok(s) => s,
            Err(e) => {
                return (
                    "HTTP/1.1 500 Internal Server Error",
                    api_error("internal_error", e),
                );
            }
        };
        let plan = match plan_storage_with_policy(&tpl, &state, storage_policy) {
            Ok(p) => p,
            Err(e) => {
                return (
                    "HTTP/1.1 422 Unprocessable Entity",
                    api_error(e.error_code(), e.to_string()),
                );
            }
        };
        if let Err((code, reason)) =
            check_boot_media_allows_target(boot_media, Some(&plan.target_disk))
        {
            return ("HTTP/1.1 422 Unprocessable Entity", api_error(code, reason));
        }
        let report = apply_fn(&plan, true);
        let payload = serde_json::json!({
            "outcome": report.outcome,
            "stateDigest": plan.state_digest,
            "planDigest": plan.plan_digest,
            "plan": plan,
            "report": report,
            "state": state,
        });
        return (
            "HTTP/1.1 200 OK",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string()),
        );
    }

    // Serialize live storage mutations; fail fast with 409 Conflict if another
    // storage apply is already in flight.
    let _guard = match storage_lock.try_lock() {
        Ok(g) => g,
        Err(_) => {
            return (
                "HTTP/1.1 409 Conflict",
                api_error(
                    "mutation_in_progress",
                    "another storage apply mutation is already in progress",
                ),
            );
        }
    };

    let live_state = match inspect_fn() {
        Ok(s) => s,
        Err(e) => {
            return (
                "HTTP/1.1 500 Internal Server Error",
                api_error("internal_error", e),
            );
        }
    };
    let live_state_digest = live_state.state_digest();
    let live_plan = match plan_storage_with_policy(&tpl, &live_state, storage_policy) {
        Ok(p) => p,
        Err(e) => {
            return (
                "HTTP/1.1 422 Unprocessable Entity",
                api_error(e.error_code(), e.to_string()),
            );
        }
    };
    if let Err((code, reason)) =
        check_boot_media_allows_target(boot_media, Some(&live_plan.target_disk))
    {
        return ("HTTP/1.1 422 Unprocessable Entity", api_error(code, reason));
    }

    let state_mismatch = intent
        .state_digest
        .as_deref()
        .is_some_and(|expected| expected != live_state_digest);
    let plan_mismatch = intent
        .plan_digest
        .as_deref()
        .is_some_and(|expected| expected != live_plan.plan_digest);

    if state_mismatch || plan_mismatch {
        let payload = serde_json::json!({
            "code": "state_drift",
            "error": "storage state or plan drifted since inspection; re-inspect and re-plan before applying",
            "details": {
                "expectedStateDigest": intent.state_digest,
                "actualStateDigest": live_state_digest,
                "expectedPlanDigest": intent.plan_digest,
                "actualPlanDigest": live_plan.plan_digest,
            },
            "expectedStateDigest": intent.state_digest,
            "actualStateDigest": live_state_digest,
            "expectedPlanDigest": intent.plan_digest,
            "actualPlanDigest": live_plan.plan_digest,
        });
        return (
            "HTTP/1.1 409 Conflict",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string()),
        );
    }

    let report = apply_fn(&live_plan, false);
    let post_state = inspect_fn().ok();
    let post_state_digest = post_state.as_ref().map(StorageState::state_digest);
    let payload = serde_json::json!({
        "outcome": report.outcome,
        "stateDigest": post_state_digest.unwrap_or_else(|| live_plan.state_digest.clone()),
        "planDigest": live_plan.plan_digest,
        "plan": live_plan,
        "report": report,
        "state": post_state,
        "error": report.error,
    });
    let status_line = match report.outcome {
        ApplyOutcome::Committed | ApplyOutcome::Preview => "HTTP/1.1 200 OK",
        ApplyOutcome::PartialFailure => "HTTP/1.1 500 Internal Server Error",
    };
    (
        status_line,
        serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_string()),
    )
}
