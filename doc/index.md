# Wiki Index

Master catalog of every page in this development-focused LLM Wiki. Read this
first when answering a query, then drill into the relevant pages. Update it on
every ingest (see [AGENTS.md → Project as an LLM Wiki](../AGENTS.md#project-as-an-llm-wiki)).

Status: ✅ live · 🚧 stub / planned

## Core wiki pages

| Page | Summary | Status |
|---|---|---|
| [overview.md](overview.md) | High-level idea: UKI software-BMC loop, target fleet, CAPI/Tinkerbell/Talos vision | ✅ |
| [goals.md](goals.md) | Long-horizon (north star) and Phase 0 architecture spike goals | ✅ |
| [status.md](status.md) | Progress snapshot cross-linked to `bd`: Phase 0 QEMU spikes, RPi 5 UEFI bring-up, native `arm64` `SYS_kexec_load` -> Talos v1.14.7, live crash drill, UEFI/SMBIOS + KASLR, prod mTLS UKI rollout, verified UKI upgrades, and live MS-A2 `x86_64` bring-up done; CAPI, native tink-agent, controller, crash-upload, and USB pre-flight open | ✅ |
| [log.md](log.md) | Append-only chronological log of ingests / decisions / progress / lint | ✅ |
| [index.md](index.md) | This catalog | ✅ |

## Project pages

| Page | Summary | Status |
|---|---|---|
| [sources/2026-12-06-initial-vision.md](sources/2026-12-06-initial-vision.md) | Founding brief: UKI initial boot + iPXE + kexec + crash kernel + amd64/arm64 + self-managed CAPI/Tinkerbell/Talos | ✅ |
| [sources/2026-12-06-architecture-direction.md](sources/2026-12-06-architecture-direction.md) | Architectural direction: OS-agnostic Linux iPXE fronting, EFI-only GRUB-less, generic LVM template, dev/prod profiles, Rust | ✅ |
| [sources/2026-12-06-rest-api-cli-clarification.md](sources/2026-12-06-rest-api-cli-clarification.md) | Clarification: no web app — production REST API + dedicated CLI client only | ✅ |
| [decisions/ADR-0001-rust-implementation-and-access-profiles.md](decisions/ADR-0001-rust-implementation-and-access-profiles.md) | Proposed ADR: Rust implementation and dev-SSH vs prod no-SSH REST API + CLI client access profiles | ✅ |
| [decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md](decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md) | Proposed ADR: EFI-only GRUB-less boot paths, OS-agnostic Linux iPXE fronting, and generic LVM storage template | ✅ |
| [decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md](decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md) | Accepted ADR: `arm64` UEFI firmware/kernel strategy, U-Boot UEFI + 4K/`VA_BITS=48` + `nr_cpus=1` + `crashkernel=512M` on RPi 5, and DGX Spark (GB10) posture | ✅ |
| [architecture/system-overview.md](architecture/system-overview.md) | End-to-end `liferaft` system architecture with Mermaid topology, state machine, sequence, and disk layout diagrams | ✅ |
| [architecture/control-plane.md](architecture/control-plane.md) | Rust UKI control plane design (`liferaft-arch-control`): crates, dev/prod profiles, REST API + `liferaft-ctl`, mTLS, and RAM budget | ✅ |
| [architecture/arm64-kexec-and-fdt.md](architecture/arm64-kexec-and-fdt.md) | Current working `arm64` / Raspberry Pi 5 end-to-end boot architecture: U-Boot UEFI, live FDT merge, RP1 `arm,sbsa-uart` console, native `SYS_kexec_load`, UEFI/SMBIOS + KASLR preservation, `liferaft-preinit` dual-RP1 crash recovery, prod mTLS + SNTPv4/floor clock hardening, and PE signing analysis | ✅ |
| [plans/2026-12-06-qemu-kexec-spike.md](plans/2026-12-06-qemu-kexec-spike.md) | Implementation plan for QEMU UEFI virtual target (first test target) & EFI-only iPXE/`kexec` spike (`liferaft-arch-kexec`) | ✅ |
| [plans/2026-12-07-crashkernel-spike.md](plans/2026-12-07-crashkernel-spike.md) | Implementation plan for UKI crash-kernel recovery (`crashkernel=` + `KEXEC_FILE_ON_CRASH`) spike (`liferaft-arch-crashkernel`) | ✅ |
| [plans/2026-12-07-lvm-storage-spike.md](plans/2026-12-07-lvm-storage-spike.md) | Implementation plan for generic LVM partitioning template, OS positioning, resizing & Talos hybrid GPT+LVM spike (`liferaft-arch-lvm`) | ✅ |
| [plans/2026-12-08-bare-metal-usb-bootstrap-image.md](plans/2026-12-08-bare-metal-usb-bootstrap-image.md) | Implementation plan for `dd`-able bare-metal USB bootstrap image (`liferaft-usb-bootstrap`) | ✅ |
| [plans/2026-12-08-bare-metal-usb-wifi-bootstrap.md](plans/2026-12-08-bare-metal-usb-wifi-bootstrap.md) | Implementation plan for bare-metal USB Wi-Fi bootstrap stack and gitignored secret injection (`liferaft-usb-wifi`) | ✅ |
| [plans/2026-12-08-p1-storage-and-api-mtls-hardening.md](plans/2026-12-08-p1-storage-and-api-mtls-hardening.md) | Implementation plan for P1 storage safety & API mTLS hardening (`liferaft-storage-*` + `liferaft-api-mtls`) | ✅ |
| [plans/2026-12-08-boot-target-usb-install-and-api-contract.md](plans/2026-12-08-boot-target-usb-install-and-api-contract.md) | Implementation plan for verified local boot target, USB-to-NVMe self-install & versioned REST API contract (`liferaft-boot-target`, `liferaft-usb-install`, `liferaft-api-contract`) | ✅ |
| [plans/2026-12-09-usb-auto-installer-and-distinct-consoles.md](plans/2026-12-09-usb-auto-installer-and-distinct-consoles.md) | Implementation plan for destructive USB auto-installer, build-gated Enter/auto guard, auto-reboot & distinct console screens (`liferaft-usb-autoflash`) | ✅ |
| [plans/2026-12-09-bootloader-smee-pull-and-countdown.md](plans/2026-12-09-bootloader-smee-pull-and-countdown.md) | Implementation plan for Phase 1.1 bootloader: Smee-direct `allowPXE` pull, persistent `/liferaft/boot-config.json`, 30s offline countdown, `/v1/boot/hold`, `/v1/boot/targets` & `/v1/power/reset` (`liferaft-bootloader`) | ✅ |
| [plans/2026-12-10-rpi5-uefi-bringup.md](plans/2026-12-10-rpi5-uefi-bringup.md) | Implementation plan for Raspberry Pi 5 U-Boot UEFI + custom `rpi-6.12.y` UKI + GPIO 6/8/10 serial SD card bring-up (`liferaft-arch-arm64`) | ✅ |
| [plans/2026-12-10-per-target-dtb-kexec.md](plans/2026-12-10-per-target-dtb-kexec.md) | Implementation plan (Complete) for per-target Device Tree (`dtb`) `kexec` support, live FDT merge & RPi 5 CaptainOS kernel parity (`liferaft-per-target-dtb`) | ✅ |
| [plans/2026-12-11-ai-assisted-engineering-integration.md](plans/2026-12-11-ai-assisted-engineering-integration.md) | Implementation plan (Complete) for adopting `ai-assisted-engineering` (`factory-gate` v0.2.0), workspace `llvm-cov`, threat model & isolated R2 CI (`liferaft-eng-baseline`) | ✅ |
| [plans/2026-12-11-codebase-audit-and-refinement.md](plans/2026-12-11-codebase-audit-and-refinement.md) | Implementation plan (Complete) for CodeGraph-driven codebase decomposition, PID 1 panic/`unsafe` hardening, test coverage & script cleanup (`liferaft-refine`) | ✅ |
| [plans/2026-12-11-rpi5-crashkernel-rp1-nexus.md](plans/2026-12-11-rpi5-crashkernel-rp1-nexus.md) | Implementation plan (Complete) for RPi 5 `rpi-6.18.y` dual-RP1 (`rp1_nexus` + downstream) crash kernel & `liferaft-crashloader` `clk_ignore_unused` fix (`liferaft-rpi5-talos-crash-drill`) | ✅ |
| [plans/2026-12-11-arm64-kexec-uefi-smbios-and-kaslr.md](plans/2026-12-11-arm64-kexec-uefi-smbios-and-kaslr.md) | Implementation plan (Complete) for preserving UEFI/SMBIOS and injecting fresh `kaslr-seed`/`rng-seed` across `arm64` `SYS_kexec_load` (`liferaft-arm64-kexec-uefi-smbios`, `liferaft-arm64-fdt-kaslr-seed`) | ✅ |
| [plans/2026-12-11-rpi5-prod-uki.md](plans/2026-12-11-rpi5-prod-uki.md) | Implementation plan (Complete) for RPi 5 production mTLS UKI (`liferaft-rpi5-prod.efi`), RTC-less SNTPv4 + `MonotonicFloorTimeProvider` hardening, GitOps `cert-manager` PKI, and PE signing analysis (`liferaft-rpi5-prod-uki`) | ✅ |
| [plans/2026-12-11-uki-upgrade.md](plans/2026-12-11-uki-upgrade.md) | Implementation plan (Complete) for dedicated Ed25519/SHA-256-verified UKI upgrade core, static musl `liferaft-uki-upgrade` CLI, `POST /v1/uki/upgrade` + `rollback` mTLS API, and RPi 5 / T490s rollout (`liferaft-uki-upgrade`) | ✅ |
| [plans/2026-12-13-usb-preflight-and-discovery.md](plans/2026-12-13-usb-preflight-and-discovery.md) | Implementation plan (Complete) for USB pre-flight network check, hardware/platform self-check, fail-closed flash gate & non-destructive discovery mode (`liferaft-usb-preflight`) | ✅ |
| [plans/2026-12-14-spark-arm64-uki.md](plans/2026-12-14-spark-arm64-uki.md) | Implementation plan (Complete) for NVIDIA DGX Spark GB10 generic `aarch64` bare-metal UKI kernel (`v6.18.68` LTS 4K/`VA_BITS=48`), `r8169` RTL8127 + `rtl8127a-1.fw`, and `mlx5_core` ConnectX-7 support (`liferaft-spark-arm64-uki`) | ✅ |
| [plans/2026-12-17-crash-upload-and-autonotify.md](plans/2026-12-17-crash-upload-and-autonotify.md) | Implementation plan (Complete) for two-tier crash uploader (`makedumpfile` + `VMCOREINFO` + pstore + streaming Tier 2), `vmcore-dmesg` on `/v1/diagnostics/crash`, and bounded auto-reboot (`liferaft-crash-upload`) | ✅ |
| [plans/2026-12-17-net-mac-pin-and-artifact-limit.md](plans/2026-12-17-net-mac-pin-and-artifact-limit.md) | Implementation plan (Planning) for multi-NIC `LIFERAFT_NET_MAC` pinning and per-node runtime `max_artifact_bytes` override (`liferaft-net-mac-pin`, `liferaft-boot-artifact-limit`) | ✅ |
| [benchmarks/2026-12-11-coverage-baseline.md](benchmarks/2026-12-11-coverage-baseline.md) | Measured workspace `llvm-cov` coverage baseline (`58.72%` -> `62.50%` lines, `61.7%` Linux R2) and `aarch64` QEMU E2E regression summary (`liferaft-refine-test-gaps`) | ✅ |
| [runbooks/build-usb-image.md](runbooks/build-usb-image.md) | Operational runbook: build `liferaft-usb-<profile>.img` using `scripts/build-usb.sh` defaults and overrides | ✅ |
| [runbooks/usb-bootstrap.md](runbooks/usb-bootstrap.md) | Operational runbook: flash, boot, verify the bare-metal USB auto-installer, and upgrade Partition 1 ESP in place | ✅ |
| [runbooks/uki-upgrade.md](runbooks/uki-upgrade.md) | Operational runbook: sign, verify, atomically upgrade, and roll back Partition 1 ESP UKIs via `liferaft-uki-upgrade` CLI or `POST /v1/uki/upgrade` mTLS API | ✅ |
| [considerations/boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md) | Open technical unknowns and Phase 0 spikes across crashkernel, kexec, LVM, control plane, RPi 5/arm64, and CAPI/Tinkerbell | ✅ |
| [considerations/arm64-rpi5-uefi-feasibility.md](considerations/arm64-rpi5-uefi-feasibility.md) | Primary-source `arm64` UEFI research (`liferaft-arch-arm64`): RPi 5 U-Boot UEFI vs EDK2, mainline vs `raspberrypi/linux`, GPIO 6/8/10 `UART0`, and NVIDIA DGX Spark (GB10) | ✅ |
| [development/2026-12-06-ecosystem-analysis.md](development/2026-12-06-ecosystem-analysis.md) | Code-level analysis of 10 similar open-source projects (`u-root`, `stboot`, `tinkerbell`, `boot-to-talos`, `bmc-shim`, `qemu-bmc`, etc.) | ✅ |
| [development/2026-12-06-qemu-kexec-spike.md](development/2026-12-06-qemu-kexec-spike.md) | QEMU UEFI virtual target quick start, measured UKI sizes & E2E `kexec` results, and 6 kernel/platform findings (`liferaft-arch-kexec`) | ✅ |
| [development/2026-12-07-crashkernel-spike.md](development/2026-12-07-crashkernel-spike.md) | UKI crash-kernel recovery spike report: `rdinit` pre-init arming, Talos `CAP_SYS_BOOT` findings, and `crashkernel=` RAM sweep (`liferaft-arch-crashkernel`) | ✅ |
| [development/2026-12-07-lvm-storage-spike.md](development/2026-12-07-lvm-storage-spike.md) | Generic LVM storage template, OS positioning, safe resizing, Talos hybrid GPT+LVM E2E & UKI size delta (`liferaft-arch-lvm`) | ✅ |
| [development/2026-12-10-rpi5-uefi-spike.md](development/2026-12-10-rpi5-uefi-spike.md) | Physical Raspberry Pi 5 EFI-only U-Boot UEFI, SD-less NVMe cold boot, 4-core `kexec`, and `crashkernel=512M` recovery (`liferaft-arch-arm64`) | ✅ |
| [development/2026-12-10-rpi5-talos-kexec-investigation.md](development/2026-12-10-rpi5-talos-kexec-investigation.md) | Resolved hardware investigation log (Runs #1–#8C-2, Gate 5, F13 UEFI/SMBIOS `/dev/mem` root cause) for RPi 5 `kexec` -> Talos v1.14.7 (`liferaft-rpi5-talos-kexec`) | ✅ |
| [development/2026-12-11-rpi5-talos-crash-drill.md](development/2026-12-11-rpi5-talos-crash-drill.md) | Physical RPi 5 live `6.18.65-talos` crash-kernel drill report: `mfd/rp1.c` `rp1_nexus` root cause, `rpi-6.18.y` dual-RP1 fix, 16.71 GB valid ELF `/proc/vmcore`, and hands-free recovery (`liferaft-rpi5-talos-crash-drill`) | ✅ |

## Raw sources (immutable)

| Area | Summary |
|---|---|
| [sources/](sources/README.md) | Requirements, transcripts, external references, research notes |
| [guidance/](guidance/README.md) | External expert consultations (requests + responses) |
| [inbox/](inbox/README.md) | Untriaged incoming feature requests |

## Knowledge & decisions

| Area | Summary |
|---|---|
| [architecture/](architecture/README.md) | System design, component / concept pages |
| [decisions/](decisions/README.md) | Architecture Decision Records (ADRs) |
| [considerations/](considerations/README.md) | Open trade-offs, risks, unresolved questions |
| [vision/](vision/README.md) | Exploratory product ideas and future concepts |

## Execution & operations

| Area | Summary |
|---|---|
| [plans/](plans/README.md) | Implementation plans and task tracking |
| [runbooks/](runbooks/README.md) | Operational procedures (incl. [wiki-lint](runbooks/wiki-lint.md)) |
| [development/](development/README.md) | Developer guides, setup, post-mortems |
| [benchmarks/](benchmarks/README.md) | E2E verification scenarios and benchmark runs |

## Related

- [AGENTS.md](../AGENTS.md) — the wiki schema (conventions + ingest/query/lint workflows)
- Discrete work items live in `bd`; run `bd ready` / `bd status`.
