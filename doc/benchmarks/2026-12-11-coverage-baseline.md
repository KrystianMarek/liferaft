# Workspace Test Coverage Baseline (`llvm-cov`) — 2026-12-11

**Ticket:** `liferaft-refine-test-gaps` (Epic `liferaft-refine`)
**Date:** 2026-12-11
**Tooling:** `scripts/coverage.sh` (`mise exec -- cargo llvm-cov --workspace --summary-only`) + `factory-gate` `v0.2.0` (`policy.toml` floor: `55.0%`)

## Summary

| Metric | Before (`8142d1e`) | After (`liferaft-refine-test-gaps`) | Delta |
|---|---:|---:|---:|
| Workspace lines covered (macOS host) | `58.72%` (`9,009 / 15,341`) | `62.50%` (`10,098 / 16,158`) | `+3.78 pp` |
| Workspace regions covered (macOS host) | `58.77%` (`9,341 / 15,893`) | `62.21%` (`10,419 / 16,747`) | `+3.44 pp` |
| Workspace functions executed (macOS host) | `48.64%` (`572 / 1,176`) | `52.12%` (`627 / 1,203`) | `+3.48 pp` |
| Isolated Linux `aarch64` container `R2` (`factory-gate`) | — | `61.7%` (floor `55.0%`, `PASS`) | — |
| Total workspace Rust tests passing | `103` | `118` | `+15` |

> **Note on macOS vs Linux container denominator:** Linux `R2` compiles Linux-only `#[cfg(target_os = "linux")]` syscall wrappers (`crates/liferaft-core/src/sys.rs`, `kexec_load_arm64_native`, and `liferaft-crashloader` `run_preinit`), which are exercised by the live QEMU UEFI E2E suites rather than host unit tests, accounting for the `0.5 pp` difference between host (`62.2%`) and Linux container (`61.7%`).

## High-Blast-Radius Module Improvements

| File | Before (Lines) | After (Lines) | Delta | Focus of Added Tests |
|---|---:|---:|---:|---|
| `crates/liferaft-crashloader/src/main.rs` | `0.00%` (0 tests) | `60.53%` (6 tests) | `+60.53 pp` | CLI flag parsing & error paths, `liferaft-preinit` argv0 detection, exact `/proc/cmdline` token matching, source OS detection precedence, default/override crash context JSON + `newc` CPIO overlay, `arm_from_uki` missing/invalid PE errors |
| `crates/liferaft-core/src/storage/schema.rs` | `61.94%` | `92.52%` | `+30.58 pp` | JSON parsing, `GiB`/`MiB`/`TiB`/`B`/`%VG`/`%FREE` size expressions, marker path traversal rejection, all template `validate()` invariants |
| `crates/liferaft-agent/src/http/auth.rs` | `83.46%` | `98.43%` (`100%` fns) | `+14.97 pp` | Exhaustive RBAC route matrix, `X-Liferaft-Confirm` & `confirm=1/true` escalation, `404`/`405`, `resolve_api_auth_mode` fail-closed on partial/corrupt PKI in both `dev` and `prod` |
| `crates/liferaft-agent/src/http/parser.rs` | `71.15%` | `79.62%` | `+8.47 pp` | `parse_storage_apply_intent` duplicate params, invalid booleans/SHA-256, query vs header digest conflicts, uppercase hex normalization |
| `crates/liferaft-agent/src/tls.rs` | `86.39%` | `94.74%` | `+8.35 pp` | `discover_tls_bundle` ESP vs initramfs precedence and fail-closed on partial bundles, `build_mtls_server_config` invalid/mismatched PEMs, ASN.1 DER TLV & BMPString edge cases |
| `crates/liferaft-core/src/kexec.rs` | `78.79%` | `84.79%` | `+6.00 pp` | `plan_arm64_kexec_layout` invalid page size, >2 MiB DTB rejection, initrd-less layout, `>= 4 GiB` RAM fallback, tight-hole slack fallback, `parse_iomem_free_ram` multi-exclusion parsing |
| `crates/liferaft-core/src/storage/plan.rs` | `83.26%` | `86.67%` | `+3.41 pp` | `%VG` sizing + deterministic `plan_digest`, server-side `protected_disks`, `ResizePolicy::GrowOnly`/`Fixed`, `StorageError::error_code` mappings |
| `crates/liferaft-core/src/fdt.rs` | `89.70%` | `91.15%` | `+1.45 pp` | Truncated FDT header rejections, 1-cell <-> 2-cell `reg` & `size` conversions + overflow checks, corrupt DTB safety |

## Full Per-File Breakdown (After, macOS Host `scripts/coverage.sh`)

| File | Regions | Cover | Functions | Executed | Lines | Cover |
|---|---:|---:|---:|---:|---:|---:|
| `liferaft-agent/src/boot.rs` | 1394 | 32.28% | 144 | 29.17% | 1356 | 32.60% |
| `liferaft-agent/src/console.rs` | 123 | 50.41% | 10 | 30.00% | 118 | 54.24% |
| `liferaft-agent/src/http/auth.rs` | 91 | 97.80% | 10 | 100.00% | 127 | 98.43% |
| `liferaft-agent/src/http/mod.rs` | 149 | 68.46% | 10 | 80.00% | 134 | 69.40% |
| `liferaft-agent/src/http/parser.rs` | 242 | 79.34% | 19 | 63.16% | 260 | 79.62% |
| `liferaft-agent/src/http/routes.rs` | 662 | 53.93% | 40 | 37.50% | 556 | 48.38% |
| `liferaft-agent/src/installer.rs` | 246 | 0.00% | 15 | 0.00% | 264 | 0.00% |
| `liferaft-agent/src/main.rs` | 249 | 0.00% | 26 | 0.00% | 230 | 0.00% |
| `liferaft-agent/src/network.rs` | 708 | 9.18% | 52 | 11.54% | 666 | 12.16% |
| `liferaft-agent/src/orchestrator.rs` | 373 | 0.00% | 13 | 0.00% | 289 | 0.00% |
| `liferaft-agent/src/state.rs` | 150 | 19.33% | 17 | 29.41% | 194 | 19.59% |
| `liferaft-agent/src/tests.rs` | 1418 | 98.52% | 57 | 75.44% | 1337 | 98.58% |
| `liferaft-agent/src/tls.rs` | 554 | 92.06% | 32 | 78.12% | 570 | 94.74% |
| `liferaft-core/src/boot_config.rs` | 281 | 66.19% | 33 | 48.48% | 281 | 72.60% |
| `liferaft-core/src/boot_target.rs` | 967 | 61.53% | 55 | 50.91% | 1049 | 60.06% |
| `liferaft-core/src/bootstrap.rs` | 1247 | 66.48% | 90 | 55.56% | 1292 | 63.16% |
| `liferaft-core/src/cpio.rs` | 144 | 98.61% | 4 | 100.00% | 112 | 98.21% |
| `liferaft-core/src/esp.rs` | 975 | 62.67% | 102 | 55.88% | 875 | 62.86% |
| `liferaft-core/src/fdt.rs` | 1162 | 90.71% | 75 | 90.67% | 949 | 91.15% |
| `liferaft-core/src/gpt.rs` | 627 | 78.79% | 44 | 63.64% | 485 | 80.82% |
| `liferaft-core/src/ipxe.rs` | 409 | 80.20% | 23 | 86.96% | 420 | 79.29% |
| `liferaft-core/src/kexec.rs` | 665 | 86.17% | 47 | 70.21% | 526 | 84.79% |
| `liferaft-core/src/storage/apply.rs` | 907 | 15.33% | 53 | 11.32% | 838 | 16.83% |
| `liferaft-core/src/storage/inspect.rs` | 752 | 52.39% | 59 | 35.59% | 676 | 47.78% |
| `liferaft-core/src/storage/mod.rs` | 12 | 0.00% | 1 | 0.00% | 8 | 0.00% |
| `liferaft-core/src/storage/plan.rs` | 1216 | 87.17% | 83 | 81.93% | 1403 | 86.67% |
| `liferaft-core/src/storage/schema.rs` | 361 | 90.30% | 34 | 88.24% | 588 | 92.52% |
| `liferaft-core/src/sys.rs` | 18 | 0.00% | 4 | 0.00% | 20 | 0.00% |
| `liferaft-core/src/uki.rs` | 224 | 83.48% | 14 | 71.43% | 155 | 78.06% |
| `liferaft-crashloader/src/main.rs` | 421 | 58.91% | 37 | 51.35% | 380 | 60.53% |
| **TOTAL** | **16747** | **62.21%** | **1203** | **52.12%** | **16158** | **62.50%** |

## Live QEMU UEFI E2E Verification (`aarch64`, Rebuilt Dev & Prod UKIs)

The Linux PID 1 / syscall / LVM / crashkernel modules (`installer.rs`, `main.rs`, `orchestrator.rs`, `storage/apply.rs`, `sys.rs`) were verified end-to-end on real `aarch64` QEMU AAVMF UEFI against freshly built `liferaft-dev.efi` and `liferaft-prod.efi`:

- `make test-qemu-bootloader ARCH=aarch64` — **PASS** (Scenarios A, B, C, D: Smee HTTP `200`, Smee HTTP `403` local fallback, countdown + `/v1/boot/hold` + reboot persistence + expiry, atomic one-shot `nextBoot`).
- `make test-qemu-prod-mtls ARCH=aarch64` — **PASS** (Phases A, B, C: fail-closed without PKI, ESP mTLS + RBAC, embedded initramfs PKI).
- `make test-qemu-lvm ARCH=aarch64` — **PASS** (Scenario 1 Generic Full-LVM + OS positioning + ext4 shrink/rebalance + XFS shrink rejection + 2G→3G expansion + cold UEFI reboot; Scenario 2 Talos v1.9.5 Hybrid GPT+LVM; bit-for-bit ESP SHA-256 verified throughout).
- `make test-qemu-crash-generic ARCH=aarch64` — **PASS** (`liferaft-crashloader` armed `kexec_crash_loaded=1`, sysrq panic recovered into `mode=crash` with valid `1.95 GB` ELF `/proc/vmcore` and `crash-context.json`).

## Related

- Plan: [2026-12-11-codebase-audit-and-refinement.md](../plans/2026-12-11-codebase-audit-and-refinement.md) (`liferaft-refine`)
- Engineering baseline: [2026-12-11-ai-assisted-engineering-integration.md](../plans/2026-12-11-ai-assisted-engineering-integration.md) (`liferaft-eng-baseline`)
- Wiki hub: [Overview](../overview.md) · [Index](../index.md) · [Status](../status.md) · [Log](../log.md)
