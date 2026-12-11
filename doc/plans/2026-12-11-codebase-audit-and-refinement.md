# Plan: CodeGraph-Driven Codebase Refinement, Safety Hardening & Build Cleanup

**Status:** Complete
**Epic:** `liferaft-refine`
**Date:** 2026-12-11

## Objective

Use our working hardware checkpoint (Phase 0 spikes + RPi 5 `arm64` UEFI & Talos v1.14.7 native `SYS_kexec_load` verified) to pay down structural debt surfaced by a `codegraph` + static codebase audit across all 20 Rust files (27,973 LOC), `api/v1/`, and 20 shell scripts — **without regressing any working `x86_64` or `arm64` hardware/QEMU path**.

## CodeGraph & Static Audit Findings

Every target below was directly observed in the repository at `9961074`:

### 1. Structural Complexity & Monolithic Files

- **`crates/liferaft-agent/src/main.rs` is 5,524 lines** mixing PID 1 early Linux init, console/TTY rendering, destructive USB auto-installer, startup boot/Smee/countdown orchestration, raw HTTP framing parser, bounded connection pool, mTLS/RBAC auth, 15 REST route handlers, wired/Wi-Fi/Dropbear networking, and inline tests.
- **Largest production functions:**
  - `plan_storage_with_policy()` — **662 lines** (`crates/liferaft-core/src/storage/plan.rs:268`)
  - `handle_http_request()` — **373 lines** (`crates/liferaft-agent/src/main.rs:2617`)
  - `spawn_startup_boot_sequence()` — **331 lines** (`crates/liferaft-agent/src/main.rs:1149`)
  - `execute_action()` — **318 lines** (`crates/liferaft-core/src/storage/apply.rs:308`)
  - `main()` — **265 lines** (`crates/liferaft-agent/src/main.rs:246`)
  - `collect_source_assets_from_dir()` — **256 lines** (`crates/liferaft-core/src/bootstrap.rs:326`)
  - `evaluate()` — **237 lines** (`crates/liferaft-core/src/ipxe.rs:96`)
  - `run_usb_installer()` — **233 lines** (`crates/liferaft-agent/src/main.rs:780`)
- **Clippy suppressions:** **10 `#[allow(clippy::too_many_arguments)]`** (6 in `agent/main.rs`, 2 in `agent/boot.rs`, 1 in `boot_target.rs`, 1 in `storage/plan.rs`) and **1 `#[allow(deprecated)]`** (`crates/liferaft-agent/src/tls.rs:112`).

### 2. PID 1 Panic Risk & `unsafe` Hygiene

- **83 non-test `.unwrap()` / `.expect()` calls** across production code:
  - ~45 `Mutex::lock().unwrap()` calls in `liferaft-agent` — if any worker thread panics while holding `AgentStatus` or `BootController`, a subsequent `.lock().unwrap()` panics **PID 1**, immediately crashing the Linux kernel!
  - `header_end.unwrap()` in HTTP parsing (`agent/main.rs:1721`), `CString::new(...).unwrap()` in 4 files, and 16 `try_into().unwrap()` calls in `gpt.rs`.
- **27 `unsafe` blocks** across 9 files (`kexec.rs` 8, `agent/main.rs` 4, `esp.rs` 3, `storage/apply.rs` 3, `boot_target.rs` 2, `bootstrap.rs` 2, `gpt.rs` 2, `crashloader/main.rs` 2, `boot_config.rs` 1) without uniform `// SAFETY:` invariants or workspace `clippy::undocumented_unsafe_blocks` enforcement.

### 3. Test Coverage Gaps (CodeGraph Blast-Radius Analysis)

- **`crates/liferaft-crashloader` has 0 unit tests.**
- **High-blast-radius symbols with zero test callers within 3 hops:**
  - API & Auth: `handle_api_connection`, `handle_http_request`, `required_role_for_route`, `ApiRole`, `discover_tls_bundle`
  - Networking: `configure_network`
  - Storage: `inspect_storage`, `plan_storage_with_policy`
  - Boot / FDT / `kexec`: `merge_live_board_fdt`, `kexec_load_with_dtb_and_boot`, `arm_from_uki`

### 4. API Contract, Dependency & Build Automation Drift

- **OpenAPI / JSON Schema drift:** `api/v1/openapi.yaml` and `api/v1/schemas/boot-target.v1alpha1.schema.json` (`additionalProperties: false`) are missing the optional `dtb` / `dtbUrl` / `dtbSha256` fields added in `28822ff` (`liferaft-per-target-dtb`).
- **Duplicate YAML dependency:** `liferaft-core` uses `serde_yaml_ng = "0.10"`, while `liferaft-agent` `[dev-dependencies]` still pulls deprecated `serde_yaml = "0.9"`.
- **Redundant `kexec-tools` bundling candidate:** `scripts/build-uki.sh:322` still bundles `/sbin/kexec` on `aarch64` despite `9c5277d` moving `aarch64` to native Rust `SYS_kexec_load`.
- **Build & script drift:** 8 QEMU E2E scripts duplicate OVMF/AAVMF lookup, serial polling, HTTP waits, and cleanup traps; `Makefile` `help` omits `test-qemu-usb-install` and `test-qemu-boot-target`; `tools/builder/Dockerfile:45` uses unpinned `--default-toolchain stable`.

## Scope & Hard Invariants

### Hard Invariants (Must NOT Break)

- **Zero regressions to external REST API wire formats, status codes, RBAC roles, or `BootTargetManifest` / `boot-config.json` on-disk schemas.**
- **Preserve CaptainOS containerd built-in kernel configs in `scripts/build-rpi5-artifacts.sh:241-262`** (required until `liferaft-native-tink-agent` lands).
- **Preserve RPi 5 `arm64` boot path** (`fdt.rs` RP1 `arm,sbsa-uart` rewrite, `kexec.rs` `adjust_cmdline_for_dtb`, native `SYS_kexec_load`, `nr_cpus=1`, `crashkernel=512M`) and ThinkPad T490s `x86_64` boot/crash paths.

### Target Module Layout for `crates/liferaft-agent/src/`

```
crates/liferaft-agent/src/
├── main.rs          # PID 1 early init, --contract-check CLI, startup wiring (~250-350 LOC)
├── boot.rs          # Existing HTTP streaming downloader + Smee probe (cleaned of too_many_arguments)
├── tls.rs           # Existing mTLS ServerConfig + OU RBAC (deprecated allow audited)
├── state.rs         # AgentStatus, BootController, NetworkStatus, CrashReport, poison-safe lock helpers
├── console.rs       # TTY0/serial banners, USB installer warning screen, fast /sys/block summary
├── installer.rs     # Destructive USB-to-internal auto-installer & disk inspection helpers
├── orchestrator.rs  # Startup boot sequence, Smee allowPXE decision matrix, countdown, boot-config persistence
├── network.rs       # Wired/Wi-Fi discovery, udhcpc, wpa_supplicant + log sanitizer, static IPv4, Dropbear
└── http/
    ├── mod.rs       # Bounded connection pool (MAX_CONCURRENT_API_CONNS), listener, TLS accept
    ├── parser.rs    # Strict HTTP/1.1 framing parser (64 KiB header / 256 KiB body limits)
    ├── auth.rs      # ApiAuthMode, RequestAuth, required_role_for_route, authorize_request
    └── routes.rs    # Per-domain route handlers (status, boot, storage, diagnostics, power)
```

## Tasks & `bd` Ticket Breakdown

| Ticket ID | Priority | Blocked By | Scope |
|---|---|---|---|
| `liferaft-refine` | P2 (epic) | — | Parent epic for CodeGraph-driven codebase refinement & hardening |
| `liferaft-refine-api-deps` | P2 | — | Sync `api/v1/openapi.yaml` + `boot-target.v1alpha1.schema.json` + fixtures with `dtb` fields + schema-lockstep test; replace deprecated `serde_yaml` with `serde_yaml_ng`; audit `tls.rs:112` `#[allow(deprecated)]`; audit `aarch64` `/sbin/kexec` bundling in `scripts/build-uki.sh` |
| `liferaft-refine-agent-split` | P2 | `liferaft-eng-baseline-taxonomy` | Decompose 5,524-line `liferaft-agent/src/main.rs` into `state.rs`, `console.rs`, `installer.rs`, `orchestrator.rs`, `network.rs`, `http/{mod,parser,auth,routes}.rs`; eliminate all 8 `too_many_arguments` allows in `liferaft-agent` |
| `liferaft-refine-core-decomplex` | P2 | `liferaft-eng-baseline-taxonomy` | Decompose `plan_storage_with_policy` (662 LOC), `execute_action` (318 LOC), `collect_source_assets_from_dir` (256 LOC), and `ipxe::evaluate` (237 LOC); eliminate `too_many_arguments` allows in `storage/plan.rs` and `boot_target.rs` |
| `liferaft-refine-panic-unsafe` | P2 | `liferaft-refine-agent-split` | Eliminate PID 1 `.unwrap()`/`.expect()` panic paths (poison-safe mutex helper for ~45 locks, checked HTTP parser, `CString`, `gpt.rs` slice conversions); wrap repeated syscalls and document all 27 `unsafe` blocks with `// SAFETY:` + enable `clippy::undocumented_unsafe_blocks` |
| `liferaft-refine-test-gaps` | P2 | `liferaft-refine-agent-split`, `liferaft-refine-core-decomplex` | Add `liferaft-crashloader` unit tests (0 -> comprehensive), HTTP/RBAC/framing tests, storage planner edge/property tests, and FDT/`kexec` property/regression tests; record measured `llvm-cov` baseline in `doc/benchmarks/` |
| `liferaft-refine-build-scripts` | P2 | — | `shellcheck` pass over all 20 scripts; extract shared `scripts/lib/qemu-common.sh` across `test-qemu-*.sh`; pin Rust toolchain version in `tools/builder/Dockerfile`; sync `Makefile` `help` targets |

## Milestones

1. **M1 — Hygiene & Build Automation (`-api-deps`, `-build-scripts`):** Can start immediately in parallel with `liferaft-eng-baseline`. Zero API schema drift, zero deprecated `serde_yaml`, clean `shellcheck`, shared QEMU test lib, pinned builder toolchain.
2. **M2 — Structural Decomposition (`-agent-split`, `-core-decomplex`):** Runs behind `factory-gate` `R1`/`R2` safety net. No single file > ~800 LOC, no prod function > ~120 LOC without justification, zero `#[allow(clippy::too_many_arguments)]`.
3. **M3 — PID 1 Panic & `unsafe` Hardening (`-panic-unsafe`):** Zero lock-poisoning `.unwrap()` calls in PID 1 agent paths; every `unsafe` block wrapped/documented and enforced by Clippy.
4. **M4 — High-Blast-Radius Test Hardening (`-test-gaps`):** `liferaft-crashloader` tested, HTTP/RBAC/storage/FDT/kexec blast-radius gaps closed, `llvm-cov` baseline documented, and QEMU E2E regression suite verified on `aarch64` + `x86_64`.

## Dependencies

- `liferaft-eng-baseline-taxonomy` blocks `-agent-split` and `-core-decomplex` so major structural refactors execute under active `factory-gate` verification and falsifiability probing.
- `-api-deps` and `-build-scripts` have no blockers and can execute immediately or in parallel worktrees.

## Success Criteria

- `make lint`, `make test-unit`, `factory-gate verify --tier R1`, `factory-gate probe`, and `./ci/verify-isolated.sh R2` all pass with zero warnings.
- `crates/liferaft-agent/src/main.rs` is decomposed into focused modules; zero `#[allow(clippy::too_many_arguments)]` remain in the workspace.
- Zero `Mutex::lock().unwrap()` in `liferaft-agent` production code; `clippy::undocumented_unsafe_blocks` passes across all 3 crates.
- `api/v1/openapi.yaml` and `api/v1/schemas/boot-target.v1alpha1.schema.json` match Rust structs (verified by automated contract test).
- `liferaft-crashloader` has passing unit tests, and workspace `llvm-cov` baseline is recorded in `doc/benchmarks/`.
- Live QEMU E2E regression run (`test-qemu-bootloader`, `test-qemu-prod-mtls`, `test-qemu-lvm`, `test-qemu-crash-generic`) passes after decomposition and script cleanup.

## Related

- Companion plan: [2026-12-11-ai-assisted-engineering-integration.md](2026-12-11-ai-assisted-engineering-integration.md) (`liferaft-eng-baseline`)
- Architecture reference: [control-plane.md](../architecture/control-plane.md) · [arm64-kexec-and-fdt.md](../architecture/arm64-kexec-and-fdt.md)
- Wiki hub: [Overview](../overview.md) · [Index](../index.md) · [Status](../status.md) · [Log](../log.md)
