# Spike Report: Raspberry Pi 5 EFI-Only UEFI, NVMe Cold Boot, `kexec`, and Crash-Kernel Recovery (`liferaft-arch-arm64`)

_Date: 2026-12-10 · Tickets: `liferaft-arch-arm64`, `liferaft-rpi5-console-wifi`, `liferaft-rpi5-nvme-bootstrap`, `liferaft-rpi5-uboot-nvme`, `liferaft-rpi5-hw-gates` · Decision: [ADR-0003](../decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md)_

## Summary

We brought `liferaft` up on a physical **16 GiB Raspberry Pi 5** over a strict
**EFI-only, GRUB-less** boot chain (`RPi 5 SPI EEPROM -> U-Boot v2026.10 UEFI
-> systemd-boot -> Type #2 UKI`), verified zero-touch microSD-to-NVMe
auto-installation and **SD-less NVMe cold boot**, proved `SYS_kexec_file_load`
into a second `arm64` kernel with **all 4 Cortex-A76 cores online**, and proved
end-to-end `KEXEC_FILE_ON_CRASH` (`kexec -p`) panic recovery back into
`liferaft` crash mode with a valid **15.5 GiB ELF `/proc/vmcore`**, live `:8443`
REST API, dev SSH, and clean `POST /v1/power/reset` recovery.

Bringing up physical BCM2712/RP1 silicon uncovered **five real hardware and
upstream firmware/kernel bugs** that QEMU `aarch64` never surfaces. Each was
root-caused, fixed or worked around cleanly, and re-verified on hardware.

---

## Hardware Testbed

| Component | Details |
|---|---|
| Board | Raspberry Pi 5 Model B Rev 1.1, **16 GiB** (`0xe04171`, BCM2712 **D0** stepping) |
| PCIe / NVMe HAT | 52Pi P33 M.2 NVMe HAT (EP-0241), `dtparam=pciex1` (PCIe x1 5.0 GT/s Gen 2.0) |
| Internal NVMe | **Lexar SSD NM620 1TB** (`1d97:1202`, 953.9 GiB, 512 B sectors) |
| Bootstrap media | 31.9 GB microSD card (used only for initial bootstrap install, removed for runtime) |
| Network | Wired RP1 Gigabit Ethernet (`macb`, Broadcom BCM54213PE PHY, `eth0` `88:a2:9e:87:90:35`, 1 Gbps DHCP `192.168.10.140`); Wi-Fi intentionally excluded |
| Serial console | Waveshare Industrial USB TO TTL (D) (`FT232R`, 3.3 V) on 40-pin GPIO header: Pin 6 (`GND`), Pin 8 (`GPIO14 TXD0`), Pin 10 (`GPIO15 RXD0`) -> `ttyAMA0` at `115200 8N1` |
| SPI EEPROM | Stock RPi 5 EEPROM (`BOOT_ORDER` includes `[nvme]`, BL31 PSCI v1.1) |

---

## Measured Artifact Sizes

| Artifact | Size | Notes |
|---|---|---|
| `.cache/rpi5/u-boot.bin` | **902 KiB** | Upstream U-Boot `v2026.10` + `tools/builder/patch-uboot-rpi5.py` |
| `.cache/rpi5/vmlinuz.efi` | **10 MiB** | `raspberrypi/linux` `rpi-6.12.y` (`6.12.121-v8-4k+`), `4K` pages, `VA_BITS=48`, `EFI_ZBOOT`, + `tools/builder/patch-kernel-rpi5.py` |
| `build/aarch64/liferaft-rpi5-dev.efi` | **22.4 MiB** | Type #2 UKI (down from 31.4 MiB after removing Wi-Fi modules/firmware) |
| `build/aarch64/liferaft-rpi5-sd-dev.img` | **520 MiB** | Raw GPT microSD bootstrap image with 512 MiB FAT32 Partition 1 ESP (`PARTLABEL=LIFERAFT-RPI5`) |

---

## Verification Gate Results

| Gate | Scope | Result | Key Evidence |
|---|---|---|---|
| **Gate 1** | EFI boot, `ttyAMA0` serial, 4 KiB pages, RP1 `eth0`, NVMe detection | **PASS** | `U-Boot 2026.10-dirty -> systemd-boot -> liferaft-rpi5-dev.efi -> Linux 6.12.121-v8-4k+`; EFI v2.11 + `efivars` + `LoaderDevicePartUUID`; 4 KiB pages; `eth0` 1 Gbps DHCP; `/v1/storage/inspect` `probeComplete=true` with `/dev/nvme0n1` |
| **Gate 1b** | microSD -> NVMe auto-install + SD-less NVMe cold boot | **PASS** | `Mmc` -> `Nvme` auto-installer copied & SHA-256-verified all **380** ESP files (`config.txt`, `u-boot.bin`, `bcm2712*.dtb`, `overlays/*`, `EFI/`, `loader/`, `liferaft/`). With microSD physically removed, RPi 5 cold-booted via `[nvme]` -> `nvme#0.blk#1.bootdev.part_1` -> `systemd-boot` -> `liferaft-agent` (`booted_disk=/dev/nvme0n1`, `booted_esp=/dev/nvme0n1p1`, `/dev/mmc*` absent) |
| **Gate 2** | `SYS_kexec_file_load` into second `arm64` kernel | **PASS** | `POST /v1/boot/kexec` booted target kernel in ~3 s with **`ONLINE_CPUS=0-3`** (all 4 Cortex-A76 cores online in <1 ms), EFI (`efivars`, `esrt`, `systab`), `/dev/nvme0n1p1`, and `eth0` |
| **Gate 3** | Zero-touch `liferaft-preinit` + `KEXEC_FILE_ON_CRASH` panic recovery | **PASS** | Target booted with `crashkernel=512M` (no `rdinit=` specified -> `liferaft-agent` auto-injected `rdinit=/liferaft-preinit` + `/liferaft-crash.efi`). `echo c > /proc/sysrq-trigger` cleanly stopped secondary CPUs and recovered in **12 s** into `boot_mode=crash`, `state=crash-recovery`, `vmcore_present=true`, **`vmcore_bytes=16665075712`** (15.5 GiB), `vmcore_elf_valid=true`, live `:8443` + `/v1/diagnostics/crash` + key-only dev SSH, and **`POST /v1/power/reset`** restored normal NVMe boot in **10 s** |

---

## Silicon & Upstream Bugs Discovered and Resolved

### 1. Upstream U-Boot `v2026.10` BCM2712 NVMe DMA Translation (`err=-110`) & RP1 PCIe Hang

- **Symptom:** Enabling `CONFIG_NVME_PCI=y` in stock U-Boot `v2026.10` caused
  two separate failures on BCM2712:
  1. Probing the internal RP1 PCIe controller (`pcie@1000120000`) reset/hung
     RP1 and killed `UART0`.
  2. Probing the external NVMe HAT (`pcie@1000110000`) timed out on Admin
     Identify and I/O queue reads with `err=-110` (`ETIMEDOUT`).
- **Root cause:**
  - BCM2712 maps PCIe inbound DMA to CPU RAM with a `0x10_0000_0000` bus
    offset (`dma-ranges` on `pcie@1000110000`). Dynamically enumerated PCIe
    endpoints behind a Root Port have no DT node, so U-Boot's
    `device_get_dma_constraints()` left `udev->dma_size = 0` on `nvme#0`.
  - In `drivers/nvme/nvme.c`, `nvme_blk_rw()` passed the child `UCLASS_BLK`
    device (`udev`, `nvme#0.blk#1`) instead of the parent controller
    (`dev->udev`, `nvme#0`) to `dev_phys_to_bus()`, so block I/O queues still
    missed the inbound DMA offset even after fixing `nvme_pci.c`.
- **Fix (`tools/builder/patch-uboot-rpi5.py`):**
  1. Skip internal RP1 controller (`pcie@1000120000` / `rp1` subnode) in
     `drivers/pci/pcie_brcmstb.c`.
  2. Inherit the PCI host controller's first inbound DMA window onto `udev`
     in `drivers/nvme/nvme_pci.c` (`pci_get_dma_regions(ctlr, &region, 0)`).
  3. Pass `dev->udev` to `dev_phys_to_bus()` in `drivers/nvme/nvme.c`.
  4. Mirror U-Boot console output to RP1 `UART0` (`0x1c00030000`) with an
     unmapped-MMIO (`0xffffffff`) guard and add `nvme` to `boot_targets`.

### 2. Stock RPi 5 EEPROM BL31 PSCI `CPU_OFF` Kills Secondary Cores Across `kexec`

- **Symptom:** The first Gate 2 `SYS_kexec_file_load` run booted the target
  kernel cleanly, but CPUs 1–3 timed out (`CPU1/2/3: failed to come online`,
  15 s stall), leaving only CPU0 online.
- **Root cause:** Confirmed via live CPU hotplug testing and upstream
  [raspberrypi/arm-trusted-firmware#2](https://github.com/raspberrypi/arm-trusted-firmware/pull/2):
  stock RPi 5 EEPROM BL31's PSCI `CPU_OFF` permanently powers down secondary
  Cortex-A76 cores until a full hardware reset, so `kexec`'s `migrate_to_reboot_cpu()`
  and `cpu_down()` leave CPUs 1–3 dead for the next kernel.
- **Fix (`scripts/build-uki.sh`):** Boot `LIFERAFT_BOARD=rpi5` UKIs with
  `nr_cpus=1`. Because `liferaft` is a lightweight BMC initramfs that never
  brings CPUs 1–3 online, it never invokes PSCI `CPU_OFF` during `kexec`.
  CPUs 1–3 remain in the cold-boot hold pen and wake cleanly in the target OS
  (`ONLINE_CPUS=0-3` in <1 ms) on **any** stock EEPROM without requiring a
  custom TF-A flash.

### 3. Upstream `raspberrypi/linux` RP1 IRQ Crash-Shutdown NULL Dereference

- **Symptom:** On `echo c > /proc/sysrq-trigger`, `machine_crash_shutdown()`
  triggered a recursive kernel Oops in `pci_msi_mask_irq+0xc` called from
  `rp1_mask_irq+0x2c`, aborting the handoff to the crash kernel.
- **Root cause:** In `drivers/mfd/rp1.c`, `rp1->domain` maps all 64 RP1 IRQ
  descriptors at probe time, but `rp1->pcie_irqds[hwirq]` is only populated in
  `rp1_irq_xlate()` for IRQs actually claimed by enabled DT child nodes.
  During crash shutdown, `machine_kexec_mask_interrupts()` iterates every
  allocated `irq_desc` and invokes `rp1_mask_irq()`, passing `NULL` into
  `pci_msi_mask_irq(NULL)`.
- **Fix (`tools/builder/patch-kernel-rpi5.py`):** Added NULL checks on
  `rp1->pcie_irqds[irqd->hwirq]` in `rp1_mask_irq()`, `rp1_unmask_irq()`, and
  `rp1_irq_set_affinity()`.

### 4. RP1 `UART0` (`0x1f00030000`) `earlycon` Bus Hang During PCIe Probe

- **Symptom:** Adding `earlycon=pl011,mmio32,0x1f00030000` prints kernel logs
  from `0.000000`, then hard-hangs at `1.50 s` right inside
  `brcm-pcie 1000120000.pcie` probe.
- **Root cause:** `ttyAMA0` lives behind the RP1 PCIe bridge (`1000120000.pcie`).
  When `pcie-brcmstb` resets the RP1 bridge and reconfigures outbound BAR
  windows, `0x1f00030000` is momentarily unmapped; the next `earlycon` `printk`
  triggers a synchronous bus hang before `ttyAMA0` takes over.
- **Policy:** Never include `earlycon=pl011,mmio32,0x1f00030000` on normal or
  crash kernel command lines; use `console=tty0 console=ttyAMA0,115200` (and
  drop `enable_uart=0` from `config.txt`, which disabled `rp1/serial@30000`).

### 5. `crashkernel=` Sizing on 16 GiB Raspberry Pi 5 (`256M` Fails Silently, `512M` Passes)

- **Symptom:** With `crashkernel=256M` (`0xf0000000-0xffffffff`), the target
  kernel reached `Starting crashdump kernel... Bye!`, then hung silently before
  `ttyAMA0` probed.
- **Root cause & measured RAM usage:** On the 16 GiB Pi 5, `/proc/iomem` shows
  a 64 MiB reserved block at `0xfbfff000-0xffffefff` inside the top of the
  first 4 GiB, plus the RPi 5 UKI needs room for `27 MiB` decompressed kernel,
  `12.5 MiB` compressed (~`45 MiB` unpacked in tmpfs) initrd, `8 MiB` CMA,
  `54 MiB` kernel reserved/tables, `elfcorehdr`, and `16 MiB` NVMe HMB.
- **Verified setting:** **`crashkernel=512M`** booted cleanly in **12 s** via
  `liferaft-preinit` with `MemTotal: 485296 kB` and `MemAvailable: 407212 kB`
  (~400 MiB headroom, also leaving ample budget for future `liferaft-crash-upload`
  work).

---

## Reproducing the Build

```bash
# 1. Build U-Boot v2026.10 (patched) + raspberrypi/linux 6.12 4K/VA_BITS=48 (patched)
./scripts/build-rpi5-artifacts.sh
# Incremental kernel-only rebuild after kernel patches:
./scripts/build-rpi5-artifacts.sh --kernel-only

# 2. Build RPi 5 UKI (22.4 MiB, Ethernet-only, nr_cpus=1) and microSD bootstrap image
LIFERAFT_BOARD=rpi5 LIFERAFT_ALLOW_INSECURE_DEV_API=1 ./scripts/build-uki.sh aarch64
./scripts/build-rpi5-sd-image.sh

# 3. Flash bootstrap microSD card (auto-installs onto /dev/nvme0n1 on first boot)
./scripts/flash-usb.sh --image build/aarch64/liferaft-rpi5-sd-dev.img --disk /dev/diskN
```

## Related

- [ADR-0003: `arm64` UEFI & Raspberry Pi 5 Boot Strategy](../decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md)
- [ARM64 UEFI Bring-Up Feasibility (RPi 5 & DGX Spark)](../considerations/arm64-rpi5-uefi-feasibility.md)
- [Plan: Raspberry Pi 5 EFI-Only UEFI Bring-Up](../plans/2026-12-10-rpi5-uefi-bringup.md)
- [Crash-Kernel Recovery Spike](2026-12-07-crashkernel-spike.md)
- [QEMU UEFI & `kexec` Spike](2026-12-06-qemu-kexec-spike.md)
- [Status](../status.md) · [Index](../index.md)
