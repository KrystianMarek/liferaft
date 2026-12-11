# Physical Raspberry Pi 5 Live Talos Crash-Kernel Drill (`liferaft-rpi5-talos-crash-drill`)

**Date:** 2026-12-11
**Ticket:** `liferaft-rpi5-talos-crash-drill` (Closed — Verified on Physical Hardware)
**Plan:** [2026-12-11-rpi5-crashkernel-rp1-nexus.md](../plans/2026-12-11-rpi5-crashkernel-rp1-nexus.md)
**Related:** [arm64 Kexec & FDT Architecture](../architecture/arm64-kexec-and-fdt.md) · [RPi 5 Talos Kexec Investigation](2026-12-10-rpi5-talos-kexec-investigation.md) · [RPi 5 UEFI Spike](2026-12-10-rpi5-uefi-spike.md)

## Summary

Validated live kernel panic recovery from a running upstream **Talos Linux v1.14.7 (`6.18.65-talos`)** control-plane node (`rpi5-cp-01`, `192.168.10.127`, 16 GiB BCM2712 D0 + Lexar NM620 1 TB NVMe) in `talos-lab` into crash-mode `liferaft`.

Drill #1 uncovered a real hardware bug (`rpi-6.12.y` `drivers/mfd/rp1.c` NULL dereference on Talos's upstream `6.18` `rp1_nexus` DTB plus missing `clk_ignore_unused` in `liferaft-crashloader`). Upgrading the RPi 5 UKI kernel to **`rpi-6.18.y` (`6.18.67-v8-4k+`)** with dual-RP1 runtime handoff (`CONFIG_MFD_RP1=y` + `CONFIG_MISC_RP1=y`) and `adjust_cmdline_for_dtb()` in `liferaft-crashloader` fixed both issues on the first try. Drill #2 passed every acceptance criterion end-to-end with zero human intervention on recovery.

## Drill #1 — Hardware Bug Uncovered (`liferaft@4eadc56`, `6.12.121-v8-4k+`)

- **Trigger:** Privileged `kube-system/sysrq-shell` pod on `rpi5-cp-01` ran `echo 1 > /proc/sys/kernel/sysrq && sync && (sleep 1; echo c > /proc/sysrq-trigger)`.
- **Observed:** `6.18.65-talos` panicked cleanly (`kexec_crash_loaded=1`, `crashkernel=512M` at `0xe0000000..0x100000000`) and logged `Starting crashdump kernel... Bye!` (`build/rpi5-serial.log:51078`), then both serial (`ttyAMA0`) and Ethernet (`192.168.10.127` `:8443` / `:22`) stayed dead.
- **Root cause:**
  1. Talos `6.18.65` enables `CONFIG_KEXEC_FILE=y` with `# CONFIG_KEXEC is not set`, so `SYS_kexec_file_load(KEXEC_FILE_ON_CRASH)` always passes Talos's active `6.18` FDT (`pcie@1000120000` -> `rp1_nexus` [`pci1de4,1`] -> `rp1` -> `serial@30000` [`arm,sbsa-uart`]) to the crash kernel.
  2. `rpi-6.12.y` only had `drivers/mfd/rp1.c` (`CONFIG_MISC_RP1` did not exist in 6.12 and was silently dropped by `olddefconfig`). In `rp1_probe()`, `of_find_device_by_node(rp1_node->parent)` returned `NULL` because `rp1_node->parent` was `rp1_nexus` instead of `pcie@1000120000`, causing `&pcie_pdev->dev` to dereference `NULL` before `ttyAMA0` or `eth0` ever probed.
  3. `liferaft-crashloader` built the crash command line from the UKI's `.cmdline` without calling `adjust_cmdline_for_dtb()` against `/sys/firmware/fdt`, omitting `clk_ignore_unused` for `arm,sbsa-uart` under `rp1_nexus`.

## Fix Implemented

| Component | Change |
|---|---|
| `scripts/build-rpi5-artifacts.sh` | Bumped `RPI5_LINUX_BRANCH` from `rpi-6.12.y` to `rpi-6.18.y` (`6.18.67-v8-4k+`), enforced both `CONFIG_MFD_RP1=y` and `CONFIG_MISC_RP1=y` in post-`olddefconfig` verification, and preserved all CaptainOS containerd built-ins. |
| `tools/builder/patch-kernel-rpi5.py` | Updated `drivers/mfd/rp1.c` kdump NULL `pcie_irqd` guards for `6.18`, added the same guards to `drivers/misc/rp1/rp1_pci.c`, and added runtime `rp1_nexus` DT-topology handoff so `mfd/rp1.c` binds downstream U-Boot DTBs while `rp1_pci.c` binds upstream `6.18+` / Talos DTBs. |
| `crates/liferaft-crashloader/src/main.rs` | Applied `liferaft_core::kexec::adjust_cmdline_for_dtb()` against `/sys/firmware/fdt` when arming `KEXEC_FILE_ON_CRASH`, with unit test coverage. |

## Drill #2 — End-to-End Physical Hardware Pass (`6.18.67-v8-4k+`)

- **Artifact deployed:** `build/aarch64/liferaft-rpi5-dev.efi` (`24,948,736` bytes, SHA-256 `24e7152c4fd0ad155e418c360872ebec9f67f716c4dbe2d7dd0f41c5f26cf30e`) atomically installed and SHA-256 verified across all 3 NVMe ESP paths (`EFI/BOOT/BOOTAA64.EFI`, `EFI/Linux/liferaft-rpi5-dev.efi`, `EFI/Linux/liferaft-rpi5.efi`).
- **Cold U-Boot boot (`mfd/rp1.c`):** `6.18.67-v8-4k+` bound downstream RPi 5 DTB via `rp1 0002:01:00.0` (`PL011 AXI` `ttyAMA0`, `eth0` `192.168.10.127`), checked Smee (`403`), embedded the 24.9 MiB crash UKI, and `SYS_kexec_load`'d into `6.18.65-talos` (`boot sequence: done: 15.17s`), arming `liferaft-preinit` with `clk_ignore_unused`.

| Verification Check | Observed Result |
|---|---|
| Live panic -> crash kernel boot | `sysrq c` -> `Starting crashdump kernel... Bye!` -> `6.18.67-v8-4k+` up on serial + network in **13.5 s** (`rp1_pci 0002:01:00.0` bound `rp1_nexus`, `ttyAMA0` `SBSA`, `clk: Not disabling unused clocks`, `eth0` `1Gbps/Full` `192.168.10.127`) |
| `/proc/vmcore` | `16,713,920,512` bytes (~15.57 GiB), valid ELF64 LE header (`7f 45 4c 46 02 01 01 00`) |
| `GET :8443/v1/status` | `boot_mode: "crash"`, `state: "crash-recovery"`, `boot_media.status: "crash-recovery"`, `vmcore_present: true`, `vmcore_elf_valid: true` |
| `GET :8443/v1/diagnostics/crash` | Full `crash_report` JSON with `source_os` (`6.18.65-talos`), `source_cmdline`, `crash_reserved_bytes: 536870912`, and `dmesg_tail` |
| Dev SSH `:22` & RAM headroom | Key-only SSH verified; `free -m`: `475 MiB` total, `90 MiB` used, `343 MiB` available inside `crashkernel=512M` |
| ESP read-only safety | `/dev/nvme0n1p1` unmounted in `/proc/mounts`; read-only SHA-256 check matched `24e7152c...` on all 3 EFI paths |
| Hands-free recovery to Talos | `POST :8443/v1/power/reset` -> U-Boot -> `6.18.67-v8-4k+` -> Smee `403` -> `6.18.65-talos` (`boot sequence: done: 15.22s`, VIP `192.168.10.250` active, `kexec_crash_loaded=1`) |
| Post-drill `talos-lab` health (`t14`) | `Cluster/talos-lab` `AVAILABLE=True` (`CP 1/1`, `W 1/1`), both nodes `Ready`, `9/9` `kube-system` pods `1/1 Running`, `12/12` Talos services OK, `etcd` leader healthy (`raft 23956/23956`, `0` errors), `sysrq-shell` deleted |

## Related

- [Wiki Index](../index.md) · [Status](../status.md) · [Log](../log.md)
- [Plan: RPi 5 Dual-RP1 Crash Kernel](../plans/2026-12-11-rpi5-crashkernel-rp1-nexus.md)
- [ADR-0003: arm64 UEFI & RPi 5 Boot Strategy](../decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md)
