# Plan: Raspberry Pi 5 EFI-Only UEFI & `arm64` Bring-Up Spike (`liferaft-arch-arm64`)

_Status: Active · Ticket: `liferaft-arch-arm64` · Research: [arm64-rpi5-uefi-feasibility.md](../considerations/arm64-rpi5-uefi-feasibility.md)_

## Objective

Bring `liferaft` up on a physical **Raspberry Pi 5** over an **EFI-only, GRUB-less**
boot path (`RPi 5 EEPROM -> U-Boot v2026.10 UEFI -> systemd-boot -> Type #2 UKI`)
with serial console working on 40-pin GPIO pins **6 (GND), 8 (GPIO14 `TXD0`),
10 (GPIO15 `RXD0`)** (`ttyAMA0`), prove `SYS_kexec_file_load` and
`KEXEC_FILE_ON_CRASH` (`crashkernel=`) on BCM2712 silicon, and lock in the
`arm64` firmware/kernel strategy in `ADR-0003`.

## Scope

### Included

- **M1 — Cached RPi 5 U-Boot & Kernel Builder (`scripts/build-rpi5-artifacts.sh`):**
  - Containerized cross/native `linux/arm64` build of upstream **U-Boot `v2026.10`**
    (`rpi_arm64_defconfig` + NVMe/EFI fragment: `CONFIG_NVME=y`,
    `CONFIG_NVME_PCI=y`, `CONFIG_CMD_NVME=y`, `CONFIG_BOOTSTD=y`,
    `CONFIG_BOOTMETH_EFILOADER=y`, `# CONFIG_CMD_BOOTEFI_BOOTMGR is not set`)
    into `.cache/rpi5/u-boot.bin`.
  - Containerized build of **`raspberrypi/linux` (`rpi-6.12.y`)** from
    `bcm2712_defconfig` + a `liferaft` config fragment (`CONFIG_ARM64_4K_PAGES=y`,
    `CONFIG_ARM64_VA_BITS_48=y`, `CONFIG_EFI=y`, `CONFIG_EFI_STUB=y`,
    `CONFIG_KEXEC_FILE=y`, `CONFIG_CRASH_DUMP=y`, `CONFIG_CRASH_RESERVE=y`,
    `CONFIG_BLK_DEV_DM=y`, `CONFIG_EXT4_FS=y`, `CONFIG_VFAT_FS=y`,
    `CONFIG_MACB=y`, `CONFIG_BLK_DEV_NVME=y`, `CONFIG_MFD_RP1=y`,
    `CONFIG_SERIAL_AMBA_PL011=y`, `CONFIG_SERIAL_AMBA_PL011_CONSOLE=y`,
    `CONFIG_BRCMFMAC=m`) into `.cache/rpi5/{vmlinuz,modules/,dtbs/}`.
  - Cached under gitignored `.cache/rpi5/` so UKI and SD-image rebuilds stay fast
    (seconds) while iterating on `liferaft-agent`.
- **M2 — RPi 5 UKI & Serial-Enabled SD Card Image Pipeline (`scripts/build-uki.sh`, `scripts/build-rpi5-sd-image.sh`, `Makefile`):**
  - Support `LIFERAFT_BOARD=rpi5` in `scripts/build-uki.sh`:
    - Select `.cache/rpi5/vmlinuz` + `.cache/rpi5/modules` instead of the cached
      Talos QEMU kernel (`.cache/talos/v1.9.5/vmlinuz-arm64`).
    - Bundle RPi 5 modules (`macb`, `pcie-brcmstb`, `sdhci-brcmstb`,
      `mmc_block`, `brcmfmac`, `nvme`, `xhci_pci`, `usb_storage`, `simpledrm`)
      plus Broadcom Wi-Fi firmware (`brcmfmac43455-*` / `brcmfmac43456-*`), and
      add `/sys/bus/platform/devices/*/modalias` probing in `/sbin/init-modules.sh`.
    - Set UKI `.cmdline` to include `console=tty0 console=ttyAMA0,115200 earlycon=pl011,mmio32,0x1f00030000`
      (and `console=ttyAMA10,115200` if a JST-SH debug cable is later attached).
  - Add `scripts/build-rpi5-sd-image.sh` (and `make build-rpi5-sd`) producing
    `build/aarch64/liferaft-rpi5-sd-<profile>.img`:
    - GPT disk with FAT32 Partition 1 ESP (`PARTLABEL=LIFERAFT-RPI5`; because
      microSD `/dev/mmcblk0` is non-USB transport, `is_usb_bootstrap` is
      `false` and first boot enters safe `LIFERAFT READY` BMC mode without
      running the destructive USB auto-installer). Also verify `esp.rs`
      handles `mmcblk0p1` partition naming cleanly.
    - Stages `u-boot.bin`, `bcm2712-rpi-5-b.dtb`, `bcm2712d0-rpi-5-b.dtb`,
      `overlays/`, `EFI/BOOT/BOOTAA64.EFI` (`systemd-bootaa64.efi`),
      `EFI/Linux/liferaft-rpi5-<profile>.efi`, `/loader/loader.conf`,
      `/liferaft/config.env`, `/liferaft/authorized_keys`, and optional
      `/liferaft/wifi.env` / `/liferaft/pki/`.
    - Writes RPi 5 `config.txt` configured for GPIO pins 6/8/10 (`ttyAMA0`):
      ```ini
      [pi5]
      arm_64bit=1
      kernel=u-boot.bin
      enable_rp1_uart=1
      dtparam=uart0=on
      dtparam=uart0_console
      uart_2ndstage=1
      enable_uart=0
      [all]
      ```
  - Ensure `scripts/flash-usb.sh` (or an explicit `--image` flag on it) can
    flash and SHA-256 verify the SD card image safely.
- **M3 — Physical Raspberry Pi 5 Hardware Validation Gates:**
  - **Gate 1 — EFI Boot, Serial Console & Networking:** Flash SD card, connect
    3.3 V USB-TTL adapter (`GND -> pin 6`, `RX -> pin 8`, `TX -> pin 10`,
    `115200 8n1`), verify `earlycon` + Linux + `liferaft-agent` console output
    on `ttyAMA0`, RP1 Gigabit Ethernet DHCP (and optional Wi-Fi), key-only SSH,
    `GET :8443/v1/status`, and `GET :8443/v1/storage/inspect` (microSD + NVMe if
    present).
  - **Gate 2 — `SYS_kexec_file_load` on BCM2712:** Trigger `POST /v1/boot/kexec`
    into the `aarch64` generic BusyBox Linux target (paired with the 4K
    `VA_BITS=48` RPi 5 kernel) and verify clean transition (checking against
    `raspberrypi/linux#6465`).
  - **Gate 3 — `KEXEC_FILE_ON_CRASH` (`kexec -p`) Panic Recovery:** Boot target
    with `crashkernel=256M` (testing `256M,high` + `128M,low` if >4 GiB RAM
    requires low DMA memory) + `rdinit=/liferaft-preinit`, trigger
    `echo c > /proc/sysrq-trigger`, and confirm recovery into `liferaft` crash
    mode (`boot_mode=crash`, live `:8443` + SSH + valid ELF `/proc/vmcore` +
    `ttyAMA0` output + clean `POST /v1/power/reset`).
- **M4 — Findings Report, `ADR-0003` & Ticket Close-Out:**
  - Document hardware results (timings, UKI size, `crashkernel=` floor, DTB /
    `macb` / PCIe findings) in `doc/development/2026-12-10-rpi5-uefi-spike.md`.
  - Author `doc/decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md`
    covering U-Boot UEFI on RPi 5, `4K` + `VA_BITS=48` `arm64` UKI kernel
    standardization, and native UEFI/ACPI support for standard `arm64` servers
    and NVIDIA DGX Spark (GB10).
  - Update `doc/considerations/boot-crash-and-capi-risks.md`, `doc/status.md`,
    `doc/goals.md`, `doc/index.md`, and `doc/log.md`, and close
    `liferaft-arch-arm64`.

### Excluded

- EDK2 `rpi5-uefi` bring-up (ruled out as primary path by primary-source
  research: `worproject` archived, hard-coded JST-SH UART10, no EEPROM NVRAM,
  partial ACPI).
- Live NVIDIA DGX Spark (GB10) hardware test (covered via primary-source
  research in [arm64-rpi5-uefi-feasibility.md](../considerations/arm64-rpi5-uefi-feasibility.md)
  and captured in `ADR-0003`; physical test deferred until hardware access).
- Converging RPi 5 UKI onto mainline Linux `6.19+`/`7.3+` (deferred follow-up
  once a 3-pin JST-SH debug cable or upstream `rp1_uart0` DT support is
  available, or when testing Talos `sbc-raspberrypi v0.3.0` `kexec` DTB handoff).

## Tasks

- [x] M1: Add `scripts/build-rpi5-artifacts.sh` (U-Boot `v2026.10` + `raspberrypi/linux` `rpi-6.12.y` 4K/`VA_BITS=48` kernel + DTBs + modules)
- [x] M2: Add `LIFERAFT_BOARD=rpi5` support in `scripts/build-uki.sh`, add `scripts/build-rpi5-sd-image.sh` (`make build-rpi5-sd`), and verify flashing custom `.img` paths via `scripts/flash-usb.sh --image`
- [x] M2b: Verify `make lint`, `make test-unit`, and zero regressions in `aarch64` QEMU tests
- [ ] M3: Run physical RPi 5 Gates 1–3 with user over GPIO pins 6/8/10 serial (`115200 8n1`)
- [ ] M4: Publish hardware spike report, author `ADR-0003`, sync wiki, and close `liferaft-arch-arm64`

## Milestones

1. **M1 complete:** `.cache/rpi5/{u-boot.bin,vmlinuz,modules/,dtbs/}` built reproducibly inside Docker.
2. **M2 complete:** `build/aarch64/liferaft-rpi5-sd-dev.img` built and verified (`mdir` shows `config.txt`, `u-boot.bin`, DTBs, `BOOTAA64.EFI`, UKI, `/liferaft/config.env`).
3. **M3 complete:** All 3 hardware gates pass on physical Raspberry Pi 5 over `ttyAMA0`.
4. **M4 complete:** Empirical spike report + `ADR-0003` merged and `liferaft-arch-arm64` closed.

## Dependencies

- Primary-source research complete: [arm64-rpi5-uefi-feasibility.md](../considerations/arm64-rpi5-uefi-feasibility.md).
- Physical Raspberry Pi 5 with updated SPI EEPROM (`>= 2025-06-09` recommended),
  microSD card, and 3.3 V USB-to-TTL serial adapter wired to pins 6 (GND),
  8 (`TXD0`), and 10 (`RXD0`).

## Success Criteria

- `liferaft` UKI boots EFI-only via `U-Boot -> systemd-boot -> UKI` on physical
  Raspberry Pi 5 with live serial console on GPIO pins 6/8/10 (`ttyAMA0`).
- Networking (RP1 Ethernet and/or Wi-Fi), SSH (`dev`), and REST API `:8443`
  work on the Pi 5.
- `SYS_kexec_file_load` boots a target Linux kernel cleanly on BCM2712 silicon.
- Main-OS panic (`sysrq c`) recovers back into `liferaft` crash mode via
  `KEXEC_FILE_ON_CRASH` with live `:8443` API, serial output, and `/proc/vmcore`.
- Findings and architectural decision captured in `doc/development/` and
  `ADR-0003`.

## Related

- [ARM64 UEFI Bring-Up Feasibility (RPi 5 & DGX Spark)](../considerations/arm64-rpi5-uefi-feasibility.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](../considerations/boot-crash-and-capi-risks.md)
- [QEMU UEFI & `kexec` Spike](../development/2026-12-06-qemu-kexec-spike.md)
- [Crash-Kernel Recovery Spike](../development/2026-12-07-crashkernel-spike.md)
- [Status](../status.md) · [Goals](../goals.md) · [Index](../index.md)
