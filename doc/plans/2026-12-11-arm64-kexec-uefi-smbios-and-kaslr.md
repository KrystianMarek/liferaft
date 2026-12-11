# Plan: Preserve UEFI/SMBIOS and Inject Fresh KASLR/RNG Seeds Across `arm64` `SYS_kexec_load`

**Status:** Complete (verified on physical RPi 5 `rpi5-cp-01` + `6.18.65-talos`, 2026-12-11)
**Tickets:** `liferaft-arm64-kexec-uefi-smbios` (P2 bug) · `liferaft-arm64-fdt-kaslr-seed` (P2 feature)
**Related:** [arm64 Kexec & FDT Architecture](../architecture/arm64-kexec-and-fdt.md) · [RPi 5 Talos Kexec Investigation](../development/2026-12-10-rpi5-talos-kexec-investigation.md) · [RPi 5 Live Talos Crash Drill](../development/2026-12-11-rpi5-talos-crash-drill.md)

## Objective

Close the two remaining `arm64` FDT/kexec gaps before building the first production RPi 5 UKI (`liferaft-rpi5-prod-uki`):

1. **Preserve UEFI + SMBIOS 3.x across native `arm64` `SYS_kexec_load`** (`liferaft-arm64-kexec-uefi-smbios`) so kexec'd Talos `6.18.65-talos` populates `/sys/firmware/dmi/tables`, `hardware.SystemInfoController` stops logging `open /dev/mem: no such file or directory`, and `talosctl get systeminformations` returns real Raspberry Pi 5 SMBIOS metadata.
2. **Inject fresh random `/chosen/kaslr-seed` and `/chosen/rng-seed`** (`liferaft-arm64-fdt-kaslr-seed`) on every native `arm64` `SYS_kexec_load` so kexec'd kernels enable KASLR (`KASLR enabled` instead of `KASLR disabled due to lack of seed`) and initialize early CRNG entropy.

## Design & Kernel-Verified Safety Invariants

Verified against `external/linux-6.18.65/drivers/firmware/efi/efi-init.c:159-278`, `external/linux-6.18.65/drivers/of/kexec.c:23,461-496`, and live RPi 5 U-Boot `v2026.10` FDT (`/chosen` + Gate 3 `SYS_kexec_file_load` boot log):

1. **All-or-nothing UEFI `/chosen` preservation (`crates/liferaft-core/src/fdt.rs`):**
   - `merge_live_board_fdt()` first strips any stale `linux,uefi-*` / `smbios3-entrypoint` properties from the target DTB.
   - It then inspects the live `/sys/firmware/fdt` `/chosen` node and copies the 5 UEFI properties **only when all 5 are present and structurally valid**:
     - `linux,uefi-system-table`: 8-byte BE `u64` (`!= 0`)
     - `linux,uefi-mmap-start`: 8-byte BE `u64` (`!= 0`)
     - `linux,uefi-mmap-size`: 4-byte BE `u32` (`!= 0`)
     - `linux,uefi-mmap-desc-size`: 4-byte BE `u32` (`>= 40` and `<= mmap_size`)
     - `linux,uefi-mmap-desc-ver`: 4-byte BE `u32` (`== 1`, matching `efi-init.c:252`)
   - When those 5 are valid, also preserve `smbios3-entrypoint` (8-byte BE `u64`, `!= 0`) if present in live `/chosen`. If the live FDT has no UEFI metadata or only a partial/malformed set, copy none of them (safe pure-DT fallback).
   - `patch_chosen_for_kexec()` keeps valid complete UEFI + SMBIOS properties intact (and still strips any partial/malformed `linux,uefi-*` set so `efi_memmap_init_early()` can never panic).

2. **Layout overlap guard (`crates/liferaft-core/src/fdt.rs` + `crates/liferaft-core/src/kexec.rs`):**
   - Linux `efi_init()` calls `memblock_reserve()` on `linux,uefi-mmap-start..+size` (`efi-init.c:271-272`), which protects it from first-stage Linux allocations, but `memblock_reserve()` regions can still appear inside `System RAM` in `/proc/iomem`.
   - Add `extract_uefi_reserved_ranges(dtb_bytes, page_size)` in `fdt.rs` and `subtract_reserved_ranges(free_ram, reserved)` in `kexec.rs`, and subtract page-aligned UEFI mmap, UEFI system table, and SMBIOS entry point ranges from `free_ram` inside `kexec_load_arm64_native()` before `plan_arm64_kexec_layout()`.

3. **Fresh `/chosen/kaslr-seed`, `/chosen/rng-seed`, and `/chosen/linux,booted-from-kexec` (`crates/liferaft-core/src/fdt.rs`):**
   - Match Linux `drivers/of/kexec.c:461-495`:
     - Replace `/chosen/kaslr-seed` with a fresh non-zero 8-byte big-endian `u64`.
     - Replace `/chosen/rng-seed` with a fresh 128-byte (`RNG_SEED_SIZE`) cryptographic random buffer.
     - Set empty `/chosen/linux,booted-from-kexec`.
   - Read entropy from `/dev/urandom` using standard library `File::read_exact` (zero new dependencies, zero `unsafe`, works on Linux and macOS). Keep the existing `patch_chosen_for_kexec()` signature intact and factor a pure `patch_chosen_for_kexec_with_seeds()` helper for deterministic unit tests.

## Scope

### Included

- `crates/liferaft-core/src/fdt.rs`: all-or-nothing UEFI/SMBIOS preservation in `merge_live_board_fdt()` and `patch_chosen_for_kexec()`, `extract_uefi_reserved_ranges()`, fresh `kaslr-seed` (8 B) + `rng-seed` (128 B) + `linux,booted-from-kexec`, and unit tests.
- `crates/liferaft-core/src/kexec.rs`: `subtract_reserved_ranges()` applied to UEFI/SMBIOS ranges in `kexec_load_arm64_native()` before `plan_arm64_kexec_layout()`, plus unit tests.
- Verification: `make verify` (`factory-gate` R1), `aarch64` QEMU UEFI E2E (`make test-qemu-bootloader ARCH=aarch64`), rebuilt `liferaft-rpi5-dev.efi` (`6.18.67-v8-4k+`), and live physical RPi 5 (`rpi5-cp-01`) validation with `home-lab` (`t14`).
- Wiki updates (`doc/architecture/arm64-kexec-and-fdt.md`, `doc/status.md`, `doc/log.md`, `doc/plans/README.md`) and closing both `bd` tickets.

### Excluded

- Production mTLS UKI build/rollout (`liferaft-rpi5-prod-uki`, queued next).
- `x86_64` kexec paths (unchanged).

## Tasks

- [x] Implement validated all-or-nothing UEFI/SMBIOS preservation and `extract_uefi_reserved_ranges()` in `crates/liferaft-core/src/fdt.rs`.
- [x] Implement fresh `/chosen/kaslr-seed` (8 B), `/chosen/rng-seed` (128 B), and `/chosen/linux,booted-from-kexec` in `patch_chosen_for_kexec()` using `/dev/urandom`.
- [x] Subtract UEFI/SMBIOS reserved ranges from `free_ram` in `kexec_load_arm64_native()` (`crates/liferaft-core/src/kexec.rs`) before `plan_arm64_kexec_layout()`.
- [x] Add/update unit tests in `fdt.rs` and `kexec.rs` covering valid/partial UEFI preservation, range subtraction, and non-zero/non-static random seeds.
- [x] Run `make verify` and `make test-qemu-bootloader ARCH=aarch64`.
- [x] Rebuild `build/aarch64/liferaft-rpi5-dev.efi`, deploy to `rpi5-cp-01` with `t14` (Option A), and verify live Talos `6.18.65-talos` UEFI/SMBIOS + KASLR + `talosctl get systeminformations` + zero `/dev/mem` errors + `kexec_crash_loaded=1`.
- [x] Update docs, close `liferaft-arm64-kexec-uefi-smbios` and `liferaft-arm64-fdt-kaslr-seed`, commit and push.

## Milestones

1. **Unit tests & QEMU E2E green** — `make verify` + `make test-qemu-bootloader ARCH=aarch64` pass.
2. **Physical RPi 5 Talos verified** — `6.18.65-talos` boots with `EFI v2.11 by Das U-Boot`, `SMBIOS 3.0`, `KASLR enabled`, zero `SystemInfoController` `/dev/mem` errors, populated `talosctl get systeminformations`, 16 GiB RAM, NVMe, RP1 `eth0`, `ttyAMA0`, and `kexec_crash_loaded=1`.

## Dependencies

- User approval of this plan before editing `crates/liferaft-core/src/{fdt,kexec}.rs`.
- `home-lab` (`t14`) Option A coordination to deploy the rebuilt UKI to `rpi5-cp-01` and run `talosctl get systeminformations`.

## Success Criteria

- `6.18.65-talos` kexec'd from `liferaft` logs `efi: EFI v2.11 by Das U-Boot`, `SMBIOS 3.0=...`, and `KASLR enabled` (no `KASLR disabled due to lack of seed`).
- Zero `hardware.SystemInfoController` `/dev/mem` errors in serial or Talos logs.
- `talosctl get systeminformations` returns Raspberry Pi 5 SMBIOS fields.
- Full 16 GiB RAM, NVMe, RP1 `eth0`, `ttyAMA0`, `talos-lab` `Ready`, and `kexec_crash_loaded=1` (`512M`) remain green.
