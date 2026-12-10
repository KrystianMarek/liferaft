# Plan: Destructive USB Auto-Installer, Build-Gated Guard, and Distinct Console Screens

- **Ticket:** `liferaft-usb-autoflash`
- **Status:** Complete
- **Date:** 2026-12-09
- **Related:** [doc/runbooks/usb-bootstrap.md](../runbooks/usb-bootstrap.md), [doc/architecture/control-plane.md](../architecture/control-plane.md), [doc/plans/2026-12-08-boot-target-usb-install-and-api-contract.md](2026-12-08-boot-target-usb-install-and-api-contract.md)

## Objective

Make booting from a `liferaft` USB stick a **self-contained, destructive bare-metal installer** by design, and clearly separate the USB installer experience from the internal-drive `liferaft` runtime:

1. **USB boot = destructive installer:** Booting from the USB stick immediately detects the internal target drive, flushes it clean, creates Partition 1 FAT32 ESP (`512 MiB` default), copies and SHA-256-verifies `systemd-boot`, the `liferaft` UKI, `/liferaft/config.env`, and any staged `authorized_keys`, `wifi.env`, and `pki/*`, then **auto-reboots** into the newly installed NVMe/internal ESP.
2. **Build-time feature gate (`LIFERAFT_USB_INSTALL_GUARD`):**
   - `LIFERAFT_USB_INSTALL_GUARD=1` (default): displays a destructive warning screen naming the target drive and existing partitions/VGs and waits for **Enter** (`tty0` keyboard or serial console) before wiping.
   - `LIFERAFT_USB_INSTALL_GUARD=0`: headless unattended mode that displays a short countdown (`LIFERAFT_USB_INSTALL_COUNTDOWN_SECS`, default `5`) and automatically flashes + reboots without user input.
3. **Internal drive boot = protected remote bootloader / recovery partition:** Once booted from the internal NVMe/disk ESP, `liferaft` protects Partition 1 ESP during subsequent iPXE / Tinkerbell / LVM OS installations and serves the mTLS REST API (plus dev SSH).
4. **Distinct console screens:** Visually unmistakable console layouts on `/dev/tty0` + serial for:
   - **USB Installer** (`LIFERAFT USB INSTALLER [DESTRUCTIVE]`)
   - **Internal Drive Ready** (`LIFERAFT READY [INTERNAL ESP — PROTECTED]`)
   - **Crash Recovery** (`LIFERAFT CRASH RECOVERY`)
5. **Remove redundant `/v1/bootstrap/install` HTTP endpoint:** Remove the API route, handler, capability entry, and OpenAPI/fixture artifacts while keeping the tested `liferaft-core::bootstrap` planning/execution/verification engine for the USB installer itself.

## Scope

### In Scope

- **`crates/liferaft-core/src/esp.rs`**:
  - Extend `EspBootstrapConfig` and `parse_config_env` with USB installer settings:
    - `usb_install_guard: Option<bool>` (`LIFERAFT_USB_INSTALL_GUARD`, default `true`)
    - `usb_install_countdown_secs: Option<u64>` (`LIFERAFT_USB_INSTALL_COUNTDOWN_SECS`, default `5`)
    - `usb_install_disk: Option<String>` (`LIFERAFT_INSTALL_DISK`, optional explicit target for multi-disk hosts)
    - `usb_install_esp_mib: Option<u64>` (`LIFERAFT_INSTALL_ESP_MIB`, default `512`)
  - Unit tests covering config parsing and defaults.
- **`crates/liferaft-core/src/bootstrap.rs`**:
  - Add `select_install_target_disk(state, boot_media, configured_disk)` that:
    - Always excludes the booted USB disk, any removable disk, and any USB-transport disk.
    - Uses `configured_disk` when provided (still enforcing non-USB/non-removable checks).
    - Auto-selects the sole internal disk when exactly one candidate exists.
    - Fails closed with a clear diagnostic error when `0` or `>1` internal disks exist without `LIFERAFT_INSTALL_DISK`.
  - Keep `collect_usb_bootstrap_assets`, `plan_bootstrap_install`, and `execute_bootstrap_install` (with full SHA-256 verification and raw ESP attestation), always passing `wipe_existing: true` and copying staged PKI / Wi-Fi / authorized keys + runtime `config.env` (without `LIFERAFT_USB_INSTALL_*` keys).
  - Unit tests for single-disk auto-selection, multi-disk fail-closed refusal, explicit disk override, and booted-USB refusal.
- **`crates/liferaft-agent/src/main.rs`**:
  - When `boot_media` is proven USB bootstrap (`is_usb_bootstrap == true`):
    - Enter dedicated `run_usb_installer(...)` flow immediately (do not stall on slow Wi-Fi/DHCP before showing the installer screen).
    - Inspect storage passively (`inspect_storage()`), select target internal disk via `select_install_target_disk`, and render the distinct **USB INSTALLER** screen on `/dev/tty0` + serial showing:
      - Source USB device (`partPath`, `partName`)
      - Target internal disk (`path`, `transport`, size, existing partitions & LVM VGs that will be erased)
      - Mode (`GUARDED: Press ENTER to ERASE & install` or `UNATTENDED AUTO-FLASH: starting in Ns`)
    - In guarded mode, listen concurrently on `/dev/tty0` (keyboard) and `stdin` (serial) for Enter (`\n` or `\r`); ignore stray non-Enter keys until Enter is pressed.
    - In auto mode, count down `N` seconds with clear serial/tty0 progress.
    - Execute `collect_usb_bootstrap_assets` -> `plan_bootstrap_install` (`wipe_existing: true`) -> `execute_bootstrap_install`, printing live step progress (`[1/4]`..`[4/4]`) and verified ESP SHA-256.
    - On success: print `[LIFERAFT] USB_INSTALL_COMPLETE` + verified summary + `"Auto-rebooting into <disk> in 5s (unplug USB if UEFI boot order prefers USB)..."`, `sync()`, and `libc::reboot(LINUX_REBOOT_CMD_RESTART)`.
    - On failure (e.g. 0 disks, ambiguous >1 disks, write/verify error): print a clear `[LIFERAFT] USB_INSTALL_FAILED` error screen, bring up network + dev SSH (if `dev` profile) for inspection, and stay alive instead of rebooting.
  - When booted from internal drive (`is_usb_bootstrap == false`):
    - Render the distinct **LIFERAFT READY [INTERNAL ESP — PROTECTED]** screen on `/dev/tty0` + serial (and **LIFERAFT CRASH RECOVERY** when in crash mode).
    - Keep Partition 1 ESP protection active across all storage/iPXE/kexec operations.
  - Remove `POST /v1/bootstrap/install` route, `handle_bootstrap_install`, `bootstrapUsbInstall` capability flag, and obsolete API unit tests; add unit tests confirming `POST /v1/bootstrap/install` returns `404 not_found` and verifying both console banner renderers (`usb-installer` vs `internal-esp`).
- **`scripts/build-usb-image.sh` & `Makefile`**:
  - Add build-time env vars (and `Makefile` passthrough):
    - `LIFERAFT_USB_INSTALL_GUARD` (`1` default = hit-Enter guard, `0` = unattended auto-flash)
    - `LIFERAFT_USB_INSTALL_COUNTDOWN_SECS` (`5` default for auto mode)
    - `LIFERAFT_USB_INSTALL_DISK` (optional explicit target device)
    - `LIFERAFT_USB_INSTALL_ESP_MIB` (`512` default)
  - Write these keys into `::/liferaft/config.env` on the USB ESP.
- **`api/v1/`**:
  - Remove `/v1/bootstrap/install` and `BootstrapInstallRequest` from `api/v1/openapi.yaml`.
  - Remove `api/v1/fixtures/bootstrap-install.valid.json` and `api/v1/fixtures/bootstrap-install.invalid-unknown-field.json`.
  - Update Rust contract test in `crates/liferaft-agent/src/main.rs`.
- **QEMU E2E Verification (`scripts/test-qemu-usb.sh` & `scripts/test-qemu-usb-install.sh`)**:
  - `test-qemu-usb-install.sh`: build prod USB with `LIFERAFT_USB_INSTALL_GUARD=0` + staged PKI, attach USB + pre-populated NVMe (containing an existing partition/LVM signature to prove destructive flush!), boot QEMU UEFI, observe USB installer screen -> automatic wipe/install -> SHA-256 verification -> auto-reboot trigger, detach USB, cold-boot NVMe alone, and verify the **INTERNAL ESP — PROTECTED** screen, `https-mtls` active from `/dev/nvme0n1p1`, matching ESP SHA-256, and `404` on `/v1/bootstrap/install`.
  - `test-qemu-usb.sh`: verify `LIFERAFT_USB_INSTALL_GUARD=1` stops at the `Press ENTER` destructive warning screen without wiping the NVMe, then proceeds to wipe/install + reboot once Enter is sent over serial, and boots cleanly from the installed NVMe ESP with dev SSH + mock-Smee iPXE `kexec`.
- **Documentation**:
  - Update `doc/runbooks/usb-bootstrap.md`, `doc/architecture/control-plane.md`, `doc/status.md`, `doc/index.md`, and `doc/log.md`.

### Out of Scope

- Tinkerbell Rufio bridge / Redfish shim / CAPT manifests (tracked separately in `liferaft-arch-capi`, immediately next after this change).
- Custom LVM layout creation during USB install (USB install creates only the clean Partition 1 FAT32 ESP and leaves the remaining space clean for remote orchestration / iPXE / LVM templates).

## Tasks

- [x] Add USB installer config keys & target-disk auto-selection in `liferaft-core` (`esp.rs`, `bootstrap.rs`) with unit tests.
- [x] Implement `run_usb_installer` (guarded Enter prompt on `tty0` + serial, unattended auto-flash countdown, progress updates, auto-reboot), distinct console banners (`USB INSTALLER` vs `INTERNAL ESP — PROTECTED`), and remove `POST /v1/bootstrap/install` in `liferaft-agent`.
- [x] Wire `LIFERAFT_USB_INSTALL_GUARD` and related build-time knobs into `scripts/build-usb-image.sh` and `Makefile`.
- [x] Remove `/v1/bootstrap/install` from `api/v1/openapi.yaml` and `api/v1/fixtures/`.
- [x] Update and run `scripts/test-qemu-usb-install.sh` (`guard=0` prod mTLS auto-flash + NVMe cold boot) and `scripts/test-qemu-usb.sh` (`guard=1` Enter prompt + NVMe cold boot).
- [x] Rebuild `build/x86_64/liferaft-usb-dev.img` with `.secret/wifi`, SSH key, and `LIFERAFT_USB_INSTALL_GUARD=1` (ready to flash & test on bare-metal `x86_64` hardware).
- [x] Update docs (`usb-bootstrap.md`, `control-plane.md`, `status.md`, `index.md`, `log.md`), commit, push, and sync `bd`.

## Milestones

1. Core target selection & config parsing complete (`cargo test --workspace` green).
2. Agent USB installer flow, distinct screens, and API cleanup complete (`cargo test` + `clippy` green).
3. Live QEMU UEFI E2E passed for both `guard=0` (auto-flash prod mTLS) and `guard=1` (interactive Enter guard dev).
4. Fresh bare-metal `x86_64` dev USB image rebuilt and verified, docs updated, all changes pushed.

## Dependencies

- Existing `liferaft-core::bootstrap` engine and `scripts/build-usb-image.sh` (already complete).
- Docker builder (`liferaft-builder:x86_64`) and QEMU OVMF (available locally).

## Success Criteria

- Booting a `LIFERAFT_USB_INSTALL_GUARD=1` USB image displays the unmistakable **USB INSTALLER [DESTRUCTIVE]** screen naming the target internal disk and waits for Enter before wiping; pressing Enter wipes, installs `liferaft` onto Partition 1 ESP, verifies SHA-256, and auto-reboots into the internal NVMe ESP.
- Booting a `LIFERAFT_USB_INSTALL_GUARD=0` USB image automatically flushes an existing/blank internal disk, verifies SHA-256, and auto-reboots without human input.
- Multi-disk ambiguity (>1 internal disks without `LIFERAFT_INSTALL_DISK`) and 0-disk hosts fail closed with a clear error screen and never wipe the wrong disk or the booted USB stick.
- Booting from the installed internal NVMe ESP displays the distinct **LIFERAFT READY [INTERNAL ESP — PROTECTED]** screen, serves the API (`https-mtls` in prod / dev HTTP+SSH in dev), protects Partition 1 ESP, and returns `404` on `/v1/bootstrap/install`.
