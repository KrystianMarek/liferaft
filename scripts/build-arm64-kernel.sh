#!/usr/bin/env bash
set -euo pipefail

# Build and cache the generic arm64 UEFI/ACPI bare-metal Linux kernel under
# .cache/arm64-generic/:
#   - vmlinuz.efi (upstream Linux 6.18.x LTS, 4K pages, VA_BITS=48, no LPA2,
#                  EFI_STUB + EFI_ZBOOT, ACPI + multi-domain PCIe ECAM,
#                  KEXEC + KEXEC_FILE + CRASH_DUMP + PROC_VMCORE,
#                  Realtek RTL8127 r8169 + realtek PHY, Mellanox ConnectX-7
#                  mlx5_core, NVMe, LVM/dm, USB, UEFI GOP simpledrm)
#   - kver (kernel release string)
#   - kernel.config (exact .config used)
#   - modules/lib/modules/<kver>/... (stripped loadable modules)
#
# Reuses tools/builder/Dockerfile.rpi5 as the native linux/arm64 kernel
# compiler container. Target hardware includes NVIDIA DGX Spark GB10 and
# standard arm64 UEFI/ACPI bare-metal servers.
#
# Usage:
#   scripts/build-arm64-kernel.sh [--force] [--incremental]

FORCE=0
INCREMENTAL=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --force)
      FORCE=1
      shift
      ;;
    --incremental)
      INCREMENTAL=1
      FORCE=1
      shift
      ;;
    -h|--help)
      sed -n '4,20p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "ERROR: unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

LINUX_REF="${ARM64_LINUX_REF:-v6.18.68}"
LINUX_REPO="${ARM64_LINUX_REPO:-https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git}"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CACHE_DIR="${REPO_ROOT}/.cache/arm64-generic"
BUILDER_IMAGE="liferaft-rpi5-builder:aarch64"

if [ "${FORCE}" != "1" ] && \
   [ -f "${CACHE_DIR}/vmlinuz.efi" ] && \
   [ -f "${CACHE_DIR}/kver" ] && \
   [ -d "${CACHE_DIR}/modules/lib/modules/$(cat "${CACHE_DIR}/kver" 2>/dev/null || echo missing)" ]; then
  echo "==> Reusing cached generic arm64 bare-metal kernel in .cache/arm64-generic/ (kver=$(cat "${CACHE_DIR}/kver")). Pass --force to rebuild."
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

echo "==> Building generic arm64 UEFI/ACPI bare-metal Linux (${LINUX_REF}, 4K/VA_BITS=48, r8169 RTL8127 + mlx5_core) inside ${BUILDER_IMAGE}..."
docker run --rm \
  --platform linux/arm64 \
  -v "${REPO_ROOT}:/workspace" \
  -v "liferaft-arm64-kernel-src-cache:/src-cache" \
  -w /workspace \
  -e "LINUX_REF=${LINUX_REF}" \
  -e "LINUX_REPO=${LINUX_REPO}" \
  -e "INCREMENTAL=${INCREMENTAL}" \
  "${BUILDER_IMAGE}" \
  bash -euxo pipefail -c '
    JOBS="$(nproc)"
    OUT="/workspace/.cache/arm64-generic"
    mkdir -p "${OUT}/modules"

    if [ ! -d /src-cache/linux/.git ]; then
      git clone --depth 1 --branch "${LINUX_REF}" "${LINUX_REPO}" /src-cache/linux
    elif [ "${INCREMENTAL}" != "1" ]; then
      CURRENT_TAG="$(git -C /src-cache/linux describe --tags --exact-match 2>/dev/null || true)"
      if [ "${CURRENT_TAG}" != "${LINUX_REF}" ]; then
        git -C /src-cache/linux fetch --depth 1 origin "refs/tags/${LINUX_REF}:refs/tags/${LINUX_REF}"
        git -C /src-cache/linux checkout -f "${LINUX_REF}"
      fi
    fi

    cd /src-cache/linux

    # Preserve LINUX_EFI_SCREEN_INFO_TABLE_GUID across arm64 kexec_file_load.
    # Upstream drivers/firmware/efi/efi-init.c zeroes the EFI screen_info table
    # (which libstub allocates in EFI_ACPI_RECLAIM_MEMORY) during first boot,
    # causing earlycon=efifb and simpledrm in kexec payloads to see orig_video_isVGA=0.
    # liferaft never alters UEFI GOP display modes (nouveau/amdgpu/tegra disabled),
    # so keeping screen_info intact restores HDMI earlycon and simpledrm after kexec.
    python3 - <<PY
from pathlib import Path
import sys

p = Path("drivers/firmware/efi/efi-init.c")
src = p.read_text()
marker = "/* liferaft: preserve LINUX_EFI_SCREEN_INFO_TABLE_GUID across arm64 kexec_file_load */"
tab, nl = chr(9) * 2, chr(10)
old = f"{tab}screen_info = *si;{nl}{tab}memset(si, 0, sizeof(*si));{nl}{tab}early_memunmap(si, sizeof(*si));"
new = f"{tab}screen_info = *si;{nl}{tab}{marker}{nl}{tab}early_memunmap(si, sizeof(*si));"

if marker in src and "memset(si, 0, sizeof(*si));" not in src:
    print("==> efi-init.c screen_info preservation patch already applied")
elif old in src:
    p.write_text(src.replace(old, new, 1))
    print("==> Patched drivers/firmware/efi/efi-init.c to preserve EFI screen_info across arm64 kexec")
else:
    sys.exit("ERROR: expected init_screen_info() memset(si, 0, sizeof(*si)) pattern not found in drivers/firmware/efi/efi-init.c")
PY

    if [ "${INCREMENTAL}" = "1" ] && [ -f .config ]; then
      echo "==> --incremental rebuild (reusing existing .config)..."
      if grep -q "^CONFIG_LOCALVERSION_AUTO=y$" .config; then
        ./scripts/config --disable CONFIG_LOCALVERSION_AUTO
        make olddefconfig
      fi
    else
      make defconfig

      # 1) Non-negotiable ADR-0003 paging: 4K pages + 48-bit VA (no LPA2 / VA_BITS=52)
      ./scripts/config --set-str CONFIG_LOCALVERSION "-liferaft-arm64"
      ./scripts/config --disable CONFIG_LOCALVERSION_AUTO
      ./scripts/config --disable CONFIG_ARM64_16K_PAGES
      ./scripts/config --disable CONFIG_ARM64_64K_PAGES
      ./scripts/config --enable CONFIG_ARM64_4K_PAGES
      ./scripts/config --disable CONFIG_ARM64_VA_BITS_39
      ./scripts/config --disable CONFIG_ARM64_VA_BITS_52
      ./scripts/config --disable CONFIG_ARM64_LPA2
      ./scripts/config --enable CONFIG_ARM64_VA_BITS_48
      ./scripts/config --set-val CONFIG_ARM64_VA_BITS 48

      # 2) UEFI UKI / EFI_ZBOOT / ACPI / DMI-SMBIOS / Multi-domain PCIe / IOMMU
      ./scripts/config --enable CONFIG_EFI
      ./scripts/config --enable CONFIG_EFI_STUB
      ./scripts/config --enable CONFIG_EFI_GENERIC_STUB
      ./scripts/config --enable CONFIG_EFI_ZBOOT
      ./scripts/config --enable CONFIG_KERNEL_GZIP
      ./scripts/config --enable CONFIG_EFIVAR_FS
      ./scripts/config --enable CONFIG_EFI_VARS_PSTORE
      ./scripts/config --enable CONFIG_ACPI
      ./scripts/config --enable CONFIG_ACPI_SPCR_TABLE
      ./scripts/config --enable CONFIG_ACPI_IORT
      ./scripts/config --enable CONFIG_ACPI_PCI_SLOT
      ./scripts/config --enable CONFIG_DMI
      ./scripts/config --enable CONFIG_DMI_SYSFS
      ./scripts/config --enable CONFIG_PCI
      ./scripts/config --enable CONFIG_PCI_MSI
      ./scripts/config --enable CONFIG_PCI_ECAM
      ./scripts/config --enable CONFIG_PCI_HOST_GENERIC
      ./scripts/config --enable CONFIG_PCI_DOMAINS
      ./scripts/config --enable CONFIG_PCI_DOMAINS_GENERIC
      ./scripts/config --enable CONFIG_PCIEPORTBUS
      ./scripts/config --enable CONFIG_IOMMU_SUPPORT
      ./scripts/config --enable CONFIG_ARM_SMMU_V3

      # 3) kexec + kexec_file_load (ACPI arm64) + crashkernel /proc/vmcore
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

      # 4) Firmware loader (including compressed .fw.xz / .fw.zst)
      ./scripts/config --enable CONFIG_FW_LOADER
      ./scripts/config --enable CONFIG_FW_LOADER_COMPRESS
      ./scripts/config --enable CONFIG_FW_LOADER_COMPRESS_XZ
      ./scripts/config --enable CONFIG_FW_LOADER_COMPRESS_ZSTD

      # 5) Wired, fabric, USB-C, virtio & Wi-Fi networking (DGX Spark GB10 + generic arm64)
      ./scripts/config --enable CONFIG_NETDEVICES
      ./scripts/config --enable CONFIG_ETHERNET
      ./scripts/config --enable CONFIG_PHYLIB
      ./scripts/config --module CONFIG_REALTEK_PHY
      ./scripts/config --enable CONFIG_NET_VENDOR_REALTEK
      ./scripts/config --module CONFIG_R8169
      ./scripts/config --enable CONFIG_R8169_LEDS
      ./scripts/config --enable CONFIG_NET_VENDOR_MELLANOX
      ./scripts/config --module CONFIG_MLX5_CORE
      ./scripts/config --enable CONFIG_MLX5_CORE_EN
      ./scripts/config --enable CONFIG_MLX5_EN_ARFS
      ./scripts/config --enable CONFIG_MLX5_EN_RXNFC
      ./scripts/config --enable CONFIG_NET_VENDOR_INTEL
      ./scripts/config --module CONFIG_E1000
      ./scripts/config --module CONFIG_E1000E
      ./scripts/config --module CONFIG_IGB
      ./scripts/config --module CONFIG_IGC
      ./scripts/config --module CONFIG_IXGBE
      ./scripts/config --module CONFIG_I40E
      ./scripts/config --enable CONFIG_NET_VENDOR_BROADCOM
      ./scripts/config --module CONFIG_TIGON3
      ./scripts/config --module CONFIG_BNX2
      ./scripts/config --enable CONFIG_USB_NET_DRIVERS
      ./scripts/config --module CONFIG_USB_RTL8152
      ./scripts/config --module CONFIG_USB_NET_CDCETHER
      ./scripts/config --module CONFIG_USB_NET_CDC_NCM
      ./scripts/config --module CONFIG_USB_NET_AX88179_178A
      ./scripts/config --module CONFIG_USB_NET_AX8817X
      ./scripts/config --module CONFIG_USB_NET_AQC111
      ./scripts/config --module CONFIG_USB_NET_SMSC95XX
      ./scripts/config --module CONFIG_VIRTIO_PCI
      ./scripts/config --module CONFIG_VIRTIO_MMIO
      ./scripts/config --module CONFIG_VIRTIO_NET
      ./scripts/config --module CONFIG_VIRTIO_BLK
      ./scripts/config --module CONFIG_VIRTIO_SCSI
      ./scripts/config --module CONFIG_VIRTIO_RNG
      ./scripts/config --module CONFIG_NET_FAILOVER
      ./scripts/config --module CONFIG_FAILOVER

      # Optional Wi-Fi + mac80211 dynamic crypto transforms
      ./scripts/config --enable CONFIG_WIRELESS
      ./scripts/config --module CONFIG_RFKILL
      ./scripts/config --module CONFIG_CFG80211
      ./scripts/config --module CONFIG_MAC80211
      ./scripts/config --enable CONFIG_WLAN
      ./scripts/config --enable CONFIG_WLAN_VENDOR_INTEL
      ./scripts/config --module CONFIG_IWLWIFI
      ./scripts/config --module CONFIG_IWLMVM
      ./scripts/config --enable CONFIG_WLAN_VENDOR_MEDIATEK
      ./scripts/config --module CONFIG_MT7921E
      ./scripts/config --module CONFIG_MT7925E
      ./scripts/config --module CONFIG_CRYPTO_CCM
      ./scripts/config --module CONFIG_CRYPTO_CMAC
      ./scripts/config --module CONFIG_CRYPTO_GCM
      ./scripts/config --module CONFIG_CRYPTO_GHASH
      ./scripts/config --module CONFIG_CRYPTO_SEQIV
      ./scripts/config --module CONFIG_CRYPTO_MICHAEL_MIC
      ./scripts/config --module CONFIG_CRYPTO_AES_ARM64_CE_BLK
      ./scripts/config --module CONFIG_CRYPTO_AES_ARM64_CE_CCM
      ./scripts/config --module CONFIG_CRYPTO_GHASH_ARM64_CE
      ./scripts/config --module CONFIG_CRYPTO_SHA2_ARM64_CE
      ./scripts/config --module CONFIG_CRYPTO_USER_API_HASH
      ./scripts/config --module CONFIG_CRYPTO_USER_API_SKCIPHER
      ./scripts/config --module CONFIG_CRYPTO_USER_API_AEAD

      # 6) Storage / NVMe / USB / LVM2 / Filesystems
      ./scripts/config --module CONFIG_NVME_CORE
      ./scripts/config --module CONFIG_BLK_DEV_NVME
      ./scripts/config --module CONFIG_SATA_AHCI
      ./scripts/config --module CONFIG_BLK_DEV_SD
      ./scripts/config --module CONFIG_USB_XHCI_HCD
      ./scripts/config --module CONFIG_USB_XHCI_PCI
      ./scripts/config --module CONFIG_USB_XHCI_PLATFORM
      ./scripts/config --module CONFIG_USB_STORAGE
      ./scripts/config --module CONFIG_USB_UAS
      ./scripts/config --module CONFIG_USB_HID
      ./scripts/config --module CONFIG_HID_GENERIC
      ./scripts/config --module CONFIG_HID_MULTITOUCH
      ./scripts/config --module CONFIG_BLK_DEV_DM
      ./scripts/config --module CONFIG_DM_SNAPSHOT
      ./scripts/config --module CONFIG_EXT4_FS
      ./scripts/config --module CONFIG_XFS_FS
      ./scripts/config --module CONFIG_VFAT_FS
      ./scripts/config --module CONFIG_FAT_FS
      ./scripts/config --module CONFIG_NLS_CODEPAGE_437
      ./scripts/config --module CONFIG_NLS_ASCII
      ./scripts/config --module CONFIG_NLS_ISO8859_1
      ./scripts/config --module CONFIG_NLS_UTF8
      ./scripts/config --module CONFIG_CRYPTO_CRC32C

      # 7) Built-in early UEFI GOP framebuffer + ACPI/PL011/8250 serial consoles
      ./scripts/config --enable CONFIG_DRM
      ./scripts/config --enable CONFIG_DRM_SIMPLEDRM
      ./scripts/config --enable CONFIG_FB
      ./scripts/config --enable CONFIG_FB_EFI
      ./scripts/config --enable CONFIG_FRAMEBUFFER_CONSOLE
      ./scripts/config --enable CONFIG_SERIAL_AMBA_PL011
      ./scripts/config --enable CONFIG_SERIAL_AMBA_PL011_CONSOLE
      ./scripts/config --enable CONFIG_SERIAL_8250
      ./scripts/config --enable CONFIG_SERIAL_8250_CONSOLE
      ./scripts/config --enable CONFIG_SERIAL_EARLYCON

      # 8) Fast lean build: skip multi-GB DWARF/BTF debug info and unneeded GPU drivers
      ./scripts/config --disable CONFIG_DEBUG_INFO
      ./scripts/config --disable CONFIG_DEBUG_INFO_DWARF_TOOLCHAIN_DEFAULT
      ./scripts/config --disable CONFIG_DEBUG_INFO_BTF
      ./scripts/config --enable CONFIG_DEBUG_INFO_NONE
      ./scripts/config --disable CONFIG_DRM_NOUVEAU
      ./scripts/config --disable CONFIG_DRM_AMDGPU
      ./scripts/config --disable CONFIG_DRM_TEGRA
      ./scripts/config --disable CONFIG_SOUND

      make olddefconfig
    fi

    # Verify non-negotiable options survived olddefconfig
    for opt in \
      "CONFIG_ARM64_4K_PAGES=y" \
      "CONFIG_ARM64_VA_BITS=48" \
      "CONFIG_ARM64_VA_BITS_48=y" \
      "CONFIG_EFI_STUB=y" \
      "CONFIG_EFI_ZBOOT=y" \
      "CONFIG_ACPI=y" \
      "CONFIG_DMI=y" \
      "CONFIG_KEXEC=y" \
      "CONFIG_KEXEC_FILE=y" \
      "CONFIG_CRASH_DUMP=y" \
      "CONFIG_PROC_VMCORE=y" \
      "CONFIG_REALTEK_PHY=m" \
      "CONFIG_R8169=m" \
      "CONFIG_MLX5_CORE=m" \
      "CONFIG_MLX5_CORE_EN=y" \
      "CONFIG_USB_XHCI_PLATFORM=m" \
      "CONFIG_DRM_SIMPLEDRM=y" \
      "CONFIG_SERIAL_AMBA_PL011_CONSOLE=y"; do
      if ! grep -q "^${opt}$" .config; then
        echo "ERROR: required kernel config option missing after olddefconfig: ${opt}" >&2
        grep -E "^#? ?${opt%%=*}" .config || true
        exit 1
      fi
    done

    if grep -q "^CONFIG_ARM64_LPA2=y$" .config || grep -q "^CONFIG_ARM64_VA_BITS_52=y$" .config; then
      echo "ERROR: CONFIG_ARM64_LPA2 / VA_BITS_52 must be disabled (ADR-0003)" >&2
      exit 1
    fi

    echo "==> Compiling upstream Linux (${LINUX_REF}) with ${JOBS} jobs..."
    make LOCALVERSION="" -j"${JOBS}" vmlinuz.efi modules
    KVER="$(make LOCALVERSION="" -s kernelrelease)"
    echo "==> Built generic arm64 Linux (${KVER})"

    cp -f arch/arm64/boot/vmlinuz.efi "${OUT}/vmlinuz.efi"
    cp -f .config "${OUT}/kernel.config"
    printf "%s\n" "${KVER}" > "${OUT}/kver"

    rm -rf "${OUT}/modules/lib"
    make LOCALVERSION="" INSTALL_MOD_PATH="${OUT}/modules" INSTALL_MOD_STRIP=1 modules_install

    # Verify DGX Spark GB10 NIC drivers & PCI IDs are present in the built modules
    echo "==> Verifying r8169 (RTL8127 10ec:8127 + rtl8127a-1.fw), realtek PHY, and mlx5_core..."
    R8169_INFO="$(modinfo -b "${OUT}/modules" -k "${KVER}" r8169)"
    printf "%s\n" "${R8169_INFO}" | grep -qi "v000010ECd00008127" || {
      echo "ERROR: r8169 module missing PCI alias 10ec:8127 (RTL8127)!" >&2
      exit 1
    }
    printf "%s\n" "${R8169_INFO}" | grep -Fq "rtl_nic/rtl8127a-1.fw" || {
      echo "ERROR: r8169 module missing firmware reference rtl_nic/rtl8127a-1.fw!" >&2
      exit 1
    }
    modinfo -b "${OUT}/modules" -k "${KVER}" realtek >/dev/null
    modinfo -b "${OUT}/modules" -k "${KVER}" mlx5_core >/dev/null
    modinfo -b "${OUT}/modules" -k "${KVER}" xhci_plat_hcd | grep -Fq "PNP0D15" || {
      echo "ERROR: xhci_plat_hcd module missing ACPI PNP0D15 alias!" >&2
      exit 1
    }
    echo "  [OK] r8169 advertises PCI 10ec:8127 + rtl_nic/rtl8127a-1.fw"
    echo "  [OK] realtek MDIO PHY, mlx5_core (ConnectX-7), and xhci_plat_hcd (ACPI PNP0D15) verified"

    ls -lh "${OUT}/vmlinuz.efi"
  '

echo "==> Generic arm64 bare-metal kernel ready in ${CACHE_DIR} (kver=$(cat "${CACHE_DIR}/kver"))"
