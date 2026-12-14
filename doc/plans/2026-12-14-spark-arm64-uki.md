# Plan: NVIDIA DGX Spark GB10 Generic `aarch64` Bare-Metal UKI Kernel & NIC Support (`liferaft-spark-arm64-uki`)

**Status:** Complete
**Ticket:** `liferaft-spark-arm64-uki` (P2 task, `discovered-from:liferaft-usb-preflight`, Phase 7 prerequisite for `home-lab-talos-migration-sparks`)
**Related:** [ADR-0003: `arm64` UEFI & DGX Spark Posture](../decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md) · [USB Pre-Flight & Discovery Plan](2026-12-13-usb-preflight-and-discovery.md) · [RPi 5 Crashkernel Plan](2026-12-11-rpi5-crashkernel-rp1-nexus.md) · [Bare-Metal USB Bootstrap Runbook](../runbooks/usb-bootstrap.md)

## Objective

Enable the generic `aarch64` bare-metal `liferaft` UKI (`build/aarch64/liferaft-baremetal-{dev,prod}.efi`) and USB discovery/installer images to boot, bring up networking, run `SYS_kexec_file_load` (ACPI), and arm `crashkernel` on **NVIDIA DGX Spark GB10** (`NVIDIA_DGX_Spark Rev A.7 Founders Edition`, `aarch64` UEFI+ACPI, 4K pages / `VA_BITS=48`) and other modern `arm64` UEFI+ACPI servers:

1. **Primary LAN NIC:** Realtek RTL8127 10GbE (`PCI 10ec:8127`, `enP7s7`) via Linux `6.18.x` LTS `r8169` + `realtek` MDIO PHY driver + `/lib/firmware/rtl_nic/rtl8127a-1.fw`.
2. **Fabric NIC:** Mellanox ConnectX-7 dual-domain PCIe (`0000:01:00.{0,1}` + `0002:01:00.{0,1}`) via `mlx5_core` (`CONFIG_MLX5_CORE=m`, `CONFIG_MLX5_CORE_EN=y`).
3. **Storage, UEFI/ACPI, and `kexec`:** NVMe (`/dev/nvme0n1`), 4K pages / `VA_BITS=48` (no `LPA2`/`VA_BITS=52`), `CONFIG_KEXEC_FILE=y`, `CONFIG_CRASH_DUMP=y`, `CONFIG_PROC_VMCORE=y`, `CONFIG_ACPI=y`, `CONFIG_IOMMU_SUPPORT=y` + `CONFIG_ARM_SMMU_V3=y`, and built-in UEFI GOP framebuffer (`CONFIG_DRM_SIMPLEDRM=y` + `CONFIG_FB_EFI=y`).
4. **Fix generic `aarch64` bare-metal kernel selection in `scripts/build-uki.sh`:** Remove the `.cache/talos/v1.9.5/vmlinuz-arm64` fallback on `TARGET=baremetal`, which previously shadowed modular bare-metal kernels with Talos v1.9.5's monolithic 6.12 kernel (`KVER=""`, zero modules).

## Why a Custom Generic `arm64` Linux `6.18.x` LTS Kernel (Not Debian `linux-image-arm64`)

Direct inspection of Debian Trixie (`6.12.121+deb13-arm64`) and Debian `trixie-backports` (`7.3.4+deb13-arm64`) inside `liferaft-builder:aarch64` confirmed two hard blockers in Debian's stock `arm64` kernels:

1. **`# CONFIG_KEXEC_FILE is not set`** — Debian disables `CONFIG_KEXEC_FILE` on `arm64`, which breaks both `liferaft-agent`'s ACPI `kexec_file_load_and_boot()` and `liferaft-crashloader`'s `SYS_kexec_file_load(..., KEXEC_FILE_ON_CRASH)`.
2. **`CONFIG_ARM64_VA_BITS=52` + `CONFIG_ARM64_LPA2=y`** — violates [ADR-0003](../decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md) and triggers `create_kpti_ng_temp_pgd` panics under `arm64` `kexec`.

By contrast, `firmware-realtek` in `trixie-backports` (`20260916-1~bpo13+1`) ships `/lib/firmware/rtl_nic/rtl8127a-1.fw` (9,632 bytes), and upstream Linux **`v6.18.68` LTS** builds natively in ~2-3 minutes on Apple Silicon (`linux/arm64`) using the existing `tools/builder/Dockerfile.rpi5` kernel builder container.

## Scope

### In Scope

1. **Generic `arm64` bare-metal kernel builder (`scripts/build-arm64-kernel.sh`):**
   - Mirrors `scripts/build-rpi5-artifacts.sh` (cached in `.cache/arm64-generic/`: `vmlinuz.efi`, `kver`, `kernel.config`, stripped `modules/lib/modules/<kver>/`; source cache volume `liferaft-arm64-kernel-src-cache`).
   - Reuses `tools/builder/Dockerfile.rpi5` as the native `linux/arm64` kernel build container (zero extra Dockerfile duplication).
   - Builds pinned upstream Linux LTS **`v6.18.68`** (overridable via `ARM64_LINUX_REF`) starting from `arm64` `defconfig` plus an explicit `liferaft` bare-metal fragment:
     - Paging: `CONFIG_ARM64_4K_PAGES=y`, `CONFIG_ARM64_VA_BITS_48=y`, `CONFIG_ARM64_VA_BITS=48`, `CONFIG_ARM64_LPA2=n`
     - UEFI/ACPI/PCIe/IOMMU: `CONFIG_EFI=y`, `CONFIG_EFI_STUB=y`, `CONFIG_EFI_ZBOOT=y`, `CONFIG_EFIVAR_FS=y`, `CONFIG_ACPI=y`, `CONFIG_ACPI_SPCR_TABLE=y`, `CONFIG_ACPI_IORT=y`, `CONFIG_DMI=y`, `CONFIG_DMI_SYSFS=y`, `CONFIG_PCI=y`, `CONFIG_PCI_ECAM=y`, `CONFIG_PCI_HOST_GENERIC=y`, `CONFIG_PCI_DOMAINS=y`, `CONFIG_PCI_DOMAINS_GENERIC=y`, `CONFIG_IOMMU_SUPPORT=y`, `CONFIG_ARM_SMMU_V3=y`
     - `kexec`/crash: `CONFIG_SUSPEND=y`, `CONFIG_PM_SLEEP=y`, `CONFIG_KEXEC=y`, `CONFIG_KEXEC_FILE=y`, `CONFIG_KEXEC_SIG=n`, `CONFIG_CRASH_DUMP=y`, `CONFIG_CRASH_RESERVE=y`, `CONFIG_PROC_VMCORE=y`, `CONFIG_VMCORE_INFO=y`, `CONFIG_MAGIC_SYSRQ=y`
     - NICs (`=m`): `CONFIG_REALTEK_PHY=m`, `CONFIG_R8169=m`, `CONFIG_MLX5_CORE=m`, `CONFIG_MLX5_CORE_EN=y`, `CONFIG_MLX5_EN_ARFS=y`, `CONFIG_MLX5_EN_RXNFC=y`, Intel/Broadcom wired (`e1000e`, `e1000`, `igb`, `igc`, `ixgbe`, `i40e`, `tg3`, `bnx2`), USB-C Ethernet (`r8152`, `cdc_ether`, `cdc_ncm`, `ax88179_178a`, `asix`, `aqc111`, `smsc95xx`), QEMU `virtio_net`, and Wi-Fi (`rfkill`, `cfg80211`, `mac80211`, `iwlwifi`, `iwlmvm`, `mt7921e`, `mt7925e` + crypto)
     - Storage/LVM/USB/Display/Console: `nvme`/`nvme_core`, `ahci`, `sd_mod`, `usb_storage`, `uas`, `xhci_pci`, `xhci_hcd`, `usbhid`, `hid_generic`, `dm_mod`, `dm_snapshot`, `ext4`, `xfs`, `vfat`, `nls_*`, `virtio_*`, built-in `CONFIG_DRM_SIMPLEDRM=y` + `CONFIG_FB_EFI=y` + `CONFIG_FRAMEBUFFER_CONSOLE=y`, `CONFIG_SERIAL_AMBA_PL011=y` + `CONFIG_SERIAL_AMBA_PL011_CONSOLE=y` + `CONFIG_SERIAL_8250=y` + `CONFIG_SERIAL_8250_CONSOLE=y`, `CONFIG_FW_LOADER_COMPRESS_XZ=y` + `CONFIG_FW_LOADER_COMPRESS_ZSTD=y`
   - Enforces post-`olddefconfig` required-option assertions AND post-build `modinfo` checks proving `r8169` carries PCI alias `v000010ECd00008127` + firmware `rtl_nic/rtl8127a-1.fw` and `mlx5_core` is built.
2. **Updated Realtek NIC firmware in `tools/builder/Dockerfile`:**
   - Add `trixie-backports` (`non-free-firmware`) apt source and install `firmware-realtek` from `trixie-backports` so `/lib/firmware/rtl_nic/rtl8127a-1.fw` is present in both `liferaft-builder:aarch64` and `liferaft-builder:x86_64` (verified at Docker build time).
3. **`scripts/build-uki.sh` & `Makefile` updates:**
   - For `ARCH=aarch64`, `BOARD=generic`, `TARGET=baremetal`:
     - Replace `DEFAULT_CUSTOM_KERNEL=".cache/talos/${TALOS_VERSION}/vmlinuz-arm64"` with `.cache/arm64-generic/vmlinuz.efi` + `.cache/arm64-generic/kver` + read-only mount `.cache/arm64-generic/modules:/tmp/arm64-generic-modroot:ro`.
     - Auto-invoke `./scripts/build-arm64-kernel.sh` when `.cache/arm64-generic/vmlinuz.efi` is absent (unless `LIFERAFT_KERNEL` is explicitly overridden).
     - Add `mlx5_core` (and `mt7925e`) to `BM_MODS` and bare-metal `init-modules.sh` (keeping `realtek` before `r8169`).
   - Add `make build-arm64-kernel` target to `Makefile`.
   - Preserve `LIFERAFT_BOARD=rpi5` (all CaptainOS built-ins, `nr_cpus=1`, dual-RP1, `fdt.rs`, `kexec.rs`) and `TARGET=qemu` (`aarch64` and `x86_64`) untouched.
4. **Verification & Documentation:**
   - Verify embedded initramfs contents on `build/aarch64/liferaft-baremetal-{dev,prod}.efi` (`realtek.ko*`, `r8169.ko*`, `mlx5_core.ko*`, `rtl_nic/rtl8127a-1.fw`).
   - Run native `aarch64` HVF QEMU UEFI E2E:
     - `scripts/test-qemu-usb-preflight.sh aarch64` (Cases A/B/C: fail-closed network gate, `usb-discovery` + `GET /v1/diagnostics/hardware`, air-gap override).
     - `scripts/test-qemu-usb-install.sh aarch64` (prod mTLS unattended auto-flash + NVMe-only cold boot + ESP SHA-256).
     - `aarch64` bare-metal UKI `kexec_file_load` check (via QEMU `test-qemu-kexec.sh generic aarch64` or dedicated check) confirming `6.18.68` `VA_BITS=48` `CONFIG_KEXEC_FILE=y` kexecs cleanly.
   - Run `make verify INTENT=liferaft-spark-arm64-uki` and `pre-commit run --all-files`.
   - Update `doc/runbooks/build-usb-image.md`, `doc/decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md`, `doc/status.md`, `doc/plans/README.md`, and `doc/log.md`.

### Out of Scope

- Physical DGX Spark GB10 live boot (owned by `home-lab` Phase 7 after this UKI + `--discover` USB image is handed off).
- UKI-side `vmcore-dmesg` persistence + bounded auto-reboot policy (`home-lab-liferaft-crash-autonotify` — tracked separately).
- Secure Boot own-key UKI signing (remains disabled during Spark Phase 7 bring-up; tracked separately).

## Tasks

- [x] Update `tools/builder/Dockerfile` to install `firmware-realtek` from `trixie-backports` with build-time check for `/lib/firmware/rtl_nic/rtl8127a-1.fw`.
- [x] Add `scripts/build-arm64-kernel.sh` building upstream Linux `v6.18.68` LTS (`4K`, `VA_BITS=48`, `KEXEC_FILE=y`, `CRASH_DUMP=y`, `ACPI=y`, `R8169=m`, `REALTEK_PHY=m`, `MLX5_CORE=m`, `DRM_SIMPLEDRM=y`) into `.cache/arm64-generic/` with config + `modinfo` assertions.
- [x] Fix `scripts/build-uki.sh` generic `aarch64` bare-metal kernel selection (`.cache/arm64-generic/` instead of `.cache/talos/`) and add `mlx5_core` + `mt7925e` to `BM_MODS` and `init-modules.sh`; add `make build-arm64-kernel` to `Makefile`.
- [x] Build generic `aarch64` bare-metal `dev` + `prod` UKIs and `--discover` USB image; inspect embedded modules & `rtl8127a-1.fw`.
- [x] Run `scripts/test-qemu-usb-preflight.sh aarch64`, `scripts/test-qemu-usb-install.sh aarch64`, live ACPI `SYS_kexec_file_load` (`QEMU_ACCEL=tcg ./scripts/test-qemu-kexec.sh generic aarch64`), `make verify INTENT=liferaft-spark-arm64-uki`, and `pre-commit run --all-files`.
- [x] Update wiki/runbooks, close `liferaft-spark-arm64-uki` in `bd`, commit, push to `origin` + `github`, and notify `t14`.

## Verification Results (2026-12-14)

- **Kernel:** `.cache/arm64-generic/vmlinuz.efi` (`14,197,248` B, `6.18.68-liferaft-arm64`, `sha256: c60ff1e0...`) built with `CONFIG_ARM64_4K_PAGES=y`, `CONFIG_ARM64_VA_BITS=48` (no `LPA2`), `CONFIG_KEXEC_FILE=y`, `CONFIG_CRASH_DUMP=y`, `CONFIG_PROC_VMCORE=y`, `CONFIG_ACPI=y`, `CONFIG_IOMMU_SUPPORT=y` + `CONFIG_ARM_SMMU_V3=y`, `CONFIG_REALTEK_PHY=m`, `CONFIG_R8169=m` (`modinfo` confirmed PCI `10ec:8127` + `rtl_nic/rtl8127a-1.fw`), `CONFIG_MLX5_CORE=m` + `CONFIG_MLX5_CORE_EN=y`, `CONFIG_DRM_SIMPLEDRM=y`.
- **UKIs & USB image:**
  - `build/aarch64/liferaft-baremetal-dev.efi`: `37,375,488` B (`sha256: 6b244536...`)
  - `build/aarch64/liferaft-baremetal-prod.efi`: `36,520,448` B (`sha256: 9516eeb3...`)
  - `build/aarch64/liferaft-usb-dev.img` (`--arch aarch64 --profile dev --discover --no-wifi`): `545,259,520` B (`sha256: d50e4010...`)
  - Embedded zstd `.initrd` inspected: `realtek` PHY, `r8169.ko`, `mlx5_core.ko`, `nvme.ko`, `virtio_net.ko`, and `lib/firmware/rtl_nic/rtl8127a-1.fw` all present.
- **Builder regression:** Both `liferaft-builder:aarch64` and `liferaft-builder:x86_64` rebuilt cleanly with `trixie-backports` `firmware-realtek` (`20260916-1~bpo13+1`) passing `test -f /lib/firmware/rtl_nic/rtl8127a-1.fw`.
- **QEMU UEFI E2E (`aarch64`):**
  - `scripts/test-qemu-usb-preflight.sh aarch64`: PASS (Cases A/B/C; Case A `/v1/diagnostics/hardware` reported `kernelRelease=6.18.68-liferaft-arm64`, `acpiPresent=true`, `kexecSupported=true`, `crashkernelSupported=true`).
  - `scripts/test-qemu-usb-install.sh aarch64`: PASS (Phase 1 unattended prod mTLS auto-flash + Phase 2 NVMe-only cold boot + ESP SHA-256 bit-for-bit match).
  - `QEMU_ACCEL=tcg MOCK_SMEE_PORT=18181 ./scripts/test-qemu-kexec.sh generic aarch64`: PASS in 17s (`KEXEC_FILE_LOAD_OK` -> `6.18.68-liferaft-arm64` `[GENERIC-LINUX] KEXEC_BOOT_SUCCESS`).
- **Quality gates:** `make verify INTENT=liferaft-spark-arm64-uki` (R1 pass) and `pre-commit run --all-files`.
