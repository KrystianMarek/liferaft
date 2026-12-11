# Plan: Per-Target Device Tree (`dtb`) `kexec` Support & RPi 5 CaptainOS Kernel Parity

**Status:** Complete
**Date:** 2026-12-10 (completed 2026-12-11)
**Ticket:** `bd` `liferaft-per-target-dtb` (closed; follow-up: `liferaft-rpi5-talos-kexec` closed, `liferaft-arm64-kexec-uefi-smbios` open, `liferaft-native-tink-agent` open)

> **Completion note (2026-12-11):** Initial implementation landed in `28822ff`. During physical Raspberry Pi 5 hardware bring-up against Talos v1.14.7 (`6.18.65-talos`, `liferaft-rpi5-talos-kexec`), `kexec-tools` on `aarch64` was superseded by a pure-Rust native `SYS_kexec_load` loader with a 48-byte AArch64 trampoline (`9c5277d`), `#address-cells`/`#size-cells` translation in `merge_live_board_fdt()`, and automatic RP1 `arm,sbsa-uart` + `amba_console` cmdline resolution (`4ff4c81`). Verified live on RPi 5 in Run #8C-2 and hands-free Gate 5 reboot (`machine is running and ready` with live `ttyAMA0` console). See [doc/architecture/arm64-kexec-and-fdt.md](../architecture/arm64-kexec-and-fdt.md).

## Objective

Enable `liferaft` on `arm64` Device Tree boards (starting with Raspberry Pi 5) to kexec into target OS kernels that expect a different Device Tree binding than `liferaft`'s own kernel — specifically official upstream **Talos `v1.14.7` `arm64`** (`6.18.65-talos`, `sbc-raspberrypi@v0.2.2` `rp1_nexus` DTB) and future Talos `v1.15` / Linux `7.3` (`sbc-raspberrypi@v0.3.0` static PCIe DTB) — while keeping `liferaft`'s proven `rpi-6.12.y` kernel, `ttyAMA0` console, and `SYS_kexec_file_load` path intact for targets without a `dtb`.

## Scope

Included:
- Optional `dtb: Option<BootArtifactRef>` in `liferaft.io/v1alpha1` `BootTargetManifest` (covered by existing Ed25519 signature over `manifest.json` and SHA-256 verification) and optional `dtb_url` / `dtb_sha256` in `POST /v1/boot/kexec`.
- Pure-Rust live FDT merge helper (`liferaft-core::fdt::merge_live_board_fdt`) that copies board-runtime facts from `/sys/firmware/fdt` into the target `.dtb` before kexec: `/memory*`, `/reserved-memory` children (e.g., `atf@0`), `/chosen` UEFI properties (`linux,uefi-*`), enabled PCIe root-port `status` (e.g., `/axi/pcie@1000110000`), and factory Ethernet `local-mac-address` / `mac-address`.
- `kexec_load` execution path via bundled `/sbin/kexec` (`kexec-tools` in `aarch64` UKI) when a target DTB is provided, keeping `SYS_kexec_file_load` unchanged when `dtb` is `None`.
- RPi 5 kernel config updates in `scripts/build-rpi5-artifacts.sh`: enable `CONFIG_SUSPEND=y` + `CONFIG_KEXEC=y` (required by `ARCH_SUPPORTS_KEXEC` on `arm64`) and build in containerd/CaptainOS filesystem & networking features (`SQUASHFS`, `OVERLAY_FS`, `VETH`, `BRIDGE`, `BRIDGE_NETFILTER`, `NF_TABLES`, `NF_NAT`, `IP_NF_IPTABLES`, `NETFILTER_XT_*`, `FUSE_FS`) so `.cache/rpi5/vmlinuz.efi` also serves cleanly as an RPi 5 CaptainOS kernel.

Excluded:
- Running Tinkerbell actions natively inside `liferaft` without CaptainOS (tracked separately in `liferaft-native-tink-agent`).
- Crash-kernel DTB swapping inside kernels that disable `CONFIG_KEXEC` (like Talos `v1.14.7`, which enforces `CONFIG_KEXEC_IMAGE_VERIFY_SIG=y`).

## Tasks

- [x] Update `scripts/build-rpi5-artifacts.sh` to enable `CONFIG_SUSPEND=y`, `CONFIG_KEXEC=y`, and built-in CaptainOS containerd options, and assert `CONFIG_KEXEC=y` after `olddefconfig` (`28822ff`).
- [x] Add `kexec-tools` to `tools/builder/Dockerfile` and bundle `/sbin/kexec` (+ shared libs) into `aarch64` UKIs in `scripts/build-uki.sh` (`28822ff`; superseded on `aarch64` by native Rust `SYS_kexec_load` + 48-byte trampoline in `9c5277d`).
- [x] Add `dtb: Option<BootArtifactRef>` to `BootTargetManifest` and `load_verified_boot_target()` in `liferaft-core/src/boot_target.rs` (`28822ff`).
- [x] Implement `liferaft-core/src/fdt.rs` (`merge_live_board_fdt`) with full unit test coverage for `/memory`, `/reserved-memory` (with cell-width translation), PCIe `status`, RP1 `arm,sbsa-uart` rewrite, and `local-mac-address` preservation (`28822ff`, `9c5277d`, `4ff4c81`; UEFI `/chosen` preservation tracked in `liferaft-arm64-kexec-uefi-smbios`).
- [x] Add `kexec_load_with_dtb_and_boot()` in `liferaft-core/src/kexec.rs` and wire optional `dtb` through `liferaft-agent/src/boot.rs` (local `LIFERAFT-BOOT` + `POST /v1/boot/kexec`) (`28822ff`, `9c5277d`, `4ff4c81`).
- [x] Pass `cargo test --workspace` (91/91), `cargo clippy`, `cargo fmt`, `shellcheck`, `pre-commit`, rebuild RPi 5 artifacts + `liferaft-rpi5-dev.efi`, and validate live kexec into official Talos `v1.14.7` `arm64` on RPi 5 (`192.168.10.127`, Run #8C-2 + Gate 5 hands-free reboot).

## Success Criteria

- `cargo test --workspace` passes with new FDT merge + `BootTarget.dtb` validation tests.
- Existing `SYS_kexec_file_load` path (no `dtb`) is completely unchanged.
- RPi 5 `liferaft-rpi5-dev.efi` cleanly kexecs into official Talos `v1.14.7` `arm64` (`6.18.65-talos`) with `bcm2712-d-rpi-5-b.dtb`, bringing up all 4 CPUs, 16 GiB RAM, `/dev/nvme0n1`, and RP1 `eth0` with board MAC `88:a2:9e:87:90:35`.
