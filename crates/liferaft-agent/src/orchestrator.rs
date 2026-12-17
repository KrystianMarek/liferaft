use crate::boot::{
    execute_ipxe_kexec, execute_ipxe_kexec_with_spec, execute_local_kexec, probe_ipxe_script,
    resolve_ipxe_chain_from_initial, resolve_local_from_boot_entry, BootInFlightGuard,
    IpxeProbeOutcome, IpxeRunOutcome, ResolvedKexecPlan, ResolvedLocalKexec,
};
use crate::console::write_console;
use crate::state::{persist_boot_config_live, AgentContext};
use liferaft_core::boot_config::{expand_boot_url, BootTargetEntry, BootTargetMode};
use std::thread;
use std::time::Duration;

fn mark_boot_error(ctx: &AgentContext, err: String) {
    let mut s = crate::state::lock_or_recover(&ctx.status);
    s.state = format!("error:{err}");
    s.boot.mark_failed(err);
}

fn mark_boot_ready_held(ctx: &AgentContext) {
    let mut s = crate::state::lock_or_recover(&ctx.status);
    s.state = "ready".to_string();
    s.boot.mark_held();
}

pub(crate) fn run_local_with_countdown(
    local_spec: ResolvedLocalKexec,
    timeout_secs: Option<u64>,
    gen: u64,
    mac: &str,
    ctx: &AgentContext,
) {
    let target_desc = format!("local:{}", local_spec.source.describe());
    let Some(secs) = timeout_secs else {
        println!("[LIFERAFT] AUTO_BOOT_HOLD target={target_desc} reason=timeout-null");
        let mut s = crate::state::lock_or_recover(&ctx.status);
        s.state = "held".to_string();
        s.boot.mark_held();
        ctx.boot_ctrl.countdown.finish(gen);
        return;
    };

    if secs > 0 {
        {
            let mut s = crate::state::lock_or_recover(&ctx.status);
            s.state = format!("countdown:{target_desc}");
            s.boot.mark_countdown("local", &target_desc, secs);
        }
        write_console(&format!(
            "\n[LIFERAFT] AUTO_BOOT_COUNTDOWN remaining={secs}s target={target_desc} (POST /v1/boot/hold to pause)\n"
        ));
        for rem in (1..=secs).rev() {
            if ctx.boot_ctrl.countdown.is_cancelled(gen) {
                println!("[LIFERAFT] AUTO_BOOT_CANCELLED remaining={rem}s target={target_desc}");
                return;
            }
            {
                let mut s = crate::state::lock_or_recover(&ctx.status);
                s.boot.update_countdown(rem);
            }
            if rem != secs && (rem % 5 == 0 || rem <= 5) {
                write_console(&format!(
                    "[LIFERAFT] AUTO_BOOT_COUNTDOWN remaining={rem}s target={target_desc}\n"
                ));
            }
            for _ in 0..10 {
                if ctx.boot_ctrl.countdown.is_cancelled(gen) {
                    println!(
                        "[LIFERAFT] AUTO_BOOT_CANCELLED remaining={rem}s target={target_desc}"
                    );
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
        if ctx.boot_ctrl.countdown.is_cancelled(gen) {
            println!("[LIFERAFT] AUTO_BOOT_CANCELLED remaining=0s target={target_desc}");
            return;
        }
    }

    ctx.boot_ctrl.countdown.finish(gen);
    let Some(_guard) = BootInFlightGuard::try_acquire(&ctx.boot_in_flight) else {
        println!("[LIFERAFT] AUTO_BOOT_SKIPPED reason=boot-already-in-flight");
        return;
    };
    run_boot_plan(ResolvedKexecPlan::Local(local_spec), mac, ctx);
}

fn take_startup_boot_entry(ctx: &AgentContext, mac: &str) -> (BootTargetEntry, Option<u64>, bool) {
    let mut cfg = crate::state::lock_or_recover(&ctx.boot_ctrl.config);
    let timeout = cfg.auto_boot_timeout_secs;
    if let Some(next) = cfg.next_boot.take() {
        let updated = cfg.clone();
        drop(cfg);
        println!(
            "[LIFERAFT] NEXT_BOOT_CONSUMED target={}",
            next.describe(mac, std::env::consts::ARCH)
        );
        if let Err((_, _, e)) = persist_boot_config_live(&ctx.boot_media, &updated) {
            eprintln!("[LIFERAFT] WARN failed to clear nextBoot on ESP: {e}");
        }
        (next, timeout, true)
    } else {
        (cfg.default_target.clone(), timeout, false)
    }
}

fn fallback_local_or_error(
    entry: &BootTargetEntry,
    timeout_secs: Option<u64>,
    gen: u64,
    mac: &str,
    ctx: &AgentContext,
    immediate_reason: Option<&str>,
) {
    match resolve_local_from_boot_entry(entry, &ctx.boot_cfg) {
        Ok(local_spec) => {
            if let Some(reason) = immediate_reason {
                println!(
                    "[LIFERAFT] IPXE_IMMEDIATE_LOCAL_FALLBACK reason={reason} source={}",
                    local_spec.source.describe()
                );
            }
            run_local_with_countdown(local_spec, timeout_secs, gen, mac, ctx);
        }
        Err(err) => {
            ctx.boot_ctrl.countdown.finish(gen);
            eprintln!("[LIFERAFT] ERROR local fallback unavailable: {err}");
            mark_boot_error(ctx, err);
        }
    }
}

fn handle_smee_script_outcome(
    entry: &BootTargetEntry,
    url: &str,
    body: &str,
    timeout_secs: Option<u64>,
    gen: u64,
    mac: &str,
    ctx: &AgentContext,
) {
    let fallback_enabled = entry.fallback_to_local.unwrap_or(false);
    println!("[LIFERAFT] SMEE_PROBE_OK status=200 url={url}");
    {
        let mut s = crate::state::lock_or_recover(&ctx.status);
        s.boot.set_probe_result("http-200");
    }
    match resolve_ipxe_chain_from_initial(url, body, mac, ctx.boot_cfg.download_timeout) {
        Ok(Some(boot_spec)) => {
            ctx.boot_ctrl.countdown.finish(gen);
            let Some(_guard) = BootInFlightGuard::try_acquire(&ctx.boot_in_flight) else {
                return;
            };
            {
                let mut s = crate::state::lock_or_recover(&ctx.status);
                s.state = format!("fetching-ipxe:{url}");
                s.boot.mark_fetching(url);
            }
            let mut on_progress = |phase: &str, bytes: u64| {
                let mut s = crate::state::lock_or_recover(&ctx.status);
                match phase {
                    "fetching" => {
                        if bytes > 0 {
                            s.boot.add_bytes(bytes);
                        } else {
                            s.boot.mark_fetching(url);
                        }
                    }
                    "loading" => {
                        s.state = format!("kexec-loading:{url}");
                        s.boot.mark_loading(None);
                    }
                    "booting" => {
                        s.state = format!("kexec-booting:{url}");
                        s.boot.mark_booting();
                    }
                    _ => {}
                }
            };
            let boot_cfg = ctx.effective_boot_cfg();
            if let Err(err) = execute_ipxe_kexec_with_spec(&boot_spec, &boot_cfg, &mut on_progress)
            {
                eprintln!("[LIFERAFT] ERROR ipxe/kexec failed: {err}");
                drop(_guard);
                if fallback_enabled {
                    if let Ok(local_spec) = resolve_local_from_boot_entry(entry, &ctx.boot_cfg) {
                        let gen2 = ctx.boot_ctrl.countdown.begin();
                        run_local_with_countdown(local_spec, timeout_secs, gen2, mac, ctx);
                        return;
                    }
                }
                mark_boot_error(ctx, err);
            }
        }
        Ok(None) => {
            println!("[LIFERAFT] SMEE_PROBE_EXIT url={url}");
            {
                let mut s = crate::state::lock_or_recover(&ctx.status);
                s.boot.set_probe_result("ipxe-exit");
            }
            if fallback_enabled {
                fallback_local_or_error(entry, Some(0), gen, mac, ctx, Some("ipxe-exit"));
            } else {
                ctx.boot_ctrl.countdown.finish(gen);
                mark_boot_ready_held(ctx);
            }
        }
        Err(err) => {
            eprintln!("[LIFERAFT] ERROR ipxe eval/chain failed: {err}");
            if fallback_enabled {
                if let Ok(local_spec) = resolve_local_from_boot_entry(entry, &ctx.boot_cfg) {
                    run_local_with_countdown(local_spec, timeout_secs, gen, mac, ctx);
                    return;
                }
            }
            ctx.boot_ctrl.countdown.finish(gen);
            mark_boot_error(ctx, err);
        }
    }
}

fn execute_startup_ipxe_entry(
    entry: &BootTargetEntry,
    timeout_secs: Option<u64>,
    gen: u64,
    mac: &str,
    ctx: &AgentContext,
) {
    let raw_url = entry.ipxe_url.clone().unwrap_or_default();
    let expanded = expand_boot_url(&raw_url, mac, std::env::consts::ARCH);
    {
        let mut s = crate::state::lock_or_recover(&ctx.status);
        s.state = format!("probing-ipxe:{expanded}");
        s.boot.mark_probing(&expanded);
    }
    println!("[LIFERAFT] SMEE_PROBE_START url={expanded} mac={mac}");
    let outcome = probe_ipxe_script(&raw_url, mac);
    if ctx.boot_ctrl.countdown.is_cancelled(gen) {
        println!("[LIFERAFT] SMEE_PROBE_CANCELLED_BY_HOLD");
        return;
    }

    let fallback_enabled = entry.fallback_to_local.unwrap_or(false);
    match outcome {
        IpxeProbeOutcome::Script { url, body } => {
            handle_smee_script_outcome(entry, &url, &body, timeout_secs, gen, mac, ctx);
        }
        IpxeProbeOutcome::NotAllowed { url, status: code } => {
            println!(
                "[LIFERAFT] SMEE_PROBE_DENIED status={code} url={url} fallback_local={fallback_enabled}"
            );
            {
                let mut s = crate::state::lock_or_recover(&ctx.status);
                s.boot.set_probe_result(format!("http-{code}"));
            }
            if fallback_enabled {
                let reason = format!("http-{code}");
                fallback_local_or_error(entry, Some(0), gen, mac, ctx, Some(&reason));
            } else {
                ctx.boot_ctrl.countdown.finish(gen);
                mark_boot_ready_held(ctx);
            }
        }
        IpxeProbeOutcome::Unreachable { url, reason } => {
            println!(
                "[LIFERAFT] SMEE_PROBE_UNREACHABLE url={url} reason={reason} fallback_local={fallback_enabled}"
            );
            {
                let mut s = crate::state::lock_or_recover(&ctx.status);
                s.boot.set_probe_result("unreachable");
            }
            if fallback_enabled {
                fallback_local_or_error(entry, timeout_secs, gen, mac, ctx, None);
            } else {
                ctx.boot_ctrl.countdown.finish(gen);
                let mut s = crate::state::lock_or_recover(&ctx.status);
                s.state = format!("error:smee-unreachable:{reason}");
                s.boot.mark_failed(format!("Smee unreachable: {reason}"));
            }
        }
    }
}

pub(crate) fn spawn_startup_boot_sequence(mac: String, ctx: AgentContext) {
    let (entry, timeout_secs, was_next_boot) = take_startup_boot_entry(&ctx, &mac);
    if entry.mode == BootTargetMode::None {
        return;
    }

    let gen = ctx.boot_ctrl.countdown.begin();
    let _ = thread::Builder::new()
        .name("startup-boot".to_string())
        .spawn(move || {
            // Give the HTTP listener a tiny window to bind so /v1/boot/status is immediately reachable.
            thread::sleep(Duration::from_millis(150));
            if ctx.boot_ctrl.countdown.is_cancelled(gen) {
                return;
            }
            println!(
                "[LIFERAFT] STARTUP_BOOT_BEGIN source={} target={} timeout={:?}",
                if was_next_boot {
                    "nextBoot"
                } else {
                    "defaultTarget"
                },
                entry.describe(&mac, std::env::consts::ARCH),
                timeout_secs
            );

            match entry.mode {
                BootTargetMode::None => {
                    ctx.boot_ctrl.countdown.finish(gen);
                }
                BootTargetMode::Local => match resolve_local_from_boot_entry(&entry, &ctx.boot_cfg)
                {
                    Ok(local_spec) => {
                        run_local_with_countdown(local_spec, timeout_secs, gen, &mac, &ctx);
                    }
                    Err(err) => {
                        ctx.boot_ctrl.countdown.finish(gen);
                        eprintln!("[LIFERAFT] ERROR local boot target unavailable: {err}");
                        mark_boot_error(&ctx, err);
                    }
                },
                BootTargetMode::Ipxe => {
                    execute_startup_ipxe_entry(&entry, timeout_secs, gen, &mac, &ctx);
                }
            }
        });
}

pub(crate) fn run_boot_plan(plan: ResolvedKexecPlan, mac: &str, ctx: &AgentContext) {
    match plan {
        ResolvedKexecPlan::Ipxe {
            url,
            dtb_url,
            fallback_local,
        } => {
            {
                let mut s = crate::state::lock_or_recover(&ctx.status);
                s.state = format!("fetching-ipxe:{url}");
                s.boot.mark_fetching(&url);
            }
            let mut on_progress = |phase: &str, bytes: u64| {
                let mut s = crate::state::lock_or_recover(&ctx.status);
                match phase {
                    "fetching" => {
                        if bytes > 0 {
                            s.boot.add_bytes(bytes);
                        } else {
                            s.boot.mark_fetching(&url);
                        }
                    }
                    "loading" => {
                        s.state = format!("kexec-loading:{url}");
                        s.boot.mark_loading(None);
                    }
                    "booting" => {
                        s.state = format!("kexec-booting:{url}");
                        s.boot.mark_booting();
                    }
                    _ => {}
                }
            };
            let boot_cfg = ctx.effective_boot_cfg();
            match execute_ipxe_kexec(&url, dtb_url.as_deref(), mac, &boot_cfg, &mut on_progress) {
                Ok(IpxeRunOutcome::Booted) => {}
                Ok(IpxeRunOutcome::Held) => {
                    if let Some(local_spec) = fallback_local {
                        println!(
                            "[LIFERAFT] IPXE_FALLBACK_LOCAL reason=ipxe-exit source={}",
                            local_spec.source.describe()
                        );
                        run_boot_plan(ResolvedKexecPlan::Local(local_spec), mac, ctx);
                    } else {
                        mark_boot_ready_held(ctx);
                    }
                }
                Err(err) => {
                    eprintln!("[LIFERAFT] ERROR ipxe/kexec failed: {err}");
                    if let Some(local_spec) = fallback_local {
                        println!(
                            "[LIFERAFT] IPXE_FALLBACK_LOCAL reason=ipxe-error source={}",
                            local_spec.source.describe()
                        );
                        run_boot_plan(ResolvedKexecPlan::Local(local_spec), mac, ctx);
                    } else {
                        mark_boot_error(ctx, err);
                    }
                }
            }
        }
        ResolvedKexecPlan::Local(local_spec) => {
            let desc = local_spec.source.describe();
            {
                let mut s = crate::state::lock_or_recover(&ctx.status);
                s.state = format!("verifying-local-boot:{desc}");
                s.boot.mark_verifying(&desc);
            }
            let mut on_phase = |phase: &str, sha: Option<String>| {
                let mut s = crate::state::lock_or_recover(&ctx.status);
                match phase {
                    "verifying" => {
                        s.state = format!("verifying-local-boot:{desc}");
                        s.boot.mark_verifying(&desc);
                    }
                    "loading" => {
                        s.state = format!("kexec-loading-local:{desc}");
                        s.boot.mark_loading(sha);
                    }
                    "booting" => {
                        s.state = format!("kexec-booting-local:{desc}");
                        s.boot.mark_booting();
                    }
                    _ => {}
                }
            };
            let boot_cfg = ctx.effective_boot_cfg();
            if let Err(err) = execute_local_kexec(
                &local_spec,
                &ctx.boot_media,
                &ctx.storage_policy,
                &boot_cfg,
                &mut on_phase,
            ) {
                eprintln!("[LIFERAFT] ERROR local/kexec failed: {err}");
                mark_boot_error(ctx, err);
            }
        }
    }
}
