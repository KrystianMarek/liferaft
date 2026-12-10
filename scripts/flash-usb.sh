#!/usr/bin/env bash
set -euo pipefail

# Safely detect an external physical USB flash drive, optionally rebuild the
# latest liferaft bare-metal USB bootstrap image, write it with dd, verify the
# flashed bytes via SHA-256 read-back, and eject the drive.
#
# Supports macOS (diskutil) and Linux (lsblk). Never targets internal, virtual,
# or non-USB disks.
#
# Usage:
#   scripts/flash-usb.sh [options]
#
# Options:
#   --arch <x86_64|aarch64>   Target architecture (default: x86_64)
#   --profile <dev|prod>      Build profile (default: dev)
#   --image <path>            Explicit USB image path (default: build/<arch>/liferaft-usb-<profile>.img)
#   --device <path>           Explicit whole-disk USB device (still verified as external removable USB)
#   --build                   Rebuild UKI + USB image via scripts/build-usb-image.sh before flashing
#   --list, --dry-run         List detected USB drives and resolved image without writing
#   --no-verify               Skip SHA-256 read-back verification after dd
#   --no-eject                Do not eject the USB drive after flashing
#   --yes                     Skip interactive confirmation (only when unambiguous / --device given)
#   -h, --help                Show this help text

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

ARCH="${ARCH:-x86_64}"
PROFILE="${LIFERAFT_PROFILE:-${PROFILE:-dev}}"
IMAGE_PATH=""
TARGET_DEVICE=""
DO_BUILD=0
DRY_RUN=0
DO_VERIFY=1
DO_EJECT=1
ASSUME_YES=0

usage() {
  sed -n '3,24p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --arch)
      [ "$#" -ge 2 ] || { echo "ERROR: --arch requires a value" >&2; exit 1; }
      ARCH="$2"
      shift 2
      ;;
    --profile)
      [ "$#" -ge 2 ] || { echo "ERROR: --profile requires a value" >&2; exit 1; }
      PROFILE="$2"
      shift 2
      ;;
    --image)
      [ "$#" -ge 2 ] || { echo "ERROR: --image requires a value" >&2; exit 1; }
      IMAGE_PATH="$2"
      shift 2
      ;;
    --device)
      [ "$#" -ge 2 ] || { echo "ERROR: --device requires a value" >&2; exit 1; }
      TARGET_DEVICE="$2"
      shift 2
      ;;
    --build)
      DO_BUILD=1
      shift
      ;;
    --list|--dry-run)
      DRY_RUN=1
      shift
      ;;
    --no-verify)
      DO_VERIFY=0
      shift
      ;;
    --no-eject)
      DO_EJECT=0
      shift
      ;;
    --yes)
      ASSUME_YES=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "ERROR: Unknown argument: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

case "${ARCH}" in
  x86_64|aarch64) ;;
  *)
    echo "ERROR: Unsupported --arch '${ARCH}' (expected x86_64 or aarch64)" >&2
    exit 1
    ;;
esac

case "${PROFILE}" in
  dev|prod) ;;
  *)
    echo "ERROR: Unsupported --profile '${PROFILE}' (expected dev or prod)" >&2
    exit 1
    ;;
esac

OS_NAME="$(uname -s)"
if [ "${OS_NAME}" != "Darwin" ] && [ "${OS_NAME}" != "Linux" ]; then
  echo "ERROR: Unsupported host OS '${OS_NAME}' (supported: Darwin, Linux)" >&2
  exit 1
fi

sha256_file() {
  local path="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "${path}" | awk '{print $1}'
  else
    shasum -a 256 "${path}" | awk '{print $1}'
  fi
}

sha256_stream() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum | awk '{print $1}'
  else
    shasum -a 256 | awk '{print $1}'
  fi
}

file_size_bytes() {
  local path="$1"
  if [ "${OS_NAME}" = "Darwin" ]; then
    stat -f%z "${path}"
  else
    stat -c%s "${path}"
  fi
}

format_bytes_human() {
  local bytes="$1"
  awk -v b="${bytes}" 'BEGIN {
    if (b >= 1000000000000) printf "%.1f TB", b / 1000000000000;
    else if (b >= 1000000000) printf "%.1f GB", b / 1000000000;
    else if (b >= 1048576) printf "%.1f MiB", b / 1048576;
    else printf "%d B", b;
  }'
}

# Candidate arrays (parallel indices)
CAND_DEVS=()
CAND_RAW_DEVS=()
CAND_MODELS=()
CAND_SIZES=()
CAND_HUMAN_SIZES=()
CAND_LABELS=()

darwin_field() {
  local info="$1"
  local key="$2"
  printf '%s\n' "${info}" | awk -F':' -v k="${key}" '
    {
      lhs = $1
      gsub(/^[[:space:]]+|[[:space:]]+$/, "", lhs)
      if (lhs == k) {
        sub(/^[^:]*:[[:space:]]*/, "", $0)
        print $0
        exit
      }
    }
  '
}

inspect_darwin_disk() {
  local dev="$1"
  case "${dev}" in
    /dev/rdisk*) dev="/dev/disk${dev#/dev/rdisk}" ;;
  esac
  case "${dev}" in
    /dev/disk[0-9]*) ;;
    *) return 1 ;;
  esac

  local info whole loc virt proto rem media size_line size_bytes labels
  info="$(diskutil info "${dev}" 2>/dev/null)" || return 1

  whole="$(darwin_field "${info}" "Whole")"
  loc="$(darwin_field "${info}" "Device Location")"
  virt="$(darwin_field "${info}" "Virtual")"
  proto="$(darwin_field "${info}" "Protocol")"
  rem="$(darwin_field "${info}" "Removable Media")"

  if [ "${whole}" != "Yes" ] || [ "${loc}" != "External" ] || [ "${virt}" = "Yes" ]; then
    return 1
  fi
  if [ "${proto}" != "USB" ] || [ "${rem}" != "Removable" ]; then
    return 1
  fi

  media="$(darwin_field "${info}" "Device / Media Name")"
  [ -n "${media}" ] || media="USB Storage"

  size_line="$(darwin_field "${info}" "Disk Size")"
  size_bytes="$(printf '%s\n' "${size_line}" | sed -n 's/.*(\([0-9][0-9]*\) Bytes).*/\1/p')"
  [ -n "${size_bytes}" ] || return 1

  labels="$(diskutil list "${dev}" 2>/dev/null | awk 'NR > 2 && $1 ~ /^[1-9][0-9]*:$/ {
    # Extract partition volume name if present (between TYPE and SIZE)
    line = $0
    sub(/^[[:space:]]*[0-9]+:[[:space:]]+/, "", line)
    print line
  }' | tr '\n' ';' | sed 's/;*$//; s/;/ | /g')"
  [ -n "${labels}" ] || labels="(no partitions)"

  CAND_DEVS+=("${dev}")
  CAND_RAW_DEVS+=("/dev/rdisk${dev#/dev/disk}")
  CAND_MODELS+=("${media}")
  CAND_SIZES+=("${size_bytes}")
  CAND_HUMAN_SIZES+=("$(format_bytes_human "${size_bytes}")")
  CAND_LABELS+=("${labels}")
  return 0
}

inspect_linux_disk() {
  local dev="$1"
  [ -b "${dev}" ] || return 1

  local line type tran rm size_bytes model root_src root_pk labels
  line="$(lsblk -dn -b -P -o TYPE,TRAN,RM,SIZE,MODEL "${dev}" 2>/dev/null | head -n 1)" || return 1

  type="$(printf '%s\n' "${line}" | sed -n 's/.*TYPE="\([^"]*\)".*/\1/p')"
  tran="$(printf '%s\n' "${line}" | sed -n 's/.*TRAN="\([^"]*\)".*/\1/p')"
  rm="$(printf '%s\n' "${line}" | sed -n 's/.*RM="\([^"]*\)".*/\1/p')"
  size_bytes="$(printf '%s\n' "${line}" | sed -n 's/.*SIZE="\([^"]*\)".*/\1/p')"
  model="$(printf '%s\n' "${line}" | sed -n 's/.*MODEL="\([^"]*\)".*/\1/p')"

  if [ "${type}" != "disk" ] || [ "${tran}" != "usb" ] || [ "${rm}" != "1" ]; then
    return 1
  fi
  [ -n "${size_bytes}" ] || return 1

  # Never allow targeting the disk hosting /
  root_src="$(findmnt -n -o SOURCE / 2>/dev/null || true)"
  if [ -n "${root_src}" ]; then
    root_pk="$(lsblk -no PKNAME "${root_src}" 2>/dev/null | head -n 1 || true)"
    if [ -n "${root_pk}" ] && [ "/dev/${root_pk}" = "${dev}" ]; then
      return 1
    fi
  fi

  [ -n "${model}" ] || model="USB Storage"
  labels="$(lsblk -n -o NAME,FSTYPE,LABEL,PARTLABEL,SIZE "${dev}" 2>/dev/null | tail -n +2 | tr '\n' ';' | sed 's/;*$//; s/;/ | /g')"
  [ -n "${labels}" ] || labels="(no partitions)"

  CAND_DEVS+=("${dev}")
  CAND_RAW_DEVS+=("${dev}")
  CAND_MODELS+=("${model}")
  CAND_SIZES+=("${size_bytes}")
  CAND_HUMAN_SIZES+=("$(format_bytes_human "${size_bytes}")")
  CAND_LABELS+=("${labels}")
  return 0
}

discover_usb_drives() {
  CAND_DEVS=()
  CAND_RAW_DEVS=()
  CAND_MODELS=()
  CAND_SIZES=()
  CAND_HUMAN_SIZES=()
  CAND_LABELS=()

  if [ -n "${TARGET_DEVICE}" ]; then
    if [ "${OS_NAME}" = "Darwin" ]; then
      if ! inspect_darwin_disk "${TARGET_DEVICE}"; then
        echo "ERROR: '${TARGET_DEVICE}' is not an external, physical, removable USB whole disk." >&2
        exit 1
      fi
    else
      if ! inspect_linux_disk "${TARGET_DEVICE}"; then
        echo "ERROR: '${TARGET_DEVICE}' is not a removable USB whole disk (or hosts /)." >&2
        exit 1
      fi
    fi
    return 0
  fi

  if [ "${OS_NAME}" = "Darwin" ]; then
    local d
    while IFS= read -r d; do
      [ -n "${d}" ] || continue
      inspect_darwin_disk "${d}" || true
    done < <(diskutil list external physical 2>/dev/null | awk '/^\/dev\/disk[0-9]+/ {print $1}')
  else
    local name
    while IFS= read -r name; do
      [ -n "${name}" ] || continue
      inspect_linux_disk "/dev/${name}" || true
    done < <(lsblk -dn -o NAME,TYPE,TRAN,RM 2>/dev/null | awk '$2=="disk" && $3=="usb" && $4=="1" {print $1}')
  fi
}

print_usb_candidates() {
  local count="${#CAND_DEVS[@]}"
  if [ "${count}" -eq 0 ]; then
    echo "No external physical removable USB drives detected."
    return 0
  fi
  echo "Detected external removable USB drive(s):"
  local i
  for i in "${!CAND_DEVS[@]}"; do
    printf '  [%d] %-12s  %-22s  %-10s  %s\n' \
      "$((i + 1))" \
      "${CAND_DEVS[$i]}" \
      "${CAND_MODELS[$i]}" \
      "${CAND_HUMAN_SIZES[$i]}" \
      "${CAND_LABELS[$i]}"
  done
}

# 1) Optional build step
if [ "${DO_BUILD}" -eq 1 ]; then
  if [ "${DRY_RUN}" -eq 1 ]; then
    echo "[dry-run] Would run: LIFERAFT_REBUILD_UKI=1 LIFERAFT_PROFILE=${PROFILE} ${REPO_ROOT}/scripts/build-usb-image.sh ${ARCH}"
  else
    echo "==> Building latest liferaft bare-metal USB image (arch=${ARCH}, profile=${PROFILE})..."
    LIFERAFT_REBUILD_UKI="${LIFERAFT_REBUILD_UKI:-1}" \
    LIFERAFT_PROFILE="${PROFILE}" \
      "${REPO_ROOT}/scripts/build-usb-image.sh" "${ARCH}"
  fi
fi

# 2) Resolve image path
if [ -z "${IMAGE_PATH}" ]; then
  IMAGE_PATH="${REPO_ROOT}/build/${ARCH}/liferaft-usb-${PROFILE}.img"
fi

# 3) Discover USB drives
discover_usb_drives
print_usb_candidates

if [ "${DRY_RUN}" -eq 1 ]; then
  echo ""
  echo "Resolved image: ${IMAGE_PATH}"
  if [ -f "${IMAGE_PATH}" ]; then
    IMG_BYTES="$(file_size_bytes "${IMAGE_PATH}")"
    IMG_SHA="$(sha256_file "${IMAGE_PATH}")"
    echo "Image size:     $(format_bytes_human "${IMG_BYTES}") (${IMG_BYTES} bytes)"
    echo "Image SHA-256:  ${IMG_SHA}"
  else
    echo "Image status:   NOT FOUND (pass --build or run 'make build-usb ARCH=${ARCH}')"
  fi
  exit 0
fi

if [ ! -f "${IMAGE_PATH}" ]; then
  echo "ERROR: USB image not found: ${IMAGE_PATH}" >&2
  echo "       Run with --build or 'make build-usb ARCH=${ARCH}' first." >&2
  exit 1
fi

COUNT="${#CAND_DEVS[@]}"
if [ "${COUNT}" -eq 0 ]; then
  echo "ERROR: Connect an external USB drive and retry (or pass --device)." >&2
  exit 1
fi

SELECTED_IDX=0
if [ "${COUNT}" -gt 1 ]; then
  if [ "${ASSUME_YES}" -eq 1 ]; then
    echo "ERROR: Multiple USB drives detected (${COUNT}); specify --device <path> when using --yes." >&2
    exit 1
  fi
  if [ ! -t 0 ]; then
    echo "ERROR: Multiple USB drives detected (${COUNT}) in non-interactive mode; specify --device <path>." >&2
    exit 1
  fi
  echo ""
  read -r -p "Select USB drive number [1-${COUNT}]: " choice
  if ! [[ "${choice}" =~ ^[0-9]+$ ]] || [ "${choice}" -lt 1 ] || [ "${choice}" -gt "${COUNT}" ]; then
    echo "ERROR: Invalid selection '${choice}'." >&2
    exit 1
  fi
  SELECTED_IDX=$((choice - 1))
fi

SEL_DEV="${CAND_DEVS[$SELECTED_IDX]}"
SEL_RAW="${CAND_RAW_DEVS[$SELECTED_IDX]}"
SEL_MODEL="${CAND_MODELS[$SELECTED_IDX]}"
SEL_SIZE="${CAND_SIZES[$SELECTED_IDX]}"
SEL_HUMAN="${CAND_HUMAN_SIZES[$SELECTED_IDX]}"

IMG_BYTES="$(file_size_bytes "${IMAGE_PATH}")"
IMG_HUMAN="$(format_bytes_human "${IMG_BYTES}")"
IMG_SHA="$(sha256_file "${IMAGE_PATH}")"

if [ "${SEL_SIZE}" -lt "${IMG_BYTES}" ]; then
  echo "ERROR: Target ${SEL_DEV} (${SEL_HUMAN}) is smaller than image ${IMAGE_PATH} (${IMG_HUMAN})." >&2
  exit 1
fi

echo ""
echo "Flash plan:"
echo "  Image:    ${IMAGE_PATH}"
echo "  Size:     ${IMG_HUMAN} (${IMG_BYTES} bytes)"
echo "  SHA-256:  ${IMG_SHA}"
echo "  Target:   ${SEL_DEV} (raw: ${SEL_RAW})"
echo "  Device:   ${SEL_MODEL} (${SEL_HUMAN})"
echo "  Verify:   $([ "${DO_VERIFY}" -eq 1 ] && echo "yes (SHA-256 read-back)" || echo "no")"
echo "  Eject:    $([ "${DO_EJECT}" -eq 1 ] && echo "yes" || echo "no")"
echo ""

if [ "${ASSUME_YES}" -ne 1 ]; then
  if [ ! -t 0 ]; then
    echo "ERROR: Refusing to flash without confirmation in non-interactive shell (pass --yes after verifying --list)." >&2
    exit 1
  fi
  read -r -p "WARNING: This will erase ${SEL_DEV} (${SEL_MODEL}, ${SEL_HUMAN}). Type 'yes' to continue: " confirm
  if [ "${confirm}" != "yes" ]; then
    echo "Aborted."
    exit 1
  fi
fi

# Re-verify target is still an external removable USB whole disk right before writing
if [ "${OS_NAME}" = "Darwin" ]; then
  CAND_DEVS=()
  if ! inspect_darwin_disk "${SEL_DEV}"; then
    echo "ERROR: Safety re-check failed for ${SEL_DEV}; aborting." >&2
    exit 1
  fi
  echo "==> Unmounting ${SEL_DEV}..."
  diskutil unmountDisk "${SEL_DEV}"
  echo "==> Writing ${IMG_HUMAN} to ${SEL_RAW} (sudo required)..."
  sudo dd if="${IMAGE_PATH}" of="${SEL_RAW}" bs=4m status=progress
  sync
else
  CAND_DEVS=()
  if ! inspect_linux_disk "${SEL_DEV}"; then
    echo "ERROR: Safety re-check failed for ${SEL_DEV}; aborting." >&2
    exit 1
  fi
  echo "==> Unmounting any mounted partitions on ${SEL_DEV}..."
  while IFS= read -r mp; do
    [ -n "${mp}" ] || continue
    sudo umount "${mp}"
  done < <(lsblk -nr -o MOUNTPOINT "${SEL_DEV}" | awk 'NF > 0')
  echo "==> Writing ${IMG_HUMAN} to ${SEL_RAW} (sudo required)..."
  sudo dd if="${IMAGE_PATH}" of="${SEL_RAW}" bs=4M status=progress conv=fsync
  sync
fi

if [ "${DO_VERIFY}" -eq 1 ]; then
  echo "==> Verifying ${IMG_BYTES} bytes read back from ${SEL_RAW}..."
  if [ $((IMG_BYTES % 1048576)) -eq 0 ]; then
    IMG_MIB=$((IMG_BYTES / 1048576))
    if [ "${OS_NAME}" = "Darwin" ]; then
      READ_SHA="$(sudo dd if="${SEL_RAW}" bs=1m count="${IMG_MIB}" status=none | sha256_stream)"
    else
      READ_SHA="$(sudo dd if="${SEL_RAW}" bs=1M count="${IMG_MIB}" status=none | sha256_stream)"
    fi
  else
    IMG_MIB=$(((IMG_BYTES + 1048575) / 1048576))
    if [ "${OS_NAME}" = "Darwin" ]; then
      READ_SHA="$(sudo dd if="${SEL_RAW}" bs=1m count="${IMG_MIB}" status=none | head -c "${IMG_BYTES}" | sha256_stream)"
    else
      READ_SHA="$(sudo dd if="${SEL_RAW}" bs=1M count="${IMG_MIB}" status=none | head -c "${IMG_BYTES}" | sha256_stream)"
    fi
  fi

  if [ "${READ_SHA}" != "${IMG_SHA}" ]; then
    echo "ERROR: SHA-256 verification FAILED!" >&2
    echo "  Expected: ${IMG_SHA}" >&2
    echo "  Readback: ${READ_SHA}" >&2
    exit 1
  fi
  echo "  [OK] Verified SHA-256 matches: ${READ_SHA}"
fi

if [ "${DO_EJECT}" -eq 1 ]; then
  echo "==> Ejecting ${SEL_DEV}..."
  if [ "${OS_NAME}" = "Darwin" ]; then
    diskutil eject "${SEL_DEV}"
  else
    sync
    if command -v eject >/dev/null 2>&1; then
      sudo eject "${SEL_DEV}" || true
    fi
  fi
fi

echo "==> Done! ${SEL_DEV} (${SEL_MODEL}) is flashed and ready to boot."
