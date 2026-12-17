#!/usr/bin/env bash
set -euo pipefail

# Build a dd-able, EFI-only, GRUB-less USB bootstrap image for bare-metal
# x86_64 or aarch64 UEFI hardware:
#   - GPT disk (~520 MiB by default; fits on any >= 1 GiB USB stick)
#   - Partition 1: 512 MiB FAT32 ESP (EF00, PARTLABEL=LIFERAFT-USB, 4 KiB clusters)
#   - Contains systemd-boot, bare-metal liferaft UKI, /liferaft/config.env, and
#     optional /liferaft/authorized_keys (enables key-only Dropbear SSH in dev).
#
# Usage:
#   scripts/build-usb-image.sh [x86_64|aarch64]
#
# Optional environment variables:
#   LIFERAFT_PROFILE              dev (default) or prod
#   LIFERAFT_USB_SIZE_MIB         Total image size in MiB (default: 520)
#   LIFERAFT_ESP_SIZE_MIB         FAT32 ESP size in MiB (default: 512)
#   LIFERAFT_IPXE_URL             Default iPXE URL written into /liferaft/config.env
#   LIFERAFT_WAIT                 1 (default, stay in BMC mode) or 0 (auto-boot iPXE)
#   LIFERAFT_STATIC_IP            Optional static IPv4 CIDR (e.g. 192.0.2.50/24)
#   LIFERAFT_GATEWAY              Optional IPv4 default gateway
#   LIFERAFT_DNS                  Optional IPv4 DNS server
#   LIFERAFT_NET_MAC              Optional wired NIC MAC address pin (fail-closed)
#   LIFERAFT_MAX_BOOT_ARTIFACT_BYTES Optional per-node boot artifact cap (16MiB..2GiB, default 512MiB)
#   LIFERAFT_SSH_AUTHORIZED_KEYS  Optional path to SSH public key(s) file
#   LIFERAFT_WIFI_FILE            Optional path to gitignored Wi-Fi credentials file
#                                 (NETWORK=... / NETWORK_KEY=... or LIFERAFT_WIFI_*)
#   LIFERAFT_WPA_SUPPLICANT_CONF  Optional path to raw wpa_supplicant.conf
#   LIFERAFT_PKI_DIR              Optional dir containing ca.crt (or ca.pem), node.crt,
#                                 node.key to stage onto /liferaft/pki/ on the USB ESP
#                                 (required for LIFERAFT_PROFILE=prod unless
#                                 LIFERAFT_EMBED_PKI=1 or LIFERAFT_ALLOW_NO_PKI_IMAGE=1)
#   LIFERAFT_EMBED_PKI            1 to also embed LIFERAFT_PKI_DIR into the UKI initramfs
#   LIFERAFT_ALLOW_NO_PKI_IMAGE   1 to explicitly allow building a prod USB without PKI
#   LIFERAFT_ALLOW_INSECURE_DEV_API 1 (dev only) write LIFERAFT_ALLOW_INSECURE_DEV_API=1 to config.env
#   LIFERAFT_USB_MODE             install (default) or discover (read-only hardware discovery; never wipes)
#   LIFERAFT_USB_PREFLIGHT_NET    1 (default) require active link + IPv4 before destructive install;
#                                 0 skip network pre-flight gate (explicit air-gapped override)
#   LIFERAFT_PREFLIGHT_PROBE_URL  Optional HTTP(S) URL probed during pre-flight (e.g. Smee endpoint)
#   LIFERAFT_USB_INSTALL_GUARD    1 (default) require Enter on console before wiping internal drive;
#                                 0 unattended auto-flash after countdown
#   LIFERAFT_USB_INSTALL_COUNTDOWN_SECS  Countdown seconds for unattended auto-flash (default: 5)
#   LIFERAFT_USB_INSTALL_DISK     Optional explicit internal disk (e.g. /dev/nvme0n1) for multi-disk hosts
#   LIFERAFT_USB_INSTALL_ESP_MIB  Optional target Partition 1 ESP size in MiB (default: 512)
#   LIFERAFT_REBUILD_UKI          1 to force rebuilding the bare-metal UKI before packaging

ARCH="${1:-x86_64}"
PROFILE="${LIFERAFT_PROFILE:-dev}"
USB_SIZE_MIB="${LIFERAFT_USB_SIZE_MIB:-520}"
ESP_SIZE_MIB="${LIFERAFT_ESP_SIZE_MIB:-512}"
IPXE_URL="${LIFERAFT_IPXE_URL:-}"
WAIT_MODE="${LIFERAFT_WAIT:-1}"
STATIC_IP="${LIFERAFT_STATIC_IP:-}"
GATEWAY="${LIFERAFT_GATEWAY:-}"
DNS="${LIFERAFT_DNS:-}"
NET_MAC="${LIFERAFT_NET_MAC:-}"
MAX_BOOT_ARTIFACT_BYTES="${LIFERAFT_MAX_BOOT_ARTIFACT_BYTES:-}"
SSH_KEYS_FILE="${LIFERAFT_SSH_AUTHORIZED_KEYS:-}"
WIFI_FILE="${LIFERAFT_WIFI_FILE:-}"
WPA_CONF_FILE="${LIFERAFT_WPA_SUPPLICANT_CONF:-}"
PKI_DIR="${LIFERAFT_PKI_DIR:-}"
EMBED_PKI="${LIFERAFT_EMBED_PKI:-0}"
ALLOW_NO_PKI="${LIFERAFT_ALLOW_NO_PKI_IMAGE:-0}"
ALLOW_INSECURE_DEV_API="${LIFERAFT_ALLOW_INSECURE_DEV_API:-0}"
USB_MODE="${LIFERAFT_USB_MODE:-install}"
USB_PREFLIGHT_NET="${LIFERAFT_USB_PREFLIGHT_NET:-1}"
PREFLIGHT_PROBE_URL="${LIFERAFT_PREFLIGHT_PROBE_URL:-}"
USB_INSTALL_GUARD="${LIFERAFT_USB_INSTALL_GUARD:-1}"
USB_INSTALL_COUNTDOWN_SECS="${LIFERAFT_USB_INSTALL_COUNTDOWN_SECS:-5}"
USB_INSTALL_DISK="${LIFERAFT_USB_INSTALL_DISK:-}"
USB_INSTALL_ESP_MIB="${LIFERAFT_USB_INSTALL_ESP_MIB:-}"
REBUILD_UKI="${LIFERAFT_REBUILD_UKI:-0}"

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
  echo "LIFERAFT_USB_SIZE_MIB (${USB_SIZE_MIB}) must be at least LIFERAFT_ESP_SIZE_MIB + 4 ($((ESP_SIZE_MIB + 4)))" >&2
  exit 1
fi

if [ -n "${NET_MAC}" ]; then
  if [[ "${NET_MAC}" =~ ^([0-9A-Fa-f]{2}:){5}[0-9A-Fa-f]{2}$ ]]; then
    NET_MAC="$(printf '%s' "${NET_MAC}" | tr '[:upper:]' '[:lower:]')"
  elif [[ "${NET_MAC}" =~ ^([0-9A-Fa-f]{2}-){5}[0-9A-Fa-f]{2}$ ]]; then
    NET_MAC="$(printf '%s' "${NET_MAC}" | tr '[:upper:]' '[:lower:]' | tr '-' ':')"
  else
    echo "ERROR: invalid LIFERAFT_NET_MAC '${NET_MAC}' (expected 6 hex octets separated by ':' or '-')" >&2
    exit 1
  fi
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILDER_IMAGE="liferaft-builder:${ARCH}"
OUT_DIR="build/${ARCH}"
UKI_PATH="${REPO_ROOT}/${OUT_DIR}/liferaft-baremetal-${PROFILE}.efi"

if [ "${PROFILE}" = "prod" ] && [ -z "${PKI_DIR}" ] && [ "${EMBED_PKI}" != "1" ] && [ "${ALLOW_NO_PKI}" != "1" ]; then
  echo "ERROR: LIFERAFT_PROFILE=prod USB images require LIFERAFT_PKI_DIR (with ca.crt/ca.pem, node.crt, node.key)." >&2
  echo "       Set LIFERAFT_PKI_DIR=/path/to/pki (or LIFERAFT_EMBED_PKI=1, or LIFERAFT_ALLOW_NO_PKI_IMAGE=1 for intentional fail-closed testing)." >&2
  exit 1
fi

if [ ! -f "${UKI_PATH}" ] || [ "${REBUILD_UKI}" = "1" ]; then
  echo "==> Building bare-metal UKI (${PROFILE}, embed_pki=${EMBED_PKI})..."
  UKI_PKI_ARG=""
  if [ "${EMBED_PKI}" = "1" ] && [ -n "${PKI_DIR}" ]; then
    UKI_PKI_ARG="${PKI_DIR}"
  fi
  LIFERAFT_TARGET=baremetal LIFERAFT_PROFILE="${PROFILE}" LIFERAFT_WAIT="${WAIT_MODE}" LIFERAFT_IPXE_URL="${IPXE_URL}" LIFERAFT_PKI_DIR="${UKI_PKI_ARG}" \
    "${REPO_ROOT}/scripts/build-uki.sh" "${ARCH}"
fi

STAGE_DIR="$(mktemp -d "${REPO_ROOT}/${OUT_DIR}/.usb-stage.XXXXXX")"
cleanup() {
  rm -rf "${STAGE_DIR}"
}
trap cleanup EXIT

cat > "${STAGE_DIR}/config.env" <<CFG
# liferaft USB bootstrap runtime configuration
#
# Edit this file directly on the FAT32 LIFERAFTUSB partition from macOS or Linux
# to change provisioning settings without rebuilding the UKI.
#
# Set LIFERAFT_WAIT=0 together with LIFERAFT_IPXE_URL to auto-chain iPXE -> kexec
# immediately on boot. Leave LIFERAFT_WAIT=1 to stay in BMC control mode (API +
# SSH) until triggered via POST /v1/boot/kexec.
LIFERAFT_WAIT=${WAIT_MODE}
CFG

if [ -n "${IPXE_URL}" ]; then
  printf 'LIFERAFT_IPXE_URL="%s"\n' "${IPXE_URL}" >> "${STAGE_DIR}/config.env"
else
  printf '# LIFERAFT_IPXE_URL="http://<smee-host>:8080/auto.ipxe"\n' >> "${STAGE_DIR}/config.env"
fi

if [ -n "${STATIC_IP}" ]; then
  printf 'LIFERAFT_STATIC_IP="%s"\n' "${STATIC_IP}" >> "${STAGE_DIR}/config.env"
else
  printf '# LIFERAFT_STATIC_IP="192.0.2.50/24"\n' >> "${STAGE_DIR}/config.env"
fi

if [ -n "${GATEWAY}" ]; then
  printf 'LIFERAFT_GATEWAY="%s"\n' "${GATEWAY}" >> "${STAGE_DIR}/config.env"
else
  printf '# LIFERAFT_GATEWAY="192.0.2.1"\n' >> "${STAGE_DIR}/config.env"
fi

if [ -n "${DNS}" ]; then
  printf 'LIFERAFT_DNS="%s"\n' "${DNS}" >> "${STAGE_DIR}/config.env"
else
  printf '# LIFERAFT_DNS="192.0.2.1"\n' >> "${STAGE_DIR}/config.env"
fi

if [ -n "${NET_MAC}" ]; then
  printf 'LIFERAFT_NET_MAC="%s"\n' "${NET_MAC}" >> "${STAGE_DIR}/config.env"
else
  printf '# LIFERAFT_NET_MAC="aa:bb:cc:dd:ee:ff"\n' >> "${STAGE_DIR}/config.env"
fi

if [ -n "${MAX_BOOT_ARTIFACT_BYTES}" ]; then
  printf 'LIFERAFT_MAX_BOOT_ARTIFACT_BYTES="%s"\n' "${MAX_BOOT_ARTIFACT_BYTES}" >> "${STAGE_DIR}/config.env"
fi

if [ "${ALLOW_INSECURE_DEV_API}" = "1" ]; then
  if [ "${PROFILE}" != "dev" ]; then
    echo "ERROR: LIFERAFT_ALLOW_INSECURE_DEV_API=1 is only permitted for LIFERAFT_PROFILE=dev" >&2
    exit 1
  fi
  printf 'LIFERAFT_ALLOW_INSECURE_DEV_API=1\n' >> "${STAGE_DIR}/config.env"
fi

case "${USB_MODE}" in
  install|discover|discovery)
    printf 'LIFERAFT_USB_MODE=%s\n' "${USB_MODE}" >> "${STAGE_DIR}/config.env"
    ;;
  *)
    echo "ERROR: LIFERAFT_USB_MODE must be 'install' or 'discover' (got '${USB_MODE}')" >&2
    exit 1
    ;;
esac

case "${USB_PREFLIGHT_NET}" in
  0|false|FALSE)
    printf 'LIFERAFT_USB_PREFLIGHT_NET=0\n' >> "${STAGE_DIR}/config.env"
    ;;
  1|true|TRUE)
    printf 'LIFERAFT_USB_PREFLIGHT_NET=1\n' >> "${STAGE_DIR}/config.env"
    ;;
  *)
    echo "ERROR: LIFERAFT_USB_PREFLIGHT_NET must be 1 or 0 (got '${USB_PREFLIGHT_NET}')" >&2
    exit 1
    ;;
esac

if [ -n "${PREFLIGHT_PROBE_URL}" ]; then
  printf 'LIFERAFT_PREFLIGHT_PROBE_URL="%s"\n' "${PREFLIGHT_PROBE_URL}" >> "${STAGE_DIR}/config.env"
fi

case "${USB_INSTALL_GUARD}" in
  0|false|FALSE)
    printf 'LIFERAFT_USB_INSTALL_GUARD=0\n' >> "${STAGE_DIR}/config.env"
    printf 'LIFERAFT_USB_INSTALL_COUNTDOWN_SECS=%s\n' "${USB_INSTALL_COUNTDOWN_SECS}" >> "${STAGE_DIR}/config.env"
    ;;
  1|true|TRUE)
    printf 'LIFERAFT_USB_INSTALL_GUARD=1\n' >> "${STAGE_DIR}/config.env"
    ;;
  *)
    echo "ERROR: LIFERAFT_USB_INSTALL_GUARD must be 1 or 0 (got '${USB_INSTALL_GUARD}')" >&2
    exit 1
    ;;
esac

if [ -n "${USB_INSTALL_DISK}" ]; then
  printf 'LIFERAFT_INSTALL_DISK="%s"\n' "${USB_INSTALL_DISK}" >> "${STAGE_DIR}/config.env"
fi
if [ -n "${USB_INSTALL_ESP_MIB}" ]; then
  printf 'LIFERAFT_INSTALL_ESP_MIB=%s\n' "${USB_INSTALL_ESP_MIB}" >> "${STAGE_DIR}/config.env"
fi

HAS_KEYS=0
if [ -n "${SSH_KEYS_FILE}" ]; then
  if [ ! -f "${SSH_KEYS_FILE}" ]; then
    echo "LIFERAFT_SSH_AUTHORIZED_KEYS file not found: ${SSH_KEYS_FILE}" >&2
    exit 1
  fi
  cp -f "${SSH_KEYS_FILE}" "${STAGE_DIR}/authorized_keys"
  HAS_KEYS=1
fi

HAS_WIFI=0
if [ -n "${WIFI_FILE}" ]; then
  if [ ! -r "${WIFI_FILE}" ]; then
    echo "LIFERAFT_WIFI_FILE is not readable: ${WIFI_FILE}" >&2
    exit 1
  fi
  cp -f "${WIFI_FILE}" "${STAGE_DIR}/wifi.env"
  chmod 0600 "${STAGE_DIR}/wifi.env"
  HAS_WIFI=1
fi

HAS_WPA_CONF=0
if [ -n "${WPA_CONF_FILE}" ]; then
  if [ ! -r "${WPA_CONF_FILE}" ]; then
    echo "LIFERAFT_WPA_SUPPLICANT_CONF is not readable: ${WPA_CONF_FILE}" >&2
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
    echo "ERROR: LIFERAFT_PKI_DIR (${PKI_DIR}) must contain readable ca.crt (or ca.pem), node.crt, and node.key" >&2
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
USB_IMG_REL="${OUT_DIR}/liferaft-usb-${PROFILE}.img"

echo "==> Building dd-able bare-metal USB image (${USB_IMG_REL}, mode=${USB_MODE}, preflight_net=${USB_PREFLIGHT_NET}, guard=${USB_INSTALL_GUARD}, pki=${HAS_PKI}, keys=${HAS_KEYS}, wifi=${HAS_WIFI}, wpa_conf=${HAS_WPA_CONF})..."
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
    mkfs.vfat -F 32 -s 8 -n "LIFERAFTUSB" "${ESP_IMG}"

    mmd -i "${ESP_IMG}" ::/EFI ::/EFI/BOOT ::/EFI/systemd ::/EFI/Linux ::/loader ::/liferaft
    mcopy -i "${ESP_IMG}" "${OUT_DIR}/systemd-boot.efi" "::/EFI/BOOT/${BOOT_EFI_NAME}"
    mcopy -i "${ESP_IMG}" "${OUT_DIR}/systemd-boot.efi" "::/EFI/systemd/systemd-boot.efi"
    mcopy -i "${ESP_IMG}" "${OUT_DIR}/liferaft-baremetal-${PROFILE}.efi" "::/EFI/Linux/liferaft-baremetal-${PROFILE}.efi"
    mcopy -i "${ESP_IMG}" "${STAGE_REL}/config.env" ::/liferaft/config.env
    if [ "${HAS_KEYS}" = "1" ]; then
      mcopy -i "${ESP_IMG}" "${STAGE_REL}/authorized_keys" ::/liferaft/authorized_keys
    fi
    if [ "${HAS_WIFI}" = "1" ]; then
      mcopy -i "${ESP_IMG}" "${STAGE_REL}/wifi.env" ::/liferaft/wifi.env
    fi
    if [ "${HAS_WPA_CONF}" = "1" ]; then
      mcopy -i "${ESP_IMG}" "${STAGE_REL}/wpa_supplicant.conf" ::/liferaft/wpa_supplicant.conf
    fi
    if [ "${HAS_PKI}" = "1" ]; then
      mmd -i "${ESP_IMG}" ::/liferaft/pki
      mcopy -i "${ESP_IMG}" "${STAGE_REL}/pki/ca.crt" ::/liferaft/pki/ca.crt
      mcopy -i "${ESP_IMG}" "${STAGE_REL}/pki/node.crt" ::/liferaft/pki/node.crt
      mcopy -i "${ESP_IMG}" "${STAGE_REL}/pki/node.key" ::/liferaft/pki/node.key
    fi

    LOADER_CONF="${STAGE_REL}/loader.conf"
    cat > "${LOADER_CONF}" <<'"'"'LOADER'"'"'
default liferaft-*.efi
timeout 0
console-mode keep
LOADER
    mcopy -i "${ESP_IMG}" "${LOADER_CONF}" ::/loader/loader.conf

    truncate -s "${USB_SIZE_MIB}M" "${USB_IMG}"
    sgdisk --clear \
      --new="1:2048:+${ESP_SIZE_MIB}M" \
      --typecode=1:EF00 \
      --change-name=1:"LIFERAFT-USB" \
      "${USB_IMG}"

    dd if="${ESP_IMG}" of="${USB_IMG}" bs=1M seek=1 conv=notrunc status=none
    rm -f "${ESP_IMG}"

    sgdisk -p "${USB_IMG}"
    mdir -i "${USB_IMG}@@1M" ::/ ::/EFI/BOOT ::/EFI/Linux ::/liferaft
    ls -lh "${USB_IMG}"
  '

echo "==> USB bootstrap image ready: ${USB_IMG_REL}"
