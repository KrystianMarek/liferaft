#!/usr/bin/env bash
set -euo pipefail

# Dedicated bare-metal USB image builder with sensible defaults for required
# environment variables. Wraps scripts/build-usb-image.sh (and optionally
# scripts/build-uki.sh when --rebuild-uki is passed or the UKI is missing).
#
# Defaults (all overridable via CLI flags or LIFERAFT_* environment variables):
#   - ARCH=x86_64
#   - PROFILE=dev
#   - LIFERAFT_WAIT=1 (stay in BMC mode on internal ESP boot unless boot-config.json overrides)
#   - LIFERAFT_USB_INSTALL_GUARD=1 (require Enter on console before wiping internal drive)
#   - LIFERAFT_ALLOW_INSECURE_DEV_API=1 when PROFILE=dev (0 when PROFILE=prod)
#   - LIFERAFT_SSH_AUTHORIZED_KEYS (dev only): auto-detects first existing file among
#       .secret/authorized_keys, ~/.ssh/id_ed25519.pub, ~/.ssh/id_ecdsa.pub, ~/.ssh/id_rsa.pub
#   - LIFERAFT_WIFI_FILE: auto-detects .secret/wifi if readable (never printed)
#   - LIFERAFT_PKI_DIR (prod only): auto-detects .secret/pki if ca.{crt,pem}+node.crt+node.key exist
#
# Usage:
#   scripts/build-usb.sh [options]
#
# Options:
#   --arch <x86_64|aarch64>       Target architecture (default: x86_64)
#   --profile <dev|prod>          Build profile (default: dev)
#   --rebuild-uki                 Force rebuilding the bare-metal UKI before packaging
#   --ssh-keys <path>             Path to SSH authorized_keys / .pub file (dev only)
#   --no-ssh-keys                 Disable SSH key auto-detection
#   --wifi-file <path>            Path to Wi-Fi credentials file (e.g. .secret/wifi)
#   --wpa-conf <path>             Path to raw wpa_supplicant.conf
#   --no-wifi                     Disable .secret/wifi auto-detection
#   --pki-dir <path>              Directory containing ca.crt (or ca.pem), node.crt, node.key
#   --embed-pki                   Embed LIFERAFT_PKI_DIR into UKI initramfs instead of USB ESP
#   --allow-no-pki                Allow building a prod image without PKI (fail-closed testing)
#   --ipxe-url <url>              Optional default LIFERAFT_IPXE_URL in /liferaft/config.env
#   --wait <0|1>                  LIFERAFT_WAIT value in config.env (default: 1)
#   --static-ip <cidr>            Optional LIFERAFT_STATIC_IP (e.g. 192.0.2.50/24)
#   --gateway <ip>                Optional LIFERAFT_GATEWAY
#   --dns <ip>                    Optional LIFERAFT_DNS
#   --net-mac <mac>               Optional LIFERAFT_NET_MAC to pin wired NIC selection (fail-closed)
#   --mode <install|discover>     USB boot mode (default: install; discover is strictly read-only)
#   --discover                    Shorthand for --mode discover (non-destructive hardware discovery)
#   --preflight-net <0|1>         Require network link + IPv4 before destructive install (default: 1)
#   --skip-preflight-net          Shorthand for --preflight-net 0 (air-gapped install override)
#   --preflight-probe-url <url>   Optional HTTP(S) URL to probe during pre-flight (e.g. Smee)
#   --guard <0|1>                 Destructive installer guard (1=Enter prompt, 0=unattended)
#   --unattended                  Shorthand for --guard 0
#   --countdown <secs>            Unattended installer countdown seconds (default: 5)
#   --install-disk <dev>          Pin internal target disk (e.g. /dev/nvme0n1) for multi-disk hosts
#   --esp-mib <MiB>               Target Partition 1 ESP size in MiB (default: 512)
#   --usb-size-mib <MiB>          Total USB image size in MiB (default: 520)
#   --allow-insecure-dev-api <0|1> Enable plaintext HTTP dev API writes (default: 1 in dev, 0 in prod)
#   --dry-run                     Print resolved build configuration and exit without building
#   -h, --help                    Show this help text

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

ARCH="${ARCH:-x86_64}"
PROFILE="${LIFERAFT_PROFILE:-${PROFILE:-dev}}"
REBUILD_UKI="${LIFERAFT_REBUILD_UKI:-0}"
WAIT_MODE="${LIFERAFT_WAIT:-1}"
IPXE_URL="${LIFERAFT_IPXE_URL:-}"
STATIC_IP="${LIFERAFT_STATIC_IP:-}"
GATEWAY="${LIFERAFT_GATEWAY:-}"
DNS="${LIFERAFT_DNS:-}"
NET_MAC="${LIFERAFT_NET_MAC:-}"
USB_SIZE_MIB="${LIFERAFT_USB_SIZE_MIB:-520}"
ESP_SIZE_MIB="${LIFERAFT_ESP_SIZE_MIB:-512}"
USB_MODE="${LIFERAFT_USB_MODE:-install}"
USB_PREFLIGHT_NET="${LIFERAFT_USB_PREFLIGHT_NET:-1}"
PREFLIGHT_PROBE_URL="${LIFERAFT_PREFLIGHT_PROBE_URL:-}"
USB_INSTALL_GUARD="${LIFERAFT_USB_INSTALL_GUARD:-1}"
USB_INSTALL_COUNTDOWN_SECS="${LIFERAFT_USB_INSTALL_COUNTDOWN_SECS:-5}"
USB_INSTALL_DISK="${LIFERAFT_USB_INSTALL_DISK:-}"
USB_INSTALL_ESP_MIB="${LIFERAFT_USB_INSTALL_ESP_MIB:-}"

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
  sed -n '4,53p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

require_val() {
  if [ "$#" -lt 2 ] || [ -z "$2" ]; then
    echo "ERROR: $1 requires a value" >&2
    exit 1
  fi
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --arch)
      require_val "$@"
      ARCH="$2"
      shift 2
      ;;
    --profile)
      require_val "$@"
      PROFILE="$2"
      shift 2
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
    --net-mac)
      require_val "$@"
      NET_MAC="$2"
      shift 2
      ;;
    --mode)
      require_val "$@"
      USB_MODE="$2"
      shift 2
      ;;
    --discover)
      USB_MODE="discover"
      shift
      ;;
    --preflight-net)
      require_val "$@"
      USB_PREFLIGHT_NET="$2"
      shift 2
      ;;
    --skip-preflight-net)
      USB_PREFLIGHT_NET=0
      shift
      ;;
    --preflight-probe-url)
      require_val "$@"
      PREFLIGHT_PROBE_URL="$2"
      shift 2
      ;;
    --guard)
      require_val "$@"
      USB_INSTALL_GUARD="$2"
      shift 2
      ;;
    --unattended)
      USB_INSTALL_GUARD=0
      shift
      ;;
    --countdown)
      require_val "$@"
      USB_INSTALL_COUNTDOWN_SECS="$2"
      shift 2
      ;;
    --install-disk)
      require_val "$@"
      USB_INSTALL_DISK="$2"
      shift 2
      ;;
    --esp-mib)
      require_val "$@"
      ESP_SIZE_MIB="$2"
      USB_INSTALL_ESP_MIB="$2"
      shift 2
      ;;
    --usb-size-mib)
      require_val "$@"
      USB_SIZE_MIB="$2"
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

case "${ARCH}" in
  x86_64|aarch64) ;;
  *)
    echo "ERROR: unsupported --arch '${ARCH}' (expected x86_64 or aarch64)" >&2
    exit 1
    ;;
esac

case "${PROFILE}" in
  dev|prod) ;;
  *)
    echo "ERROR: unsupported --profile '${PROFILE}' (expected dev or prod)" >&2
    exit 1
    ;;
esac

case "${USB_MODE}" in
  install|discover|discovery) ;;
  *)
    echo "ERROR: unsupported --mode '${USB_MODE}' (expected install or discover)" >&2
    exit 1
    ;;
esac

if [ -n "${NET_MAC}" ]; then
  if [[ "${NET_MAC}" =~ ^([0-9A-Fa-f]{2}:){5}[0-9A-Fa-f]{2}$ ]]; then
    NET_MAC="$(printf '%s' "${NET_MAC}" | tr '[:upper:]' '[:lower:]')"
  elif [[ "${NET_MAC}" =~ ^([0-9A-Fa-f]{2}-){5}[0-9A-Fa-f]{2}$ ]]; then
    NET_MAC="$(printf '%s' "${NET_MAC}" | tr '[:upper:]' '[:lower:]' | tr '-' ':')"
  else
    echo "ERROR: invalid --net-mac / LIFERAFT_NET_MAC '${NET_MAC}' (expected 6 hex octets separated by ':' or '-')" >&2
    exit 1
  fi
fi

# Resolve profile-dependent defaults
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

# Auto-detect SSH public keys for dev profile unless explicitly disabled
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

# Auto-detect gitignored .secret/wifi unless explicitly disabled
if [ "${DISABLE_WIFI}" = "0" ] && [ -z "${WIFI_FILE}" ] && [ -z "${WPA_CONF_FILE}" ]; then
  if [ -r "${REPO_ROOT}/.secret/wifi" ]; then
    WIFI_FILE="${REPO_ROOT}/.secret/wifi"
  fi
fi

# Auto-detect gitignored .secret/pki for prod profile when not explicitly provided
if [ "${PROFILE}" = "prod" ] && [ -z "${PKI_DIR}" ] && [ "${ALLOW_NO_PKI}" != "1" ]; then
  if [ -d "${REPO_ROOT}/.secret/pki" ] && \
     { [ -r "${REPO_ROOT}/.secret/pki/ca.crt" ] || [ -r "${REPO_ROOT}/.secret/pki/ca.pem" ]; } && \
     [ -r "${REPO_ROOT}/.secret/pki/node.crt" ] && \
     [ -r "${REPO_ROOT}/.secret/pki/node.key" ]; then
    PKI_DIR="${REPO_ROOT}/.secret/pki"
  else
    echo "ERROR: --profile prod requires --pki-dir <dir> (or .secret/pki with ca.crt/ca.pem, node.crt, node.key)." >&2
    echo "       Pass --allow-no-pki only for intentional fail-closed testing." >&2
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

UKI_PATH="${REPO_ROOT}/build/${ARCH}/liferaft-baremetal-${PROFILE}.efi"
USB_IMG="${REPO_ROOT}/build/${ARCH}/liferaft-usb-${PROFILE}.img"
UKI_ACTION="reuse existing"
if [ "${REBUILD_UKI}" = "1" ]; then
  UKI_ACTION="force rebuild"
elif [ ! -f "${UKI_PATH}" ]; then
  UKI_ACTION="build (not present)"
fi

echo "==> liferaft USB image build plan"
echo "    Arch:                ${ARCH}"
echo "    Profile:             ${PROFILE}"
echo "    UKI:                 ${UKI_PATH} (${UKI_ACTION})"
echo "    Output image:        ${USB_IMG} (${USB_SIZE_MIB} MiB disk, ${ESP_SIZE_MIB} MiB ESP)"
echo "    USB boot mode:       ${USB_MODE} (install=flash internal disk, discover=read-only)"
echo "    Network pre-flight:  ${USB_PREFLIGHT_NET} (probe=${PREFLIGHT_PROBE_URL:-<none>})"
echo "    Install guard:       ${USB_INSTALL_GUARD} (1=Enter prompt, 0=unattended ${USB_INSTALL_COUNTDOWN_SECS}s)"
echo "    Wait mode:           ${WAIT_MODE}"
echo "    Insecure dev API:    ${ALLOW_INSECURE_DEV_API}"
echo "    SSH authorized_keys: ${SSH_KEYS_FILE:-<none>}"
echo "    Wi-Fi credentials:   ${WIFI_FILE:-${WPA_CONF_FILE:-<none>}}"
echo "    mTLS PKI dir:        ${PKI_DIR:-<none>} (embed=${EMBED_PKI})"
if [ -n "${IPXE_URL}" ]; then
  echo "    Default iPXE URL:    ${IPXE_URL}"
fi
if [ -n "${NET_MAC}" ]; then
  echo "    Pinned wired MAC:    ${NET_MAC}"
fi
if [ -n "${USB_INSTALL_DISK}" ]; then
  echo "    Pinned target disk:  ${USB_INSTALL_DISK}"
fi

if [ "${DRY_RUN}" = "1" ]; then
  echo "==> Dry run requested; exiting without building."
  exit 0
fi

LIFERAFT_PROFILE="${PROFILE}" \
LIFERAFT_REBUILD_UKI="${REBUILD_UKI}" \
LIFERAFT_WAIT="${WAIT_MODE}" \
LIFERAFT_IPXE_URL="${IPXE_URL}" \
LIFERAFT_STATIC_IP="${STATIC_IP}" \
LIFERAFT_GATEWAY="${GATEWAY}" \
LIFERAFT_DNS="${DNS}" \
LIFERAFT_NET_MAC="${NET_MAC}" \
LIFERAFT_USB_SIZE_MIB="${USB_SIZE_MIB}" \
LIFERAFT_ESP_SIZE_MIB="${ESP_SIZE_MIB}" \
LIFERAFT_USB_MODE="${USB_MODE}" \
LIFERAFT_USB_PREFLIGHT_NET="${USB_PREFLIGHT_NET}" \
LIFERAFT_PREFLIGHT_PROBE_URL="${PREFLIGHT_PROBE_URL}" \
LIFERAFT_USB_INSTALL_GUARD="${USB_INSTALL_GUARD}" \
LIFERAFT_USB_INSTALL_COUNTDOWN_SECS="${USB_INSTALL_COUNTDOWN_SECS}" \
LIFERAFT_USB_INSTALL_DISK="${USB_INSTALL_DISK}" \
LIFERAFT_USB_INSTALL_ESP_MIB="${USB_INSTALL_ESP_MIB}" \
LIFERAFT_SSH_AUTHORIZED_KEYS="${SSH_KEYS_FILE}" \
LIFERAFT_WIFI_FILE="${WIFI_FILE}" \
LIFERAFT_WPA_SUPPLICANT_CONF="${WPA_CONF_FILE}" \
LIFERAFT_PKI_DIR="${PKI_DIR}" \
LIFERAFT_EMBED_PKI="${EMBED_PKI}" \
LIFERAFT_ALLOW_NO_PKI_IMAGE="${ALLOW_NO_PKI}" \
LIFERAFT_ALLOW_INSECURE_DEV_API="${ALLOW_INSECURE_DEV_API}" \
  "${REPO_ROOT}/scripts/build-usb-image.sh" "${ARCH}"

UKI_SHA="$(sha256_file "${UKI_PATH}")"
IMG_SHA="$(sha256_file "${USB_IMG}")"
IMG_BYTES="$(wc -c < "${USB_IMG}" | tr -d ' ')"
IMG_MIB="$((IMG_BYTES / 1024 / 1024))"
IMG_SIZE="${IMG_MIB} MiB"

echo ""
echo "==> Build summary"
echo "    Image:       ${USB_IMG} (${IMG_SIZE})"
echo "    Image SHA:   ${IMG_SHA}"
echo "    UKI SHA:     ${UKI_SHA}"
echo ""
echo "Next step (flash to removable USB drive):"
echo "    ./scripts/flash-usb.sh --arch ${ARCH} --profile ${PROFILE}"
