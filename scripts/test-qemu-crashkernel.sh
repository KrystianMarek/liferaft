#!/usr/bin/env bash
set -euo pipefail

# End-to-end QEMU UEFI crash-kernel recovery & two-tier crash upload test.
#
# Proves:
#   UEFI -> liferaft UKI -> mock Smee iPXE -> kexec -> Target OS (crashkernel=...)
#   -> liferaft-crashloader extracts ESP UKI + enriched crash-context overlay -> KEXEC_FILE_ON_CRASH
#   -> real kernel panic (sysrq c) -> crashkernel jump -> liferaft UKI (mode=crash)
#   -> /proc/vmcore ELF valid + VMCOREINFO + makedumpfile --dump-dmesg on GET /v1/diagnostics/crash
#   -> Tier 1 POST /v1/crashes + zero-disk streaming Tier 2 PUT /v1/crashes/{id}/vmcore (makedumpfile -F)
#      + POST /v1/crashes/{id}/vmcore/commit (verified SHA-256) against mock collector on 10.0.2.2
#   -> GET /v1/status & GET /v1/crash report uploaded state + dev SSH reachable + token never logged
#
# Usage:
#   scripts/test-qemu-crashkernel.sh <generic|talos> [aarch64|x86_64] [crashkernel_size]

TARGET="${1:-generic}"
ARCH="${2:-aarch64}"
CRASHKERNEL="${3:-256M}"
PORT="${MOCK_SMEE_PORT:-18080}"
COLLECTOR_PORT="${MOCK_COLLECTOR_PORT:-18090}"
COLLECTOR_TOKEN="${MOCK_COLLECTOR_TOKEN:-qemu-crash-drill-token-secret-42}"
API_PORT="${QEMU_API_PORT:-18444}"
SSH_PORT="${QEMU_SSH_PORT:-2224}"
TIMEOUT_SECS="${QEMU_TEST_TIMEOUT:-180}"
UPLOAD_TIMEOUT_SECS="${QEMU_UPLOAD_TIMEOUT:-120}"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILD_DIR="${REPO_ROOT}/build/${ARCH}"
LOG_DIR="${BUILD_DIR}/test-logs"
mkdir -p "${LOG_DIR}"

SERIAL_LOG="${LOG_DIR}/crash-${TARGET}-${CRASHKERNEL}.serial.log"
SMEE_LOG="${LOG_DIR}/crash-${TARGET}-${CRASHKERNEL}.smee.log"
COLLECTOR_LOG="${LOG_DIR}/crash-${TARGET}-${CRASHKERNEL}.collector.log"
COLLECTOR_STATE="${LOG_DIR}/crash-${TARGET}-${CRASHKERNEL}.collector.state.json"
CRASH_JSON="${LOG_DIR}/crash-${TARGET}-${CRASHKERNEL}.diagnostics.json"
CRASH_COMBINED_JSON="${LOG_DIR}/crash-${TARGET}-${CRASHKERNEL}.crash.json"
TEMP_DISK="${LOG_DIR}/crash-${TARGET}-${CRASHKERNEL}.disk.raw"
rm -f "${SERIAL_LOG}" "${SMEE_LOG}" "${COLLECTOR_LOG}" "${COLLECTOR_STATE}" "${CRASH_JSON}" "${CRASH_COMBINED_JSON}" "${TEMP_DISK}"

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

# shellcheck source=scripts/lib/qemu-common.sh
# shellcheck disable=SC1091
source "${REPO_ROOT}/scripts/lib/qemu-common.sh"

DOCKER_PLATFORM="$(qemu_resolve_docker_platform "${ARCH}")"
BUILDER_IMAGE="liferaft-builder:${ARCH}"

echo "==> Preparing temporary ESP disk copy with crash-collector config (${TEMP_DISK})..."
cp -f "${BUILD_DIR}/disk.raw" "${TEMP_DISK}"

TMP_CFG_DIR="$(mktemp -d "${LOG_DIR}/esp-cfg.XXXXXX")"
cat > "${TMP_CFG_DIR}/config.env" <<EOF
LIFERAFT_NODE_NAME=qemu-crash-${ARCH}
LIFERAFT_CRASH_COLLECTOR_URL=http://10.0.2.2:${COLLECTOR_PORT}
LIFERAFT_CRASH_UPLOAD_TIER2=1
LIFERAFT_CRASH_AUTO_REBOOT=never
EOF
printf '%s\n' "${COLLECTOR_TOKEN}" > "${TMP_CFG_DIR}/crash-collector.token"

if command -v mcopy >/dev/null 2>&1 && command -v mmd >/dev/null 2>&1; then
  mmd -D s -i "${TEMP_DISK}@@1048576" ::/liferaft 2>/dev/null || true
  mcopy -o -i "${TEMP_DISK}@@1048576" "${TMP_CFG_DIR}/config.env" ::/liferaft/config.env
  mcopy -o -i "${TEMP_DISK}@@1048576" "${TMP_CFG_DIR}/crash-collector.token" ::/liferaft/crash-collector.token
else
  docker run --rm \
    --platform "${DOCKER_PLATFORM}" \
    -v "${REPO_ROOT}:/workspace" \
    -w /workspace \
    "${BUILDER_IMAGE}" \
    bash -euo pipefail -c "
      mmd -D s -i '${TEMP_DISK#"${REPO_ROOT}/"}@@1048576' ::/liferaft 2>/dev/null || true
      mcopy -o -i '${TEMP_DISK#"${REPO_ROOT}/"}@@1048576' '${TMP_CFG_DIR#"${REPO_ROOT}/"}/config.env' ::/liferaft/config.env
      mcopy -o -i '${TEMP_DISK#"${REPO_ROOT}/"}@@1048576' '${TMP_CFG_DIR#"${REPO_ROOT}/"}/crash-collector.token' ::/liferaft/crash-collector.token
    "
fi
rm -rf "${TMP_CFG_DIR}"

echo "==> Starting mock crash-collector server (port=${COLLECTOR_PORT})..."
python3 "${REPO_ROOT}/tools/qemu/mock-crash-collector.py" \
  --port "${COLLECTOR_PORT}" \
  --expected-token "${COLLECTOR_TOKEN}" \
  --recommended-action hold \
  --state-file "${COLLECTOR_STATE}" >"${COLLECTOR_LOG}" 2>&1 &
COLLECTOR_PID=$!

echo "==> Starting mock Smee server (target=${TARGET}, arch=${ARCH}, crashkernel=${CRASHKERNEL}, port=${PORT})..."
python3 "${REPO_ROOT}/tools/qemu/mock-smee.py" \
  --target "${TARGET}" \
  --arch "${ARCH}" \
  --asset-dir "${ASSET_DIR}" \
  --port "${PORT}" \
  "${EXTRA_SMEE_ARGS[@]}" >"${SMEE_LOG}" 2>&1 &
SMEE_PID=$!

QEMU_PID=""
cleanup() {
  qemu_stop_pid "${QEMU_PID}"
  qemu_stop_pid "${SMEE_PID}"
  qemu_stop_pid "${COLLECTOR_PID}"
  rm -f "${TEMP_DISK}"
}
trap cleanup EXIT

sleep 1
if ! kill -0 "${COLLECTOR_PID}" 2>/dev/null; then
  echo "Mock crash collector failed to start:" >&2
  cat "${COLLECTOR_LOG}" >&2
  exit 1
fi
if ! kill -0 "${SMEE_PID}" 2>/dev/null; then
  echo "Mock Smee failed to start:" >&2
  cat "${SMEE_LOG}" >&2
  exit 1
fi

echo "==> Booting QEMU UEFI virtual target (${ARCH}, mem=${MEM}M, crashkernel=${CRASHKERNEL}, timeout=${TIMEOUT_SECS}s)..."
"${REPO_ROOT}/scripts/qemu-run.sh" \
  --arch "${ARCH}" \
  --disk "${TEMP_DISK}" \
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
  echo "==> Waiting up to ${UPLOAD_TIMEOUT_SECS}s for Tier 1 + Tier 2 crash upload to complete..."
  UP_START="$(date +%s)"
  UPLOAD_DONE=0
  UP_STATE=""
  while true; do
    UP_ELAPSED=$(( $(date +%s) - UP_START ))
    if curl -fsS --max-time 10 "http://127.0.0.1:${API_PORT}/v1/diagnostics/crash" >"${CRASH_JSON}" 2>/dev/null; then
      UP_STATE="$(python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print((d.get("upload") or {}).get("state",""))' "${CRASH_JSON}" 2>/dev/null || true)"
      if [ "${UP_STATE}" = "uploaded" ]; then
        UPLOAD_DONE=1
        echo "==> Crash upload reached state=uploaded in ${UP_ELAPSED}s!"
        break
      fi
      if [ "${UP_STATE}" = "failed" ]; then
        echo "==> FAIL: crash upload reached state=failed after ${UP_ELAPSED}s" >&2
        cat "${CRASH_JSON}" >&2 || true
        break
      fi
    fi
    if [ "${UP_ELAPSED}" -ge "${UPLOAD_TIMEOUT_SECS}" ]; then
      echo "==> TIMEOUT after ${UP_ELAPSED}s waiting for crash upload state=uploaded (last=${UP_STATE:-none})" >&2
      break
    fi
    sleep 1
  done

  if [ "${UPLOAD_DONE}" -eq 1 ]; then
    echo "==> Verifying live crash diagnostics HTTP API (127.0.0.1:${API_PORT}), mock collector state, and dev SSH (127.0.0.1:${SSH_PORT})..."
    STATUS_JSON="$(curl -fsS --max-time 10 "http://127.0.0.1:${API_PORT}/v1/status")"
    curl -fsS --max-time 10 "http://127.0.0.1:${API_PORT}/v1/crash" >"${CRASH_COMBINED_JSON}"
    python3 - "${CRASH_JSON}" "${CRASH_COMBINED_JSON}" "${STATUS_JSON}" "${COLLECTOR_STATE}" "${SSH_PORT}" "${ARCH}" <<'PY'
import json, socket, sys

diag = json.load(open(sys.argv[1]))
combined = json.load(open(sys.argv[2]))
status = json.loads(sys.argv[3])
collector = json.load(open(sys.argv[4]))
ssh_port = int(sys.argv[5])
arch = sys.argv[6]

upload = diag.get("upload") or {}
vmcoreinfo = diag.get("vmcoreinfo") or ""
vmcore_dmesg = diag.get("vmcore_dmesg") or ""
ctx = diag.get("crash_context") or {}

print(f"  status.boot_mode   = {status.get('boot_mode')}")
print(f"  status.state       = {status.get('state')}")
print(f"  vmcore_present     = {diag.get('vmcore_present')}")
print(f"  vmcore_bytes       = {diag.get('vmcore_bytes')}")
print(f"  vmcore_elf_valid   = {diag.get('vmcore_elf_valid')}")
print(f"  vmcoreinfo_bytes   = {len(vmcoreinfo)}")
print(f"  vmcore_dmesg_bytes = {len(vmcore_dmesg)}")
print(f"  crash_context      = {json.dumps(ctx)}")
print(f"  upload             = {json.dumps(upload)}")

assert status.get("boot_mode") == "crash", f"expected boot_mode=crash, got {status}"
assert "vmcore_dmesg" not in (status.get("crash_report") or {}), "GET /v1/status must omit vmcore_dmesg"
assert "vmcoreinfo" not in (status.get("crash_report") or {}), "GET /v1/status must omit vmcoreinfo"
assert (status.get("crash_upload") or {}).get("state") == "uploaded", f"expected status.crash_upload.state=uploaded, got {status.get('crash_upload')}"
assert combined.get("bootMode") == "crash", f"expected /v1/crash bootMode=crash, got {combined}"
assert (combined.get("upload") or {}).get("state") == "uploaded", "expected /v1/crash upload.state=uploaded"

assert diag.get("vmcore_present") is True, "expected vmcore_present=true"
assert diag.get("vmcore_bytes", 0) > 0, "expected vmcore_bytes > 0"
assert diag.get("vmcore_elf_valid") is True, "expected vmcore_elf_valid=true"
assert "OSRELEASE=" in vmcoreinfo, f"expected OSRELEASE= in vmcoreinfo, got {vmcoreinfo[:200]!r}"
assert len(vmcore_dmesg) > 0, "expected non-empty vmcore_dmesg from makedumpfile --dump-dmesg"
assert ("sysrq" in vmcore_dmesg.lower() or "kernel panic" in vmcore_dmesg.lower()), (
    f"expected panic/sysrq trace in vmcore_dmesg tail: {vmcore_dmesg[-400:]!r}"
)

assert ctx.get("armed_by") == "liferaft-crashloader", f"unexpected crash_context: {ctx}"
assert ctx.get("kernel_release"), f"expected kernel_release in crash_context: {ctx}"
assert ctx.get("kernel_version"), f"expected kernel_version in crash_context: {ctx}"

assert upload.get("state") == "uploaded", f"unexpected upload state: {upload}"
assert upload.get("tier1Sent") is True, f"expected tier1Sent=true: {upload}"
assert upload.get("tier2BytesSent", 0) > 0, f"expected tier2BytesSent > 0: {upload}"
assert len(upload.get("tier2Sha256") or "") == 64, f"expected 64-hex tier2Sha256: {upload}"
assert upload.get("recommendedAction") == "hold", f"expected recommendedAction=hold: {upload}"

# Verify mock collector received exact Tier 1 + Tier 2 stream + SHA-256 commit
assert collector.get("auth_failures") == 0, f"unexpected auth failures: {collector}"
assert collector.get("tier1_count") == 1, f"expected tier1_count=1, got {collector}"
crash_id = upload["crashId"]
rec = (collector.get("crashes") or {}).get(crash_id)
assert rec is not None, f"crash {crash_id} missing from collector state: {collector}"
assert rec.get("auth_ok") is True, f"expected auth_ok=True: {rec}"
assert rec.get("expect_tier2") is True, f"expected expect_tier2=True: {rec}"
assert rec.get("vmcoreinfo_bytes", 0) > 0, f"collector missing vmcoreinfo: {rec}"
assert rec.get("dmesg_crashed_bytes", 0) > 0, f"collector missing dmesg_crashed: {rec}"
assert (rec.get("crash_context") or {}).get("host") == f"qemu-crash-{arch}", f"unexpected collector host: {rec.get('crash_context')}"
assert rec.get("tier2_received") is True, f"collector missing tier2 stream: {rec}"
assert rec.get("tier2_magic_makedumpfile") is True, f"expected makedumpfile flattened magic, got {rec.get('tier2_magic_hex')}"
assert rec.get("tier2_committed") is True, f"collector missing tier2 commit: {rec}"
assert rec.get("tier2_sha256") == upload.get("tier2Sha256"), (
    f"SHA-256 mismatch: collector={rec.get('tier2_sha256')} agent={upload.get('tier2Sha256')}"
)
print(f"  collector_tier2    = bytes={rec.get('tier2_bytes')} sha256={rec.get('tier2_sha256')} magic_ok=True committed=True")

s = socket.create_connection(("127.0.0.1", ssh_port), timeout=5)
banner = s.recv(128).decode("utf-8", errors="replace").strip().splitlines()[0]
s.close()
print(f"  dev_ssh_banner     = {banner}")
assert banner.startswith("SSH-2.0-dropbear"), f"unexpected SSH banner: {banner}"
PY
    if ! grep -Fq "sysrq: Trigger a crash" "${SERIAL_LOG}"; then
      echo "==> FAIL: crash recovery was NOT triggered by expected sysrq panic!" >&2
    elif grep -Fq "${COLLECTOR_TOKEN}" "${SERIAL_LOG}"; then
      echo "==> FAIL: secret crash-collector token leaked into serial log!" >&2
    elif [ "${TARGET}" = "talos" ] && ! grep -Fq "[LIFERAFT-CRASHLOADER] VERIFIED_ARMED_IN_USERSPACE" "${SERIAL_LOG}"; then
      echo "==> FAIL: Talos userspace did not verify armed crash kernel before panic!" >&2
    else
      PASSED=1
      echo "==> PASS (crash/${TARGET}/${ARCH}, crashkernel=${CRASHKERNEL}) in ${ELAPSED}s!"
    fi
  fi
fi

echo "--- Key Serial Markers (${SERIAL_LOG}) ---"
grep -E "\[LIFERAFT\]|\[LIFERAFT-CRASHLOADER\]|\[GENERIC-LINUX\]|crashkernel|Reserving|Kernel panic|sysrq|Linux version" "${SERIAL_LOG}" | head -n 60 || true
echo "--- Mock Collector Log (${COLLECTOR_LOG}) ---"
cat "${COLLECTOR_LOG}" || true
echo "--- Mock Smee Log (${SMEE_LOG}) ---"
cat "${SMEE_LOG}" || true

if [ "${PASSED}" -ne 1 ]; then
  echo "--- Tail of Serial Log ---" >&2
  tail -n 60 "${SERIAL_LOG}" >&2 || true
  exit 1
fi
