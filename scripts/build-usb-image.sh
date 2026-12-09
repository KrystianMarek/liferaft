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
#   SOFT_BMC_WIFI_FILE            Optional path to gitignored Wi-Fi credentials file
#                                 (NETWORK=... / NETWORK_KEY=... or SOFTBMC_WIFI_*)
#   SOFT_BMC_WPA_SUPPLICANT_CONF  Optional path to raw wpa_supplicant.conf
#   SOFT_BMC_PKI_DIR              Optional dir containing ca.crt (or ca.pem), node.crt,
#                                 node.key to stage onto /soft-bmc/pki/ on the USB ESP
#                                 (required for SOFT_BMC_PROFILE=prod unless
#                                 SOFT_BMC_EMBED_PKI=1 or SOFT_BMC_ALLOW_NO_PKI_IMAGE=1)
#   SOFT_BMC_EMBED_PKI            1 to also embed SOFT_BMC_PKI_DIR into the UKI initramfs
#   SOFT_BMC_ALLOW_NO_PKI_IMAGE   1 to explicitly allow building a prod USB without PKI
#   SOFT_BMC_ALLOW_INSECURE_DEV_API 1 (dev only) write SOFTBMC_ALLOW_INSECURE_DEV_API=1 to config.env
#   SOFT_BMC_USB_INSTALL_GUARD    1 (default) require Enter on console before wiping internal drive;
#                                 0 unattended auto-flash after countdown
#   SOFT_BMC_USB_INSTALL_COUNTDOWN_SECS  Countdown seconds for unattended auto-flash (default: 5)
#   SOFT_BMC_USB_INSTALL_DISK     Optional explicit internal disk (e.g. /dev/nvme0n1) for multi-disk hosts
#   SOFT_BMC_USB_INSTALL_ESP_MIB  Optional target Partition 1 ESP size in MiB (default: 512)
#   SOFT_BMC_REBUILD_UKI          1 to force rebuilding the bare-metal UKI before packaging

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
WIFI_FILE="${SOFT_BMC_WIFI_FILE:-}"
WPA_CONF_FILE="${SOFT_BMC_WPA_SUPPLICANT_CONF:-}"
PKI_DIR="${SOFT_BMC_PKI_DIR:-}"
EMBED_PKI="${SOFT_BMC_EMBED_PKI:-0}"
ALLOW_NO_PKI="${SOFT_BMC_ALLOW_NO_PKI_IMAGE:-0}"
ALLOW_INSECURE_DEV_API="${SOFT_BMC_ALLOW_INSECURE_DEV_API:-0}"
USB_INSTALL_GUARD="${SOFT_BMC_USB_INSTALL_GUARD:-1}"
USB_INSTALL_COUNTDOWN_SECS="${SOFT_BMC_USB_INSTALL_COUNTDOWN_SECS:-5}"
USB_INSTALL_DISK="${SOFT_BMC_USB_INSTALL_DISK:-}"
USB_INSTALL_ESP_MIB="${SOFT_BMC_USB_INSTALL_ESP_MIB:-}"
REBUILD_UKI="${SOFT_BMC_REBUILD_UKI:-0}"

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

if [ "${PROFILE}" = "prod" ] && [ -z "${PKI_DIR}" ] && [ "${EMBED_PKI}" != "1" ] && [ "${ALLOW_NO_PKI}" != "1" ]; then
  echo "ERROR: SOFT_BMC_PROFILE=prod USB images require SOFT_BMC_PKI_DIR (with ca.crt/ca.pem, node.crt, node.key)." >&2
  echo "       Set SOFT_BMC_PKI_DIR=/path/to/pki (or SOFT_BMC_EMBED_PKI=1, or SOFT_BMC_ALLOW_NO_PKI_IMAGE=1 for intentional fail-closed testing)." >&2
  exit 1
fi

if [ ! -f "${UKI_PATH}" ] || [ "${REBUILD_UKI}" = "1" ]; then
  echo "==> Building bare-metal UKI (${PROFILE}, embed_pki=${EMBED_PKI})..."
  UKI_PKI_ARG=""
  if [ "${EMBED_PKI}" = "1" ] && [ -n "${PKI_DIR}" ]; then
    UKI_PKI_ARG="${PKI_DIR}"
  fi
  SOFT_BMC_TARGET=baremetal SOFT_BMC_PROFILE="${PROFILE}" SOFT_BMC_WAIT="${WAIT_MODE}" SOFT_BMC_IPXE_URL="${IPXE_URL}" SOFT_BMC_PKI_DIR="${UKI_PKI_ARG}" \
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

if [ "${ALLOW_INSECURE_DEV_API}" = "1" ]; then
  if [ "${PROFILE}" != "dev" ]; then
    echo "ERROR: SOFT_BMC_ALLOW_INSECURE_DEV_API=1 is only permitted for SOFT_BMC_PROFILE=dev" >&2
    exit 1
  fi
  printf 'SOFTBMC_ALLOW_INSECURE_DEV_API=1\n' >> "${STAGE_DIR}/config.env"
fi

case "${USB_INSTALL_GUARD}" in
  0|false|FALSE)
    printf 'SOFTBMC_USB_INSTALL_GUARD=0\n' >> "${STAGE_DIR}/config.env"
    printf 'SOFTBMC_USB_INSTALL_COUNTDOWN_SECS=%s\n' "${USB_INSTALL_COUNTDOWN_SECS}" >> "${STAGE_DIR}/config.env"
    ;;
  1|true|TRUE)
    printf 'SOFTBMC_USB_INSTALL_GUARD=1\n' >> "${STAGE_DIR}/config.env"
    ;;
  *)
    echo "ERROR: SOFT_BMC_USB_INSTALL_GUARD must be 1 or 0 (got '${USB_INSTALL_GUARD}')" >&2
    exit 1
    ;;
esac

if [ -n "${USB_INSTALL_DISK}" ]; then
  printf 'SOFTBMC_INSTALL_DISK="%s"\n' "${USB_INSTALL_DISK}" >> "${STAGE_DIR}/config.env"
fi
if [ -n "${USB_INSTALL_ESP_MIB}" ]; then
  printf 'SOFTBMC_INSTALL_ESP_MIB=%s\n' "${USB_INSTALL_ESP_MIB}" >> "${STAGE_DIR}/config.env"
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

HAS_WIFI=0
if [ -n "${WIFI_FILE}" ]; then
  if [ ! -r "${WIFI_FILE}" ]; then
    echo "SOFT_BMC_WIFI_FILE is not readable: ${WIFI_FILE}" >&2
    exit 1
  fi
  cp -f "${WIFI_FILE}" "${STAGE_DIR}/wifi.env"
  chmod 0600 "${STAGE_DIR}/wifi.env"
  HAS_WIFI=1
fi

HAS_WPA_CONF=0
if [ -n "${WPA_CONF_FILE}" ]; then
  if [ ! -r "${WPA_CONF_FILE}" ]; then
    echo "SOFT_BMC_WPA_SUPPLICANT_CONF is not readable: ${WPA_CONF_FILE}" >&2
    exit 1
  fi
  cp -f "${WPA_CONF_FILE}" "${STAGE_DIR}/wpa_supplicant.conf"
  chmod 0600 "${STAGE_DIR}/wpa_supplicant.conf"
  HAS_WPA_CONF=1
fi

HAS_PKI=0
if [ -n "${PKI_DIR}" ]; then
  CA_SRC=""
  if [ -r "${PKI_DIR}/ca.crt" ]; then
    CA_SRC="${PKI_DIR}/ca.crt"
  elif [ -r "${PKI_DIR}/ca.pem" ]; then
    CA_SRC="${PKI_DIR}/ca.pem"
  fi
  if [ -z "${CA_SRC}" ] || [ ! -r "${PKI_DIR}/node.crt" ] || [ ! -r "${PKI_DIR}/node.key" ]; then
    echo "ERROR: SOFT_BMC_PKI_DIR (${PKI_DIR}) must contain readable ca.crt (or ca.pem), node.crt, and node.key" >&2
    exit 1
  fi
  mkdir -p "${STAGE_DIR}/pki"
  cp -f "${CA_SRC}" "${STAGE_DIR}/pki/ca.crt"
  cp -f "${PKI_DIR}/node.crt" "${STAGE_DIR}/pki/node.crt"
  cp -f "${PKI_DIR}/node.key" "${STAGE_DIR}/pki/node.key"
  chmod 0644 "${STAGE_DIR}/pki/ca.crt" "${STAGE_DIR}/pki/node.crt"
  chmod 0600 "${STAGE_DIR}/pki/node.key"
  HAS_PKI=1
fi

STAGE_REL="${STAGE_DIR#"${REPO_ROOT}/"}"
USB_IMG_REL="${OUT_DIR}/soft-bmc-usb-${PROFILE}.img"

echo "==> Building dd-able bare-metal USB installer image (${USB_IMG_REL}, guard=${USB_INSTALL_GUARD}, pki=${HAS_PKI}, keys=${HAS_KEYS}, wifi=${HAS_WIFI}, wpa_conf=${HAS_WPA_CONF})..."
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
  -e "HAS_PKI=${HAS_PKI}" \
  -e "HAS_KEYS=${HAS_KEYS}" \
  -e "HAS_WIFI=${HAS_WIFI}" \
  -e "HAS_WPA_CONF=${HAS_WPA_CONF}" \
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
    if [ "${HAS_WIFI}" = "1" ]; then
      mcopy -i "${ESP_IMG}" "${STAGE_REL}/wifi.env" ::/soft-bmc/wifi.env
    fi
    if [ "${HAS_WPA_CONF}" = "1" ]; then
      mcopy -i "${ESP_IMG}" "${STAGE_REL}/wpa_supplicant.conf" ::/soft-bmc/wpa_supplicant.conf
    fi
    if [ "${HAS_PKI}" = "1" ]; then
      mmd -i "${ESP_IMG}" ::/soft-bmc/pki
      mcopy -i "${ESP_IMG}" "${STAGE_REL}/pki/ca.crt" ::/soft-bmc/pki/ca.crt
      mcopy -i "${ESP_IMG}" "${STAGE_REL}/pki/node.crt" ::/soft-bmc/pki/node.crt
      mcopy -i "${ESP_IMG}" "${STAGE_REL}/pki/node.key" ::/soft-bmc/pki/node.key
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
