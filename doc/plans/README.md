# Implementation Plans & Tasks

This directory contains implementation plans, feature roadmaps, and design documents.

> **Hard rule (from CLAUDE.md):** All implementation plans MUST be saved here **before implementation begins**. Agents must save the plan file and get user approval before writing any implementation code.

## Naming Convention

- `YYYY-MM-DD-<description>.md` for dated plans
- `<topic>.md` for ongoing tracking documents (e.g., `prehistoryk-issues-log.md`)

## Plans Index

| Plan | Description | Status | Date |
|------|-------------|--------|------|
| [2026-12-06-qemu-kexec-spike.md](2026-12-06-qemu-kexec-spike.md) | QEMU UEFI virtual target (first test target) & EFI-only iPXE/`kexec` spike (`liferaft-arch-kexec`) | Complete | 2026-12-06 |
| [2026-12-07-crashkernel-spike.md](2026-12-07-crashkernel-spike.md) | UKI as Linux crash kernel (`crashkernel=` + `kexec_file_load`) spike on generic Linux & Talos (`liferaft-arch-crashkernel`) | Complete | 2026-12-07 |
| [2026-12-07-lvm-storage-spike.md](2026-12-07-lvm-storage-spike.md) | Generic LVM partitioning template, OS positioning, resizing & Talos hybrid GPT+LVM spike (`liferaft-arch-lvm`) | Complete | 2026-12-07 |
| [2026-12-08-bare-metal-usb-bootstrap-image.md](2026-12-08-bare-metal-usb-bootstrap-image.md) | Dedicated `dd`-able bare-metal USB bootstrap image, multi-NIC DHCP, runtime USB config & QEMU USB+NVMe E2E (`liferaft-usb-bootstrap`) | Complete | 2026-12-08 |
| [2026-12-08-bare-metal-usb-wifi-bootstrap.md](2026-12-08-bare-metal-usb-wifi-bootstrap.md) | Bare-metal Wi-Fi bootstrap stack (`wpa_supplicant`, `iwlwifi` + firmware, gitignored `LIFERAFT_WIFI_FILE` injection & Wi-Fi fallback) (`liferaft-usb-wifi`) | Complete | 2026-12-08 |
| [2026-12-08-p1-storage-and-api-mtls-hardening.md](2026-12-08-p1-storage-and-api-mtls-hardening.md) | P1 storage safety & API mTLS hardening (`liferaft-storage-passive`, `attest`, `ownership`, `write-intent`, `liferaft-api-mtls`) | Complete | 2026-12-08 |
| [2026-12-08-boot-target-usb-install-and-api-contract.md](2026-12-08-boot-target-usb-install-and-api-contract.md) | Verified local boot target, USB-to-NVMe self-install & versioned REST API contract (`liferaft-boot-target`, `liferaft-usb-install`, `liferaft-api-contract`) | Complete | 2026-12-08 |
| [2026-12-09-usb-auto-installer-and-distinct-consoles.md](2026-12-09-usb-auto-installer-and-distinct-consoles.md) | Destructive USB auto-installer with build-time Enter/auto guard, auto-reboot, distinct USB vs internal-ESP console screens & removal of `/v1/bootstrap/install` (`liferaft-usb-autoflash`) | Complete | 2026-12-09 |
| [2026-12-09-bootloader-smee-pull-and-countdown.md](2026-12-09-bootloader-smee-pull-and-countdown.md) | Phase 1.1 bootloader: Smee-direct `allowPXE` pull, persistent `/liferaft/boot-config.json`, 30s offline countdown, `/v1/boot/hold`, `/v1/boot/targets` & `/v1/power/reset` (`liferaft-bootloader`) | Complete | 2026-12-09 |
| [2026-12-10-rpi5-uefi-bringup.md](2026-12-10-rpi5-uefi-bringup.md) | Raspberry Pi 5 EFI-only U-Boot UEFI + custom `rpi-6.12.y` 4K/`VA_BITS=48` UKI + GPIO 6/8/10 serial SD image & hardware validation (`liferaft-arch-arm64`) | Complete | 2026-12-10 |
| [2026-12-10-per-target-dtb-kexec.md](2026-12-10-per-target-dtb-kexec.md) | Per-target Device Tree (`dtb`) `kexec_load` support with live FDT board-property merge & RPi 5 CaptainOS kernel parity (`liferaft-per-target-dtb`) | Complete | 2026-12-10 |
| [2026-12-11-ai-assisted-engineering-integration.md](2026-12-11-ai-assisted-engineering-integration.md) | Integrate `ai-assisted-engineering` (`factory-gate` v0.2.0) policy-as-code verification, workspace `llvm-cov`, threat model & isolated R2 container CI (`liferaft-eng-baseline`) | Complete | 2026-12-11 |
| [2026-12-11-codebase-audit-and-refinement.md](2026-12-11-codebase-audit-and-refinement.md) | CodeGraph-driven codebase refinement: decompose `liferaft-agent/src/main.rs` & oversized `liferaft-core` fns, eliminate PID 1 `.unwrap()` panics, wrap/document `unsafe`, close test gaps & clean up build/QEMU scripts (`liferaft-refine`) | Complete | 2026-12-11 |
| [2026-12-11-rpi5-crashkernel-rp1-nexus.md](2026-12-11-rpi5-crashkernel-rp1-nexus.md) | Upgrade RPi 5 UKI kernel to `rpi-6.18.y` with dual `CONFIG_MFD_RP1` + `CONFIG_MISC_RP1` (`rp1_nexus`) runtime handoff & `liferaft-crashloader` `clk_ignore_unused` fix (`liferaft-rpi5-talos-crash-drill`) | Complete | 2026-12-11 |
| [2026-12-11-arm64-kexec-uefi-smbios-and-kaslr.md](2026-12-11-arm64-kexec-uefi-smbios-and-kaslr.md) | Preserve validated UEFI/SMBIOS `/chosen` pointers with layout overlap guard and inject fresh `kaslr-seed`/`rng-seed` across `arm64` `SYS_kexec_load` (`liferaft-arm64-kexec-uefi-smbios`, `liferaft-arm64-fdt-kaslr-seed`) | Complete | 2026-12-11 |
| [2026-12-11-rpi5-prod-uki.md](2026-12-11-rpi5-prod-uki.md) | Build & roll out RPi 5 production mTLS UKI (`liferaft-rpi5-prod.efi`) with two-layer RTC-less clock hardening (SNTPv4 + `MonotonicFloorTimeProvider`), GitOps `cert-manager` PKI, and PE signing analysis (`liferaft-rpi5-prod-uki`) | Complete | 2026-12-11 |
| [2026-12-11-uki-upgrade.md](2026-12-11-uki-upgrade.md) | Dedicated Ed25519/SHA-256-verified UKI upgrade core, static musl `liferaft-uki-upgrade` CLI (Talos K8s Job + Linux hosts), `POST /v1/uki/upgrade` + `rollback` mTLS API, QEMU E2E, and RPi 5 / T490s rollout (`liferaft-uki-upgrade`) | Complete | 2026-12-11 |
| [2026-12-13-usb-preflight-and-discovery.md](2026-12-13-usb-preflight-and-discovery.md) | USB pre-flight network check, hardware/platform self-check, fail-closed flash gate & non-destructive discovery mode (`liferaft-usb-preflight`) | Complete | 2026-12-13 |
| [2026-12-14-spark-arm64-uki.md](2026-12-14-spark-arm64-uki.md) | NVIDIA DGX Spark GB10 generic `aarch64` bare-metal UKI kernel (`v6.18.68` LTS 4K/`VA_BITS=48`), `r8169` RTL8127 + `rtl8127a-1.fw`, and `mlx5_core` ConnectX-7 support (`liferaft-spark-arm64-uki`) | Complete | 2026-12-14 |
| [2026-12-17-crash-upload-and-autonotify.md](2026-12-17-crash-upload-and-autonotify.md) | Two-tier crash uploader (`makedumpfile` + `VMCOREINFO` + pstore + streaming SHA-256 Tier 2), `vmcore-dmesg` on `/v1/diagnostics/crash`, and bounded post-upload auto-reboot (`liferaft-crash-upload`) | Complete | 2026-12-17 |
| [2026-12-17-net-mac-pin-and-artifact-limit.md](2026-12-17-net-mac-pin-and-artifact-limit.md) | Multi-NIC `LIFERAFT_NET_MAC` pinning (static IP/DHCP/USB builders) & per-node runtime `max_artifact_bytes` override (`liferaft-net-mac-pin`, `liferaft-boot-artifact-limit`) | Complete | 2026-12-17 |

Status vocabulary: `Planning` → `Approved` → `Active` → `Complete` / `Superseded` / `Parked` / `Disabled`.

## Plan Template

```markdown
# Plan: <Title>

## Objective
What are we trying to achieve?

## Scope
What is included / excluded?

## Tasks
- [ ] Task 1
- [ ] Task 2
- [ ] Task 3

## Milestones
Target milestones (no time estimates — focus on what, not how long).

## Dependencies
Prerequisites and blockers.

## Success Criteria
How do we know this is done?
```

## Related

- Wiki hub: [Overview](../overview.md) · [Index](../index.md) · [Goals](../goals.md) · [Status](../status.md)
- [Operational Runbooks](../runbooks/README.md)
- [Inbox — Incoming Requests](../inbox/README.md)
- [Architecture Decisions](../decisions/README.md)
- [Vision & Ideas](../vision/README.md)
