# Plan: Integrate `ai-assisted-engineering` (`factory-gate`) Baseline & Isolated CI

**Status:** Planning
**Epic:** `liferaft-eng-baseline`
**Date:** 2026-12-11

## Objective

Adopt the standardized [`ai-assisted-engineering`](/Users/krystian/Development/ai-assisted-engineering) baseline (Rust profile + `factory-gate` `v0.2.0` policy-as-code verification engine) into `liferaft` at our current working checkpoint (Phase 0 + RPi 5 `arm64` native `SYS_kexec_load` into Talos v1.14.7 verified on physical hardware).

Doing this **before** the codebase refinement refactor (`liferaft-refine`) gives every subsequent change an automated, non-vacuous verification harness with Evidence Envelopes, Policy Decision Records, coverage measurement, secret scanning, SBOM provenance, lockfile integrity, seeded-defect falsification probing (`PASS -> FAIL -> PASS`), and ephemeral non-root container CI.

## Current Baseline & Adaptation Findings

Audit of `liferaft` against `ai-assisted-engineering` (`profiles/rust/` and `profiles/_shared/`):

| Surface | `ai-assisted-engineering` template | `liferaft` adaptation required |
|---|---|---|
| Workspace layout | Single crate (`src/lib.rs`, `src/main.rs`) | 3-crate Cargo workspace (`liferaft-core`, `liferaft-agent`, `liferaft-crashloader`) with `#[cfg(target_os = "linux")]` code; all Cargo commands must use `--workspace --locked` |
| Artifact & CLI contract | Single binary `dist/<name>` printing JSON checked against `schemas/cli-contract.schema.json` | Add deterministic non-PID-1 CLI mode (`liferaft-agent --contract-check`) emitting capability/version JSON validated against `api/v1/schemas/capabilities.v1.schema.json` (or `schemas/cli-contract.schema.json`), staged as `dist/liferaft-agent` |
| Coverage (`scripts/coverage.sh`) | Single-crate binary glob (`{{PACKAGE_NAME}}-*`) | Workspace-wide `llvm-profdata` / `llvm-cov` collection across `liferaft_core-*`, `liferaft_agent-*`, `liferaft_crashloader-*`, and integration test binaries; works on macOS dev host and Linux CI container |
| Threat model (`THREAT_MODEL.md`) | Generic CLI STRIDE starter | Tailor to `liferaft` real trust boundaries: UEFI/UKI boot chain, `kexec_file_load`/`SYS_kexec_load`, `crashkernel` `/proc/vmcore`, mTLS + RFC 5280 `OU` RBAC (`readonly`/`bmc-automation`/`admin`), Partition 1 ESP attestation, destructive USB auto-installer, LVM/GPT writes, and `.secret/wifi` PSK handling |
| Large / sensitive untracked dirs | `factory-gate` `security.py` `SKIP_DIRS` and `probe.py` `IGNORE_COPY_PATTERNS` only skip standard caches (`target`, `build`, `.git`, `.venv`, etc.) | **Critical catch:** `liferaft` has `external/` (13 GiB upstream clones with test PEM keys), `.cache/` (217 MiB), `.secret/` (real Wi-Fi creds), `.codegraph/`, and `.beads/`. Direct host `rglob("*")` or `shutil.copytree` would scan/copy 13+ GiB and trip false-positive secret findings. Exclude all of these in `ci/verify-isolated.sh` tar stream AND provide a clean git-tracked staging wrapper (or upstream `exclude_dirs` support in `factory-gate`) for host `R1`/`probe` runs |
| Host toolchain | `rustc`, `mise`, `uv`, `docker` | Already installed (`rustc 1.100.1`, `mise`, `uv`, `docker 29.10.0`). Install `factory-gate` CLI from local wheel (`engine/factory-gate/dist/factory_gate-0.2.0-py3-none-any.whl` via `uv tool install`), `llvm-tools-preview` rustup component, and optional `cargo-audit` |
| Toolchain version pinning | `mise.toml` + `ci/Containerfile` pinned to `1.86` | Align pinned Rust version across `mise.toml`, `ci/Containerfile`, and `tools/builder/Dockerfile` (currently floating `--default-toolchain stable`) once verified against `Cargo.lock` v4 and all workspace dependencies |

## Scope

### Included

- Policy & governance overlay: `AGENTS.engineering.md`, domain-specific `THREAT_MODEL.md`, `mise.toml`, `.gitignore` additions (`.factory-gate/`, `dist/`), `.template-manifest.json`.
- `factory-gate` configuration & workspace tooling: `gate.toml`, `liferaft-agent --contract-check` (non-PID-1 deterministic JSON contract mode), workspace `scripts/coverage.sh`, and `[probe]` configuration targeting a real `liferaft-core` safety invariant.
- Complete `factory-gate` test taxonomy across the Rust workspace (`unit_`, `component_`, `functional_`, `acceptance_`, `regression_`, `property_`, `fuzz_`, `benchmark_and_performance_`, `integration_`) with real assertions and zero vacuous passes.
- Isolated container verification & CI automation: `ci/Containerfile`, `ci/container-prepare.sh`, `ci/verify-isolated.sh`, `.forgejo/workflows/ci.yml`, and `Makefile` integration (`verify`, `verify-r2`, `probe`, `coverage`, `audit`, `lint-all`).

### Excluded

- Modifying `liferaft` runtime boot/kexec/storage/API behavior (covered by `liferaft-refine` and feature tickets).
- Replacing QEMU UEFI E2E tests (`test-qemu-*.sh`) — `factory-gate` complements them as the fast, deterministic software verification gate; QEMU E2E remains available via `Makefile` and optional CI triggers.
- Modifying `ai-assisted-engineering` itself (unless we decide to upstream a small `exclude_dirs` enhancement for `security.py` / `probe.py` as a separate follow-up in that repo).

## Tasks & `bd` Ticket Breakdown

| Ticket ID | Priority | Blocked By | Scope |
|---|---|---|---|
| `liferaft-eng-baseline` | P1 (epic) | — | Parent epic tracking full `ai-assisted-engineering` adoption |
| `liferaft-eng-baseline-policy` | P1 | — | Add `AGENTS.engineering.md`, `liferaft`-specific `THREAT_MODEL.md`, `mise.toml`, `.gitignore` updates, and `.template-manifest.json` |
| `liferaft-eng-baseline-gate` | P1 | `-policy` | Author workspace `gate.toml`, add `liferaft-agent --contract-check` JSON contract + schema, adapt `scripts/coverage.sh` for 3-crate workspace, configure `[probe]` invariant, and solve `external/`/`.secret/`/`.cache/` staging for host runs |
| `liferaft-eng-baseline-taxonomy` | P1 | `-gate` | Implement non-vacuous workspace tests covering all `factory-gate` taxonomy categories (`unit_`, `component_`, `functional_`, `acceptance_`, `regression_`, `property_`, `fuzz_`, `benchmark_and_performance_`, `integration_`) and verify `factory-gate probe` (`PASS -> FAIL -> PASS`) + `R1` pass |
| `liferaft-eng-baseline-ci` | P1 | `-taxonomy` | Add `ci/Containerfile`, `ci/container-prepare.sh`, `ci/verify-isolated.sh` (with `liferaft` tar excludes), `.forgejo/workflows/ci.yml`, and `Makefile` targets (`verify`, `verify-r2`, `probe`, `coverage`, `audit`, `lint-all`) |

## Milestones

1. **M1 — Governance & Toolchain Baseline (`-policy`):** `AGENTS.engineering.md`, real `THREAT_MODEL.md`, `mise.toml`, and `.gitignore` committed; `factory-gate` CLI + `llvm-tools-preview` verified on host.
2. **M2 — Workspace Gate & Coverage (`-gate`):** `gate.toml`, `liferaft-agent --contract-check`, and `scripts/coverage.sh` produce valid JSON contract output and workspace `llvm-cov` coverage report on macOS and Linux.
3. **M3 — Non-Vacuous Taxonomy & Falsification Probe (`-taxonomy`):** Every `factory-gate` test category executes real `liferaft` assertions; `factory-gate probe` proves `PASS -> FAIL -> PASS`; `R1` Policy Decision Record exits `0` (`accepted`).
4. **M4 — Isolated `R2` Container & CI Workflow (`-ci`):** `./ci/verify-isolated.sh R2` passes cleanly inside an ephemeral non-root container (`--cap-drop=ALL`, `no-new-privileges`) without touching `external/`/`.secret/`/`build/`, and `.forgejo/workflows/ci.yml` + `Makefile` targets are wired.

## Dependencies

- Local wheel `/Users/krystian/Development/ai-assisted-engineering/engine/factory-gate/dist/factory_gate-0.2.0-py3-none-any.whl` (or published `factory-gate` package in CI).
- Docker daemon running locally for `M4` (`./ci/verify-isolated.sh R2`).
- `rustup component add llvm-tools-preview` on host (included in `ci/Containerfile` for CI).

## Success Criteria

- `factory-gate verify --tier R1` (via clean staged root or `mise run verify`) returns exit `0` with `decision = "accepted"` and persists a redacted Evidence Envelope + CycloneDX SBOM under `.factory-gate/evidence/`.
- `factory-gate probe` returns exit `0` confirming seeded defect detection (`PASS -> FAIL -> PASS`).
- `./ci/verify-isolated.sh R2 <intent>` returns exit `0` inside a non-root container (`--cap-drop=ALL`, `no-new-privileges`) in bounded time without copying `external/`, `build/`, `.cache/`, or `.secret/`.
- `scripts/coverage.sh` reports non-zero line/region coverage across `liferaft-core`, `liferaft-agent`, and `liferaft-crashloader`.
- All existing checks (`make lint`, `make test-unit`, `pre-commit run --all-files`) remain green.

## Related

- Companion plan: [2026-12-11-codebase-audit-and-refinement.md](2026-12-11-codebase-audit-and-refinement.md) (`liferaft-refine`)
- Wiki hub: [Overview](../overview.md) · [Index](../index.md) · [Status](../status.md) · [Log](../log.md)
- Upstream baseline: `/Users/krystian/Development/ai-assisted-engineering`
