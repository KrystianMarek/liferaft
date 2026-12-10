#!/usr/bin/env bash
set -euo pipefail

# Build a dd-able, EFI-only, GRUB-less Raspberry Pi 5 microSD image:
#   - GPT disk (520 MiB by default)
#   - Partition 1: 512 MiB FAT32 ESP (EF00, PARTLABEL=LIFERAFT-RPI5, 4 KiB clusters)
#   - Boot chain: RPi 5 EEPROM -> config.txt -> U-Boot v2026.10 UEFI ->
#                 EFI/BOOT/BOOTAA64.EFI (systemd-boot) -> EFI/Linux/liferaft-rpi5-<profile>.efi
#   - Serial console enabled on 40-pin GPIO header pins 6 (GND), 8 (TXD0), 10 (RXD0)
#     at 115200 8n1 (ttyAMA0) via enable_rp1_uart=1 + dtparam=uart0=on + dtparam=uart0_console.
#
# Usage:
#   scripts/build-rpi5-sd-image.sh [options]
#
# Options:
#   --profile <dev|prod>           Build profile (default: dev)
#   --rebuild-artifacts            Force rebuilding U-Boot + raspberrypi/linux in .cache/rpi5/
#   --rebuild-uki                  Force rebuilding build/aarch64/liferaft-rpi5-<profile>.efi
#   --ssh-keys <path>              Path to SSH authorized_keys / .pub file (dev only)
#   --no-ssh-keys                  Disable SSH key auto-detection
#   --wifi-file <path>             Path to Wi-Fi credentials file (e.g. .secret/wifi)
#   --wpa-conf <path>              Path to raw wpa_supplicant.conf
#   --no-wifi                      Disable .secret/wifi auto-detection
#   --pki-dir <path>               Directory containing ca.crt (or ca.pem), node.crt, node.key
#   --embed-pki                    Embed LIFERAFT_PKI_DIR into UKI initramfs
#   --allow-no-pki                 Allow building a prod image without PKI (fail-closed testing)
#   --ipxe-url <url>               Optional default LIFERAFT_IPXE_URL in /liferaft/config.env
#   --wait <0|1>                   LIFERAFT_WAIT value in config.env (default: 1)
#   --static-ip <cidr>             Optional LIFERAFT_STATIC_IP (e.g. 192.0.2.50/24)
#   --gateway <ip>                 Optional LIFERAFT_GATEWAY
#   --dns <ip>                     Optional LIFERAFT_DNS
#   --esp-mib <MiB>                FAT32 ESP size in MiB (default: 512)
#   --sd-size-mib <MiB>            Total SD image size in MiB (default: 520)
#   --allow-insecure-dev-api <0|1> Enable plaintext HTTP dev API writes (default: 1 in dev, 0 in prod)
#   --dry-run                      Print resolved build configuration and exit without building
#   -h, --help                     Show this help text

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

ARCH="aarch64"
DOCKER_PLATFORM="linux/arm64"
BOOT_EFI_NAME="BOOTAA64.EFI"
BUILDER_IMAGE="liferaft-builder:${ARCH}"
OUT_DIR="build/${ARCH}"
CACHE_DIR="${REPO_ROOT}/.cache/rpi5"

PROFILE="${LIFERAFT_PROFILE:-${PROFILE:-dev}}"
REBUILD_ARTIFACTS="${LIFERAFT_REBUILD_ARTIFACTS:-0}"
REBUILD_UKI="${LIFERAFT_REBUILD_UKI:-0}"
WAIT_MODE="${LIFERAFT_WAIT:-1}"
IPXE_URL="${LIFERAFT_IPXE_URL:-}"
STATIC_IP="${LIFERAFT_STATIC_IP:-}"
GATEWAY="${LIFERAFT_GATEWAY:-}"
DNS="${LIFERAFT_DNS:-}"
SD_SIZE_MIB="${LIFERAFT_SD_SIZE_MIB:-520}"
ESP_SIZE_MIB="${LIFERAFT_ESP_SIZE_MIB:-512}"

SSH_KEYS_FILE="${LIFERAFT_SSH_AUTHORIZED_KEYS:-}"
DISABLE_SSH_KEYS=0
WIFI_FILE="${LIFERAFT_WIFI_FILE:-}"
WPA_CONF_FILE="${LIFERAFT_WPA_SUPPLICANT_CONF:-}"
DISABLE_WIFI=0
PKI_DIR="${LIFERAFT_PKI_DIR:-}"
EMBED_PKI="${LIFERAFT_EMBED_PKI:-0}"
ALLOW_NO_PKI="${LIFERAFT_ALLOW_NO_PKI_IMAGE:-0}"
ALLOW_INSECURE_DEV_API="${LIFERAFT_ALLOW_INSECURE_DEV_API:-auto}"
DRY_RUN=0

usage() {
  sed -n '4,35p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

require_val() {
  if [ "$#" -lt 2 ] || [ -z "$2" ]; then
    echo "ERROR: $1 requires a value" >&2
    exit 1
  fi
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --profile)
      require_val "$@"
      PROFILE="$2"
      shift 2
      ;;
    --rebuild-artifacts)
      REBUILD_ARTIFACTS=1
      shift
      ;;
    --rebuild-uki)
      REBUILD_UKI=1
      shift
      ;;
    --ssh-keys)
      require_val "$@"
      SSH_KEYS_FILE="$2"
      DISABLE_SSH_KEYS=0
      shift 2
      ;;
    --no-ssh-keys)
      SSH_KEYS_FILE=""
      DISABLE_SSH_KEYS=1
      shift
      ;;
    --wifi-file)
      require_val "$@"
      WIFI_FILE="$2"
      DISABLE_WIFI=0
      shift 2
      ;;
    --wpa-conf)
      require_val "$@"
      WPA_CONF_FILE="$2"
      shift 2
      ;;
    --no-wifi)
      WIFI_FILE=""
      WPA_CONF_FILE=""
      DISABLE_WIFI=1
      shift
      ;;
    --pki-dir)
      require_val "$@"
      PKI_DIR="$2"
      shift 2
      ;;
    --embed-pki)
      EMBED_PKI=1
      shift
      ;;
    --allow-no-pki)
      ALLOW_NO_PKI=1
      shift
      ;;
    --ipxe-url)
      require_val "$@"
      IPXE_URL="$2"
      shift 2
      ;;
    --wait)
      require_val "$@"
      WAIT_MODE="$2"
      shift 2
      ;;
    --static-ip)
      require_val "$@"
      STATIC_IP="$2"
      shift 2
      ;;
    --gateway)
      require_val "$@"
      GATEWAY="$2"
      shift 2
      ;;
    --dns)
      require_val "$@"
      DNS="$2"
      shift 2
      ;;
    --esp-mib)
      require_val "$@"
      ESP_SIZE_MIB="$2"
      shift 2
      ;;
    --sd-size-mib)
      require_val "$@"
      SD_SIZE_MIB="$2"
      shift 2
      ;;
    --allow-insecure-dev-api)
      require_val "$@"
      ALLOW_INSECURE_DEV_API="$2"
      shift 2
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "ERROR: unknown argument: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

case "${PROFILE}" in
  dev|prod) ;;
  *)
    echo "ERROR: unsupported --profile '${PROFILE}' (expected dev or prod)" >&2
    exit 1
    ;;
esac

if [ "${SD_SIZE_MIB}" -lt $((ESP_SIZE_MIB + 4)) ]; then
  echo "ERROR: --sd-size-mib (${SD_SIZE_MIB}) must be at least --esp-mib + 4 ($((ESP_SIZE_MIB + 4)))" >&2
  exit 1
fi

if [ "${ALLOW_INSECURE_DEV_API}" = "auto" ]; then
  if [ "${PROFILE}" = "dev" ]; then
    ALLOW_INSECURE_DEV_API=1
  else
    ALLOW_INSECURE_DEV_API=0
  fi
fi

if [ "${PROFILE}" = "prod" ] && [ "${ALLOW_INSECURE_DEV_API}" = "1" ]; then
  echo "ERROR: LIFERAFT_ALLOW_INSECURE_DEV_API=1 is only permitted for --profile dev" >&2
  exit 1
fi

if [ "${PROFILE}" = "dev" ] && [ "${DISABLE_SSH_KEYS}" = "0" ] && [ -z "${SSH_KEYS_FILE}" ]; then
  for candidate in \
    "${REPO_ROOT}/.secret/authorized_keys" \
    "${HOME}/.ssh/id_ed25519.pub" \
    "${HOME}/.ssh/id_ecdsa.pub" \
    "${HOME}/.ssh/id_rsa.pub"; do
    if [ -r "${candidate}" ]; then
      SSH_KEYS_FILE="${candidate}"
      break
    fi
  done
fi

if [ "${PROFILE}" = "prod" ] && [ -n "${SSH_KEYS_FILE}" ]; then
  echo "NOTE: ignoring SSH authorized_keys in prod profile (prod has no sshd)" >&2
  SSH_KEYS_FILE=""
fi

if [ "${DISABLE_WIFI}" = "0" ] && [ -z "${WIFI_FILE}" ] && [ -z "${WPA_CONF_FILE}" ]; then
  if [ -r "${REPO_ROOT}/.secret/wifi" ]; then
    WIFI_FILE="${REPO_ROOT}/.secret/wifi"
  fi
fi

if [ "${PROFILE}" = "prod" ] && [ -z "${PKI_DIR}" ] && [ "${ALLOW_NO_PKI}" != "1" ]; then
  if [ -d "${REPO_ROOT}/.secret/pki" ] && \
     { [ -r "${REPO_ROOT}/.secret/pki/ca.crt" ] || [ -r "${REPO_ROOT}/.secret/pki/ca.pem" ]; } && \
     [ -r "${REPO_ROOT}/.secret/pki/node.crt" ] && \
     [ -r "${REPO_ROOT}/.secret/pki/node.key" ]; then
    PKI_DIR="${REPO_ROOT}/.secret/pki"
  else
    echo "ERROR: --profile prod requires --pki-dir <dir> (or .secret/pki with ca.crt/ca.pem, node.crt, node.key)." >&2
    exit 1
  fi
fi

sha256_file() {
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  elif command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    echo "(unavailable)"
  fi
}

UKI_PATH="${REPO_ROOT}/${OUT_DIR}/liferaft-rpi5-${PROFILE}.efi"
SD_IMG_REL="${OUT_DIR}/liferaft-rpi5-sd-${PROFILE}.img"
SD_IMG="${REPO_ROOT}/${SD_IMG_REL}"

echo "==> liferaft Raspberry Pi 5 microSD image build plan"
echo "    Arch / Board:        ${ARCH} / rpi5 (U-Boot UEFI -> systemd-boot -> UKI)"
echo "    Profile:             ${PROFILE}"
echo "    RPi 5 artifacts:     ${CACHE_DIR} (rebuild=${REBUILD_ARTIFACTS})"
echo "    UKI:                 ${UKI_PATH} (rebuild=${REBUILD_UKI})"
echo "    Output image:        ${SD_IMG} (${SD_SIZE_MIB} MiB GPT, ${ESP_SIZE_MIB} MiB FAT32 ESP)"
echo "    Serial console:      GPIO pins 6 (GND), 8 (TXD0), 10 (RXD0) -> ttyAMA0 @ 115200 8n1"
echo "    Wait mode:           ${WAIT_MODE}"
echo "    Insecure dev API:    ${ALLOW_INSECURE_DEV_API}"
echo "    SSH authorized_keys: ${SSH_KEYS_FILE:-<none>}"
echo "    Wi-Fi credentials:   ${WIFI_FILE:-${WPA_CONF_FILE:-<none>}}"
echo "    mTLS PKI dir:        ${PKI_DIR:-<none>} (embed=${EMBED_PKI})"

if [ "${DRY_RUN}" = "1" ]; then
  echo "==> Dry run requested; exiting without building."
  exit 0
fi

# 1) Ensure RPi 5 U-Boot + custom 4K/VA_BITS=48 kernel/DTB artifacts exist
if [ "${REBUILD_ARTIFACTS}" = "1" ]; then
  "${REPO_ROOT}/scripts/build-rpi5-artifacts.sh" --force
  REBUILD_UKI=1
else
  "${REPO_ROOT}/scripts/build-rpi5-artifacts.sh"
fi

# 2) Ensure RPi 5 UKI exists
if [ ! -f "${UKI_PATH}" ] || [ "${REBUILD_UKI}" = "1" ]; then
  UKI_PKI_ARG=""
  if [ "${EMBED_PKI}" = "1" ] && [ -n "${PKI_DIR}" ]; then
    UKI_PKI_ARG="${PKI_DIR}"
  fi
  LIFERAFT_BOARD=rpi5 \
  LIFERAFT_TARGET=baremetal \
  LIFERAFT_PROFILE="${PROFILE}" \
  LIFERAFT_WAIT="${WAIT_MODE}" \
  LIFERAFT_IPXE_URL="${IPXE_URL}" \
  LIFERAFT_PKI_DIR="${UKI_PKI_ARG}" \
  LIFERAFT_ALLOW_INSECURE_DEV_API="${ALLOW_INSECURE_DEV_API}" \
    "${REPO_ROOT}/scripts/build-uki.sh" "${ARCH}"
fi

mkdir -p "${REPO_ROOT}/${OUT_DIR}"
STAGE_DIR="$(mktemp -d "${REPO_ROOT}/${OUT_DIR}/.rpi5-sd-stage.XXXXXX")"
cleanup() {
  rm -rf "${STAGE_DIR}"
}
trap cleanup EXIT

# RPi 5 EEPROM config.txt: boots U-Boot UEFI and enables RP1 UART0 (GPIO 8/10 -> ttyAMA0)
cat > "${STAGE_DIR}/config.txt" <<'CFG'
[pi5]
arm_64bit=1
kernel=u-boot.bin

# Initialize RP1 UART0 (GPIO 14/15, pins 8/10) at 115200 8n1 in late firmware
# and keep RP1 out of reset across OS hand-off (enables earlycon + ttyAMA0).
enable_rp1_uart=1

# Enable RP1 UART0 in firmware DTB and move the Linux console alias to it.
dtparam=uart0=on
dtparam=uart0_console

# Enable second-stage firmware logging (routed to RP1 UART0 with enable_rp1_uart=1).
uart_2ndstage=1

# Keep enable_uart=0 so newer EEPROMs (>= 2025-02-12) do not redirect U-Boot's
# serial0 alias onto RP1 UART0 (which upstream U-Boot lacks a driver for).
enable_uart=0
[all]
CFG

cat > "${STAGE_DIR}/config.env" <<CFG
# liferaft Raspberry Pi 5 runtime configuration (editable on FAT32 ESP)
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

if [ "${ALLOW_INSECURE_DEV_API}" = "1" ]; then
  printf 'LIFERAFT_ALLOW_INSECURE_DEV_API=1\n' >> "${STAGE_DIR}/config.env"
fi

HAS_KEYS=0
if [ -n "${SSH_KEYS_FILE}" ]; then
  if [ ! -f "${SSH_KEYS_FILE}" ]; then
    echo "ERROR: SSH authorized_keys file not found: ${SSH_KEYS_FILE}" >&2
    exit 1
  fi
  cp -f "${SSH_KEYS_FILE}" "${STAGE_DIR}/authorized_keys"
  HAS_KEYS=1
fi

HAS_WIFI=0
if [ -n "${WIFI_FILE}" ]; then
  if [ ! -r "${WIFI_FILE}" ]; then
    echo "ERROR: Wi-Fi file not readable: ${WIFI_FILE}" >&2
    exit 1
  fi
  cp -f "${WIFI_FILE}" "${STAGE_DIR}/wifi.env"
  chmod 0600 "${STAGE_DIR}/wifi.env"
  HAS_WIFI=1
fi

HAS_WPA_CONF=0
if [ -n "${WPA_CONF_FILE}" ]; then
  if [ ! -r "${WPA_CONF_FILE}" ]; then
    echo "ERROR: wpa_supplicant.conf not readable: ${WPA_CONF_FILE}" >&2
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
    echo "ERROR: PKI dir (${PKI_DIR}) must contain ca.crt (or ca.pem), node.crt, and node.key" >&2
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

echo "==> Packaging Raspberry Pi 5 microSD image (${SD_IMG_REL})..."
docker run --rm \
  --platform "${DOCKER_PLATFORM}" \
  -v "${REPO_ROOT}:/workspace" \
  -w /workspace \
  -e "OUT_DIR=${OUT_DIR}" \
  -e "PROFILE=${PROFILE}" \
  -e "BOOT_EFI_NAME=${BOOT_EFI_NAME}" \
  -e "SD_SIZE_MIB=${SD_SIZE_MIB}" \
  -e "ESP_SIZE_MIB=${ESP_SIZE_MIB}" \
  -e "STAGE_REL=${STAGE_REL}" \
  -e "HAS_PKI=${HAS_PKI}" \
  -e "HAS_KEYS=${HAS_KEYS}" \
  -e "HAS_WIFI=${HAS_WIFI}" \
  -e "HAS_WPA_CONF=${HAS_WPA_CONF}" \
  -e "SD_IMG_REL=${SD_IMG_REL}" \
  "${BUILDER_IMAGE}" \
  bash -euxo pipefail -c '
    SD_IMG="${SD_IMG_REL}"
    ESP_IMG="${STAGE_REL}/esp.fat"

    rm -f "${SD_IMG}" "${ESP_IMG}"
    truncate -s "${ESP_SIZE_MIB}M" "${ESP_IMG}"
    mkfs.vfat -F 32 -s 8 -n "LIFERAFTRPI" "${ESP_IMG}"

    # RPi 5 EEPROM + U-Boot UEFI + systemd-boot + liferaft UKI on single Partition 1 FAT32 ESP
    mmd -i "${ESP_IMG}" ::/overlays ::/EFI ::/EFI/BOOT ::/EFI/systemd ::/EFI/Linux ::/loader ::/liferaft
    mcopy -i "${ESP_IMG}" "${STAGE_REL}/config.txt" ::/config.txt
    mcopy -i "${ESP_IMG}" ".cache/rpi5/u-boot.bin" ::/u-boot.bin

    for dtb in .cache/rpi5/dtbs/bcm2712*.dtb; do
      [ -f "${dtb}" ] && mcopy -i "${ESP_IMG}" "${dtb}" "::/$(basename "${dtb}")"
    done
    if [ -d .cache/rpi5/overlays ]; then
      for ov in .cache/rpi5/overlays/*.dtbo .cache/rpi5/overlays/overlay_map.dtb; do
        [ -f "${ov}" ] && mcopy -i "${ESP_IMG}" "${ov}" "::/overlays/$(basename "${ov}")"
      done
    fi

    mcopy -i "${ESP_IMG}" "${OUT_DIR}/systemd-boot.efi" "::/EFI/BOOT/${BOOT_EFI_NAME}"
    mcopy -i "${ESP_IMG}" "${OUT_DIR}/systemd-boot.efi" "::/EFI/systemd/systemd-boot.efi"
    mcopy -i "${ESP_IMG}" "${OUT_DIR}/liferaft-rpi5-${PROFILE}.efi" "::/EFI/Linux/liferaft-rpi5-${PROFILE}.efi"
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

    truncate -s "${SD_SIZE_MIB}M" "${SD_IMG}"
    sgdisk --clear \
      --new="1:2048:+${ESP_SIZE_MIB}M" \
      --typecode=1:EF00 \
      --change-name=1:"LIFERAFT-RPI5" \
      "${SD_IMG}"

    dd if="${ESP_IMG}" of="${SD_IMG}" bs=1M seek=1 conv=notrunc status=none
    rm -f "${ESP_IMG}"

    sgdisk -p "${SD_IMG}"
    mdir -i "${SD_IMG}@@1M" ::/ ::/EFI/BOOT ::/EFI/Linux ::/liferaft
    ls -lh "${SD_IMG}"
  '

UKI_SHA="$(sha256_file "${UKI_PATH}")"
IMG_SHA="$(sha256_file "${SD_IMG}")"
echo ""
echo "==> Raspberry Pi 5 microSD image ready"
echo "    Image:       ${SD_IMG}"
echo "    Image SHA:   ${IMG_SHA}"
echo "    UKI SHA:     ${UKI_SHA}"
echo ""
echo "Next steps:"
echo "  1) Flash to microSD (USB card reader):"
echo "       ./scripts/flash-usb.sh --image ${SD_IMG_REL}"
echo "  2) Wire 3.3 V USB-to-TTL serial adapter (NEVER 5 V):"
echo "       Adapter GND -> Pi pin 6  (GND)"
echo "       Adapter RX  -> Pi pin 8  (GPIO14 TXD0)"
echo "       Adapter TX  -> Pi pin 10 (GPIO15 RXD0)"
echo "  3) Open serial console at 115200 8n1 (e.g. screen /dev/cu.usbserial-* 115200) and power on."
