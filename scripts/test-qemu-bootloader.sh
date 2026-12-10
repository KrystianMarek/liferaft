#!/usr/bin/env bash
set -euo pipefail

# End-to-end QEMU UEFI verification of Phase 1.1 (liferaft-bootloader):
#   1. Provision LIFERAFT-BOOT (ext4) + stage local workload + verify GET /v1/boot/targets.
#   2. PUT /v1/boot/config (persists /liferaft/boot-config.json to ESP) + POST /v1/power/reset.
#   3. Smee HTTP 200 (allowPXE=true) with ${mac} expansion -> immediate iPXE kexec (0s wait).
#   4. Smee HTTP 403 (allowPXE=false) -> instant 0-retry denial -> immediate local kexec (0s wait).
#   5. Smee unreachable -> non-blocking countdown (phase="countdown") -> POST /v1/boot/hold
#      -> PUT /v1/boot/config (autoBootTimeoutSecs=4) -> POST /v1/power/reset -> countdown expiry -> local kexec.
#   6. One-shot nextBoot consumed & cleared atomically on ESP before execution.
#
# Usage:
#   scripts/test-qemu-bootloader.sh [x86_64|aarch64]

ARCH="${1:-x86_64}"
API_PORT="${QEMU_API_PORT:-18448}"
SSH_PORT="${QEMU_SSH_PORT:-12227}"
SMEE_PORT="${MOCK_SMEE_PORT:-18085}"
TIMEOUT_SECS="${QEMU_TEST_TIMEOUT:-150}"

case "${ARCH}" in
  aarch64) DOCKER_PLATFORM="linux/arm64" ;;
  x86_64) DOCKER_PLATFORM="linux/amd64" ;;
  *)
    echo "Unsupported ARCH: ${ARCH} (expected x86_64 or aarch64)" >&2
    exit 1
    ;;
esac

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILD_DIR="${REPO_ROOT}/build/${ARCH}"
LOG_DIR="${BUILD_DIR}/test-logs"
mkdir -p "${LOG_DIR}"

DISK_IMG="${BUILD_DIR}/disk-bootloader.raw"
SERIAL_LOG="${LOG_DIR}/bootloader-${ARCH}.log"
SMEE_LOG="${LOG_DIR}/bootloader-smee-${ARCH}.log"
SMEE_MODE_FILE="${LOG_DIR}/bootloader-smee-mode.txt"
RESP_FILE="${LOG_DIR}/bootloader-resp.json"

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

start_qemu() {
  local log_file="$1"
  rm -f "${log_file}"
  "${REPO_ROOT}/scripts/qemu-run.sh" \
    --arch "${ARCH}" \
    --disk "${DISK_IMG}" \
    --api-port "${API_PORT}" \
    --ssh-port "${SSH_PORT}" \
    --serial-log "${log_file}" \
    --mem 2048 >/dev/null 2>&1 &
  QEMU_PID=$!
}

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
      tail -n 80 "${log_file}" >&2 || true
      return 1
    fi
    if [ -n "${QEMU_PID}" ] && ! kill -0 "${QEMU_PID}" 2>/dev/null; then
      echo "ERROR: QEMU exited before ${label}" >&2
      tail -n 80 "${log_file}" >&2 || true
      return 1
    fi
    sleep 1
  done
}

wait_for_power_reset() {
  local log_file="$1"
  wait_for_marker "${log_file}" "POWER_RESET action=reboot" "POST /v1/power/reset reboot trigger"
  local start_ts
  start_ts="$(date +%s)"
  while kill -0 "${QEMU_PID}" 2>/dev/null; do
    if [ $(( $(date +%s) - start_ts )) -ge 30 ]; then
      echo "ERROR: QEMU did not reboot/exit after POST /v1/power/reset" >&2
      return 1
    fi
    sleep 1
  done
  wait "${QEMU_PID}" 2>/dev/null || true
  QEMU_PID=""
  echo "  [OK] QEMU cleanly exited on guest reboot (-no-reboot)"
}

start_mock_smee() {
  local initial_mode="$1"
  echo "${initial_mode}" > "${SMEE_MODE_FILE}"
  python3 -u - "${SMEE_PORT}" "${BUILD_DIR}" "${SMEE_MODE_FILE}" "${ARCH}" >"${SMEE_LOG}" 2>&1 <<'PY' &
import http.server, os, socketserver, sys

port = int(sys.argv[1])
asset_dir = sys.argv[2]
mode_file = sys.argv[3]
arch = sys.argv[4]

kernel_path = os.path.join(asset_dir, "generic-vmlinuz")
initrd_path = os.path.join(asset_dir, "generic-initrd.img")
console = "ttyS0" if arch == "x86_64" else "ttyAMA0"

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        with open(mode_file, "r", encoding="utf-8") as f:
            mode = f.read().strip()
        if self.path.startswith("/ipxe/script/"):
            if mode == "403":
                self.send_response(403)
                self.send_header("Content-Length", "14")
                self.end_headers()
                self.wfile.write(b"allowPXE=false")
                return
            if mode == "404":
                self.send_response(404)
                self.send_header("Content-Length", "11")
                self.end_headers()
                self.wfile.write(b"unknown mac")
                return
            script = (
                "#!ipxe\n"
                f"kernel http://10.0.2.2:{port}/assets/vmlinuz console={console} "
                f"liferaft.target=generic-linux liferaft.bootpath=smee-200 rdinit=/init\n"
                f"initrd http://10.0.2.2:{port}/assets/initrd\n"
                "boot\n"
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(script)))
            self.end_headers()
            self.wfile.write(script)
            return
        if self.path == "/assets/vmlinuz":
            with open(kernel_path, "rb") as f:
                data = f.read()
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        if self.path == "/assets/initrd":
            with open(initrd_path, "rb") as f:
                data = f.read()
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        self.send_response(404)
        self.end_headers()

socketserver.TCPServer.allow_reuse_address = True
with socketserver.TCPServer(("127.0.0.1", port), Handler) as httpd:
    httpd.serve_forever()
PY
  SMEE_PID=$!
  sleep 1
}

echo "==> Building dev UKI & GPT ESP disk for bootloader Phase 1.1 E2E (${ARCH})..."
LIFERAFT_TARGET=qemu LIFERAFT_PROFILE=dev LIFERAFT_WAIT=1 \
  "${REPO_ROOT}/scripts/build-uki.sh" "${ARCH}"
LIFERAFT_PROFILE=dev LIFERAFT_DISK_OUT="build/${ARCH}/disk-bootloader.raw" \
  "${REPO_ROOT}/scripts/build-esp-disk.sh" "${ARCH}"

# Seed ESP /liferaft/config.env with dev API + unsigned local dev opt-in
CFG_TMP="$(mktemp "${LOG_DIR}/bootloader-cfg.XXXXXX")"
cat > "${CFG_TMP}" <<CFG
LIFERAFT_WAIT=1
LIFERAFT_ALLOW_INSECURE_DEV_API=1
LIFERAFT_LOCAL_BOOT_ALLOW_UNSIGNED=1
CFG
docker run --rm --platform "${DOCKER_PLATFORM}" \
  -v "${REPO_ROOT}:/workspace" -w /workspace \
  "liferaft-builder:${ARCH}" \
  bash -euo pipefail -c "
    DISK_REL='build/${ARCH}/disk-bootloader.raw'
    CFG_REL='${CFG_TMP#"${REPO_ROOT}/"}'
    mmd -i \"\${DISK_REL}@@1M\" ::/liferaft 2>/dev/null || true
    mcopy -o -i \"\${DISK_REL}@@1M\" \"\${CFG_REL}\" ::/liferaft/config.env
  "
rm -f "${CFG_TMP}"

echo "==> Step 1: Boot QEMU, provision LIFERAFT-BOOT, stage local workload, verify GET /v1/boot/targets..."
start_mock_smee "200"
start_qemu "${SERIAL_LOG}"
wait_for_marker "${SERIAL_LOG}" "CONTROL_LOOP_ACTIVE" "liferaft control loop"

curl -fsS --max-time 15 "http://127.0.0.1:${API_PORT}/v1/storage/inspect" > "${RESP_FILE}"
DISK_PATH="$(python3 -c "import json,sys; d=json.load(open(sys.argv[1])); print(d['disks'][0]['path'])" "${RESP_FILE}")"

TPL_JSON="$(cat <<JSON
{
  "apiVersion": "liferaft.io/v1alpha1",
  "kind": "StorageTemplate",
  "metadata": { "name": "bootloader-layout" },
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

STAGE_BODY="$(cat <<JSON
{
  "source": { "partLabel": "LIFERAFT-BOOT" },
  "name": "local-linux",
  "kernelUrl": "http://10.0.2.2:${SMEE_PORT}/assets/vmlinuz",
  "initrdUrls": ["http://10.0.2.2:${SMEE_PORT}/assets/initrd"],
  "cmdline": "console=$([ "${ARCH}" = "x86_64" ] && echo ttyS0 || echo ttyAMA0) liferaft.target=generic-linux liferaft.bootpath=local-liferaft-boot rdinit=/init"
}
JSON
)"
curl -fsS --max-time 20 -X POST -H "Content-Type: application/json" -d "${STAGE_BODY}" \
  "http://127.0.0.1:${API_PORT}/v1/boot/target/stage" > "${RESP_FILE}"
STATE_DIGEST="$(python3 -c "import json,sys; print(json.load(open(sys.argv[1]))['stateDigest'])" "${RESP_FILE}")"
curl -fsS --max-time 60 -X POST -H "Content-Type: application/json" -d "${STAGE_BODY}" \
  "http://127.0.0.1:${API_PORT}/v1/boot/target/stage?confirm=true&state_digest=${STATE_DIGEST}" > "${RESP_FILE}"
MANIFEST_SHA="$(python3 -c "import json,sys; print(json.load(open(sys.argv[1]))['manifestSha256'])" "${RESP_FILE}")"
echo "  [OK] Staged local target manifestSha256=${MANIFEST_SHA}"

curl -fsS --max-time 15 "http://127.0.0.1:${API_PORT}/v1/boot/targets" > "${RESP_FILE}"
python3 - "${RESP_FILE}" "${MANIFEST_SHA}" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
expected_sha = sys.argv[2]
targets = d.get("targets", [])
assert len(targets) >= 1, f"expected >= 1 target, got {d}"
t = targets[0]
assert t["name"] == "local-linux", t
assert t["manifestSha256"] == expected_sha, t
assert t["verificationStatus"] == "unsigned-dev-allowed", t
print(f"  [OK] GET /v1/boot/targets verified: name={t['name']} status={t['verificationStatus']}")
PY

echo "==> Step 2: PUT /v1/boot/config (Smee pull + local fallback) -> POST /v1/power/reset -> Smee HTTP 200 immediate iPXE kexec..."
BOOT_CFG_JSON="$(cat <<JSON
{
  "defaultTarget": {
    "mode": "ipxe",
    "ipxeUrl": "http://10.0.2.2:${SMEE_PORT}/ipxe/script/\${mac}/auto.ipxe",
    "fallbackToLocal": true,
    "source": { "partLabel": "LIFERAFT-BOOT" },
    "expectedManifestSha256": "${MANIFEST_SHA}"
  },
  "autoBootTimeoutSecs": 20
}
JSON
)"
curl -fsS --max-time 15 -X PUT -H "Content-Type: application/json" -d "${BOOT_CFG_JSON}" \
  "http://127.0.0.1:${API_PORT}/v1/boot/config" > "${RESP_FILE}"
python3 -c "import json,sys; d=json.load(open(sys.argv[1])); assert d['persisted'] is True" "${RESP_FILE}"
echo "  [OK] Persisted /liferaft/boot-config.json onto internal ESP"

# Trigger real cold reboot via POST /v1/power/reset!
CODE="$(curl -sS --max-time 10 -X POST -H "Content-Type: application/json" -d '{"action":"reboot"}' \
  -o "${RESP_FILE}" -w "%{http_code}" "http://127.0.0.1:${API_PORT}/v1/power/reset")"
[ "${CODE}" = "202" ] || { echo "ERROR: expected 202 from /v1/power/reset, got ${CODE}" >&2; exit 1; }
wait_for_power_reset "${SERIAL_LOG}"

SERIAL_200="${LOG_DIR}/bootloader-200-${ARCH}.log"
start_qemu "${SERIAL_200}"
wait_for_marker "${SERIAL_200}" "SMEE_PROBE_OK status=200 url=http://10.0.2.2:${SMEE_PORT}/ipxe/script/52:54:00:12:34:56/auto.ipxe" "Smee HTTP 200 probe with expanded MAC"
wait_for_marker "${SERIAL_200}" "KEXEC_LOAD mode=ipxe" "immediate iPXE kexec"
wait_for_marker "${SERIAL_200}" "liferaft.bootpath=smee-200" "workload booted via Smee HTTP 200"
if grep -q "AUTO_BOOT_COUNTDOWN" "${SERIAL_200}"; then
  echo "ERROR: Smee HTTP 200 must boot immediately with 0s countdown!" >&2
  exit 1
fi
stop_qemu
echo "  [OK] Scenario A PASSED: Smee HTTP 200 -> 0s immediate iPXE kexec with \${mac} expansion!"

echo "==> Step 3: Scenario B — Smee HTTP 403 (allowPXE=false) -> 0s immediate verified local LIFERAFT-BOOT kexec..."
echo "403" > "${SMEE_MODE_FILE}"
SERIAL_403="${LOG_DIR}/bootloader-403-${ARCH}.log"
start_qemu "${SERIAL_403}"
wait_for_marker "${SERIAL_403}" "SMEE_PROBE_DENIED status=403" "Smee HTTP 403 instant denial"
wait_for_marker "${SERIAL_403}" "IPXE_IMMEDIATE_LOCAL_FALLBACK reason=http-403" "immediate local fallback"
wait_for_marker "${SERIAL_403}" "KEXEC_LOAD mode=local" "immediate local kexec"
wait_for_marker "${SERIAL_403}" "liferaft.bootpath=local-liferaft-boot" "workload booted from LIFERAFT-BOOT"
if grep -q "AUTO_BOOT_COUNTDOWN" "${SERIAL_403}"; then
  echo "ERROR: Smee HTTP 403 must NOT wait for countdown!" >&2
  exit 1
fi
stop_qemu
echo "  [OK] Scenario B PASSED: Smee HTTP 403 -> 0s immediate verified local kexec!"

echo "==> Step 4: Scenario C — Smee unreachable -> non-blocking countdown -> POST /v1/boot/hold -> reboot -> countdown expiry..."
stop_smee
SERIAL_OFFLINE="${LOG_DIR}/bootloader-offline-${ARCH}.log"
start_qemu "${SERIAL_OFFLINE}"
wait_for_marker "${SERIAL_OFFLINE}" "SMEE_PROBE_UNREACHABLE" "Smee unreachable detection"
wait_for_marker "${SERIAL_OFFLINE}" "AUTO_BOOT_COUNTDOWN remaining=" "non-blocking countdown started"

# Poll GET /v1/boot/status while countdown is running
curl -fsS --max-time 10 "http://127.0.0.1:${API_PORT}/v1/boot/status" > "${RESP_FILE}"
python3 - "${RESP_FILE}" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert d.get("phase") == "countdown", f"expected phase=countdown, got {d}"
assert d.get("probeResult") == "unreachable", f"expected probeResult=unreachable, got {d}"
assert isinstance(d.get("countdownRemainingSecs"), int) and d["countdownRemainingSecs"] > 0, d
assert str(d.get("scheduledTarget", "")).startswith("local:"), d
print(f"  [OK] Live countdown visible on API: remaining={d['countdownRemainingSecs']}s target={d['scheduledTarget']}")
PY

# Interrupt countdown via POST /v1/boot/hold
curl -fsS --max-time 10 -X POST "http://127.0.0.1:${API_PORT}/v1/boot/hold" > "${RESP_FILE}"
python3 - "${RESP_FILE}" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert d.get("status") == "held" and d.get("cancelledCountdown") is True, d
assert d["boot"]["phase"] == "held", d
print("  [OK] POST /v1/boot/hold cancelled active countdown and held node in liferaft")
PY

# Shorten autoBootTimeoutSecs to 4s via PUT /v1/boot/config, reboot, and verify countdown expiry auto-boots!
SHORT_CFG_JSON="$(cat <<JSON
{
  "defaultTarget": {
    "mode": "ipxe",
    "ipxeUrl": "http://10.0.2.2:${SMEE_PORT}/ipxe/script/\${mac}/auto.ipxe",
    "fallbackToLocal": true,
    "source": { "partLabel": "LIFERAFT-BOOT" },
    "expectedManifestSha256": "${MANIFEST_SHA}"
  },
  "autoBootTimeoutSecs": 4
}
JSON
)"
curl -fsS --max-time 15 -X PUT -H "Content-Type: application/json" -d "${SHORT_CFG_JSON}" \
  "http://127.0.0.1:${API_PORT}/v1/boot/config" > "${RESP_FILE}"
curl -fsS --max-time 10 "http://127.0.0.1:${API_PORT}/v1/boot/config" > "${RESP_FILE}"
python3 -c "import json,sys; d=json.load(open(sys.argv[1])); assert d['bootConfig']['autoBootTimeoutSecs']==4" "${RESP_FILE}"

# Cold reboot via POST /v1/power/reset -> countdown 4s -> expires -> local kexec!
curl -fsS --max-time 10 -X POST "http://127.0.0.1:${API_PORT}/v1/power/reset" >/dev/null
wait_for_power_reset "${SERIAL_OFFLINE}"

SERIAL_EXPIRY="${LOG_DIR}/bootloader-expiry-${ARCH}.log"
start_qemu "${SERIAL_EXPIRY}"
wait_for_marker "${SERIAL_EXPIRY}" "AUTO_BOOT_COUNTDOWN remaining=4s" "4s persisted countdown after reboot"
wait_for_marker "${SERIAL_EXPIRY}" "KEXEC_LOAD mode=local" "local kexec after countdown expiry"
wait_for_marker "${SERIAL_EXPIRY}" "liferaft.bootpath=local-liferaft-boot" "workload booted after countdown expiry"
stop_qemu
echo "  [OK] Scenario C PASSED: Smee unreachable -> countdown -> hold -> reboot persistence -> expiry local kexec!"

echo "==> Step 5: Scenario D — One-shot nextBoot consumed & cleared atomically on ESP..."
# Boot once, hold, set defaultTarget=none + nextBoot=local, reboot, verify NEXT_BOOT_CONSUMED + local kexec, then inspect ESP JSON!
SERIAL_NEXT="${LOG_DIR}/bootloader-nextboot-${ARCH}.log"
# Write boot-config with defaultTarget=none, nextBoot=local via QEMU API after holding
start_qemu "${SERIAL_NEXT}"
wait_for_marker "${SERIAL_NEXT}" "AUTO_BOOT_COUNTDOWN remaining=4s" "initial countdown before hold"
curl -fsS --max-time 10 -X POST "http://127.0.0.1:${API_PORT}/v1/boot/hold" >/dev/null

NEXT_CFG_JSON="$(cat <<JSON
{
  "defaultTarget": { "mode": "none" },
  "nextBoot": {
    "mode": "local",
    "source": { "partLabel": "LIFERAFT-BOOT" },
    "expectedManifestSha256": "${MANIFEST_SHA}"
  },
  "autoBootTimeoutSecs": 0
}
JSON
)"
curl -fsS --max-time 15 -X PUT -H "Content-Type: application/json" -d "${NEXT_CFG_JSON}" \
  "http://127.0.0.1:${API_PORT}/v1/boot/config" > "${RESP_FILE}"
curl -fsS --max-time 10 -X POST "http://127.0.0.1:${API_PORT}/v1/power/reset" >/dev/null
wait_for_power_reset "${SERIAL_NEXT}"

SERIAL_NEXT_BOOT="${LOG_DIR}/bootloader-nextboot-run-${ARCH}.log"
start_qemu "${SERIAL_NEXT_BOOT}"
wait_for_marker "${SERIAL_NEXT_BOOT}" "NEXT_BOOT_CONSUMED" "one-shot nextBoot consumed"
wait_for_marker "${SERIAL_NEXT_BOOT}" "KEXEC_LOAD mode=local" "one-shot local kexec"
wait_for_marker "${SERIAL_NEXT_BOOT}" "liferaft.bootpath=local-liferaft-boot" "workload booted via nextBoot"
stop_qemu

# Verify nextBoot was cleared on ESP disk image!
ESP_JSON="$(docker run --rm --platform "${DOCKER_PLATFORM}" \
  -v "${REPO_ROOT}:/workspace" -w /workspace \
  "liferaft-builder:${ARCH}" \
  mtype -i "build/${ARCH}/disk-bootloader.raw@@1M" ::/liferaft/boot-config.json)"
python3 - "${ESP_JSON}" <<'PY'
import json, sys
cfg = json.loads(sys.argv[1])
assert cfg["defaultTarget"]["mode"] == "none", cfg
assert cfg.get("nextBoot") is None, f"nextBoot was not cleared on ESP: {cfg}"
print("  [OK] Confirmed nextBoot cleared atomically on ESP /liferaft/boot-config.json")
PY

echo ""
echo "PASS: Phase 1.1 bootloader E2E verified on ${ARCH}!"
