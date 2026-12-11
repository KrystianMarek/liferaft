# AGENTS.engineering.md

Engineering conventions for **`liferaft`** (profile: `rust`, 3-crate Cargo workspace).
This file complements [`AGENTS.md`](./AGENTS.md) (which owns documentation, LLM Wiki, `bd`, and git completion rules) so engineering guidelines upgrade independently of project-specific governance edits.

## Verification & Quality Gates

- **Toolchain pinning:** Use [`mise`](https://mise.jdx.dev/) (`mise.toml`) for Rust toolchain versions and standard verification tasks.
- **Policy-as-code verification (`factory-gate`):**
  - Local pre-PR verification (Risk Tier `R1`, automatically staging git-tracked files so untracked `external/`/`build/`/`.cache/`/`.secret/` are never scanned or copied):
    ```bash
    ./scripts/run-factory-gate.sh verify --tier R1 --intent <bd-ticket-or-pr-id>
    ```
  - Isolated falsifiability probe (proves tests catch a seeded defect in a temp copy without poisoning host build caches):
    ```bash
    ./scripts/run-factory-gate.sh probe
    ```
  - High-risk (`R2`+) isolated container verification (fail-closed on host; requires non-root ephemeral container):
    ```bash
    ./ci/verify-isolated.sh R2 <bd-ticket-or-pr-id>
    ```
- **Contract:** `factory-gate` prints a single Policy Decision Record JSON object to `stdout`, human-readable progress to `stderr`, and exits `0` (accepted), `1` (rejected), or `2` (blocked / missing tool / unisolated R2).
- **Evidence artifacts:** Persisted under `.factory-gate/evidence/<run-id>/` (gitignored).
- **Hardware / QEMU E2E complement:** `factory-gate` verifies software invariants fast and deterministically; full UEFI boot, `kexec`, LVM, mTLS, and `crashkernel` E2E remain covered by `make test-qemu-*` and physical hardware drills.

## Safe Template Upgrades

This repository records template-owned file hashes from `ai-assisted-engineering` in `.template-manifest.json`.
When upgrading from a newer `ai-assisted-engineering` release:

- Files whose local SHA-256 still matches `.template-manifest.json` update cleanly (`UPGRADE_SAFE`).
- Files customized locally (`LOCALLY_MODIFIED`) and project-owned files (`README.md`, `doc/`, `crates/`, `api/`, `scripts/`) are preserved automatically.
