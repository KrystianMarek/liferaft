#!/usr/bin/env bash
set -euo pipefail

# End-to-end QEMU UEFI verification of Stage 1 (liferaft-boot-target):
#   1. Malformed JSON, empty body, empty object, and unknown fields on
#      POST /v1/boot/kexec all return HTTP 400 (no silent default ipxeUrl fallback).
#   2. Unreachable iPXE attempt transitions GET /v1/boot/status to phase="failed"
#      with an observed error message.
#   3. Provision Partition 2 (LIFERAFT-BOOT, ext4) while preserving Partition 1 ESP.
#   4. Stage generic Linux kernel+initrd+cmdline onto LIFERAFT-BOOT via
#      POST /v1/boot/target/stage (preview -> confirm=true + state_digest)
#      while verifying Partition 1 ESP raw SHA-256 is bit-for-bit unchanged.
#   5. Shut down mock iPXE server completely (offline / allowPXE=false).
#   6. Reject wrong expectedManifestSha256 (observed phase="failed").
#   7. Boot verified local workload offline with pinned expectedManifestSha256
#      and observe generic Linux kernel boot cleanly via kexec.
#
# Usage:
#   scripts/test-qemu-boot-target.sh [aarch64|x86_64]

ARCH="${1:-aarch64}"
API_PORT="${QEMU_API_PORT:-18447}"
SSH_PORT="${QEMU_SSH_PORT:-12226}"
SMEE_PORT="${MOCK_SMEE_PORT:-18084}"
TIMEOUT_SECS="${QEMU_TEST_TIMEOUT:-150}"

case "${ARCH}" in
  aarch64) DOCKER_PLATFORM="linux/arm64" ;;
  x86_64) DOCKER_PLATFORM="linux/amd64" ;;
  *)
    echo "Unsupported ARCH: ${ARCH} (expected aarch64 or x86_64)" >&2
    exit 1
    ;;
esac

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILD_DIR="${REPO_ROOT}/build/${ARCH}"
LOG_DIR="${BUILD_DIR}/test-logs"
mkdir -p "${LOG_DIR}"

DISK_IMG="${BUILD_DIR}/disk-boot-target.raw"
SERIAL_LOG="${LOG_DIR}/boot-target-${ARCH}.log"
SMEE_LOG="${LOG_DIR}/boot-target-smee-${ARCH}.log"
RESP_FILE="${LOG_DIR}/boot-target-resp.json"

QEMU_PID=""
SMEE_PID=""

stop_qemu() {
  if [ -n "${QEMU_PID}" ]; then
    kill "${QEMU_PID}" 2>/dev/null || true
    wait "${QEMU_PID}" 2>/dev/null || true
    QEMU_PID=""
  fi
}

stop_smee() {
  if [ -n "${SMEE_PID}" ]; then
    kill "${SMEE_PID}" 2>/dev/null || true
    wait "${SMEE_PID}" 2>/dev/null || true
    SMEE_PID=""
  fi
}

cleanup() {
  stop_qemu
  stop_smee
}
trap cleanup EXIT

wait_for_marker() {
  local log_file="$1"
  local pattern="$2"
  local label="$3"
  local start_ts
  start_ts="$(date +%s)"
  while true; do
    if [ -f "${log_file}" ] && grep -Eiq "${pattern}" "${log_file}"; then
      echo "  [OK] Observed ${label} in $(( $(date +%s) - start_ts ))s"
      return 0
    fi
    if [ $(( $(date +%s) - start_ts )) -ge "${TIMEOUT_SECS}" ]; then
      echo "ERROR: timed out waiting for ${label} (${pattern})" >&2
      tail -n 60 "${log_file}" >&2 || true
      return 1
    fi
    if [ -n "${QEMU_PID}" ] && ! kill -0 "${QEMU_PID}" 2>/dev/null; then
      echo "ERROR: QEMU exited before ${label}" >&2
      tail -n 60 "${log_file}" >&2 || true
      return 1
    fi
    sleep 1
  done
}

echo "==> Building dev UKI & GPT ESP disk for boot-target E2E (${ARCH})..."
LIFERAFT_TARGET=qemu LIFERAFT_PROFILE=dev LIFERAFT_WAIT=1 \
  "${REPO_ROOT}/scripts/build-uki.sh" "${ARCH}"
LIFERAFT_PROFILE=dev LIFERAFT_DISK_OUT="build/${ARCH}/disk-boot-target.raw" \
  "${REPO_ROOT}/scripts/build-esp-disk.sh" "${ARCH}"

# Configure ESP /liferaft/config.env with default iPXE URL + insecure dev API opt-in
CFG_TMP="$(mktemp "${LOG_DIR}/boot-target-cfg.XXXXXX")"
cat > "${CFG_TMP}" <<CFG
LIFERAFT_WAIT=1
LIFERAFT_ALLOW_INSECURE_DEV_API=1
LIFERAFT_IPXE_URL="http://10.0.2.2:${SMEE_PORT}/52:54:00:12:34:56/hook.ipxe"
CFG
docker run --rm --platform "${DOCKER_PLATFORM}" \
  -v "${REPO_ROOT}:/workspace" -w /workspace \
  "liferaft-builder:${ARCH}" \
  bash -euo pipefail -c "
    DISK_REL='build/${ARCH}/disk-boot-target.raw'
    CFG_REL='${CFG_TMP#"${REPO_ROOT}/"}'
    mmd -i \"\${DISK_REL}@@1M\" ::/liferaft 2>/dev/null || true
    mcopy -o -i \"\${DISK_REL}@@1M\" \"\${CFG_REL}\" ::/liferaft/config.env
  "
rm -f "${CFG_TMP}"

rm -f "${SERIAL_LOG}" "${SMEE_LOG}" "${RESP_FILE}"
echo "==> Booting QEMU UEFI (${ARCH})..."
"${REPO_ROOT}/scripts/qemu-run.sh" \
  --arch "${ARCH}" \
  --disk "${DISK_IMG}" \
  --api-port "${API_PORT}" \
  --ssh-port "${SSH_PORT}" \
  --serial-log "${SERIAL_LOG}" \
  --mem 2048 >/dev/null 2>&1 &
QEMU_PID=$!

wait_for_marker "${SERIAL_LOG}" "CONTROL_LOOP_ACTIVE" "liferaft control loop"

# 1) Strict POST /v1/boot/kexec validation (all must return 400, never silent default fallback)
echo "==> 1) Verifying strict POST /v1/boot/kexec HTTP 400 validation..."
for bad_payload in '' '{bad-json' '{}' '{"ipxeUrl":"http://10.0.2.2/a.ipxe","bogus":1}'; do
  CODE="$(curl -sS --max-time 10 -X POST -H "Content-Type: application/json" \
    -d "${bad_payload}" -o "${RESP_FILE}" -w "%{http_code}" \
    "http://127.0.0.1:${API_PORT}/v1/boot/kexec")"
  if [ "${CODE}" != "400" ]; then
    echo "ERROR: expected HTTP 400 for body '${bad_payload}', got ${CODE}: $(cat "${RESP_FILE}")" >&2
    exit 1
  fi
done
echo "  [OK] Empty, malformed, ambiguous, and unknown-field bodies all returned HTTP 400"

# 2) Observed boot failure state via GET /v1/boot/status
echo "==> 2) Verifying observed failure state on unreachable iPXE URL..."
CODE="$(curl -sS --max-time 10 -X POST -H "Content-Type: application/json" \
  -d '{"ipxeUrl":"http://10.0.2.2:1/unreachable.ipxe"}' \
  -o "${RESP_FILE}" -w "%{http_code}" "http://127.0.0.1:${API_PORT}/v1/boot/kexec")"
if [ "${CODE}" != "202" ]; then
  echo "ERROR: expected HTTP 202 for valid kexec schedule, got ${CODE}: $(cat "${RESP_FILE}")" >&2
  exit 1
fi
FAILED_OK=0
for _ in $(seq 1 20); do
  curl -fsS --max-time 10 "http://127.0.0.1:${API_PORT}/v1/boot/status" > "${RESP_FILE}"
  if python3 -c "import json,sys; d=json.load(open(sys.argv[1])); sys.exit(0 if d.get('phase')=='failed' and d.get('error') else 1)" "${RESP_FILE}"; then
    FAILED_OK=1
    break
  fi
  sleep 1
done
if [ "${FAILED_OK}" != "1" ]; then
  echo "ERROR: GET /v1/boot/status did not transition to failed: $(cat "${RESP_FILE}")" >&2
  exit 1
fi
echo "  [OK] Observed boot failure state in GET /v1/boot/status"

# 3) Inspect initial ESP SHA-256 and provision Partition 2 LIFERAFT-BOOT (ext4)
echo "==> 3) Provisioning Partition 2 LIFERAFT-BOOT (ext4) while preserving Partition 1 ESP..."
curl -fsS --max-time 15 "http://127.0.0.1:${API_PORT}/v1/storage/inspect" > "${RESP_FILE}"
ESP_SHA_BEFORE="$(python3 -c "import json,sys; d=json.load(open(sys.argv[1])); print(d['disks'][0]['espAttestation']['rawSha256'])" "${RESP_FILE}")"
DISK_PATH="$(python3 -c "import json,sys; d=json.load(open(sys.argv[1])); print(d['disks'][0]['path'])" "${RESP_FILE}")"
echo "  [INFO] disk=${DISK_PATH} esp_sha_before=${ESP_SHA_BEFORE}"

TPL_JSON="$(cat <<JSON
{
  "apiVersion": "liferaft.io/v1alpha1",
  "kind": "StorageTemplate",
  "metadata": { "name": "boot-target-layout" },
  "spec": {
    "disk": { "byPath": "${DISK_PATH}" },
    "esp": { "preserve": true, "minSizeMiB": 256 },
    "gptPartitions": [
      { "name": "LIFERAFT-BOOT", "sizeMiB": 256, "filesystem": "ext4", "label": "LIFERAFT-BOOT" }
    ]
  }
}
JSON
)"
curl -fsS --max-time 20 -X POST -H "Content-Type: application/json" -d "${TPL_JSON}" \
  "http://127.0.0.1:${API_PORT}/v1/storage/apply" > "${RESP_FILE}"
PLAN_DIGEST="$(python3 -c "import json,sys; print(json.load(open(sys.argv[1]))['planDigest'])" "${RESP_FILE}")"
curl -fsS --max-time 30 -X POST -H "Content-Type: application/json" -d "${TPL_JSON}" \
  "http://127.0.0.1:${API_PORT}/v1/storage/apply?confirm=true&plan_digest=${PLAN_DIGEST}" > "${RESP_FILE}"
python3 -c "import json,sys; d=json.load(open(sys.argv[1])); assert d['outcome']=='committed' and d['report']['espVerifiedUnchanged'] is True" "${RESP_FILE}"

# 4) Start mock-smee briefly and stage verified workload onto LIFERAFT-BOOT
echo "==> 4) Staging verified workload onto LIFERAFT-BOOT via POST /v1/boot/target/stage..."
python3 "${REPO_ROOT}/tools/qemu/mock-smee.py" \
  --port "${SMEE_PORT}" \
  --target generic \
  --arch "${ARCH}" \
  --asset-dir "${BUILD_DIR}" >"${SMEE_LOG}" 2>&1 &
SMEE_PID=$!
sleep 1

STAGE_BODY="$(cat <<JSON
{
  "source": { "partLabel": "LIFERAFT-BOOT" },
  "name": "generic-linux-offline",
  "ipxeUrl": "http://10.0.2.2:${SMEE_PORT}/52:54:00:12:34:56/hook.ipxe"
}
JSON
)"
# Preview first
curl -fsS --max-time 20 -X POST -H "Content-Type: application/json" -d "${STAGE_BODY}" \
  "http://127.0.0.1:${API_PORT}/v1/boot/target/stage" > "${RESP_FILE}"
STATE_DIGEST="$(python3 -c "import json,sys; d=json.load(open(sys.argv[1])); assert d['outcome']=='preview'; print(d['stateDigest'])" "${RESP_FILE}")"

# Commit staging
curl -fsS --max-time 60 -X POST -H "Content-Type: application/json" -d "${STAGE_BODY}" \
  "http://127.0.0.1:${API_PORT}/v1/boot/target/stage?confirm=true&state_digest=${STATE_DIGEST}" > "${RESP_FILE}"
MANIFEST_SHA="$(python3 -c "import json,sys; d=json.load(open(sys.argv[1])); assert d['outcome']=='committed' and d['espPreserved'] is True; print(d['manifestSha256'])" "${RESP_FILE}")"
echo "  [OK] Staged local boot target manifestSha256=${MANIFEST_SHA}"

# Verify Partition 1 ESP raw SHA-256 is completely untouched
curl -fsS --max-time 15 "http://127.0.0.1:${API_PORT}/v1/storage/inspect" > "${RESP_FILE}"
ESP_SHA_AFTER="$(python3 -c "import json,sys; d=json.load(open(sys.argv[1])); print(d['disks'][0]['espAttestation']['rawSha256'])" "${RESP_FILE}")"
if [ "${ESP_SHA_BEFORE}" != "${ESP_SHA_AFTER}" ]; then
  echo "ERROR: Partition 1 ESP raw SHA-256 changed after staging (${ESP_SHA_BEFORE} -> ${ESP_SHA_AFTER})" >&2
  exit 1
fi
echo "  [OK] Partition 1 ESP raw SHA-256 bit-for-bit unchanged (${ESP_SHA_AFTER})"

# 5) Stop mock-smee completely (offline / allowPXE=false)
echo "==> 5) Stopping mock iPXE server (offline mode)..."
stop_smee

# 6) Verify wrong expectedManifestSha256 fails cleanly
echo "==> 6) Verifying wrong pinned manifest SHA-256 is refused..."
BAD_LOCAL="$(cat <<JSON
{
  "mode": "local",
  "local": {
    "source": { "partLabel": "LIFERAFT-BOOT" },
    "expectedManifestSha256": "0000000000000000000000000000000000000000000000000000000000000000"
  }
}
JSON
)"
CODE="$(curl -sS --max-time 10 -X POST -H "Content-Type: application/json" -d "${BAD_LOCAL}" \
  -o "${RESP_FILE}" -w "%{http_code}" "http://127.0.0.1:${API_PORT}/v1/boot/kexec")"
if [ "${CODE}" != "202" ]; then
  echo "ERROR: expected 202 for local kexec schedule, got ${CODE}" >&2
  exit 1
fi
MISMATCH_OK=0
for _ in $(seq 1 15); do
  curl -fsS --max-time 10 "http://127.0.0.1:${API_PORT}/v1/boot/status" > "${RESP_FILE}"
  if python3 -c "import json,sys; d=json.load(open(sys.argv[1])); sys.exit(0 if d.get('phase')=='failed' and 'mismatch' in (d.get('error') or '').lower() else 1)" "${RESP_FILE}"; then
    MISMATCH_OK=1
    break
  fi
  sleep 1
done
if [ "${MISMATCH_OK}" != "1" ]; then
  echo "ERROR: expected SHA-256 mismatch failure in boot/status: $(cat "${RESP_FILE}")" >&2
  exit 1
fi
echo "  [OK] Wrong pinned manifest SHA-256 rejected and observed in GET /v1/boot/status"

# 7) Boot verified local workload completely offline!
echo "==> 7) Triggering verified offline local kexec (no iPXE server running)..."
GOOD_LOCAL="$(cat <<JSON
{
  "mode": "local",
  "local": {
    "source": { "partLabel": "LIFERAFT-BOOT" },
    "expectedManifestSha256": "${MANIFEST_SHA}"
  }
}
JSON
)"
CODE="$(curl -sS --max-time 10 -X POST -H "Content-Type: application/json" -d "${GOOD_LOCAL}" \
  -o "${RESP_FILE}" -w "%{http_code}" "http://127.0.0.1:${API_PORT}/v1/boot/kexec")"
if [ "${CODE}" != "202" ]; then
  echo "ERROR: expected 202 for verified local kexec, got ${CODE}: $(cat "${RESP_FILE}")" >&2
  exit 1
fi

wait_for_marker "${SERIAL_LOG}" "LOCAL_BOOT_VERIFIED" "local boot verification"
wait_for_marker "${SERIAL_LOG}" "\\[GENERIC-LINUX\\] KEXEC_BOOT_SUCCESS" "offline kexec'd generic Linux boot"

echo "==> PASS QEMU UEFI Verified Local Boot Target E2E (${ARCH})!"
