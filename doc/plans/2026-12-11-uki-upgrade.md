# Plan: Dedicated Verified UKI Upgrade Tool & API (`liferaft-uki-upgrade`)

**Status:** Complete
**Ticket:** `liferaft-uki-upgrade` (P2 task, coordinates with `home-lab-liferaft-uki-upgrade`)
**Related:** [Control Plane Architecture](../architecture/control-plane.md) · [arm64 Kexec & FDT Architecture](../architecture/arm64-kexec-and-fdt.md) · [Bare-Metal USB Bootstrap Runbook](../runbooks/usb-bootstrap.md) · [RPi 5 Prod UKI Plan](2026-12-11-rpi5-prod-uki.md)

## Objective

Design and implement a dedicated, signature- and SHA-256-verified upgrade mechanism to update `liferaft` UKIs on Partition 1 ESP — strictly separate from OS provisioning workflows — operable both:

1. **From a running target OS** (immutable Talos Linux via a privileged Kubernetes Job, or Ubuntu/Flatcar/Debian via SSH/Ansible) using a static musl CLI binary (`liferaft-uki-upgrade`, `aarch64` + `x86_64`), and
2. **Directly over the `liferaft-agent` production mTLS REST API** (`POST /v1/uki/upgrade`, `POST /v1/uki/rollback`, `OU=admin`),

sharing one pure-Rust verification, planning, atomic-install, and rollback core in `crates/liferaft-core/src/uki_upgrade.rs`.

## Architecture & Safety Contract

### 1. Signed Release Manifest (`liferaft.io/v1alpha1`, `kind: UkiRelease`)

Schema published in `api/v1/schemas/uki-release.v1alpha1.schema.json`:

```json
{
  "apiVersion": "liferaft.io/v1alpha1",
  "kind": "UkiRelease",
  "version": "0.1.0-20261211",
  "gitCommit": "5791ee8",
  "arch": "aarch64",
  "board": "rpi5",
  "profile": "prod",
  "kernelVersion": "6.18.67-v8-4k+",
  "filename": "liferaft-rpi5-prod.efi",
  "sizeBytes": 24104448,
  "sha256": "...",
  "minEspFreeMiB": 64,
  "installPaths": [
    "EFI/BOOT/BOOTAA64.EFI",
    "EFI/Linux/liferaft-rpi5-prod.efi",
    "EFI/Linux/liferaft-rpi5.efi"
  ],
  "removeObsoletePaths": [
    "EFI/Linux/liferaft-rpi5-dev.efi"
  ]
}
```

### 2. Multi-Layer Pre-Write Verification (Fail-Closed)

1. **Trust anchor verification:** Verify Ed25519 signature (`uki-manifest.sig`) against `/liferaft/pki/uki-signing.pub` (falling back to `/liferaft/pki/boot-signing.pub` or explicit `--pubkey`), OR verify an explicit operator-pinned `--expected-sha256` / `expectedSha256`. Prod profile upgrades fail closed if neither a valid Ed25519 signature nor a pinned SHA-256 is provided (`--allow-unsigned-dev` permitted only for `dev` UKIs when explicitly passed).
2. **PE/COFF & UKI structural validation (`crates/liferaft-core/src/uki.rs`):**
   - Validate COFF `Machine` header (`0xAA64` for `aarch64`, `0x8664` for `x86_64`) against both the manifest `arch` AND the live host architecture (refuses cross-arch flashing).
   - Validate board compatibility (`rpi5` vs `generic-aarch64` vs `generic-x86_64`) using `/proc/device-tree/compatible` (or explicit `--board` override).
   - Run `extract_uki()` to prove `.linux`, `.initrd`, and `.cmdline` sections are intact and non-empty, and verify `.cmdline` contains `liferaft.profile=<manifest.profile>`.
   - Verify exact `sizeBytes` and SHA-256 digest of the downloaded/local UKI bytes before touching the ESP.
3. **Strict Partition 1 ESP confinement:**
   - All target install paths must be relative, symlink-free, traversal-free paths under `EFI/` (and `removeObsoletePaths` strictly confined to `EFI/Linux/*.efi`).
   - Never modifies `/liferaft/{boot-config.json,config.env,wifi.env,pki/*}` or any non-ESP partition (`LIFERAFT-BOOT`, `SOFTBMC-BOOT`, `META`, `STATE`, `EPHEMERAL`).
   - `liferaft-agent` refuses ESP writes in `boot_mode=crash` (`BootMediaStatus::CrashRecovery`).

### 3. Board-Aware ESP Layout Auto-Detection & Atomic Swap

- **RPi 5 (`board=rpi5`):** Defaults to updating all 3 ESP paths atomically (`EFI/BOOT/BOOTAA64.EFI`, `EFI/Linux/liferaft-rpi5-<profile>.efi`, `EFI/Linux/liferaft-rpi5.efi`).
- **Standard UEFI (`generic-x86_64` / `generic-aarch64`, e.g., ThinkPad T490s):** Inspects existing `EFI/BOOT/BOOT{X64,AA64}.EFI` with `extract_uki()`:
  - If it is `systemd-boot` (no `.linux` section), preserves `EFI/BOOT/BOOT*.EFI` and `EFI/systemd/systemd-boot.efi`, installs into `EFI/Linux/liferaft-baremetal-<profile>.efi`, and ensures `loader/loader.conf` selects `default liferaft-*.efi`.
  - If `EFI/BOOT/BOOT*.EFI` is a direct-boot UKI, updates it atomically alongside `EFI/Linux/`.
- **Backup outside `EFI/Linux/`:** Copies the current primary UKI to `/liferaft/backups/uki/<timestamp>-<filename>.bak` and writes `/liferaft/backups/uki/last-upgrade.json` (recording old/new SHA-256, installed paths, backup path, timestamp) so `systemd-boot`'s `default liferaft-*.efi` glob never matches backups.
- **Atomic write & read-back verification:** Checks free ESP space (`minEspFreeMiB`), writes `<target>.new`, `fsync`s, verifies read-back SHA-256, atomically `rename()`s into place, removes `removeObsoletePaths` only after all new paths verify on disk, syncs filesystem, and re-verifies every installed path.
- **Automatic rollback on failure + explicit rollback:** Mid-flight write/verify errors automatically restore backed-up UKIs; `liferaft-uki-upgrade rollback` and `POST /v1/uki/rollback` restore cleanly from `/liferaft/backups/uki/last-upgrade.json`.
- **Idempotency:** If every target path already matches the manifest SHA-256 and no obsolete paths exist, returns `status: "already-current"` with zero flash writes.

## Scope

### Included

- `crates/liferaft-core/src/uki.rs`: add `UkiPeMetadata` (`machine`, `arch`, `profile`, `uname`) and `inspect_uki_pe()` / `validate_uki_pe_for_arch()`.
- `crates/liferaft-core/src/uki_upgrade.rs`: `UkiReleaseManifest`, planner (`plan_uki_upgrade`), atomic applier (`apply_uki_upgrade`), rollback (`rollback_uki_upgrade`), ESP inspector (`inspect_esp_ukis`), and comprehensive unit tests (wrong arch, wrong board, tampered SHA-256, path traversal/symlink rejection, `systemd-boot` vs RPi 5 3-path layout, backup outside `EFI/Linux/`, mid-flight rollback, idempotent no-op).
- `crates/liferaft-uki-upgrade/` (new workspace crate, zero new `Cargo.lock` dependencies): static musl CLI binary with `inspect`, `apply`, `rollback`, and `sign` subcommands; auto-discovers and mounts/unmounts Partition 1 ESP (or accepts `--esp-dir` / `--esp-dev`) for running inside privileged Talos Kubernetes Jobs or on Linux hosts.
- `crates/liferaft-agent`: add `POST /v1/uki/upgrade` (`OU=admin`, dry-run without `confirm=true` / `X-Liferaft-Confirm: true`, confirmed apply with it) and `POST /v1/uki/rollback` (`OU=admin`, confirm required); update `/v1/capabilities`, `api/v1/openapi.yaml`, `api/v1/schemas/uki-release.v1alpha1.schema.json`, and contract/RBAC unit tests.
- Build & container packaging: `tools/upgrader/Containerfile`, `scripts/build-upgrader.sh`, `Makefile` targets (`build-upgrader`, `test-qemu-uki-upgrade`), and `scripts/coverage.sh` update to include `liferaft_uki_upgrade-*`.
- Verification:
  - `make verify INTENT=liferaft-uki-upgrade` (`factory-gate` R1) + `pre-commit run --all-files`.
  - New QEMU UEFI E2E test `scripts/test-qemu-uki-upgrade.sh` (`make test-qemu-uki-upgrade ARCH=aarch64`): proves signed UKI upgrade via both `POST /v1/uki/upgrade` and `liferaft-uki-upgrade` CLI, wrong-arch & tampered-sig refusal, backup outside `EFI/Linux/`, reboot into upgraded UKI, and rollback.
  - Coordinated fleet validation with `home-lab` (`t14`):
    1. Build signed `liferaft-rpi5-prod.efi` (`aarch64`) + `liferaft-baremetal-prod.efi` (`x86_64` for ThinkPad T490s) + multi-arch `liferaft-uki-upgrade` static binaries/OCI image.
    2. Run `liferaft-uki-upgrade inspect` and `--dry-run` (and idempotent verify) on live `rpi5-cp-01` from running Talos via a Kubernetes Job.
    3. Coordinate ThinkPad T490s migration off `soft-bmc@3de7cd5` -> `liferaft-baremetal-prod.efi` (alongside `t14`'s `liferaft-node-thinkpad-t490s` cert-manager PKI + `SOFTBMC-BOOT` -> `LIFERAFT-BOOT` switch).

### Excluded

- Automatic background self-update polling (`liferaft-controller`, separate epic).
- OS/Talos kernel or `LIFERAFT-BOOT` workload provisioning (strictly separate from UKI upgrades).
- UEFI Secure Boot PE signing (`db`/MOK enrollment).

## Tasks

- [x] Add PE machine-type & profile inspection (`inspect_uki_pe`, `validate_uki_pe_for_arch`) to `crates/liferaft-core/src/uki.rs`.
- [x] Implement `crates/liferaft-core/src/uki_upgrade.rs` (`UkiReleaseManifest`, `inspect_esp_ukis`, `plan_uki_upgrade`, `apply_uki_upgrade`, `rollback_uki_upgrade`) with unit tests.
- [x] Add `crates/liferaft-uki-upgrade` workspace crate (`inspect`, `apply`, `rollback`, `sign` subcommands) reusing existing workspace crates (`ring`, `ureq`, `base64`, `liferaft-core`).
- [x] Add `POST /v1/uki/upgrade` and `POST /v1/uki/rollback` (`OU=admin` mTLS) in `crates/liferaft-agent`, plus `api/v1/openapi.yaml`, `api/v1/schemas/uki-release.v1alpha1.schema.json`, and RBAC/contract tests.
- [x] Add `tools/upgrader/Containerfile`, `scripts/build-upgrader.sh`, `scripts/test-qemu-uki-upgrade.sh`, `Makefile` targets, and update `scripts/coverage.sh`.
- [x] Run `make verify`, `pre-commit run --all-files`, and `make test-qemu-uki-upgrade ARCH=aarch64`.
- [x] Build `liferaft-uki-upgrade` (`aarch64`/`x86_64`) + signed `liferaft-baremetal-prod.efi` (`x86_64`) and coordinate live Talos Job verification on `rpi5-cp-01` + T490s cutover with `home-lab` (`t14`).
- [x] Update docs (`doc/runbooks/uki-upgrade.md`, `doc/status.md`, `doc/log.md`, `doc/index.md`), close `liferaft-uki-upgrade`, commit and push.

## Success Criteria

- `liferaft-uki-upgrade` refuses mismatched arch/board, invalid PE/UKI sections, bad Ed25519 signatures, bad SHA-256 digests, path traversal, and crash-mode writes.
- Upgrades back up the previous UKI outside `EFI/Linux/`, update all required board paths atomically (3 paths on RPi 5; preserves `systemd-boot` on standard UEFI), re-verify on-disk SHA-256, and support clean rollback + idempotent no-op.
- Both `POST /v1/uki/upgrade` (`OU=admin` mTLS) and `liferaft-uki-upgrade` CLI pass unit tests, `make verify`, and live QEMU UEFI E2E (`make test-qemu-uki-upgrade ARCH=aarch64`).
- Verified live from running Talos on `rpi5-cp-01` without rebooting or touching Tinkerbell, and ThinkPad T490s migration path ready/verified with `home-lab` (`t14`).
