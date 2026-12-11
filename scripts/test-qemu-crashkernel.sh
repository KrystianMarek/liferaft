#!/usr/bin/env bash
set -euo pipefail

# End-to-end QEMU UEFI crash-kernel recovery test (liferaft-arch-crashkernel).
#
# Proves:
#   UEFI -> liferaft UKI -> mock Smee iPXE -> kexec -> Target OS (crashkernel=...)
#   -> liferaft-crashloader extracts ESP UKI + dynamic cpio overlay -> KEXEC_FILE_ON_CRASH
#   -> real kernel panic (sysrq c) -> crashkernel jump -> liferaft UKI (mode=crash)
#   -> /proc/vmcore ELF valid + GET /v1/diagnostics/crash + dev SSH reachable
#
# Usage:
#   scripts/test-qemu-crashkernel.sh <generic|talos> [aarch64|x86_64] [crashkernel_size]

TARGET="${1:-generic}"
ARCH="${2:-aarch64}"
CRASHKERNEL="${3:-256M}"
PORT="${MOCK_SMEE_PORT:-18080}"
API_PORT="${QEMU_API_PORT:-18444}"
SSH_PORT="${QEMU_SSH_PORT:-2224}"
TIMEOUT_SECS="${QEMU_TEST_TIMEOUT:-180}"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILD_DIR="${REPO_ROOT}/build/${ARCH}"
LOG_DIR="${BUILD_DIR}/test-logs"
mkdir -p "${LOG_DIR}"

SERIAL_LOG="${LOG_DIR}/crash-${TARGET}-${CRASHKERNEL}.serial.log"
SMEE_LOG="${LOG_DIR}/crash-${TARGET}-${CRASHKERNEL}.smee.log"
CRASH_JSON="${LOG_DIR}/crash-${TARGET}-${CRASHKERNEL}.diagnostics.json"
rm -f "${SERIAL_LOG}" "${SMEE_LOG}" "${CRASH_JSON}"

EXTRA_SMEE_ARGS=(--crashkernel "${CRASHKERNEL}" --crash-test)

if [ "${TARGET}" = "talos" ]; then
  TALOS_ARCH="arm64"
  [ "${ARCH}" = "x86_64" ] && TALOS_ARCH="amd64"
  ASSET_DIR="${BUILD_DIR}/talos-crash"
  if [ ! -f "${ASSET_DIR}/initramfs-${TALOS_ARCH}-crash.xz" ]; then
    echo "Missing ${ASSET_DIR}/initramfs-${TALOS_ARCH}-crash.xz — run scripts/build-talos-crash-initrd.sh ${ARCH} first" >&2
    exit 1
  fi
  EXTRA_SMEE_ARGS+=(--initrd-override "initramfs-${TALOS_ARCH}-crash.xz")
  MEM="${QEMU_MEM:-3072}"
else
  ASSET_DIR="${BUILD_DIR}"
  MEM="${QEMU_MEM:-2048}"
fi

if [ ! -f "${BUILD_DIR}/disk.raw" ]; then
  echo "Missing ${BUILD_DIR}/disk.raw — run build-uki.sh and build-esp-disk.sh first" >&2
  exit 1
fi

echo "==> Starting mock Smee server (target=${TARGET}, arch=${ARCH}, crashkernel=${CRASHKERNEL}, port=${PORT})..."
python3 "${REPO_ROOT}/tools/qemu/mock-smee.py" \
  --target "${TARGET}" \
  --arch "${ARCH}" \
  --asset-dir "${ASSET_DIR}" \
  --port "${PORT}" \
  "${EXTRA_SMEE_ARGS[@]}" >"${SMEE_LOG}" 2>&1 &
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

echo "==> Booting QEMU UEFI virtual target (${ARCH}, mem=${MEM}M, crashkernel=${CRASHKERNEL}, timeout=${TIMEOUT_SECS}s)..."
"${REPO_ROOT}/scripts/qemu-run.sh" \
  --arch "${ARCH}" \
  --disk "${BUILD_DIR}/disk.raw" \
  --mem "${MEM}" \
  --ssh-port "${SSH_PORT}" \
  --api-port "${API_PORT}" \
  --serial-log "${SERIAL_LOG}" >/dev/null 2>&1 &
QEMU_PID=$!

START_TS="$(date +%s)"
REACHED_CRASH=0
while true; do
  NOW_TS="$(date +%s)"
  ELAPSED=$((NOW_TS - START_TS))

  if [ -f "${SERIAL_LOG}" ] && grep -Fq "[LIFERAFT] CRASH_RECOVERY_READY" "${SERIAL_LOG}"; then
    REACHED_CRASH=1
    echo "==> Reached CRASH_RECOVERY_READY (${TARGET}/${ARCH}, crashkernel=${CRASHKERNEL}) in ${ELAPSED}s!"
    break
  fi

  if [ -f "${SERIAL_LOG}" ] && grep -Fq "[LIFERAFT-CRASHLOADER] ERROR" "${SERIAL_LOG}"; then
    echo "==> FAIL: liferaft-crashloader reported error after ${ELAPSED}s" >&2
    break
  fi

  if [ -f "${SERIAL_LOG}" ] && grep -Fq "[LIFERAFT] ERROR" "${SERIAL_LOG}"; then
    echo "==> FAIL: liferaft reported error after ${ELAPSED}s" >&2
    break
  fi

  if [ "${ELAPSED}" -ge "${TIMEOUT_SECS}" ]; then
    echo "==> TIMEOUT after ${ELAPSED}s waiting for [LIFERAFT] CRASH_RECOVERY_READY" >&2
    break
  fi

  if ! kill -0 "${QEMU_PID}" 2>/dev/null; then
    echo "==> FAIL: QEMU exited after ${ELAPSED}s before CRASH_RECOVERY_READY" >&2
    break
  fi

  sleep 1
done

PASSED=0
if [ "${REACHED_CRASH}" -eq 1 ]; then
  sleep 1
  echo "==> Verifying live crash diagnostics HTTP API (127.0.0.1:${API_PORT}) and dev SSH (127.0.0.1:${SSH_PORT})..."
  if curl -fsS --max-time 10 "http://127.0.0.1:${API_PORT}/v1/diagnostics/crash" >"${CRASH_JSON}"; then
    STATUS_JSON="$(curl -fsS --max-time 10 "http://127.0.0.1:${API_PORT}/v1/status")"
    python3 - "${CRASH_JSON}" "${STATUS_JSON}" "${SSH_PORT}" <<'PY'
import json, socket, sys

diag = json.load(open(sys.argv[1]))
status = json.loads(sys.argv[2])
ssh_port = int(sys.argv[3])

print(f"  status.boot_mode   = {status.get('boot_mode')}")
print(f"  status.state       = {status.get('state')}")
print(f"  vmcore_present     = {diag.get('vmcore_present')}")
print(f"  vmcore_bytes       = {diag.get('vmcore_bytes')}")
print(f"  vmcore_elf_valid   = {diag.get('vmcore_elf_valid')}")
print(f"  crash_context      = {json.dumps(diag.get('crash_context'))}")

assert status.get("boot_mode") == "crash", f"expected boot_mode=crash, got {status}"
assert diag.get("vmcore_present") is True, "expected vmcore_present=true"
assert diag.get("vmcore_bytes", 0) > 0, "expected vmcore_bytes > 0"
assert diag.get("vmcore_elf_valid") is True, "expected vmcore_elf_valid=true"
ctx = diag.get("crash_context") or {}
assert ctx.get("armed_by") == "liferaft-crashloader", f"unexpected crash_context: {ctx}"

s = socket.create_connection(("127.0.0.1", ssh_port), timeout=5)
banner = s.recv(128).decode("utf-8", errors="replace").strip().splitlines()[0]
s.close()
print(f"  dev_ssh_banner     = {banner}")
assert banner.startswith("SSH-2.0-dropbear"), f"unexpected SSH banner: {banner}"
PY
    if ! grep -Fq "sysrq: Trigger a crash" "${SERIAL_LOG}"; then
      echo "==> FAIL: crash recovery was NOT triggered by expected sysrq panic!" >&2
    elif [ "${TARGET}" = "talos" ] && ! grep -Fq "[LIFERAFT-CRASHLOADER] VERIFIED_ARMED_IN_USERSPACE" "${SERIAL_LOG}"; then
      echo "==> FAIL: Talos userspace did not verify armed crash kernel before panic!" >&2
    else
      PASSED=1
      echo "==> PASS (crash/${TARGET}/${ARCH}, crashkernel=${CRASHKERNEL}) in ${ELAPSED}s!"
    fi
  else
    echo "==> FAIL: could not fetch /v1/diagnostics/crash from 127.0.0.1:${API_PORT}" >&2
  fi
fi

echo "--- Key Serial Markers (${SERIAL_LOG}) ---"
grep -E "\[LIFERAFT\]|\[LIFERAFT-CRASHLOADER\]|\[GENERIC-LINUX\]|crashkernel|Reserving|Kernel panic|sysrq|Linux version" "${SERIAL_LOG}" | head -n 50 || true
echo "--- Mock Smee Log (${SMEE_LOG}) ---"
cat "${SMEE_LOG}" || true

if [ "${PASSED}" -ne 1 ]; then
  echo "--- Tail of Serial Log ---" >&2
  tail -n 60 "${SERIAL_LOG}" >&2 || true
  exit 1
fi
