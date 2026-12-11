#!/usr/bin/env bash
set -euo pipefail

# End-to-end QEMU UEFI virtual target smoke test for liferaft-arch-kexec.
#
# Usage:
#   scripts/test-qemu-kexec.sh <generic|talos> [aarch64|x86_64]

TARGET="${1:-generic}"
ARCH="${2:-aarch64}"
TALOS_VERSION="${TALOS_VERSION:-v1.9.5}"
PORT="${MOCK_SMEE_PORT:-18080}"
TIMEOUT_SECS="${QEMU_TEST_TIMEOUT:-120}"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILD_DIR="${REPO_ROOT}/build/${ARCH}"
LOG_DIR="${BUILD_DIR}/test-logs"
mkdir -p "${LOG_DIR}"

SERIAL_LOG="${LOG_DIR}/kexec-${TARGET}.serial.log"
SMEE_LOG="${LOG_DIR}/kexec-${TARGET}.smee.log"
rm -f "${SERIAL_LOG}" "${SMEE_LOG}"

if [ "${TARGET}" = "talos" ]; then
  TALOS_ARCH="arm64"
  [ "${ARCH}" = "x86_64" ] && TALOS_ARCH="amd64"
  ASSET_DIR="${REPO_ROOT}/.cache/talos/${TALOS_VERSION}"
  mkdir -p "${ASSET_DIR}"
  for artifact in "vmlinuz-${TALOS_ARCH}" "initramfs-${TALOS_ARCH}.xz"; do
    if [ ! -f "${ASSET_DIR}/${artifact}" ]; then
      echo "==> Downloading Talos ${TALOS_VERSION} ${artifact}..."
      curl -fL --retry 3 -o "${ASSET_DIR}/${artifact}.tmp" \
        "https://github.com/siderolabs/talos/releases/download/${TALOS_VERSION}/${artifact}"
      mv -f "${ASSET_DIR}/${artifact}.tmp" "${ASSET_DIR}/${artifact}"
    fi
  done
  EXPECTED_MARKER="this machine is reachable at|entering maintenance mode|\[talos\] machine is running in maintenance mode"
  MEM="3072"
else
  ASSET_DIR="${BUILD_DIR}"
  EXPECTED_MARKER="\[GENERIC-LINUX\] KEXEC_BOOT_SUCCESS"
  MEM="${QEMU_MEM:-2048}"
fi

if [ ! -f "${BUILD_DIR}/disk.raw" ]; then
  echo "Missing ${BUILD_DIR}/disk.raw — run build-uki.sh and build-esp-disk.sh first" >&2
  exit 1
fi

echo "==> Starting mock Smee server (target=${TARGET}, arch=${ARCH}, port=${PORT})..."
python3 "${REPO_ROOT}/tools/qemu/mock-smee.py" \
  --target "${TARGET}" \
  --arch "${ARCH}" \
  --asset-dir "${ASSET_DIR}" \
  --port "${PORT}" >"${SMEE_LOG}" 2>&1 &
SMEE_PID=$!

# shellcheck source=scripts/lib/qemu-common.sh
# shellcheck disable=SC1091
source "${REPO_ROOT}/scripts/lib/qemu-common.sh"

QEMU_PID=""
cleanup() {
  qemu_stop_pid "${QEMU_PID}"
  qemu_stop_pid "${SMEE_PID}"
}
trap cleanup EXIT

sleep 1
if ! kill -0 "${SMEE_PID}" 2>/dev/null; then
  echo "Mock Smee failed to start:" >&2
  cat "${SMEE_LOG}" >&2
  exit 1
fi

echo "==> Booting QEMU UEFI virtual target (${ARCH}, mem=${MEM}M, timeout=${TIMEOUT_SECS}s)..."
"${REPO_ROOT}/scripts/qemu-run.sh" \
  --arch "${ARCH}" \
  --disk "${BUILD_DIR}/disk.raw" \
  --mem "${MEM}" \
  --serial-log "${SERIAL_LOG}" >/dev/null 2>&1 &
QEMU_PID=$!

START_TS="$(date +%s)"
PASSED=0
while true; do
  NOW_TS="$(date +%s)"
  ELAPSED=$((NOW_TS - START_TS))

  if [ -f "${SERIAL_LOG}" ] && grep -Eiq "${EXPECTED_MARKER}" "${SERIAL_LOG}"; then
    PASSED=1
    echo "==> PASS (${TARGET}/${ARCH}) in ${ELAPSED}s!"
    break
  fi

  if [ -f "${SERIAL_LOG}" ] && grep -Fq "[LIFERAFT] ERROR" "${SERIAL_LOG}"; then
    echo "==> FAIL: liferaft reported error after ${ELAPSED}s" >&2
    break
  fi

  if [ "${ELAPSED}" -ge "${TIMEOUT_SECS}" ]; then
    echo "==> TIMEOUT after ${ELAPSED}s waiting for marker: ${EXPECTED_MARKER}" >&2
    break
  fi

  if ! kill -0 "${QEMU_PID}" 2>/dev/null; then
    sleep 1
    if [ -f "${SERIAL_LOG}" ] && grep -Eiq "${EXPECTED_MARKER}" "${SERIAL_LOG}"; then
      PASSED=1
      echo "==> PASS (${TARGET}/${ARCH}) in ${ELAPSED}s (VM exited cleanly)!"
    else
      echo "==> FAIL: QEMU exited after ${ELAPSED}s without expected marker" >&2
    fi
    break
  fi

  sleep 1
done

echo "--- Key Serial Markers (${SERIAL_LOG}) ---"
grep -E "\[LIFERAFT\]|\[GENERIC-LINUX\]|Linux version|talos|machined|maintenance" "${SERIAL_LOG}" | head -n 40 || true
echo "--- Mock Smee Log (${SMEE_LOG}) ---"
cat "${SMEE_LOG}" || true

if [ "${PASSED}" -ne 1 ]; then
  echo "--- Tail of Serial Log ---" >&2
  tail -n 60 "${SERIAL_LOG}" >&2 || true
  exit 1
fi
