#!/usr/bin/env bash
set -euo pipefail

# Build a dd-able, EFI-only, GRUB-less USB bootstrap image for bare-metal
# x86_64 or aarch64 UEFI hardware:
#   - GPT disk (~520 MiB by default; fits on any >= 1 GiB USB stick)
#   - Partition 1: 512 MiB FAT32 ESP (EF00, PARTLABEL=SOFTBMC-USB, 4 KiB clusters)
#   - Contains systemd-boot, bare-metal soft-bmc UKI, /soft-bmc/config.env, and
#     optional /soft-bmc/authorized_keys (enables key-only Dropbear SSH in dev).
#
# Usage:
#   scripts/build-usb-image.sh [x86_64|aarch64]
#
# Optional environment variables:
#   SOFT_BMC_PROFILE              dev (default) or prod
#   SOFT_BMC_USB_SIZE_MIB         Total image size in MiB (default: 520)
#   SOFT_BMC_ESP_SIZE_MIB         FAT32 ESP size in MiB (default: 512)
#   SOFT_BMC_IPXE_URL             Default iPXE URL written into /soft-bmc/config.env
#   SOFT_BMC_WAIT                 1 (default, stay in BMC mode) or 0 (auto-boot iPXE)
#   SOFT_BMC_STATIC_IP            Optional static IPv4 CIDR (e.g. 192.0.2.50/24)
#   SOFT_BMC_GATEWAY              Optional IPv4 default gateway
#   SOFT_BMC_DNS                  Optional IPv4 DNS server
#   SOFT_BMC_SSH_AUTHORIZED_KEYS  Optional path to SSH public key(s) file

ARCH="${1:-x86_64}"
PROFILE="${SOFT_BMC_PROFILE:-dev}"
USB_SIZE_MIB="${SOFT_BMC_USB_SIZE_MIB:-520}"
ESP_SIZE_MIB="${SOFT_BMC_ESP_SIZE_MIB:-512}"
IPXE_URL="${SOFT_BMC_IPXE_URL:-}"
WAIT_MODE="${SOFT_BMC_WAIT:-1}"
STATIC_IP="${SOFT_BMC_STATIC_IP:-}"
GATEWAY="${SOFT_BMC_GATEWAY:-}"
DNS="${SOFT_BMC_DNS:-}"
SSH_KEYS_FILE="${SOFT_BMC_SSH_AUTHORIZED_KEYS:-}"

case "${ARCH}" in
  aarch64)
    DOCKER_PLATFORM="linux/arm64"
    BOOT_EFI_NAME="BOOTAA64.EFI"
    ;;
  x86_64)
    DOCKER_PLATFORM="linux/amd64"
    BOOT_EFI_NAME="BOOTX64.EFI"
    ;;
  *)
    echo "Unsupported ARCH: ${ARCH} (expected x86_64 or aarch64)" >&2
    exit 1
    ;;
esac

if [ "${USB_SIZE_MIB}" -lt $((ESP_SIZE_MIB + 4)) ]; then
  echo "SOFT_BMC_USB_SIZE_MIB (${USB_SIZE_MIB}) must be at least SOFT_BMC_ESP_SIZE_MIB + 4 ($((ESP_SIZE_MIB + 4)))" >&2
  exit 1
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILDER_IMAGE="soft-bmc-builder:${ARCH}"
OUT_DIR="build/${ARCH}"
UKI_PATH="${REPO_ROOT}/${OUT_DIR}/soft-bmc-baremetal-${PROFILE}.efi"

if [ ! -f "${UKI_PATH}" ]; then
  echo "==> Bare-metal UKI not found; building it first..."
  SOFT_BMC_TARGET=baremetal SOFT_BMC_PROFILE="${PROFILE}" SOFT_BMC_WAIT="${WAIT_MODE}" SOFT_BMC_IPXE_URL="${IPXE_URL}" \
    "${REPO_ROOT}/scripts/build-uki.sh" "${ARCH}"
fi

STAGE_DIR="$(mktemp -d "${REPO_ROOT}/${OUT_DIR}/.usb-stage.XXXXXX")"
cleanup() {
  rm -rf "${STAGE_DIR}"
}
trap cleanup EXIT

cat > "${STAGE_DIR}/config.env" <<CFG
# soft-bmc USB bootstrap runtime configuration
#
# Edit this file directly on the FAT32 SOFTBMCUSB partition from macOS or Linux
# to change provisioning settings without rebuilding the UKI.
#
# Set SOFTBMC_WAIT=0 together with SOFTBMC_IPXE_URL to auto-chain iPXE -> kexec
# immediately on boot. Leave SOFTBMC_WAIT=1 to stay in BMC control mode (API +
# SSH) until triggered via POST /v1/boot/kexec.
SOFTBMC_WAIT=${WAIT_MODE}
CFG

if [ -n "${IPXE_URL}" ]; then
  printf 'SOFTBMC_IPXE_URL="%s"\n' "${IPXE_URL}" >> "${STAGE_DIR}/config.env"
else
  printf '# SOFTBMC_IPXE_URL="http://<smee-host>:8080/auto.ipxe"\n' >> "${STAGE_DIR}/config.env"
fi

if [ -n "${STATIC_IP}" ]; then
  printf 'SOFTBMC_STATIC_IP="%s"\n' "${STATIC_IP}" >> "${STAGE_DIR}/config.env"
else
  printf '# SOFTBMC_STATIC_IP="192.0.2.50/24"\n' >> "${STAGE_DIR}/config.env"
fi

if [ -n "${GATEWAY}" ]; then
  printf 'SOFTBMC_GATEWAY="%s"\n' "${GATEWAY}" >> "${STAGE_DIR}/config.env"
else
  printf '# SOFTBMC_GATEWAY="192.0.2.1"\n' >> "${STAGE_DIR}/config.env"
fi

if [ -n "${DNS}" ]; then
  printf 'SOFTBMC_DNS="%s"\n' "${DNS}" >> "${STAGE_DIR}/config.env"
else
  printf '# SOFTBMC_DNS="192.0.2.1"\n' >> "${STAGE_DIR}/config.env"
fi

HAS_KEYS=0
if [ -n "${SSH_KEYS_FILE}" ]; then
  if [ ! -f "${SSH_KEYS_FILE}" ]; then
    echo "SOFT_BMC_SSH_AUTHORIZED_KEYS file not found: ${SSH_KEYS_FILE}" >&2
    exit 1
  fi
  cp -f "${SSH_KEYS_FILE}" "${STAGE_DIR}/authorized_keys"
  HAS_KEYS=1
fi

STAGE_REL="${STAGE_DIR#"${REPO_ROOT}/"}"
USB_IMG_REL="${OUT_DIR}/soft-bmc-usb-${PROFILE}.img"

echo "==> Building dd-able bare-metal USB bootstrap image (${USB_IMG_REL})..."
docker run --rm \
  --platform "${DOCKER_PLATFORM}" \
  -v "${REPO_ROOT}:/workspace" \
  -w /workspace \
  -e "OUT_DIR=${OUT_DIR}" \
  -e "PROFILE=${PROFILE}" \
  -e "BOOT_EFI_NAME=${BOOT_EFI_NAME}" \
  -e "USB_SIZE_MIB=${USB_SIZE_MIB}" \
  -e "ESP_SIZE_MIB=${ESP_SIZE_MIB}" \
  -e "STAGE_REL=${STAGE_REL}" \
  -e "HAS_KEYS=${HAS_KEYS}" \
  -e "USB_IMG_REL=${USB_IMG_REL}" \
  "${BUILDER_IMAGE}" \
  bash -euxo pipefail -c '
    USB_IMG="${USB_IMG_REL}"
    ESP_IMG="${STAGE_REL}/esp.fat"

    rm -f "${USB_IMG}" "${ESP_IMG}"
    truncate -s "${ESP_SIZE_MIB}M" "${ESP_IMG}"
    # 4 KiB clusters (-s 8 = 8 * 512 B) on a 512 MiB FAT32 ESP avoids UEFI
    # firmware rejections seen on consumer machines with small 512 B clusters.
    mkfs.vfat -F 32 -s 8 -n "SOFTBMCUSB" "${ESP_IMG}"

    mmd -i "${ESP_IMG}" ::/EFI ::/EFI/BOOT ::/EFI/systemd ::/EFI/Linux ::/loader ::/soft-bmc
    mcopy -i "${ESP_IMG}" "${OUT_DIR}/systemd-boot.efi" "::/EFI/BOOT/${BOOT_EFI_NAME}"
    mcopy -i "${ESP_IMG}" "${OUT_DIR}/systemd-boot.efi" "::/EFI/systemd/systemd-boot.efi"
    mcopy -i "${ESP_IMG}" "${OUT_DIR}/soft-bmc-baremetal-${PROFILE}.efi" "::/EFI/Linux/soft-bmc-baremetal-${PROFILE}.efi"
    mcopy -i "${ESP_IMG}" "${STAGE_REL}/config.env" ::/soft-bmc/config.env
    if [ "${HAS_KEYS}" = "1" ]; then
      mcopy -i "${ESP_IMG}" "${STAGE_REL}/authorized_keys" ::/soft-bmc/authorized_keys
    fi

    LOADER_CONF="${STAGE_REL}/loader.conf"
    cat > "${LOADER_CONF}" <<'"'"'LOADER'"'"'
default soft-bmc-*.efi
timeout 0
console-mode keep
LOADER
    mcopy -i "${ESP_IMG}" "${LOADER_CONF}" ::/loader/loader.conf

    truncate -s "${USB_SIZE_MIB}M" "${USB_IMG}"
    sgdisk --clear \
      --new="1:2048:+${ESP_SIZE_MIB}M" \
      --typecode=1:EF00 \
      --change-name=1:"SOFTBMC-USB" \
      "${USB_IMG}"

    dd if="${ESP_IMG}" of="${USB_IMG}" bs=1M seek=1 conv=notrunc status=none
    rm -f "${ESP_IMG}"

    sgdisk -p "${USB_IMG}"
    mdir -i "${USB_IMG}@@1M" ::/ ::/EFI/BOOT ::/EFI/Linux ::/soft-bmc
    ls -lh "${USB_IMG}"
  '

echo "==> USB bootstrap image ready: ${USB_IMG_REL}"
