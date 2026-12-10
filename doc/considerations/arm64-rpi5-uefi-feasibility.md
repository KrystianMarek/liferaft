# Consideration: ARM64 UEFI Bring-Up Feasibility — Raspberry Pi 5 & NVIDIA DGX Spark (GB10)

_Status: Resolved (→ [ADR-0003](../decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md)) · Ticket: `liferaft-arch-arm64` · Hardware report: [2026-12-10-rpi5-uefi-spike.md](../development/2026-12-10-rpi5-uefi-spike.md)_

## Context

`liferaft` boots bare-metal `amd64` and `arm64` hosts on an **EFI-only, GRUB-less**
path (`EFI/BOOT/BOOTAA64.EFI` `systemd-boot` -> Type #2 UKI
`EFI/Linux/liferaft-baremetal-dev.efi`), uses pure-Rust `SYS_kexec_file_load`
(with `EFI_ZBOOT` decompression) to boot OS-agnostic Linux targets (including
Talos Linux), and arms `KEXEC_FILE_ON_CRASH` (`crashkernel=` +
`rdinit=/liferaft-preinit`) so main-OS kernel panics return control to `liferaft`.

Phase 0 proved this entire loop in QEMU `aarch64` AAVMF ([QEMU `kexec` spike](../development/2026-12-06-qemu-kexec-spike.md),
[crash-kernel spike](../development/2026-12-07-crashkernel-spike.md)), where we
also hit two `arm64` kernel landmines with Debian Trixie
`6.12.118+deb13-cloud-arm64`: `# CONFIG_KEXEC_FILE is not set` (`ENOSYS`), and
an early panic in `paging_init -> __map_memblock -> create_kpti_ng_temp_pgd -> early_pgtable_alloc`
under UEFI `kexec` with `CONFIG_ARM64_VA_BITS=52` / LPA2.

We now need to bring `liferaft` up on physical `arm64` hardware:

1. **Immediate hardware target — Raspberry Pi 5 (BCM2712 + RP1 southbridge):**
   An assembled RPi 5 with a 3.3 V USB-to-TTL serial adapter wired to 40-pin
   GPIO header pins **6 (GND), 8 (GPIO14 / `TXD0`), and 10 (GPIO15 / `RXD0`)**
   (i.e. RP1 `UART0` / `ttyAMA0`), without necessarily having a 3-pin 1.0 mm
   JST-SH debug probe cable for BCM2712 `UART10` (`ttyAMA10`).
2. **Forward-looking enterprise/AI target — NVIDIA DGX Spark (GB10 Grace Blackwell):**
   A standard UEFI/ACPI `arm64` Arm v9.2 workstation/appliance with 128 GB UMA
   LPDDR5x, ConnectX-7 NIC, and internal NVMe.

This document compiles primary-source evidence across RPi 5 UEFI firmware
(EDK2 forks vs. U-Boot UEFI), mainline vs. downstream Linux kernels, Talos RPi 5
support, `arm64` LPA2 / `kexec` / `crashkernel` behavior, GPIO 6/8/10 vs.
JST-SH serial console wiring, and NVIDIA DGX Spark (GB10) UEFI/kernel
requirements.

---

## Primary-Source Evidence

### 1. Raspberry Pi 5 UEFI Firmware: EDK2 Forks vs. U-Boot UEFI

#### 1.1 EDK2 (`rpi5-uefi`) Lineage & Status

| Repository | Maintenance Status | BCM2712 C1 / D0 | PCIe / NVMe in UEFI | RP1 Ethernet (`macb`) | ACPI vs. Device Tree | Firmware Serial UART | Primary Source |
|---|---|---|---|---|---|---|---|
| `worproject/rpi5-uefi` | **Archived** (Feb 4, 2025); latest release `v0.3` (Mar 15, 2024) | **C1 only** (early 4 GB / 8 GB); D0 + newer EEPROM breaks display | Working (Gen 2 default; Gen 3 selectable; Linux ACPI needs `AMAZON GRAVITON` ECAM quirk, single-function PCIe limit) | **Not working** | ACPI partial; DT mode ships stale **6.1.y** downstream DTB | **3-pin JST-SH debug UART10 only** (`0x107d001000`, `115200 8n1`) | [worproject/rpi5-uefi README](https://github.com/worproject/rpi5-uefi), [v0.3 release](https://github.com/worproject/rpi5-uefi/releases/tag/v0.3) |
| `NumberOneGit/rpi5-uefi` | Community fork (releases `v0.1` May 7, 2025, `test1` Jul 13, 2025; last commit Apr 27, 2026) | **D0 + CM5** (remaps D0 pinctrl; requires >= 2025-06-09 EEPROM to avoid framebuffer corruption) | Working (NVMe / USB boot; CM5 eMMC not supported) | **Not working** | Same as `worproject` (ACPI limited; DT mode for downstream kernel) | **3-pin JST-SH debug UART10 only** (`115200 8n1`) | [NumberOneGit/rpi5-uefi README](https://github.com/NumberOneGit/rpi5-uefi), [releases](https://github.com/NumberOneGit/rpi5-uefi/releases) |
| `eotics-com/rpi5-uefi` | **Active fork** of `NumberOneGit` (release `rpi5-20260730.1` Jul 30, 2026; commits through Nov 30, 2026) | **C1 + D0 + CM5** (rebased on upstream TF-A + EDK2 `master`) | Working (Gen 2 default, Gen 3 optional) | **Initialized & exposed in ACPI** (MAC programmed, Cadence GEM ACPI device; OS driver required; **no UEFI PXE**) | ACPI improved (RP1 USB/GEM, Wi-Fi SDIO, VC7, microSD power); README still recommends **Device Tree mode** for full Linux hardware support | **3-pin JST-SH debug UART10 only** (`PcdSerialRegisterBase\|0x107d001000`, `115200 8n1`) | [eotics-com/rpi5-uefi README](https://github.com/eotics-com/rpi5-uefi), [releases](https://github.com/eotics-com/rpi5-uefi/releases), [RPi5.dsc](https://raw.githubusercontent.com/eotics-com/edk2-platforms/rpi5/Platform/RaspberryPi/RPi5/RPi5.dsc) |
| `farjanatech/rpi5-uefi` / `Soulveig/rpi5-uefi-soulveig-edition` | `farjanatech/rpi5-uefi` (fork of `eotics-com`, Windows 11 ARM64 fan/Wi-Fi experiments) currently returns **HTTP 404** (deleted/private). `Soulveig` last commit Aug 29, 2026 (Windows/fan focus). | D0 / 8 GB (experimental) | Inherited | Inherited | Windows 11 ARM64 ACPI focus | Dedicated debug UART10 | [Soulveig/rpi5-uefi-soulveig-edition](https://github.com/Soulveig/rpi5-uefi-soulveig-edition) |

Key EDK2 caveats for `liferaft`:

- **Hard-coded UART10 in EDK2 source:** `Platform/RaspberryPi/RPi5/RPi5.dsc` sets
  `gEfiMdeModulePkgTokenSpaceGuid.PcdSerialRegisterBase|0x107d001000`
  (`PL011UartClkInHz|44000000`, `115200 8n1`) — that is BCM2712 `UART10` on the
  3-pin JST-SH connector, **not** RP1 `UART0` (`0x1f00030000`) on GPIO pins 8/10
  ([RPi5.dsc](https://raw.githubusercontent.com/eotics-com/edk2-platforms/rpi5/Platform/RaspberryPi/RPi5/RPi5.dsc)).
- **No persistent EEPROM NVRAM:** All `rpi5-uefi` forks note that SPI EEPROM-backed
  UEFI NVRAM is not implemented (`RPI_EFI.fd` stores variables in-file on the FAT
  partition only, which interacts poorly with `efibootmgr` / `systemd-boot`
  variable updates across devices).
- **Linux ACPI vs. Device Tree gap:** Even in `eotics-com/rpi5-uefi`, ACPI
  exposes only a subset of peripherals (no RP1 GPIO/PWM/UART0, partial SDIO
  Wi-Fi, non-standard ECAM quirk `AMAZON GRAVITON`), and `worproject/rpi5-uefi#21`
  documented downstream Linux serial console failure when booting in EDK2 DT mode
  with a mismatched embedded DTB ([worproject/rpi5-uefi#21](https://github.com/worproject/rpi5-uefi/issues/21)).
- **No upstream `kexec` / `crashkernel` validation under EDK2 ACPI/DT on RPi 5:**
  Because EDK2 injects its own TF-A PSCI + ACPI/FDT memory map and requires
  disabling `EFI Memory Attribute Protocol` for several Linux distros, `kexec`
  must be explicitly tested if EDK2 is ever used.

#### 1.2 Upstream U-Boot UEFI (`u-boot/u-boot`, `rpi_arm64_defconfig`)

U-Boot on Raspberry Pi 5 is loaded by the Pi 5 EEPROM bootloader as a 64-bit
kernel payload (`arm_64bit=1`, `kernel=u-boot.bin`), receives the firmware-patched
Device Tree blob (`fw_dtb_pointer` -> `gd->fdt_blob`), and exposes a full
**UEFI Boot Services / `bootefi` / `BOOTSTD` (`CONFIG_BOOTMETH_EFILOADER`)**
layer capable of launching `EFI/BOOT/BOOTAA64.EFI` (`systemd-boot`) and Type #2
UKIs while handing the Device Tree to Linux via the UEFI FDT configuration table.

| Capability | Upstream `u-boot/u-boot` (`v2026.04`–`v2026.10` / `master`) | Notes & Required Defconfig Overrides | Primary Source |
|---|---|---|---|
| **BCM2712 C1 & D0 FDT selection** | **Supported upstream** (merged in `rpi-2026.04-rc4`): `board/raspberrypi/rpi/rpi.c` maps Pi 5 rev 0 -> `bcm2712-rpi-5-b.dtb` and rev 1 (D0) -> `bcm2712-d-rpi-5-b.dtb`, plus CM5 / Pi 500 | `rpi_arm64_defconfig` uses the **firmware-provided DTB** (`board_fdt_blob_setup`), so `config.txt` `dtparam=` / `dtoverlay=` applied by the RPi EEPROM flow straight into U-Boot and into Linux via UEFI FDT! | [u-boot rpi.c](https://github.com/u-boot/u-boot/blob/master/board/raspberrypi/rpi/rpi.c), [u-boot raspberrypi.html](https://docs.u-boot.org/en/latest/board/broadcom/raspberrypi.html) |
| **BCM2712 PCIe & NVMe inbound DMA** | `drivers/pci/pcie_brcmstb.c` in **v2026.10 / `master` includes `brcm,bcm2712-pcie`** (`brcm_pcie_perst_set_2712`, UBUS remap / 32 GB SCB0 inbound window); v2026.10 also merged upstream NVMe PCI inbound address offset translation | **`CONFIG_NVME_PCI` / `CONFIG_NVME` / `CONFIG_CMD_NVME` are NOT enabled by default in `configs/rpi_arm64_defconfig`** — must be enabled in a tiny defconfig fragment (same as `siderolabs/sbc-raspberrypi` patch `0008-enable-nvme-and-fixup-efi-boot.patch`). Also disable `CONFIG_CMD_BOOTEFI_BOOTMGR=n` if hitting the `0x00080000` reservation conflict documented by Sidero. | [u-boot pcie_brcmstb.c (v2026.10)](https://raw.githubusercontent.com/u-boot/u-boot/v2026.10/drivers/pci/pcie_brcmstb.c), [rpi_arm64_defconfig](https://raw.githubusercontent.com/u-boot/u-boot/master/configs/rpi_arm64_defconfig), [sbc-raspberrypi patch 0008](https://raw.githubusercontent.com/siderolabs/sbc-raspberrypi/main/artifacts/u-boot/patches/0008-enable-nvme-and-fixup-efi-boot.patch), [sbc-raspberrypi v0.3.0](https://github.com/siderolabs/sbc-raspberrypi/releases/tag/v0.3.0) |
| **RP1 Ethernet / USB in U-Boot** | **Not yet upstream** in `u-boot/u-boot` `master` (out-of-tree 14-patch series in `siderolabs/sbc-raspberrypi#88` adds RP1 MFD/clk/gpio/macb to U-Boot) | **Not required by `liferaft`!** U-Boot only needs to read `BOOTAA64.EFI` + UKI from FAT32 ESP on microSD, USB, or NVMe; Linux (`liferaft-agent`) owns networking (`macb` / Wi-Fi) and iPXE. | [sbc-raspberrypi#88](https://github.com/siderolabs/sbc-raspberrypi/pull/88) |
| **EFI boot (`systemd-bootaa64.efi`)** | **Supported upstream** (`CONFIG_BOOTSTD_DEFAULTS=y`, `CONFIG_EFI_LOADER=y`, `CONFIG_EFI_HTTP_BOOT=y`) | Boots `EFI/BOOT/BOOTAA64.EFI` (`systemd-boot`) -> `EFI/Linux/liferaft-*.efi` from GPT FAT32 ESP on SD or NVMe without GRUB. | [rpi_arm64_defconfig](https://raw.githubusercontent.com/u-boot/u-boot/master/configs/rpi_arm64_defconfig) |
| **U-Boot Serial Console UART** | Uses `chosen/stdout-path` from the firmware DTB -> **BCM2712 `UART10`** (`0x107d001000`, 3-pin JST-SH debug connector) | **Critical interaction with `enable_uart=1`:** Starting with `pieeprom-2025-02-12.bin`, setting `enable_uart=1` in `config.txt` (with no JST-SH cable plugged in) causes the Pi 5 EEPROM to repoint `serial0` / console to **RP1 `UART0` (`0x1f00030000`)** behind PCIe2. Upstream U-Boot has **no RP1 PCIe UART0 driver** (`CONFIG_REQUIRE_SERIAL_CONSOLE` is unset so it does not panic, but U-Boot gets **no serial output on GPIO 8/10** and can break if `stdout-path` points at an unmapped RP1 node — which is why Talos `sbc-raspberrypi` explicitly sets `[pi5] enable_uart=0`). | [u-boot list thread](https://lists.denx.de/pipermail/u-boot/2025-September/598118.html), [rpi-eeprom#673](https://github.com/raspberrypi/rpi-eeprom/issues/673), [sbc-raspberrypi config.txt](https://raw.githubusercontent.com/siderolabs/sbc-raspberrypi/main/installers/rpi_5/src/config.txt) |

---

### 2. Raspberry Pi 5 Serial Console: GPIO Pins 6/8/10 (`UART0` / `ttyAMA0`) vs. 3-Pin JST-SH Debug (`UART10` / `ttyAMA10`)

This distinction is architectural on Raspberry Pi 5 and is the single easiest
bring-up trap to hit:

- **Dedicated 3-pin 1.0 mm JST-SH connector labeled `UART` (`UART10` -> `/dev/ttyAMA10`):**
  Wired directly to the **BCM2712 SoC** PL011 at MMIO **`0x107d001000`** (`irq = 15`).
  It is always accessible in early silicon boot **before PCIe / RP1 initialization**.
  Consequently, **EEPROM `BOOT_UART=1`**, **all EDK2 `rpi5-uefi` forks**, **upstream U-Boot**,
  and **mainline Linux (`chosen/stdout-path = "serial10:115200n8"`)** all use `UART10`
  (`115200 8n1`) by default ([interfaces.adoc](https://raw.githubusercontent.com/raspberrypi/documentation/master/documentation/asciidoc/computers/configuration/interfaces.adoc),
  [bcm2712-rpi-5-b-base.dtsi](https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/broadcom/bcm2712-rpi-5-b-base.dtsi)).
- **40-pin GPIO header pins 6 (GND), 8 (GPIO14 `TXD0`), 10 (GPIO15 `RXD0`) (`UART0` -> `/dev/ttyAMA0`):**
  Wired to the **RP1 I/O southbridge** PL011 AXI controller (`rp1_uart0: serial@30000`,
  `compatible = "arm,pl011-axi"`) behind **PCIe2**, mapped at MMIO **`0x1f00030000`**
  ([rpi-6.12.y rp1.dtsi](https://raw.githubusercontent.com/raspberrypi/linux/rpi-6.12.y/arch/arm64/boot/dts/broadcom/rp1.dtsi),
  [rpi-eeprom#673](https://github.com/raspberrypi/rpi-eeprom/issues/673)).
  - **Voltage warning:** 3.3 V TTL only (5 V damages RP1 GPIO).

#### Exact Stage-by-Stage Serial Output Matrix on Pins 6 / 8 / 10 vs. JST-SH

| Boot Stage | 3-Pin JST-SH Debug (`UART10` / `ttyAMA10`) | 40-Pin GPIO 6/8/10 (`UART0` / `ttyAMA0`) | Exact `config.txt` / Kernel Requirement |
|---|---|---|---|
| **RPi 5 SPI EEPROM (early stage)** | Yes (`BOOT_UART=1` in EEPROM config) | **No** (RP1 PCIe not yet up) | `BOOT_UART=1` in EEPROM targets JST-SH `UART10` only ([boot.adoc](https://raw.githubusercontent.com/raspberrypi/documentation/master/documentation/asciidoc/computers/config_txt/boot.adoc)) |
| **RPi 5 Firmware (late stage / file loads)** | Yes (`uart_2ndstage=1`) | **Yes, with `enable_rp1_uart=1`** | `enable_rp1_uart=1` initializes RP1 `UART0` at `115200 8n1`, routes late firmware logs (incl. file accesses) to GPIO 14/15, and skips resetting RP1 before OS hand-off (`pciex4_reset=0` implied unless overridden) ([boot.adoc](https://raw.githubusercontent.com/raspberrypi/documentation/master/documentation/asciidoc/computers/config_txt/boot.adoc), [interfaces.adoc](https://raw.githubusercontent.com/raspberrypi/documentation/master/documentation/asciidoc/computers/configuration/interfaces.adoc)) |
| **EDK2 `rpi5-uefi` (`worproject` / `NumberOneGit` / `eotics-com`)** | **Yes** (`0x107d001000` hard-coded) | **No** | Cannot use GPIO 8/10 without patching EDK2 to drive RP1 PL011 over PCIe2 ([RPi5.dsc](https://raw.githubusercontent.com/eotics-com/edk2-platforms/rpi5/Platform/RaspberryPi/RPi5/RPi5.dsc)) |
| **Upstream U-Boot (`rpi_arm64_defconfig`)** | **Yes** (`0x107d001000`) | **No** (no RP1 PCIe UART0 driver upstream) | Use HDMI or JST-SH if you need interactive U-Boot prompt; for unattended `bootefi` auto-boot, U-Boot runs headless without blocking (`# CONFIG_REQUIRE_SERIAL_CONSOLE is not set`) |
| **Downstream Linux (`raspberrypi/linux` `rpi-6.12.y` / `rpi-6.18.y`)** | Yes (`console=ttyAMA10,115200`) | **Yes (`console=ttyAMA0,115200`)** | Set `dtparam=uart0=on` + `dtparam=uart0_console` (and `enable_uart=1` if no JST-SH cable is attached, on EEPROM >= `2025-02-12`) in `config.txt` + `console=ttyAMA0,115200` (and optionally `earlycon=pl011,mmio32,0x1f00030000` when `enable_rp1_uart=1` keeps RP1 alive) ([bcm2712-rpi.dtsi](https://raw.githubusercontent.com/raspberrypi/linux/rpi-6.12.y/arch/arm64/boot/dts/broadcom/bcm2712-rpi.dtsi), [overlays/README](https://raw.githubusercontent.com/raspberrypi/linux/rpi-6.12.y/arch/arm/boot/dts/overlays/README)) |
| **Mainline Linux (`torvalds/linux` `v6.12` through `v6.19` / `7.x` `master`)** | **Yes (`console=ttyAMA10,115200`)** | **NO out of the box!** | **Verified in `torvalds/linux` `master`:** `arch/arm64/boot/dts/broadcom/rp1-common.dtsi` contains **zero UART/PL011 nodes** (`rp1_uart0` is omitted!). Mainline Linux only exposes `uart10` (`ttyAMA10`) unless you patch `rp1-common.dtsi` + `arm,pl011-axi` / `rp1_uart0` clocks/pinctrl or supply a downstream DTB/overlay! ([torvalds rp1-common.dtsi](https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/broadcom/rp1-common.dtsi)) |

> **Bottom line for pins 6/8/10:** With the user's USB-TTL adapter wired to GPIO
> pins **6/8/10**, you **will get full Linux kernel + `liferaft-agent` serial
> console (`ttyAMA0`) AND late RPi firmware boot logs (`enable_rp1_uart=1`)** on
> **downstream `raspberrypi/linux`**, whereas **pre-Linux U-Boot/EDK2 interactive
> console AND stock mainline Linux serial console require the 3-pin JST-SH debug
> connector (`ttyAMA10`)** (or HDMI display for U-Boot/EDK2).

---

### 3. Linux Kernel & Driver Path for Raspberry Pi 5 UKI + `kexec` + `crashkernel`

#### 3.1 Mainline Linux vs. Downstream `raspberrypi/linux` Feature Matrix

| Driver / Subsystem | Debian Trixie `linux-image-arm64` (**6.12 LTS**) | Mainline **6.15–6.18** | Mainline **6.19 – 7.4+** (`master`) | Downstream `raspberrypi/linux` (`rpi-6.12.y` / `rpi-6.18.y`) | Primary Source |
|---|---|---|---|---|---|
| **microSD (`sdhci-brcmstb`)** | Basic (`sdio1` in v6.12 DTS) | Yes | Yes | Yes (full UHS-I + CD GPIO) | [v6.12 bcm2712-rpi-5-b.dts](https://raw.githubusercontent.com/torvalds/linux/v6.12/arch/arm64/boot/dts/broadcom/bcm2712-rpi-5-b.dts) |
| **BCM2712 PCIe (`pcie-brcmstb`) + NVMe** | **NO** (`brcm,bcm2712-pcie` absent in v6.12 `pcie-brcmstb.c`) | **Merged in Linux 6.15** (`brcm,bcm2712-pcie` + `BCM2712_MIP` MSI-X) | Yes | Yes (`CONFIG_BLK_DEV_NVME=y`, `nvme.max_host_mem_size_mb=0` quirk in DTS) | [v6.12 pcie-brcmstb.c](https://raw.githubusercontent.com/torvalds/linux/v6.12/drivers/pci/controller/pcie-brcmstb.c), [KernelNewbies 6.15](https://kernelnewbies.org/Linux_6.15) |
| **RP1 PCIe Southbridge (`rp1`)** | **NO** | **Merged in Linux 6.17** (via runtime DT overlay `CONFIG_MISC_RP1`) | **6.19+** switched to **static DT topology** (`pcie2/pci@0,0/dev@0,0/rp1`, `rp1-common.dtsi`) | Yes (`CONFIG_MFD_RP1=y`, `CONFIG_PINCTRL_RP1=y`, `CONFIG_COMMON_CLK_RP1=y`) | [KernelNewbies 6.17](https://kernelnewbies.org/Linux_6.17), [v6.19 bcm2712-rpi-5-b.dts](https://raw.githubusercontent.com/torvalds/linux/v6.19/arch/arm64/boot/dts/broadcom/bcm2712-rpi-5-b.dts), [sbc-raspberrypi v0.3.0](https://github.com/siderolabs/sbc-raspberrypi/releases/tag/v0.3.0) |
| **RP1 Gigabit Ethernet (`macb` / `raspberrypi,rp1-gem`)** | **NO** | **Merged in Linux 6.18** (`cadence: macb: Add support for Raspberry Pi RP1 ethernet controller`) | Yes (note: EEE/TSO hang mitigated by disabling EEE + TSO/GSO; see `sbc-raspberrypi#91`) | Yes (`CONFIG_MACB=y`; includes EEE disable fixes in `rpi-6.18.y`) | [KernelNewbies 6.18](https://kernelnewbies.org/Linux_6.18), [sbc-raspberrypi#91](https://github.com/siderolabs/sbc-raspberrypi/issues/91) |
| **RP1 USB 3.0 (`dwc3`)** | **NO** | 6.17–6.18 | Yes (`rp1_usb0`, `rp1_usb1`) | Yes | [v6.18 bcm2712-rpi-5-b.dts](https://raw.githubusercontent.com/torvalds/linux/v6.18/arch/arm64/boot/dts/broadcom/bcm2712-rpi-5-b.dts) |
| **Onboard Wi-Fi (`brcmfmac` on `sdio2`)** | **NO** (`sdio2` absent in v6.12 DTS) | Added post-6.12 | Yes (`sdio2` -> `brcm,bcm4329-fmac` in `bcm2712-rpi-5-b-base.dtsi`) | Yes | [master bcm2712-rpi-5-b-base.dtsi](https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/broadcom/bcm2712-rpi-5-b-base.dtsi) |
| **BCM2712 D0 stepping DT (`bcm2712-d-rpi-5-b.dts`)** | **NO** | No | Added in **7.4** (`broadcom: bcm2712-d-rpi-5-b: add compatible`) | Yes (`bcm2712d0-rpi-5-b.dtb` in `rpi-6.12.y`+) | [KernelNewbies 7.4](https://kernelnewbies.org/Linux_7.4) |
| **RP1 GPIO UART0 (`ttyAMA0`, pins 8/10)** | **NO** | **NO** | **NO** (omitted from `rp1-common.dtsi` even on `master`!) | **Yes** (`rp1_uart0` + `dtparam=uart0_console`) | [master rp1-common.dtsi](https://raw.githubusercontent.com/torvalds/linux/master/arch/arm64/boot/dts/broadcom/rp1-common.dtsi), [rpi-6.12.y rp1.dtsi](https://raw.githubusercontent.com/raspberrypi/linux/rpi-6.12.y/arch/arm64/boot/dts/broadcom/rp1.dtsi) |
| **Debug UART10 (`ttyAMA10`, 3-pin JST-SH)** | Yes | Yes | Yes | Yes | [v6.12 bcm2712-rpi-5-b.dts](https://raw.githubusercontent.com/torvalds/linux/v6.12/arch/arm64/boot/dts/broadcom/bcm2712-rpi-5-b.dts) |
| **Stock `CONFIG_KEXEC_FILE` / `CONFIG_CRASH_DUMP`** | **Disabled** in Debian `cloud-arm64` (`# CONFIG_KEXEC_FILE is not set`); enabled in `linux-image-arm64` generic | Custom config required | Custom config (enabled in Talos `siderolabs/pkgs` `config-arm64`) | **Not enabled** in stock `bcm2712_defconfig` (must build custom kernel with `CONFIG_KEXEC_FILE=y`, `CONFIG_CRASH_DUMP=y`, `CONFIG_EFI=y`, `CONFIG_EFI_STUB=y`, `CONFIG_ARM64_4K_PAGES=y`, `CONFIG_ARM64_VA_BITS_48=y`) | [rpi-6.12.y bcm2712_defconfig](https://raw.githubusercontent.com/raspberrypi/linux/rpi-6.12.y/arch/arm64/configs/bcm2712_defconfig), [siderolabs/pkgs config-arm64](https://raw.githubusercontent.com/siderolabs/pkgs/main/kernel/build/config-arm64) |

**Verdict on stock Debian Trixie 6.12 (`linux-image-arm64`):** **Unusable on
Raspberry Pi 5.** Debian Wiki explicitly confirms: *"Raspberry Pi 5 is only
supported in upcoming Debian forky (debian-14-raspi-arm64 or in current sid)"*
([Debian Wiki RaspberryPiImages](https://wiki.debian.org/RaspberryPiImages)).
Stock Linux 6.12 mainline lacks BCM2712 PCIe, RP1, Gigabit Ethernet (`macb`),
NVMe, USB, Wi-Fi, and RP1 UART0.

#### 3.2 Sidero Labs / Talos Linux Raspberry Pi 5 Status

- **Official Talos RPi 5 support exists** via [`siderolabs/sbc-raspberrypi`](https://github.com/siderolabs/sbc-raspberrypi)
  (merged in [PR #71](https://github.com/siderolabs/sbc-raspberrypi/pull/71),
  listed in [`siderolabs/overlays`](https://github.com/siderolabs/overlays) as
  `rpi5`).
- **Bootloader:** Uses **U-Boot (`rpi_arm64_defconfig` + NVMe/EFI patches, U-Boot `2026.10` in `v0.3.0`)**, NOT EDK2 `rpi5-uefi`. [PR #88](https://github.com/siderolabs/sbc-raspberrypi/pull/88)
  is additionally consolidating BCM2712/RP1 U-Boot patches into `rpi_generic`.
- **Kernel & DT (`v0.3.0`, Nov 2, 2026):** Ships **mainline Linux 7.3** (via
  `siderolabs/pkgs`, `CONFIG_ARM64_4K_PAGES=y`, `CONFIG_ARM64_VA_BITS_48=y`,
  `CONFIG_KEXEC_FILE=y`, `CONFIG_CRASH_DUMP=y`, `CONFIG_PCIE_BRCMSTB=y`,
  `CONFIG_BCM2712_MIP=y`, `CONFIG_MISC_RP1=y`, `CONFIG_MACB=y`,
  `CONFIG_PINCTRL_RP1=y`, `CONFIG_COMMON_CLK_RP1=y`) paired with static RP1 DTBs
  (`pcie2/pci@0,0/dev@0,0/rp1`) and `console=ttyAMA10,115200` ([sbc-raspberrypi v0.3.0](https://github.com/siderolabs/sbc-raspberrypi/releases/tag/v0.3.0),
  [installers/rpi_5/src/main.go](https://raw.githubusercontent.com/siderolabs/sbc-raspberrypi/main/installers/rpi_5/src/main.go)).
- **Important Talos RPi 5 field findings:**
  1. `installers/rpi_5/src/main.go` sets `sysctl.kernel.kexec_load_disabled=1` by
     default in Talos kernel args — `liferaft` already overrides/arms crash
     recovery in `rdinit=/liferaft-preinit` *before* Talos `/init` applies
     sysctls, which remains essential.
  2. [`sbc-raspberrypi#91`](https://github.com/siderolabs/sbc-raspberrypi/issues/91)
     documented silent Gigabit Ethernet hangs on RPi 5 (`BCM54213PE` PHY +
     Cadence GEM `macb`) across **both** mainline Talos and `rpi-6.18.y` kernels,
     caused by (a) EEE AutogrEEEn LPI-wake race and (b) `macb` TSO/GSO TX-ring
     hang. Disabling EEE (`ethtool --set-eee end0 eee off`) and TSO/GSO
     eliminates the wedges.

#### 3.3 Linux `arm64` `VA_BITS=52` / LPA2 `kexec` Panic (`create_kpti_ng_temp_pgd`)

- **Primary-source explanation:** In `torvalds/linux` `v6.12` `arch/arm64/mm/mmu.c`,
  `create_kpti_ng_temp_pgd` is an ELF symbol alias
  (`extern __alias(__create_pgd_mapping_locked)`) for
  `__create_pgd_mapping_locked` ([v6.12 arch/arm64/mm/mmu.c](https://raw.githubusercontent.com/torvalds/linux/v6.12/arch/arm64/mm/mmu.c)).
  When `paging_init() -> map_mem() -> __map_memblock()` builds the linear map,
  `early_pgtable_alloc()` calls
  `memblock_phys_alloc_range(PAGE_SIZE, PAGE_SIZE, 0, MEMBLOCK_ALLOC_NOLEAKTRACE)`
  and panics with `"Failed to allocate page table page"` if allocation fails.
- **LPA2 / 52-bit VA factor:** Stage-1 LPA2 for 4 KB / 16 KB pages was added in
  Linux 6.9 ([Ard Biesheuvel patch series](https://lore.kernel.org/linux-arm-kernel/20240214122845.2033971-45-ardb+git@google.com/T/)).
  On `CONFIG_ARM64_VA_BITS_52=y` (4K+LPA2), `swapper_pg_dir` switches page-table
  geometry dynamically based on `id_aa64mmfr0` / `vabits_actual` and maps the
  linear region directly into `swapper_pg_dir` ([LKML linear map discussion](https://lore.kernel.org/lkml/lgyiy6z7rss6t3ytmcg2ofcfzpxg5nw6mbbc2evnshhw7xls4i@vfnbqiyabmi2/T/)).
  Debian Trixie's `6.12.118+deb13-cloud-arm64` enables `VA_BITS=52` (LPA2) and
  reproducibly hits `early_pgtable_alloc` exhaustion on `kexec` under UEFI.
- **Proven mitigation (aligned with Talos):** Build the pinned `liferaft` `arm64`
  UKI kernel with **`CONFIG_ARM64_4K_PAGES=y`** and **`CONFIG_ARM64_VA_BITS_48=y`**
  (`# CONFIG_ARM64_VA_BITS_52 is not set`), matching
  [`siderolabs/pkgs` `kernel/build/config-arm64`](https://raw.githubusercontent.com/siderolabs/pkgs/main/kernel/build/config-arm64).
  (Note: BCM2712 Cortex-A76 only implements 40-bit PA / no FEAT_LPA2, and 48-bit
  VA still addresses 256 TiB per address space — plenty for RPi 5 and 128 GB DGX
  Spark alike.)

#### 3.4 `kexec` and `crashkernel=` Caveats on Raspberry Pi 5 / BCM2712

1. **Downstream `raspberrypi/linux#6465` (`kexec` hangs after `Bye!`):**
   [`raspberrypi/linux#6465`](https://github.com/raspberrypi/linux/issues/6465)
   reported `kexec --force` on RPi 5 (`6.6.28-v8-16k` and `6.6.60`, Buildroot,
   non-UEFI) killing CPUs 1–3 cleanly via PSCI (`psci: CPU1..3 killed (polled 0 ms)`),
   printing `Bye!`, displaying one berry on HDMI0, and hanging with zero serial
   output. That issue remains **open** and unverified on `6.12+` / `6.18+` with
   `SYS_kexec_file_load` (which preserves the live FDT + UEFI memory map cleanly,
   unlike raw `kexec_load --force --dtb`!).
2. **Stock `bcm2712_defconfig` defaults that conflict with `liferaft`:**
   - Enables `CONFIG_ARM64_16K_PAGES=y` (`CONFIG_ARM64_VA_BITS_47=y`) — while
     standard `arm64` Linux / Talos uses `4K` pages (`liferaft-agent` static
     `musl` works on either, but `4K` + `VA_BITS=48` avoids 16K compatibility
     quirks and matches QEMU/Talos).
   - Omits `CONFIG_KEXEC_FILE` and `CONFIG_CRASH_DUMP` — must be enabled in our
     custom `liferaft` RPi 5 kernel config.
3. **PCIe / RP1 / NVMe DMA reset on `kexec` and `kexec -p`:**
   - Unlike normal `kexec` (where Linux calls `.shutdown()` callbacks to quiesce
     `pcie-brcmstb`, `rp1`, `macb`, `dwc3`, and `nvme`), **`kexec -p` on panic
     skips device `.shutdown()`**. The crash kernel **must** pass `reset_devices`
     (and test `maxcpus=1` / `nr_cpus=1` if GICv2 / MIP MSI-X IRQ state from the
     crashed kernel causes spurious interrupts during crash-kernel `rp1` / `nvme`
     re-probe).
   - BCM2712 uses **GICv2** + **BCM2712 MIP (MSI-X Interrupt Peripheral)** for
     RP1/PCIe interrupts, plus **PSCI** (provided by the RPi 5 EEPROM ARM stub /
     TF-A) for CPU offlining. In crash mode (`kexec -p`), `crash_smp_send_stop()`
     uses IPI/SGI rather than PSCI CPU_OFF, so `nr_cpus=1` in the crash kernel
     avoids racing parked secondary CPUs.
   - **Above-4G `crashkernel=` reservation on 8 GB / 16 GB RPi 5:** On `arm64`
     systems with >4 GiB RAM (and BCM2712 DMA constraints), `crashkernel=256M`
     (or `crashkernel=256M,high crashkernel=128M,low` if low-32-bit DMA bounce
     buffers are required for SDHCI/PCIe) should be validated on physical silicon
     ([LKML arm64 crashkernel above 4G](https://lore.kernel.org/all/e7a76906-303e-9c38-1001-cb56eb3fd2e1@huawei.com/T/)).

---

### 4. NVIDIA DGX Spark (GB10 `arm64` UEFI)

| Dimension | Primary-Source Facts | Implication for `liferaft` | Primary Source |
|---|---|---|---|
| **Hardware** | NVIDIA GB10 Grace Blackwell SoC: 20-core Arm v9.2 (2 clusters × [5× Cortex-X925 + 5× Cortex-A725]), integrated Blackwell GPU, **128 GB UMA LPDDR5x**, ConnectX-7 PCIe NIC, 1–4 TB M.2 NVMe SSD (SED), Wi-Fi/BT, HDMI + 3× DP | Standard server-class `arm64` UEFI PCIe/NVMe/NIC topology; `liferaft` UKI needs `mlx5_core` (ConnectX-7) + `nvme` + `acpi` built in | [DGX Spark Porting Guide — Overview](https://docs.nvidia.com/dgx/dgx-spark-porting-guide/latest/overview.html), [Software Stack](https://docs.nvidia.com/dgx/dgx-spark-porting-guide/latest/porting/software-requirements.html) |
| **Firmware (UEFI / ACPI / SBBR)** | Full **UEFI** (version `1.111.17` in latest release notes), **ACPI**, **SMBIOS**, UEFI capsule updates / LVFS, **IPv4/IPv6 PXE and HTTP boot**, USB boot, persistent NVRAM boot options, optional Administrator password protection for Runtime Variables. (Setup menu requires a physically attached USB keyboard: `Esc`/`Del`.) | First-class EFI-only GRUB-less target: `EFI/BOOT/BOOTAA64.EFI` (`systemd-boot`) -> `liferaft` Type #2 UKI boots natively with **zero U-Boot / DTB shims** | [DGX Spark UEFI Settings](https://docs.nvidia.com/dgx/dgx-spark/uefi-settings.html), [Advanced Tab](https://docs.nvidia.com/dgx/dgx-spark-uefi/advanced-tab.html), [Boot Tab](https://docs.nvidia.com/dgx/dgx-spark-uefi/boot-tab.html), [Release Notes](https://docs.nvidia.com/dgx/dgx-spark/release-notes.html) |
| **Secure Boot & TPM** | **Secure Boot is Enabled by default** in Standard/User mode (OS keys pre-provisioned). Can be **Disabled** (`Security -> Secure Boot -> Disabled`) or customized via **Expert Key Management** (PK/KEK/db enrollment via ESL/DER X.509/authenticated variables). dTPM is off by default on Founders Edition, configurable in UEFI. | For dev bring-up, disable Secure Boot in UEFI. For production, enroll `liferaft`'s own PK/KEK/db or sign `systemd-boot` + UKI with a custom MOK/db key. | [DGX Spark UEFI Security Tab](https://docs.nvidia.com/dgx/dgx-spark-uefi/security-tab.html), [Aerial Spark Install Guide](https://docs.nvidia.com/aerial/cuda-accelerated-ran/latest/install_guide/installing_tools_spark.html) |
| **OS & Kernel Stack** | **DGX OS** based on **Ubuntu 24.04 LTS (`arm64`)** with NVIDIA kernel stack: launched on **6.11**, updated via **6.14 HWE** -> **6.17** -> **Canonical `7.0.0-1019`** (`linux-image-*-nvidia` / `-nvidia-64k`), R580/R590 open GPU driver, inbox OFED for CX7, native `cloud-init`. | `liferaft` can `kexec` directly into DGX OS (Ubuntu `vmlinuz` + `initrd.img`) or Talos `arm64` (note: GPU workloads require NVIDIA's GB10-patched kernel + open driver modules, not stock upstream Linux). | [DGX Spark Software Stack](https://docs.nvidia.com/dgx/dgx-spark-porting-guide/latest/porting/software-requirements.html), [DGX Spark Release Notes](https://docs.nvidia.com/dgx/dgx-spark/release-notes.html), [Ubuntu noble-updates `linux-image-7.0.0-1024-nvidia-64k`](https://packages.ubuntu.com/noble-updates/linux-image-7.0.0-1024-nvidia-64k) |
| **Page Size (4 KB vs. 64 KB)** | Unlike **DGX Station / GB200 / GB300** (which mandate **64 KB** pages — `7.0.0-1018-nvidia-64k`), Canonical publishes **both** 4 KB (`linux-image-*-nvidia`) and 64 KB (`linux-image-*-nvidia-64k`) kernels for Ubuntu 24.04 `arm64`. DGX Spark ships with 4 KB by default on early/standard images while 64 KB (`7.0.0-1019-nvidia-64k`) is qualified/used for UMA memory-efficiency (saving ~3–4 GiB `vmemmap` overhead) at the cost of breaking 4K-assuming userspace (e.g., Qdrant, older `jemalloc`). | **`liferaft` UKI should stay 4 KB (`CONFIG_ARM64_4K_PAGES=y`, `VA_BITS=48`)** — on `arm64`, `kexec_file_load` turns off the MMU before jumping to the target kernel, so a **4 KB `liferaft` UKI can cleanly `kexec` into either a 4 KB or 64 KB target kernel** without cross-page-size conflict! | [DGX Station Page Size Guide](https://docs.nvidia.com/dgx/dgx-station-development-guide/porting/pagesize.html), [DGX OS 7 User Guide](https://docs.nvidia.com/dgx/dgx-os-7-user-guide/dgx-os-7-user-guide.pdf), [Ubuntu `linux-nvidia-64k`](https://packages.ubuntu.com/search?keywords=linux-nvidia-64k) |
| **`kexec` / `crashkernel` & UMA Caveats** | UEFI reserves **2 GB Display Reserved Memory** by default (configurable down to **0.5 GB** in `Auto` headless mode via `Advanced -> Display Reserved Memory`). Field reports on GB10 ([NVIDIA Forum #381655](https://forums.developer.nvidia.com/t/dgx-spark-gb10-hard-freeze-under-sustained-load-rcu-stall-on-cpu-11-watchdog-kdump-both-fail-working-pstore-only-crash-capture-recipe-eviden/381655), [#373251](https://forums.developer.nvidia.com/t/dgx-spark-gb10-reproducibly-hard-powers-off-under-gpu-load-fully-updated-zero-crash-capture/373251)) show that **GPU/UMA hard-freezes and thermal/power cutoffs can prevent `kdump` from firing**, making `pstore`/EFI-pstore complementary to `kexec -p`. Also, `kexec -p` with active Blackwell iGPU DMA requires `reset_devices` and `module_blacklist=nouveau,nvidia` in the crash UKI so the crash kernel does not touch wedged GPU state. | Size `crashkernel=256M` (or `512M,high` + `128M,low` on 128 GB RAM), keep GPU drivers **out** of the `liferaft` UKI, pass `reset_devices nr_cpus=1`, and plan `pstore` log harvest on cold boot after hard power-off. | [UEFI Settings — Display Reserved Memory](https://docs.nvidia.com/dgx/dgx-spark/uefi-settings.html), [NVIDIA Forum #381655](https://forums.developer.nvidia.com/t/dgx-spark-gb10-hard-freeze-under-sustained-load-rcu-stall-on-cpu-11-watchdog-kdump-both-fail-working-pstore-only-crash-capture-recipe-eviden/381655) |

---

## Options (for Raspberry Pi 5 Bring-Up)

- **Option A — Upstream U-Boot UEFI (`v2026.10`, `rpi_arm64_defconfig` + `CONFIG_NVME_PCI=y`) + Custom `raspberrypi/linux` (`rpi-6.12.y` or `rpi-6.18.y`) 4K / `VA_BITS=48` UKI Kernel (Device Tree hand-off)**
  - RPi 5 EEPROM loads `u-boot.bin` (`config.txt`), applies DTBs + `dtparam=uart0_console`, U-Boot hands the firmware DTB to `EFI/BOOT/BOOTAA64.EFI` (`systemd-boot`) -> `EFI/Linux/liferaft-baremetal-dev.efi`.
  - Custom `raspberrypi/linux` UKI kernel enables `CONFIG_EFI=y`, `CONFIG_EFI_STUB=y`, `CONFIG_KEXEC_FILE=y`, `CONFIG_CRASH_DUMP=y`, `CONFIG_ARM64_4K_PAGES=y`, `CONFIG_ARM64_VA_BITS_48=y`, `CONFIG_BLK_DEV_DM=y`, `CONFIG_MACB=y`, `CONFIG_BLK_DEV_NVME=y`, `CONFIG_MFD_RP1=y`, `CONFIG_SERIAL_AMBA_PL011_CONSOLE=y`.
- **Option B — Upstream U-Boot UEFI (`v2026.10`) + Mainline Linux `6.19`–`7.3` (Talos `siderolabs/pkgs` `config-arm64` style) UKI Kernel**
  - Same U-Boot -> `systemd-boot` -> UKI chain, using upstream mainline Linux >= 6.19 with static RP1 DT (`bcm2712-rpi-5-b.dts` / `bcm2712-d-rpi-5-b.dts`), mirroring `siderolabs/sbc-raspberrypi v0.3.0`.
- **Option C — EDK2 `eotics-com/rpi5-uefi` (ACPI mode or DT mode) + Mainline/Downstream Linux UKI Kernel**
  - Uses TF-A + EDK2 `RPI_EFI.fd` directly from FAT32 boot media, launching `systemd-boot` -> UKI with ACPI tables (or embedded DTB).

---

## Trade-offs

| Criterion | Option A: U-Boot UEFI + `raspberrypi/linux` UKI | Option B: U-Boot UEFI + Mainline Linux 6.19–7.3 UKI | Option C: EDK2 `eotics-com/rpi5-uefi` |
|---|---|---|---|
| **EFI-only GRUB-less (`systemd-boot` -> UKI)** | **Yes** (`bootefi` -> `BOOTAA64.EFI` -> UKI) | **Yes** (`bootefi` -> `BOOTAA64.EFI` -> UKI) | **Yes** (native EDK2) |
| **Serial console on user's GPIO pins 6/8/10 (`ttyAMA0`)** | **Yes** — full Linux + `liferaft-agent` console on `ttyAMA0` + late firmware logs via `enable_rp1_uart=1` | **NO out of the box** — mainline `rp1-common.dtsi` lacks `rp1_uart0`! Requires either a 3-pin JST-SH cable (`ttyAMA10`) or out-of-tree DT/driver patches | **NO** — EDK2 hard-codes `UART10` (`0x107d001000`); ACPI does not expose RP1 `UART0` |
| **Pre-Linux firmware serial console** | **JST-SH `UART10` only** (U-Boot runs headless cleanly and auto-boots `BOOTAA64.EFI`; HDMI works) | **JST-SH `UART10` only** | **JST-SH `UART10` only** (HDMI works) |
| **BCM2712 C1 & D0 silicon support** | **Both C1 and D0** (firmware picks matching DTB automatically) | **C1 in 6.19+, D0 in 7.4+** (or downstream DTB) | **Both C1 and D0** (in `eotics-com` fork; requires >= 2025-06-09 EEPROM) |
| **RP1 Ethernet (`macb`), NVMe, USB, Wi-Fi, SD** | **All working** out of the box (most mature RPi 5 drivers; EEE fixes in `rpi-6.18.y`) | **All working in 6.19+** (RP1 static DT; same `macb` EEE/TSO caution) | **Partial** in ACPI (no RP1 GPIO/PWM/UART0, ECAM `AMAZON GRAVITON` quirk, no UEFI PXE, no EEPROM NVRAM) |
| **Alignment with Talos Linux RPi 5 (`kexec` target)** | **High** — `liferaft` UKI passes DT cleanly; can `kexec` into Talos 7.3+ (pass Talos's upstream DTB or rely on UEFI FDT) | **Highest** — identical static RP1 DT topology (`pcie2/pci@0,0/dev@0,0/rp1`) as Talos `sbc-raspberrypi v0.3.0`! | **Low** — Talos does not use or test `rpi5-uefi` |
| **Maintenance risk** | Low — official Raspberry Pi kernel + upstream U-Boot | Lowest long-term — 100% upstream Linux + upstream U-Boot | High — original `worproject` archived; relies on small single-maintainer community forks |

---

## Leaning

**Leaning strongly toward a two-step U-Boot UEFI path: start hardware bring-up
with Option A (U-Boot `v2026.10` + custom `raspberrypi/linux` `rpi-6.12.y` /
`rpi-6.18.y` 4K `VA_BITS=48` UKI) so GPIO pins 6/8/10 (`ttyAMA0`) work
immediately on the user's current wiring, then evaluate converging the UKI
kernel onto Option B (mainline Linux `6.19+` / `7.3+`, matching Talos
`sbc-raspberrypi v0.3.0`) once a 3-pin JST-SH debug cable (`ttyAMA10`) is on
hand or RP1 UART0 lands upstream.**

**Do NOT use EDK2 `rpi5-uefi`** as our primary RPi 5 firmware path: `worproject`
is archived, all EDK2 forks still lack EEPROM NVRAM and GPIO UART0, ACPI support
remains partial with Linux quirks, and Sidero Labs / Talos standardized on
**U-Boot UEFI** (`rpi_arm64_defconfig`).

### Actionable RPi 5 First-Hardware-Test Bring-Up Recipe (GPIO Pins 6 / 8 / 10)

1. **Firmware layer (`u-boot.bin` on FAT32 Partition 1 / ESP):**
   - Build upstream **U-Boot `v2026.10`** with `rpi_arm64_defconfig` plus a
     minimal fragment enabling NVMe & EFI boot:
     ```text
     CONFIG_NVME=y
     CONFIG_NVME_PCI=y
     CONFIG_CMD_NVME=y
     CONFIG_BOOTSTD=y
     CONFIG_BOOTMETH_EFILOADER=y
     # CONFIG_CMD_BOOTEFI_BOOTMGR is not set
     ```
   - Install `u-boot.bin`, `bcm2712-rpi-5-b.dtb`, `bcm2712d0-rpi-5-b.dtb` (from
     the matching `raspberrypi/linux` build), `EFI/BOOT/BOOTAA64.EFI`
     (`systemd-bootaa64.efi`), and `EFI/Linux/liferaft-baremetal-dev.efi` onto
     the FAT32 boot partition / ESP.
   - Ensure the RPi 5 SPI EEPROM is updated to at least **`2025-06-09`** (or
     latest stable) via Raspberry Pi OS / `rpi-eeprom`.

2. **UKI kernel (`raspberrypi/linux` `rpi-6.12.y` or `rpi-6.18.y`):**
   - Start from `bcm2712_defconfig` and apply a `liferaft` fragment:
     - `CONFIG_ARM64_4K_PAGES=y` (unset `CONFIG_ARM64_16K_PAGES`)
     - `CONFIG_ARM64_VA_BITS_48=y` (unset `CONFIG_ARM64_VA_BITS_52` — avoids LPA2 `kexec` panic)
     - `CONFIG_EFI=y`, `CONFIG_EFI_STUB=y`, `CONFIG_EFI_ZBOOT=y`
     - `CONFIG_KEXEC_FILE=y`, `CONFIG_CRASH_DUMP=y`, `CONFIG_CRASH_RESERVE=y`
     - `CONFIG_BLK_DEV_DM=y`, `CONFIG_DM_MOD=y`, `CONFIG_EXT4_FS=y`, `CONFIG_VFAT_FS=y`
     - Keep `CONFIG_MACB=y`, `CONFIG_MFD_RP1=y`, `CONFIG_PINCTRL_RP1=y`,
       `CONFIG_COMMON_CLK_RP1=y`, `CONFIG_BLK_DEV_NVME=y`,
       `CONFIG_SERIAL_AMBA_PL011=y`, `CONFIG_SERIAL_AMBA_PL011_CONSOLE=y`,
       `CONFIG_BRCMFMAC=m` (or `=y` with CYW43455 firmware in initramfs for Wi-Fi).

3. **Exact `config.txt` for GPIO pins 6 (GND), 8 (TXD0), 10 (RXD0) at `115200 8n1`:**
   ```ini
   [pi5]
   arm_64bit=1
   kernel=u-boot.bin

   # Initialize RP1 UART0 (GPIO 14/15, pins 8/10) at 115200 8n1 in late firmware
   # and keep RP1 out of reset across OS hand-off (useful for earlycon + firmware logs)
   enable_rp1_uart=1

   # Enable RP1 UART0 in the firmware DTB and move the Linux console alias to it
   dtparam=uart0=on
   dtparam=uart0_console

   # Optional: enable RPi 5 second-stage firmware logging (routes to RP1 UART0 with enable_rp1_uart=1)
   uart_2ndstage=1

   # NOTE on enable_uart:
   # Do NOT set enable_uart=1 globally if U-Boot fails to boot cleanly on your EEPROM version;
   # dtparam=uart0=on + dtparam=uart0_console is sufficient for Linux ttyAMA0 without
   # triggering the pieeprom-2025-02-12 automatic console override. Test with enable_uart=0 first;
   # only test enable_uart=1 if needed.
   enable_uart=0
   [all]
   ```
   - **Pre-Linux visibility caveat:** With this wiring (pins 6/8/10 only), you
     will see **late RPi firmware messages (`enable_rp1_uart=1`)**, a brief
     silent gap while **U-Boot + `systemd-boot`** auto-boot (`systemd-boot`
     timeout -> default UKI, visible on HDMI if connected), and then **full
     Linux kernel + `liferaft-agent` interactive serial output on `ttyAMA0`**.
     To see **early EEPROM `BOOT_UART=1` and U-Boot's own interactive prompt**,
     connect a 3-pin 1.0 mm JST-SH cable (e.g., Raspberry Pi Debug Probe) to the
     dedicated `UART` header (`ttyAMA10`, `115200 8n1`).

4. **Exact UKI `.cmdline` for first RPi 5 hardware test:**
   ```text
   console=tty0 console=ttyAMA0,115200 earlycon=pl011,mmio32,0x1f00030000 crashkernel=256M loglevel=7
   ```
   - When adding a 3-pin JST-SH debug cable later (or testing mainline Linux /
     Talos), add `console=ttyAMA10,115200` (and for crash kernel recovery,
     verify `reset_devices nr_cpus=1` in the crash-kernel `.cmdline`).
   - Remember to wire your 3.3 V USB-TTL adapter **crossed**: Adapter **RX** ->
     Pi pin **8** (GPIO14 `TXD0`), Adapter **TX** -> Pi pin **10** (GPIO15 `RXD0`),
     Adapter **GND** -> Pi pin **6** (`GND`). **Never connect 5 V.**

---

## Open Questions

1. **Physical `SYS_kexec_file_load` on RPi 5 (`raspberrypi/linux#6465`):** Does
   `SYS_kexec_file_load` (preserving live FDT/UEFI tables) under U-Boot UEFI
   avoid the `Bye!` hang seen with legacy `kexec --force` on `6.6.y`, or does
   BCM2712 require a specific PCIe/RP1/GICv2 quirk? Must be verified on physical
   hardware first.
2. **Physical `KEXEC_FILE_ON_CRASH` (`kexec -p`) on RPi 5:** After `echo c > /proc/sysrq-trigger`,
   can the crash UKI cleanly re-probe `pcie-brcmstb`, `rp1`, `macb` Ethernet,
   `rp1_uart0` (`ttyAMA0`), and NVMe with `reset_devices nr_cpus=1` inside
   `crashkernel=256M` (and does 8 GB / 16 GB RAM require `crashkernel=256M,high crashkernel=128M,low`)?
3. **Downstream DTB vs. Mainline Talos DTB across `kexec`:** When a `liferaft`
   UKI built on `raspberrypi/linux` (`rpi-6.12.y`/`rpi-6.18.y`) `kexec`s into
   **Talos Linux 7.3+**, Talos expects the **upstream static RP1 DTB**
   (`pcie2/pci@0,0/dev@0,0/rp1`), which differs from the downstream
   `raspberrypi/linux` DTB (`rp1.dtsi`). Does `liferaft` need to pass a
   target-appropriate DTB (or converge the UKI itself onto mainline 6.19+/7.3+
   with a minimal `rp1_uart0` DT patch)?
4. **`macb` Ethernet reliability on RPi 5 (`sbc-raspberrypi#91`):** Should
   `liferaft-agent` proactively disable EEE (`ethtool`/netlink) on RPi 5 `macb`
   interfaces during long-lived rescue/provisioning sessions?
5. **NVIDIA DGX Spark (GB10) hardware test:** Verify `liferaft` UKI boot (with
   Secure Boot disabled and with custom enrolled db key), ConnectX-7 (`mlx5_core`)
   DHCP + iPXE, `kexec_file_load` from 4 KB UKI into 64 KB `linux-nvidia-64k`
   DGX OS, and `kexec -p` recovery under GPU load (`reset_devices`, no GPU
   driver in UKI).

---

## Related

- [Considerations Index](README.md)
- [Boot, Crash Kernel, Storage, Control Plane, and CAPI Risks](boot-crash-and-capi-risks.md)
- [QEMU UEFI Virtual Target & EFI-Only iPXE/`kexec` Spike](../development/2026-12-06-qemu-kexec-spike.md)
- [Crash-Kernel Recovery Spike Report](../development/2026-12-07-crashkernel-spike.md)
- [ADR-0002: EFI-Only GRUB-less OS-Agnostic Boot and LVM Storage](../decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
- [System Architecture Overview](../architecture/system-overview.md)
- `bd` ticket: `liferaft-arch-arm64`
