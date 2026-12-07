# Wiki Log

Append-only chronological record of wiki activity. **Newest entries at the top.**

Each entry starts with a consistent prefix so the log is greppable:

```
## [YYYY-MM-DD] <type> | <title>
```

Types: `ingest`, `decision`, `progress`, `lint`.
Timeline: `grep "^## \[" doc/log.md | head`.

---

## [2026-12-07] lint | Generalized public documentation for GitHub publication

- Removed personal homelab references and private hostnames across `README.md`, `AGENTS.md`, [doc/overview.md](overview.md), [doc/goals.md](goals.md), [doc/architecture/system-overview.md](architecture/system-overview.md), [doc/architecture/control-plane.md](architecture/control-plane.md), [doc/decisions/ADR-0002](decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md), [doc/considerations/boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md), and [doc/status.md](status.md) (preserving immutable raw sources in `doc/sources/`).
- Reframed `soft-bmc` as a generic `amd64`/`arm64` UEFI software BMC (with Raspberry Pi 5 noted as an initial `arm64` reference/test platform currently optimized for), Talos Linux as a first-class example Kubernetes node OS, and SSH (dev) / REST API + CLI (prod) as default access modes following the Talos pattern.

## [2026-12-07] progress | Completed generic LVM storage, OS positioning & Talos hybrid spike (`soft-bmc-arch-lvm`)

- Implemented `soft-bmc-core::storage` (`schema.rs`, `inspect.rs`, `plan.rs`, `apply.rs`) with 22 passing workspace unit tests and exposed `GET /v1/storage/inspect`, `POST /v1/storage/{plan,apply}`, and `POST /v1/boot/kexec` in `soft-bmc-agent`.
- Bundled `lvm2`, `sgdisk`, `e2fsprogs`, `xfsprogs`, minimal non-udev `/etc/lvm/lvm.conf`, and modular `dm_mod`/`xfs`/`ext4` drivers into the `soft-bmc` UKI (`31.6 MiB` `aarch64`, `22.1 MiB` `x86_64`).
- Passed automated QEMU UEFI E2E (`scripts/test-qemu-lvm.sh`) on both `aarch64` and `x86_64` across full-LVM generic Linux + OS positioning + safe `ext4` shrink + XFS shrink refusal + `2 GiB -> 3 GiB` disk expansion, Talos v1.9.5 hybrid GPT+LVM coexistence, bit-for-bit ESP SHA-256 preservation, and all 5 `crashkernel=` regression runs (`128M`/`192M` `x86_64`, `256M` `aarch64`).
- Published empirical findings in [doc/development/2026-12-07-lvm-storage-spike.md](development/2026-12-07-lvm-storage-spike.md) and closed `soft-bmc-arch-lvm` in `bd`.

## [2026-12-07] progress | Drafted generic LVM partitioning & OS positioning spike plan (`soft-bmc-arch-lvm`)

- Verified `BLK_DEV_DM`, `DM_SNAPSHOT`, `EXT4`, and `XFS` kernel support across both `aarch64` (`6.12.18-talos`, built-in) and `x86_64` (`6.12.118-deb13-cloud`, modules) plus Debian Trixie `lvm2`/`e2fsprogs`/`xfsprogs`/`gdisk` footprint (~3-4 MiB compressed).
- Claimed `soft-bmc-arch-lvm` and saved implementation plan to [doc/plans/2026-12-07-lvm-storage-spike.md](plans/2026-12-07-lvm-storage-spike.md) covering ESP preservation, declarative full-LVM and Talos hybrid GPT+LVM profiles, safe grow/shrink resizing, and QEMU UEFI E2E verification.

## [2026-12-07] lint | Wiki sync audit after crash-kernel spike

- Audited all 32 markdown docs under `doc/`, `README.md`, and `AGENTS.md`: 0 broken links, 0 orphan pages.
- Synchronized [doc/architecture/system-overview.md](architecture/system-overview.md), [doc/architecture/control-plane.md](architecture/control-plane.md), [doc/considerations/boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md), and [README.md](../README.md) with empirical `kexec` and `rdinit=/soft-bmc-preinit` crash-kernel results.

## [2026-12-07] progress | Completed UKI crash-kernel recovery spike (`soft-bmc-arch-crashkernel`)

- Implemented pure-Rust PE/COFF Type #2 UKI extractor (`uki.rs`), `newc` `cpio` overlay writer (`cpio.rs`), GPT ESP discovery (`esp.rs`), `KEXEC_FILE_ON_CRASH` (`kexec.rs`), `soft-bmc-crashloader` (`580-597 KiB` static `musl`), and crash-mode diagnostics (`GET /v1/diagnostics/crash`) in `soft-bmc-agent`.
- Discovered that Talos `machined` drops `CAP_SYS_BOOT` for all `ExtensionService` containers and `amd64` Talos builds `virtio_blk` as a module; solved both cleanly and OS-agnostically by having `soft-bmc-agent` inject `rdinit=/soft-bmc-preinit` + embedded ESP UKI at `kexec` time, arming `KEXEC_FILE_ON_CRASH` before `/init` and reclaiming initramfs RAM immediately before `execv("/init")`.
- Passed automated E2E panic-to-`soft-bmc` recovery on generic Linux and Talos Linux v1.9.5 across `aarch64` (`256M`/`192M`, 15-17s) and `x86_64` OVMF (`256M`/`128M`, 20-43s) with valid ELF `/proc/vmcore`, `crash-context.json`, `:8443` diagnostics API, and dev SSH.
- Published empirical findings and RAM sweep in [doc/development/2026-12-07-crashkernel-spike.md](development/2026-12-07-crashkernel-spike.md) and closed `soft-bmc-arch-crashkernel` in `bd`.

## [2026-12-07] progress | Drafted crash-kernel recovery spike plan (`soft-bmc-arch-crashkernel`)

- Verified Talos v1.9.5 (`arm64` + `amd64`) and Debian `amd64` kernel configs directly (`CONFIG_CRASH_RESERVE=y`, `CONFIG_CRASH_DUMP=y`, `CONFIG_PROC_VMCORE=y`, `CONFIG_KEXEC_FILE=y`; legacy `CONFIG_KEXEC` disabled on Talos).
- Claimed `soft-bmc-arch-crashkernel` and saved implementation plan to [doc/plans/2026-12-07-crashkernel-spike.md](plans/2026-12-07-crashkernel-spike.md) awaiting user approval.

## [2026-12-06] progress | Completed QEMU UEFI virtual target & EFI-only iPXE/`kexec` spike (`soft-bmc-arch-kexec`)

- Implemented initial Rust workspace (`crates/soft-bmc-core`, `crates/soft-bmc-agent`), containerized `ukify` + GPT ESP builder, and reusable QEMU UEFI virtual target harness (`scripts/qemu-run.sh`, `tools/qemu/mock-smee.py`, `scripts/test-qemu-kexec.sh`, `Makefile`).
- Validated E2E EFI-only GRUB-less boot -> iPXE -> `kexec_file_load` into both generic Linux and Talos Linux v1.9.5 on `aarch64` (HVF: 13s generic / 20s Talos) and `x86_64` OVMF (`no5lvl`, TCG `-cpu max`: 14s generic / 36s Talos), plus live dev SSH (`dropbear`) and `:8443` status.
- Documented artifact sizes, timings, and 6 kernel/platform findings in [doc/development/2026-12-06-qemu-kexec-spike.md](development/2026-12-06-qemu-kexec-spike.md) and closed `soft-bmc-arch-kexec` in `bd`.

## [2026-12-06] progress | Drafted QEMU virtual target & `kexec` spike plan (`soft-bmc-arch-kexec`)

- Recorded **QEMU UEFI virtual target** (`aarch64` AAVMF + `x86_64` OVMF) as the project's first test target and dev/test pipeline foundation in [doc/overview.md](overview.md) and [doc/goals.md](goals.md).
- Claimed `soft-bmc-arch-kexec` and saved implementation plan to [doc/plans/2026-12-06-qemu-kexec-spike.md](plans/2026-12-06-qemu-kexec-spike.md) awaiting user approval before writing code.

## [2026-12-06] progress | Completed `soft-bmc-arch-control` & system architecture diagrams

- Authored [doc/architecture/system-overview.md](architecture/system-overview.md) (fleet topology, node boot/crash state machine, provisioning & panic recovery sequence diagrams, and EFI-only ESP/LVM disk layout).
- Authored [doc/architecture/control-plane.md](architecture/control-plane.md) (`soft-bmc-arch-control`: Rust workspace crates, dev SSH vs prod REST API + `soft-bmc-ctl` profiles, containerized `ukify` pipeline, zero-dependency mTLS PKI flow, REST API contract, and `crashkernel=` RAM budget).
- Closed `soft-bmc-arch-control` in `bd` and updated [doc/architecture/README.md](architecture/README.md), [doc/index.md](index.md), [doc/goals.md](goals.md), and [doc/status.md](status.md).

## [2026-12-06] decision | Clarification: production REST API + dedicated CLI client (no web app)

- Captured clarification in [doc/sources/2026-12-06-krystian-rest-api-cli-clarification.md](sources/2026-12-06-krystian-rest-api-cli-clarification.md).
- Updated [ADR-0001](decisions/ADR-0001-rust-implementation-and-access-profiles.md), [overview.md](overview.md), [goals.md](goals.md), [status.md](status.md), [boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md), [ecosystem analysis](development/2026-12-06-ecosystem-analysis.md), `README.md`, `AGENTS.md`, and `bd` (`soft-bmc-arch`, `soft-bmc-arch-control`, `soft-bmc-arch-crashkernel`) to drop the web app in favor of a REST API + dedicated CLI client.

## [2026-12-06] decision | Architectural direction: Rust, EFI-only GRUB-less, OS-agnostic iPXE, LVM, dev-SSH/prod-Web-App

- Captured Krystian's architectural direction in [doc/sources/2026-12-06-krystian-architecture-direction.md](sources/2026-12-06-krystian-architecture-direction.md).
- Drafted Proposed ADRs [ADR-0001](decisions/ADR-0001-rust-implementation-and-access-profiles.md) and [ADR-0002](decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md).
- Synchronized [overview.md](overview.md), [goals.md](goals.md), [status.md](status.md), [boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md), [ecosystem analysis](development/2026-12-06-ecosystem-analysis.md), `README.md`, `AGENTS.md`, and Phase 0 `bd` tasks (`soft-bmc-arch-*`).

## [2026-12-06] ingest | Ecosystem analysis of 10 similar open-source projects

- Cloned 10 reference repositories into gitignored `external/` and indexed each with `codegraph`.
- Synthesized code-verified findings (LA57/5-level paging Talos `kexec` landmine, pure-Go UKI/ZBOOT extraction, Smee iPXE syntax vs `u-root`, Rufio `rpc` vs Redfish shims, CAPT `TemplateOverride`, and `qemu-bmc` test harness) into [doc/development/2026-12-06-ecosystem-analysis.md](development/2026-12-06-ecosystem-analysis.md).
- Added `external/` to `.gitignore` and registered the new page in [doc/index.md](index.md) and [doc/development/README.md](development/README.md).

## [2026-12-06] ingest | Initial vision and Phase 0 architectural considerations

- Recorded Krystian's initial brief in
  [doc/sources/2026-12-06-krystian-initial-vision.md](sources/2026-12-06-krystian-initial-vision.md).
- Synthesized the UKI initial-boot / iPXE / `kexec` / crash-kernel / self-managed
  CAPI + Tinkerbell + Talos vision into [doc/overview.md](overview.md),
  [doc/goals.md](goals.md), and [doc/status.md](status.md).
- Captured core technical risks and unknowns in
  [doc/considerations/boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md).
- Created Phase 0 `bd` epic `soft-bmc-arch` with four initial spike/design tasks.

## [2026-12-06] progress | Project bootstrapped from ai-assisted-development template

- Created public repository `internal/soft-bmc` on `git.gocy.org` via `fj`.
- Adopted `ai-assisted-development` template (`pre-commit`, `bd` + Dolt remote,
  LLM Wiki skeleton) and completed `AGENTS.md` initialization.
