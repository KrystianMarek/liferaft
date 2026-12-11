#!/usr/bin/env bash
set -euo pipefail

# Build and cache Raspberry Pi 5 EFI-only boot artifacts under .cache/rpi5/:
#   - u-boot.bin (upstream U-Boot v2026.10, rpi_arm64_defconfig + NVMe/EFI)
#   - vmlinuz.efi (raspberrypi/linux rpi-6.18.y, 4K pages, VA_BITS=48,
#                  EFI_STUB + EFI_ZBOOT, KEXEC_FILE, CRASH_DUMP, DM_MOD, RP1/MACB/NVMe)
#   - kver (kernel release string)
#   - modules/lib/modules/<kver>/... (stripped loadable modules)
#   - dtbs/bcm2712*.dtb and overlays/* (for RPi 5 EEPROM + dtparam=uart0_console)
#
# Usage:
#   scripts/build-rpi5-artifacts.sh [--force]

FORCE=0
UBOOT_ONLY=0
KERNEL_ONLY=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --force)
      FORCE=1
      shift
      ;;
    --uboot-only)
      UBOOT_ONLY=1
      FORCE=1
      shift
      ;;
    --kernel-only)
      KERNEL_ONLY=1
      FORCE=1
      shift
      ;;
    -h|--help)
      sed -n '4,14p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "ERROR: unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

UBOOT_REF="${RPI5_UBOOT_REF:-v2026.10}"
LINUX_BRANCH="${RPI5_LINUX_BRANCH:-rpi-6.18.y}"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CACHE_DIR="${REPO_ROOT}/.cache/rpi5"
BUILDER_IMAGE="liferaft-rpi5-builder:aarch64"

if [ "${FORCE}" != "1" ] && \
   [ -f "${CACHE_DIR}/u-boot.bin" ] && \
   [ -f "${CACHE_DIR}/vmlinuz.efi" ] && \
   [ -f "${CACHE_DIR}/kver" ] && \
   [ -f "${CACHE_DIR}/dtbs/bcm2712-rpi-5-b.dtb" ]; then
  echo "==> Reusing cached RPi 5 artifacts in .cache/rpi5/ (kver=$(cat "${CACHE_DIR}/kver")). Pass --force to rebuild."
  exit 0
fi

mkdir -p "${CACHE_DIR}"

if command -v sha256sum >/dev/null 2>&1; then
  DOCKERFILE_SHA="$(sha256sum "${REPO_ROOT}/tools/builder/Dockerfile.rpi5" | awk '{print $1}')"
else
  DOCKERFILE_SHA="$(shasum -a 256 "${REPO_ROOT}/tools/builder/Dockerfile.rpi5" | awk '{print $1}')"
fi
CURRENT_LABEL="$(docker image inspect --format '{{index .Config.Labels "liferaft.dockerfile-sha256"}}' "${BUILDER_IMAGE}" 2>/dev/null || true)"

if [ "${CURRENT_LABEL}" != "${DOCKERFILE_SHA}" ]; then
  echo "==> Building ${BUILDER_IMAGE} (linux/arm64)..."
  docker build --platform linux/arm64 \
    --label "liferaft.dockerfile-sha256=${DOCKERFILE_SHA}" \
    -t "${BUILDER_IMAGE}" \
    -f "${REPO_ROOT}/tools/builder/Dockerfile.rpi5" \
    "${REPO_ROOT}/tools/builder"
fi

echo "==> Building RPi 5 U-Boot (${UBOOT_REF}) + raspberrypi/linux (${LINUX_BRANCH}, 4K/VA_BITS=48) inside ${BUILDER_IMAGE}..."
docker run --rm \
  --platform linux/arm64 \
  -v "${REPO_ROOT}:/workspace" \
  -v "liferaft-rpi5-src-cache:/src-cache" \
  -w /workspace \
  -e "UBOOT_REF=${UBOOT_REF}" \
  -e "LINUX_BRANCH=${LINUX_BRANCH}" \
  -e "UBOOT_ONLY=${UBOOT_ONLY}" \
  -e "KERNEL_ONLY=${KERNEL_ONLY}" \
  "${BUILDER_IMAGE}" \
  bash -euxo pipefail -c '
    JOBS="$(nproc)"
    OUT="/workspace/.cache/rpi5"
    mkdir -p "${OUT}/dtbs" "${OUT}/overlays" "${OUT}/modules"

    # -----------------------------------------------------------------------
    # 1) Upstream U-Boot UEFI (rpi_arm64_defconfig + NVMe/EFI fragment)
    # -----------------------------------------------------------------------
    if [ "${KERNEL_ONLY}" != "1" ]; then
    if [ ! -d /src-cache/u-boot/.git ]; then
      git clone --depth 1 --branch "${UBOOT_REF}" https://github.com/u-boot/u-boot.git /src-cache/u-boot
    else
      git -C /src-cache/u-boot fetch --depth 1 origin "refs/tags/${UBOOT_REF}:refs/tags/${UBOOT_REF}" || true
      git -C /src-cache/u-boot checkout -f "${UBOOT_REF}"
    fi

    cd /src-cache/u-boot
    git checkout -- drivers/serial/serial_pl01x.c drivers/serial/serial-uclass.c drivers/pci/pcie_brcmstb.c drivers/nvme/nvme_pci.c drivers/nvme/nvme.c board/raspberrypi/rpi/rpi.env 2>/dev/null || true

    # Patch U-Boot for RPi 5: mirror console to RP1 UART0 (0x1c00030000), skip internal
    # RP1 PCIe bridge (0x1000120000) so NVMe scan probes only external pcie@1000110000,
    # and add nvme to boot_targets (mmc nvme usb pxe dhcp).
    python3 /workspace/tools/builder/patch-uboot-rpi5.py

    make mrproper
    make rpi_arm64_defconfig
    ./scripts/config --enable CONFIG_NVME
    ./scripts/config --enable CONFIG_NVME_PCI
    ./scripts/config --enable CONFIG_CMD_NVME
    ./scripts/config --enable CONFIG_BOOTSTD
    ./scripts/config --enable CONFIG_BOOTMETH_EFILOADER
    ./scripts/config --disable CONFIG_EFI_BOOTMGR
    ./scripts/config --disable CONFIG_BOOTMETH_EFI_BOOTMGR
    ./scripts/config --disable CONFIG_CMD_BOOTEFI_BOOTMGR
    ./scripts/config --disable CONFIG_USE_PREBOOT
    ./scripts/config --enable CONFIG_DEBUG_UART
    ./scripts/config --enable CONFIG_DEBUG_UART_PL011
    ./scripts/config --enable CONFIG_DEBUG_UART_SKIP_INIT
    ./scripts/config --enable CONFIG_DEBUG_UART_ANNOUNCE
    ./scripts/config --set-val CONFIG_DEBUG_UART_BASE 0x1c00030000
    ./scripts/config --set-val CONFIG_DEBUG_UART_CLOCK 48000000
    ./scripts/config --set-val CONFIG_BOOTDELAY 2
    make olddefconfig
    make -j"${JOBS}"

    cp -f u-boot.bin "${OUT}/u-boot.bin"
    cp -f .config "${OUT}/u-boot.config"
    ls -lh "${OUT}/u-boot.bin"

    if [ "${UBOOT_ONLY}" = "1" ]; then
      echo "==> --uboot-only complete; keeping cached kernel/modules/dtbs."
      exit 0
    fi
    fi

    # -----------------------------------------------------------------------
    # 2) raspberrypi/linux (4K pages, VA_BITS=48, EFI_ZBOOT, KEXEC_FILE, CRASH_DUMP)
    # -----------------------------------------------------------------------
    if [ ! -d /src-cache/linux/.git ]; then
      git clone --depth 1 --branch "${LINUX_BRANCH}" https://github.com/raspberrypi/linux.git /src-cache/linux
    elif [ "${KERNEL_ONLY}" != "1" ]; then
      git -C /src-cache/linux fetch --depth 1 origin "${LINUX_BRANCH}"
      git -C /src-cache/linux checkout -f FETCH_HEAD
    fi

    cd /src-cache/linux
    git checkout -- drivers/mfd/rp1.c drivers/misc/rp1/rp1_pci.c 2>/dev/null || true
    python3 /workspace/tools/builder/patch-kernel-rpi5.py

    if [ "${KERNEL_ONLY}" = "1" ] && [ -f .config ]; then
      echo "==> --kernel-only incremental rebuild (reusing existing .config)..."
      make -j"${JOBS}" vmlinuz.efi
      KVER="$(make -s kernelrelease)"
      cp -f arch/arm64/boot/vmlinuz.efi "${OUT}/vmlinuz.efi"
      printf "%s\n" "${KVER}" > "${OUT}/kver"
      ls -lh "${OUT}/vmlinuz.efi"
      exit 0
    fi

    make bcm2712_defconfig

    # 4K pages + 48-bit VA (avoids arm64 VA_BITS=52/LPA2 kexec panic and matches Talos/QEMU)
    ./scripts/config --set-str CONFIG_LOCALVERSION "-v8-4k"
    ./scripts/config --disable CONFIG_ARM64_16K_PAGES
    ./scripts/config --disable CONFIG_ARM64_64K_PAGES
    ./scripts/config --enable CONFIG_ARM64_4K_PAGES
    ./scripts/config --disable CONFIG_ARM64_VA_BITS_52
    ./scripts/config --disable CONFIG_ARM64_LPA2
    ./scripts/config --enable CONFIG_ARM64_VA_BITS_48
    ./scripts/config --set-val CONFIG_ARM64_VA_BITS 48

    # UEFI UKI / EFI_ZBOOT / efivarfs / pstore
    ./scripts/config --enable CONFIG_EFI
    ./scripts/config --enable CONFIG_EFI_STUB
    ./scripts/config --enable CONFIG_EFI_GENERIC_STUB
    ./scripts/config --enable CONFIG_EFI_ZBOOT
    ./scripts/config --enable CONFIG_KERNEL_GZIP
    ./scripts/config --enable CONFIG_EFIVAR_FS
    ./scripts/config --enable CONFIG_EFI_VARS_PSTORE
    ./scripts/config --enable CONFIG_DMI

    # kexec_load (CONFIG_KEXEC requires PM_SLEEP_SMP -> CONFIG_SUSPEND on arm64)
    # + kexec_file_load + crashkernel /proc/vmcore
    ./scripts/config --enable CONFIG_SUSPEND
    ./scripts/config --enable CONFIG_PM_SLEEP
    ./scripts/config --enable CONFIG_KEXEC
    ./scripts/config --enable CONFIG_KEXEC_CORE
    ./scripts/config --enable CONFIG_KEXEC_FILE
    ./scripts/config --disable CONFIG_KEXEC_SIG
    ./scripts/config --enable CONFIG_CRASH_DUMP
    ./scripts/config --enable CONFIG_CRASH_RESERVE
    ./scripts/config --enable CONFIG_PROC_VMCORE
    ./scripts/config --enable CONFIG_VMCORE_INFO
    ./scripts/config --enable CONFIG_MAGIC_SYSRQ

    # Storage / LVM / FAT32 ESP / ext4 / xfs / NVMe / SD
    ./scripts/config --enable CONFIG_BLK_DEV_DM
    ./scripts/config --enable CONFIG_DM_SNAPSHOT
    ./scripts/config --enable CONFIG_EXT4_FS
    ./scripts/config --enable CONFIG_XFS_FS
    ./scripts/config --enable CONFIG_VFAT_FS
    ./scripts/config --enable CONFIG_FAT_FS
    ./scripts/config --enable CONFIG_NLS_CODEPAGE_437
    ./scripts/config --enable CONFIG_NLS_ASCII
    ./scripts/config --enable CONFIG_NLS_ISO8859_1
    ./scripts/config --enable CONFIG_NLS_UTF8
    ./scripts/config --enable CONFIG_BLK_DEV_NVME
    ./scripts/config --enable CONFIG_NVME_CORE
    ./scripts/config --enable CONFIG_MMC_BLOCK
    ./scripts/config --enable CONFIG_MMC_SDHCI_BRCMSTB
    ./scripts/config --enable CONFIG_PCIE_BRCMSTB

    # RP1 southbridge, UART0/10 PL011 serial console, RP1 Gigabit Ethernet, USB, framebuffer
    ./scripts/config --enable CONFIG_MFD_RP1
    ./scripts/config --enable CONFIG_MISC_RP1
    ./scripts/config --enable CONFIG_PCI_RP1
    ./scripts/config --enable CONFIG_SERIAL_AMBA_PL011
    ./scripts/config --enable CONFIG_SERIAL_AMBA_PL011_CONSOLE
    ./scripts/config --enable CONFIG_SERIAL_EARLYCON
    ./scripts/config --enable CONFIG_MACB
    ./scripts/config --enable CONFIG_MACB_PCI
    ./scripts/config --enable CONFIG_DRM_SIMPLEDRM
    ./scripts/config --enable CONFIG_FB_EFI
    ./scripts/config --enable CONFIG_FRAMEBUFFER_CONSOLE
    ./scripts/config --enable CONFIG_USB_XHCI_HCD
    ./scripts/config --enable CONFIG_USB_XHCI_PCI
    ./scripts/config --enable CONFIG_USB_STORAGE
    ./scripts/config --enable CONFIG_USB_UAS
    ./scripts/config --enable CONFIG_USB_HID
    ./scripts/config --enable CONFIG_HID_GENERIC

    # Built-in CaptainOS / containerd filesystem & networking features so this
    # kernel can also boot CaptainOS initramfs-trixie-full-aarch64 without module skew.
    ./scripts/config --enable CONFIG_SQUASHFS
    ./scripts/config --enable CONFIG_OVERLAY_FS
    ./scripts/config --enable CONFIG_FUSE_FS
    ./scripts/config --enable CONFIG_VETH
    ./scripts/config --enable CONFIG_BRIDGE
    ./scripts/config --enable CONFIG_BRIDGE_NETFILTER
    ./scripts/config --enable CONFIG_NF_TABLES
    ./scripts/config --enable CONFIG_NF_NAT
    ./scripts/config --enable CONFIG_IP_NF_IPTABLES
    ./scripts/config --enable CONFIG_NETFILTER_XTABLES
    ./scripts/config --enable CONFIG_NETFILTER_XT_NAT
    ./scripts/config --enable CONFIG_NETFILTER_XT_MATCH_ADDRTYPE
    ./scripts/config --enable CONFIG_NETFILTER_XT_MATCH_CONNTRACK
    ./scripts/config --enable CONFIG_NETFILTER_XT_TARGET_MASQUERADE
    ./scripts/config --enable CONFIG_MEMCG
    ./scripts/config --enable CONFIG_CGROUP_PIDS
    ./scripts/config --enable CONFIG_CGROUP_CPUACCT
    ./scripts/config --enable CONFIG_CGROUP_DEVICE
    ./scripts/config --enable CONFIG_CGROUP_FREEZER
    ./scripts/config --enable CONFIG_BLK_CGROUP

    # RPi 5 is wired Ethernet-only (RP1 macb); disable Broadcom Wi-Fi and expose EEPROM blconfig nvmem.
    ./scripts/config --disable CONFIG_BRCMFMAC
    ./scripts/config --enable CONFIG_NVMEM_RMEM

    # Fast lean build (no multi-GB DWARF debug info)
    ./scripts/config --disable CONFIG_DEBUG_INFO
    ./scripts/config --disable CONFIG_DEBUG_INFO_DWARF_TOOLCHAIN_DEFAULT
    ./scripts/config --disable CONFIG_DEBUG_INFO_BTF
    ./scripts/config --enable CONFIG_DEBUG_INFO_NONE

    make olddefconfig

    # Verify non-negotiable options survived olddefconfig
    for opt in \
      "CONFIG_ARM64_4K_PAGES=y" \
      "CONFIG_ARM64_VA_BITS=48" \
      "CONFIG_EFI_STUB=y" \
      "CONFIG_EFI_ZBOOT=y" \
      "CONFIG_KEXEC=y" \
      "CONFIG_KEXEC_FILE=y" \
      "CONFIG_SQUASHFS=y" \
      "CONFIG_OVERLAY_FS=y" \
      "CONFIG_CRASH_DUMP=y" \
      "CONFIG_PROC_VMCORE=y" \
      "CONFIG_BLK_DEV_DM=y" \
      "CONFIG_MFD_RP1=y" \
      "CONFIG_MISC_RP1=y" \
      "CONFIG_SERIAL_AMBA_PL011_CONSOLE=y" \
      "CONFIG_MACB=y" \
      "CONFIG_BLK_DEV_NVME=y"; do
      if ! grep -q "^${opt}$" .config; then
        echo "ERROR: required kernel config option missing after olddefconfig: ${opt}" >&2
        grep -E "^#? ?${opt%%=*}" .config || true
        exit 1
      fi
    done

    echo "==> Compiling raspberrypi/linux with ${JOBS} jobs..."
    make -j"${JOBS}" vmlinuz.efi modules dtbs
    KVER="$(make -s kernelrelease)"
    echo "==> Built raspberrypi/linux (${KVER})"

    cp -f arch/arm64/boot/vmlinuz.efi "${OUT}/vmlinuz.efi"
    cp -f .config "${OUT}/kernel.config"
    printf "%s\n" "${KVER}" > "${OUT}/kver"

    rm -rf "${OUT}/modules/lib"
    make INSTALL_MOD_PATH="${OUT}/modules" INSTALL_MOD_STRIP=1 modules_install

    rm -f "${OUT}/dtbs/"*.dtb "${OUT}/overlays/"*.dtbo "${OUT}/overlays/"*.dtb
    cp -f arch/arm64/boot/dts/broadcom/bcm2712*.dtb "${OUT}/dtbs/"
    if [ -d arch/arm64/boot/dts/overlays ]; then
      cp -f arch/arm64/boot/dts/overlays/*.dtbo "${OUT}/overlays/" 2>/dev/null || true
      if [ -f arch/arm64/boot/dts/overlays/overlay_map.dtb ]; then
        cp -f arch/arm64/boot/dts/overlays/overlay_map.dtb "${OUT}/overlays/"
      fi
    fi

    echo "==> Cached RPi 5 artifacts:"
    ls -lh "${OUT}/u-boot.bin" "${OUT}/vmlinuz.efi" "${OUT}/dtbs/"
  '

echo "==> RPi 5 artifacts ready in ${CACHE_DIR} (kver=$(cat "${CACHE_DIR}/kver"))"
