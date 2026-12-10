# Plan: Phase 1.1 Bootloader — Smee-Direct `allowPXE` Pull, Persistent Boot Config & 30s Offline Countdown

- **Ticket:** `liferaft-bootloader` (P1)
- **Status:** Complete
- **Date:** 2026-12-09
- **Related:** [doc/architecture/control-plane.md](../architecture/control-plane.md), [doc/plans/2026-12-08-boot-target-usb-install-and-api-contract.md](2026-12-08-boot-target-usb-install-and-api-contract.md)

## Objective

Turn `liferaft` into a persistent, REST-managed, network-aware bootloader that
eliminates boot races with Tinkerbell Smee (`Hardware.spec.interfaces[].netboot.allowPXE`)
while guaranteeing autonomous cold-start recovery into a verified local OS on
`LIFERAFT-BOOT` when Smee is offline.

## Scope

### In Scope

1. **Persistent ESP Boot Config (`crates/liferaft-core/src/boot_config.rs` & `esp.rs`):**
   - `BootConfig` JSON schema persisted atomically to `/liferaft/boot-config.json`
     on the proven non-USB ESP:
     - `defaultTarget`: `{ mode: "none" | "local" | "ipxe", source?, ipxeUrl?, fallbackToLocal?, expectedManifestSha256? }`
     - `nextBoot`: optional one-shot override cleared atomically before execution
     - `autoBootTimeoutSecs`: integer (default `30`, `0` = immediate, `null` = hold indefinitely, max `3600`)
   - `${mac}` and `${arch}` template expansion in `ipxeUrl`.
   - Backward-compatible synthesis from legacy `/liferaft/config.env` / kernel
     cmdline when `/liferaft/boot-config.json` is not yet present.
2. **Fast Bounded Smee Probe & Decision Matrix (`crates/liferaft-agent/src/boot.rs`):**
   - Separate fast probe client for initial iPXE script fetch (4s connect, 5s read,
     max 2 attempts) with instant 0-retry handling of HTTP `403`/`404` and
     `#!ipxe exit`, while preserving the 600s streaming downloader for large
     kernels/initrds.
   - Decision matrix on normal boot (non-crash, non-USB):
     - **Smee HTTP 200 (`allowPXE=true`):** immediately download & `kexec` iPXE target (0s wait).
     - **Smee HTTP 403/404 or `#!ipxe exit` (`allowPXE=false` / unknown MAC):** immediately `kexec` verified local `LIFERAFT-BOOT` when `fallbackToLocal == true` (0s wait).
     - **Smee unreachable / DNS / connect / 5xx (or standalone `defaultTarget.mode == "local"`):** start non-blocking `autoBootTimeoutSecs` (default 30s) countdown while keeping `:8443` API and `/dev/tty0` live; `kexec` verified local `LIFERAFT-BOOT` on expiry.
     - **Crash recovery mode (`crash_mode`):** never auto-boot; always hold.
3. **REST API Endpoints & Live Countdown (`crates/liferaft-agent/src/main.rs`):**
   - `GET /v1/boot/config` (`readonly`) and `PUT /v1/boot/config` (`admin`).
   - `POST /v1/boot/hold` (`bmc-automation`) to cancel/pause an active countdown; `POST /v1/boot/kexec` also cancels any active countdown.
   - `GET /v1/boot/targets` (`readonly`) to inspect staged local `BootTarget` manifests and verification status without touching Partition 1 ESP.
   - `POST /v1/power/reset` (`bmc-automation`) to cleanly `sync()` and reboot/poweroff.
   - Expose `phase: "countdown"`, `countdownRemainingSecs`, `scheduledTarget`, and `probeResult` in `GET /v1/boot/status` and `GET /v1/status`, plus live countdown output on `/dev/tty0` and serial.
   - Optional `updateBootConfig: true` on `POST /v1/boot/target/stage` to atomically refresh `expectedManifestSha256` across OS updates alongside `local_boot_allow_unsigned=1` (dev) and Ed25519 `boot-signing.pub`.
4. **API Contract, Unit Tests, QEMU UEFI E2E & `x86_64` Dev UKI Build:**
   - Update `api/v1/openapi.yaml`, `/v1/capabilities`, unit tests, and QEMU UEFI E2E (`scripts/test-qemu-boot-target.sh` / `scripts/test-qemu-bootloader.sh`) covering:
     1. Smee HTTP 200 -> immediate iPXE `kexec` (0s wait)
     2. Smee HTTP 403 -> immediate verified local `LIFERAFT-BOOT` `kexec` (0s wait)
     3. Unreachable Smee -> non-blocking countdown -> `POST /v1/boot/hold` pause -> cold reboot (`POST /v1/power/reset`) -> countdown expiry -> local `kexec`
     4. Persistent `/liferaft/boot-config.json` survival across cold reboot and one-shot `nextBoot` consumption
   - Build updated `x86_64` bare-metal dev UKI (`build/x86_64/liferaft-baremetal-dev.efi`) with SHA-256 and document in-place Partition 1 ESP upgrade without touching workload partitions.

### Out of Scope

- Dedicated Kubernetes controller / Redfish proxy (`liferaft-controller` epic).
- ARM64 / Raspberry Pi 5 bring-up (`liferaft-arch-arm64`).

## Tasks

- [x] Implement `boot_config.rs` (schema, validation, `${mac}`/`${arch}` expansion, atomic ESP persistence) and `list_staged_local_targets` in `liferaft-core` with unit tests.
- [x] Implement fast Smee probe (`IpxeProbeOutcome`), non-blocking countdown state machine, `GET/PUT /v1/boot/config`, `POST /v1/boot/hold`, `GET /v1/boot/targets`, and `POST /v1/power/reset` in `liferaft-agent`.
- [x] Update `api/v1/openapi.yaml`, `/v1/capabilities`, and Rust contract + RBAC unit tests.
- [x] Add & run QEMU UEFI E2E test verifying HTTP 200, HTTP 403, unreachable Smee countdown + hold + expiry, one-shot `nextBoot`, and cold-reboot persistence.
- [x] Build updated `x86_64` bare-metal dev UKI, update wiki docs, commit, push, and sync `bd`.

## Milestones

1. Core `boot_config` + URL interpolation + target inspection unit-tested.
2. Agent REST endpoints, Smee probe decision matrix, countdown/hold, and power reset passing `cargo test --workspace` and `clippy -D warnings`.
3. Live QEMU UEFI E2E passing all four boot paths and cold-reboot persistence.
4. `x86_64` bare-metal dev UKI built, verified, committed, and pushed.

## Dependencies

- Existing `liferaft-core::{boot_target, esp, ipxe, kexec}` and `liferaft-agent` HTTP/mTLS server.
- Local Docker builder (`liferaft-builder:x86_64`) and QEMU/OVMF.

## Success Criteria

- `PUT /v1/boot/config` persists across cold reboots (`POST /v1/power/reset`) and governs auto-boot behavior without reflashing the UKI.
- `${mac}` and `${arch}` expand cleanly in `ipxeUrl`.
- Smee HTTP 200 triggers immediate iPXE `kexec`; HTTP 403/404 triggers immediate local `LIFERAFT-BOOT` `kexec`; unreachable Smee starts a non-blocking `autoBootTimeoutSecs` (default 30s) countdown interruptible via `POST /v1/boot/hold` and auto-booting on expiry.
- Crash recovery mode never auto-boots.
- `GET /v1/boot/targets` reports staged manifest metadata & verification status cleanly.

## Verification & Artifacts

- **Formatting & lint:** `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` pass cleanly; `shellcheck scripts/test-qemu-bootloader.sh` clean.
- **Unit & contract tests:** `cargo test --workspace` — **76/76 passing** (58 `liferaft-core`, 18 `liferaft-agent`, including OpenAPI v1 contract and RBAC checks).
- **QEMU UEFI E2E (`make test-qemu-bootloader`):**
  - `aarch64` (AAVMF UEFI): **PASS** across all scenarios (`GET /v1/boot/targets`, `PUT /v1/boot/config`, `POST /v1/power/reset`, Smee HTTP 200 with `${mac}` expansion -> 0s iPXE `kexec`, Smee HTTP 403 -> 0s local `kexec`, unreachable Smee -> live `countdown` + `POST /v1/boot/hold` + cold-reboot persistence + expiry -> local `kexec`, one-shot `nextBoot` consumption and atomic ESP clear).
  - `x86_64` (OVMF UEFI): **PASS** across the same full scenario matrix.
- **Bare-metal `x86_64` dev UKI:** `build/x86_64/liferaft-baremetal-dev.efi` (36 MiB, SHA-256 `6f023b9a6a1a237b54c9a32df65a70a3fa152c73b9d85c48acc7a421264c96a9`). See [In-Place Partition 1 ESP UKI Upgrade](../runbooks/usb-bootstrap.md#in-place-partition-1-esp-uki-upgrade-preserve-workload-partitions) for upgrading existing nodes without touching workload partitions.
