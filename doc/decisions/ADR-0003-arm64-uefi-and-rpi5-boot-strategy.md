# ADR-0003: `arm64` UEFI Firmware, Kernel, and Raspberry Pi 5 Boot Strategy

## Status

Accepted

## Date

2026-12-10

## Context

`liferaft` standardizes on an **EFI-only, GRUB-less** Type #2 UKI boot path
(`systemd-boot` -> `liferaft` UKI -> `SYS_kexec_file_load` -> target OS, with
`KEXEC_FILE_ON_CRASH` returning control on main-OS panic) across both `amd64`
and `arm64` hosts ([ADR-0002](ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)).

Unlike `amd64` PCs and enterprise `arm64` servers (including **NVIDIA DGX Spark
(GB10)**), the **Raspberry Pi 5** (BCM2712 + RP1 southbridge) does not ship
native UEFI firmware in its SPI EEPROM, requires board-specific firmware/DTB
assets on Partition 1 ESP, and hits several real-hardware hazards across UEFI
NVMe DMA, BL31 PSCI `CPU_OFF`, `VA_BITS=52` `kexec`, RP1 interrupt masking in
the crash path, and `crashkernel=` sizing.

We evaluated all firmware and kernel options against primary upstream sources
([arm64-rpi5-uefi-feasibility.md](../considerations/arm64-rpi5-uefi-feasibility.md))
and validated the chosen stack end-to-end on a physical 16 GiB Raspberry Pi 5
(BCM2712 D0) with a 52Pi P33 M.2 NVMe HAT ([2026-12-10-rpi5-uefi-spike.md](../development/2026-12-10-rpi5-uefi-spike.md)).

## Decision

1. **Use upstream U-Boot (`v2026.10+`) UEFI as the Raspberry Pi 5 UEFI layer —
   not EDK2 `rpi5-uefi`.**
   - Boot chain: `RPi 5 SPI EEPROM -> u-boot.bin (UEFI) -> EFI/BOOT/BOOTAA64.EFI
     (systemd-boot) -> EFI/Linux/liferaft-rpi5-<profile>.efi`.
   - Maintain a minimal, auditable U-Boot patchset (`tools/builder/patch-uboot-rpi5.py`)
     until upstream merges the fixes: skip internal RP1 PCIe bridge
     (`pcie@1000120000`) during U-Boot PCI scan, inherit PCI host controller
     inbound `dma-ranges` onto NVMe PCI endpoints and `UCLASS_BLK` I/O queues
     (fixing BCM2712 `0x10_0000_0000` DMA offset `err=-110`), mirror console
     output to RP1 `UART0` (`0x1c00030000`), and include `nvme` in `boot_targets`.
2. **Standardize all `arm64` `liferaft` UKI kernels on `CONFIG_ARM64_4K_PAGES=y`
   and `CONFIG_ARM64_VA_BITS_48=y` with `CONFIG_KEXEC_FILE=y` and
   `CONFIG_CRASH_DUMP=y`.**
   - Avoids Debian Trixie `cloud-arm64`'s missing `CONFIG_KEXEC_FILE` and
     `VA_BITS=52` (`FEAT_LPA2`) `kexec` page-table panics, while remaining
     compatible with `kexec` into either 4 KiB or 64 KiB target OS kernels
     (including Talos `arm64` and Ubuntu DGX OS on GB10).
   - For **Raspberry Pi 5** (`LIFERAFT_BOARD=rpi5`), build `raspberrypi/linux`
     (`rpi-6.12.y`, `bcm2712_defconfig` + 4K/`VA_BITS=48` fragment) with the
     RP1 crash-shutdown NULL-guard patch (`tools/builder/patch-kernel-rpi5.py`
     for `drivers/mfd/rp1.c`). Re-evaluate converging onto mainline Linux once
     mainline DT supports RP1 `UART0` (`ttyAMA0`) and full BCM2712 peripherals.
   - For **standard `arm64` UEFI/ACPI servers and NVIDIA DGX Spark (GB10)**,
     use the generic `arm64` UEFI/ACPI UKI (`LIFERAFT_BOARD=generic`) booted
     directly by platform UEFI firmware, powered by our cached upstream Linux
     `v6.18.68` LTS 4K/`VA_BITS=48` kernel (`scripts/build-arm64-kernel.sh` ->
     `.cache/arm64-generic/`) with `realtek` PHY, `r8169` (RTL8127 `10ec:8127`
     and `rtl_nic/rtl8127a-1.fw`), `mlx5_core` (ConnectX-7), `nvme`, and
     `CONFIG_KEXEC_FILE=y` (Secure Boot own-key signing remains tracked
     separately).
3. **Boot the RPi 5 `liferaft` BMC UKI with `nr_cpus=1` so stock EEPROM BL31
   never powers off secondary cores before `kexec`.**
   - Stock RPi 5 EEPROM BL31 permanently powers down secondary cores on PSCI
     `CPU_OFF` ([raspberrypi/arm-trusted-firmware#2](https://github.com/raspberrypi/arm-trusted-firmware/pull/2)).
     Keeping `liferaft` on 1 CPU leaves CPUs 1–3 in the cold-boot hold pen so
     every kexec'd target OS wakes all 4 cores cleanly (`ONLINE_CPUS=0-3`)
     without requiring operators to flash custom EEPROM firmware.
4. **Use microSD strictly as bootstrap installer media on RPi 5, and run
   NVMe-only in production over wired RP1 Gigabit Ethernet.**
   - `liferaft-core` (`esp.rs`, `bootstrap.rs`) treats booted `Mmc` media as
     bootstrap-only when an internal `Nvme` disk is present, auto-installing
     Partition 1 ESP with SHA-256 verification of both standard UEFI files and
     RPi 5 board firmware files (`config.txt`, `u-boot.bin`, `bcm2712*.dtb`,
     `overlays/*`). Once installed, the microSD card is removed and the Pi 5
     cold-boots directly from NVMe.
   - RPi 5 UKIs exclude Wi-Fi drivers/firmware (`brcmfmac`), reducing the dev
     UKI from `31.4 MiB` to `22.4 MiB`.
5. **Require `crashkernel=512M` on Raspberry Pi 5 targets (and omit RP1
   `earlycon=pl011,mmio32,0x1f00030000`).**
   - `crashkernel=256M` silently hangs on 16 GiB RPi 5 due to reserved RAM
     near the 4 GiB boundary plus kernel/initrd/DMA footprint; `crashkernel=512M`
     recovers reliably in ~12 s with ~407 MiB available RAM and a valid 15.5 GiB
     ELF `/proc/vmcore`.
   - `earlycon=pl011,mmio32,0x1f00030000` must not be set because RP1 PCIe
     bridge reset temporarily unmaps `0x1f00030000` during `pcie-brcmstb`
     probe, hanging the bus.

## Consequences

### Positive

- **Zero divergence from EFI-only, GRUB-less `liferaft`:** RPi 5 boots the
  exact same `systemd-boot` -> Type #2 UKI -> `liferaft-agent` ->
  `SYS_kexec_file_load` / `KEXEC_FILE_ON_CRASH` lifecycle as `amd64` and
  standard `arm64` UEFI servers.
- **Works on stock RPi 5 SPI EEPROMs** (no custom BL31/TF-A flashing required)
  and supports both BCM2712 C1 and D0 silicon with SD-less NVMe cold boot.
- **Full 4-core target OS execution** after `kexec` and **12 s automated panic
  recovery** with valid `/proc/vmcore` and `:8443` diagnostics.
- **Clear path for DGX Spark (GB10) and standard `arm64` servers:** native
  UEFI/ACPI + 4K/`VA_BITS=48` kernel architecture requires no board-specific
  firmware layer.

### Negative

- **Two small out-of-tree patches to maintain** until upstreamed:
  `tools/builder/patch-uboot-rpi5.py` (U-Boot BCM2712 NVMe DMA + RP1 skip) and
  `tools/builder/patch-kernel-rpi5.py` (`raspberrypi/linux` `drivers/mfd/rp1.c`
  NULL guard).
- **Separate board kernel build for RPi 5** (`LIFERAFT_BOARD=rpi5` using
  `raspberrypi/linux` `rpi-6.12.y`) until mainline Linux ships complete RP1
  `UART0` and BCM2712 DT support.
- **512 MiB `crashkernel=` reservation on RPi 5** (higher than the `192M–256M`
  QEMU `aarch64` floor, though modest on 8–16 GiB RPi 5 boards and aligned
  with `liferaft-crash-upload`'s 512 MiB budget).

### Risks

- **Upstream drift on `rpi-6.12.y` or U-Boot tags:** Mitigated by pinning
  U-Boot (`v2026.10`) and failing fast on exact-match assertions inside both
  patch scripts.
- **NVIDIA DGX Spark (GB10) untested on physical silicon:** Secure Boot
  enrollment (`sbsign`/MOK), ConnectX-7 (`mlx5_core`) firmware/driver reset
  under `reset_devices`, and 64 KiB target-kernel `kexec` remain to be
  validated once GB10 hardware is available.

## Alternatives Considered

- **EDK2 `rpi5-uefi` forks (`worproject`, `eotics-com`):** `worproject/rpi5-uefi`
  is archived, forks lack persistent EEPROM NVRAM, ACPI remains partial, and
  firmware serial output is hard-coded to the 3-pin JST-SH debug header
  (`UART10`) instead of 40-pin GPIO `UART0`.
- **Mainline Linux (`6.19`–`7.3`) on RPi 5 immediately:** Still lacks RP1
  `UART0` DT nodes (`ttyAMA0` on GPIO pins 8/10) and several BCM2712/RP1
  peripherals; revisiting once mainline parity lands is straightforward because
  the UKI interface does not change.
- **Vendor `config.txt` direct Linux boot (non-UEFI) on RPi 5:** Breaks
  `liferaft`'s EFI-only uniformity, `LoaderDevicePartUUID` ESP attestation, and
  `systemd-boot` Type #2 UKI workflow.

## References

- [`arm64` / Raspberry Pi 5 End-to-End Boot, FDT Merge & Native `SYS_kexec_load`](../architecture/arm64-kexec-and-fdt.md)
- [Raspberry Pi 5 UEFI Bring-Up Spike Report](../development/2026-12-10-rpi5-uefi-spike.md)
- [RPi 5 `kexec` -> Talos v1.14.7 Investigation Log](../development/2026-12-10-rpi5-talos-kexec-investigation.md)
- [ARM64 UEFI Bring-Up Feasibility (RPi 5 & DGX Spark)](../considerations/arm64-rpi5-uefi-feasibility.md)
- [ADR-0002: EFI-Only GRUB-less OS-Agnostic Boot and LVM Storage](ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
- [Plan: Raspberry Pi 5 EFI-Only UEFI Bring-Up](../plans/2026-12-10-rpi5-uefi-bringup.md)
- Upstream issues: [raspberrypi/arm-trusted-firmware#2](https://github.com/raspberrypi/arm-trusted-firmware/pull/2)
- `bd` tickets: `liferaft-arch-arm64`, `liferaft-rpi5-uboot-nvme`, `liferaft-rpi5-nvme-bootstrap`, `liferaft-rpi5-console-wifi`, `liferaft-rpi5-hw-gates`, `liferaft-rpi5-docs-adr`
