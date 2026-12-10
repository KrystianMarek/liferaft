#!/usr/bin/env bash
set -euo pipefail

# End-to-end QEMU UEFI storage spike test for liferaft-arch-lvm.
#
# Usage:
#   scripts/test-qemu-lvm.sh <generic|talos|all> [aarch64|x86_64]

MODE="${1:-all}"
ARCH="${2:-aarch64}"
TALOS_VERSION="${TALOS_VERSION:-v1.9.5}"
PORT="${MOCK_SMEE_PORT:-18080}"
API_PORT="${QEMU_API_PORT:-18443}"
SSH_PORT="${QEMU_SSH_PORT:-12222}"
TIMEOUT_SECS="${QEMU_TEST_TIMEOUT:-150}"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILD_DIR="${REPO_ROOT}/build/${ARCH}"
LOG_DIR="${BUILD_DIR}/test-logs"
mkdir -p "${LOG_DIR}"

if [ ! -f "${BUILD_DIR}/disk.raw" ]; then
  echo "Missing ${BUILD_DIR}/disk.raw — run build-uki.sh and build-esp-disk.sh first" >&2
  exit 1
fi

SMEE_PID=""
QEMU_PID=""

stop_bg() {
  if [ -n "${QEMU_PID}" ]; then
    kill "${QEMU_PID}" 2>/dev/null || true
    wait "${QEMU_PID}" 2>/dev/null || true
    QEMU_PID=""
  fi
  if [ -n "${SMEE_PID}" ]; then
    kill "${SMEE_PID}" 2>/dev/null || true
    wait "${SMEE_PID}" 2>/dev/null || true
    SMEE_PID=""
  fi
}
trap stop_bg EXIT

case "${ARCH}" in
  aarch64) DOCKER_PLATFORM="linux/arm64" ;;
  x86_64) DOCKER_PLATFORM="linux/amd64" ;;
  *)
    echo "Unsupported ARCH: ${ARCH} (expected aarch64 or x86_64)" >&2
    exit 1
    ;;
esac

enable_dev_api_writes() {
  local disk="$1"
  local cfg_tmp="${LOG_DIR}/lvm-dev-config.env"
  cat > "${cfg_tmp}" <<'CFG'
LIFERAFT_ALLOW_INSECURE_DEV_API=1
CFG
  local disk_rel="${disk#"${REPO_ROOT}/"}"
  local cfg_rel="${cfg_tmp#"${REPO_ROOT}/"}"
  docker run --rm \
    --platform "${DOCKER_PLATFORM}" \
    -v "${REPO_ROOT}:/workspace" \
    -w /workspace \
    "liferaft-builder:${ARCH}" \
    bash -euo pipefail -c "
      mmd -D s -i '${disk_rel}@@1M' ::/liferaft >/dev/null 2>&1 || true
      mcopy -o -i '${disk_rel}@@1M' '${cfg_rel}' ::/liferaft/config.env
    "
  rm -f "${cfg_tmp}"
}

apply_confirmed_template() {
  local tpl="$1"
  local plan_resp="${LOG_DIR}/last-plan.json"
  local apply_resp="${LOG_DIR}/last-apply.json"
  local pcode acode digest
  pcode="$(curl -sS -o "${plan_resp}" -w "%{http_code}" -X POST \
    -H "Content-Type: application/x-yaml" --data-binary "${tpl}" \
    "http://127.0.0.1:${API_PORT}/v1/storage/plan")"
  if [ "${pcode}" != "200" ]; then
    echo "ERROR: POST /v1/storage/plan returned HTTP ${pcode}: $(cat "${plan_resp}")" >&2
    return 1
  fi
  digest="$(python3 -c 'import json, sys; p=json.load(open(sys.argv[1])); d=p["planDigest"]; assert len(d)==64, d; print(d)' "${plan_resp}")"
  acode="$(curl -sS -o "${apply_resp}" -w "%{http_code}" -X POST \
    -H "Content-Type: application/x-yaml" --data-binary "${tpl}" \
    "http://127.0.0.1:${API_PORT}/v1/storage/apply?confirm=true&plan_digest=${digest}")"
  if [ "${acode}" != "200" ]; then
    echo "ERROR: POST /v1/storage/apply?confirm=true returned HTTP ${acode}: $(cat "${apply_resp}")" >&2
    return 1
  fi
  python3 - "${apply_resp}" <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))
assert r["outcome"] == "committed", f"expected outcome=committed, got {r.get('outcome')}"
assert r["report"]["dryRun"] is False, f"expected dryRun=false, got {r['report']}"
assert r["report"]["espVerifiedUnchanged"] is True, f"expected espVerifiedUnchanged=true, got {r['report']}"
PY
  cat "${apply_resp}"
}

esp_sha256() {
  local disk="$1"
  dd if="${disk}" bs=1048576 skip=1 count=256 status=none | shasum -a 256 | awk '{print $1}'
}

wait_for_api() {
  local start_ts
  start_ts="$(date +%s)"
  while true; do
    if curl -fsS --max-time 3 "http://127.0.0.1:${API_PORT}/v1/storage/inspect" >/dev/null 2>&1; then
      return 0
    fi
    local now_ts
    now_ts="$(date +%s)"
    if [ $((now_ts - start_ts)) -ge "${TIMEOUT_SECS}" ]; then
      echo "ERROR: timed out waiting for liferaft API on 127.0.0.1:${API_PORT}" >&2
      return 1
    fi
    sleep 1
  done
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
      tail -n 60 "${log_file}" >&2 || true
      return 1
    fi
    sleep 1
  done
}

wait_for_qemu_exit() {
  local start_ts
  start_ts="$(date +%s)"
  while kill -0 "${QEMU_PID}" 2>/dev/null; do
    if [ $(( $(date +%s) - start_ts )) -ge 30 ]; then
      kill "${QEMU_PID}" 2>/dev/null || true
      break
    fi
    sleep 1
  done
  wait "${QEMU_PID}" 2>/dev/null || true
  QEMU_PID=""
}

run_generic_lvm_scenario() {
  echo "================================================================"
  echo "==> Scenario 1: Generic Full-LVM + OS Positioning + Resize (${ARCH})"
  echo "================================================================"

  local work_disk="${LOG_DIR}/lvm-generic.raw"
  local serial_log="${LOG_DIR}/lvm-generic.serial.log"
  local smee_log="${LOG_DIR}/lvm-generic.smee.log"
  rm -f "${work_disk}" "${serial_log}" "${smee_log}"
  cp -f "${BUILD_DIR}/disk.raw" "${work_disk}"
  enable_dev_api_writes "${work_disk}"

  local esp_before
  esp_before="$(esp_sha256 "${work_disk}")"
  echo "  ESP SHA-256 (before): ${esp_before}"

  python3 "${REPO_ROOT}/tools/qemu/mock-smee.py" \
    --target generic \
    --arch "${ARCH}" \
    --asset-dir "${BUILD_DIR}" \
    --port "${PORT}" \
    --hold \
    --lvm-root /dev/vg_sys/root >"${smee_log}" 2>&1 &
  SMEE_PID=$!
  sleep 1

  "${REPO_ROOT}/scripts/qemu-run.sh" \
    --arch "${ARCH}" \
    --disk "${work_disk}" \
    --mem 2048 \
    --api-port "${API_PORT}" \
    --ssh-port "${SSH_PORT}" \
    --serial-log "${serial_log}" >/dev/null 2>&1 &
  QEMU_PID=$!

  wait_for_api
  echo "  [OK] liferaft REST API ready on :${API_PORT}"

  # 1) Initial inspect (verify stateDigest + raw ESP SHA-256 attestation)
  local inspect_json
  inspect_json="$(curl -fsS "http://127.0.0.1:${API_PORT}/v1/storage/inspect")"
  python3 - "${inspect_json}" "${esp_before}" <<'PY'
import json, sys
s = json.loads(sys.argv[1])
esp_before = sys.argv[2]
assert len(s.get("stateDigest", "")) == 64, f"missing stateDigest: {s}"
assert len(s["disks"]) >= 1, f"expected >=1 disk, got {s}"
d = s["disks"][0]
assert d["path"] == "/dev/vda", f"unexpected disk path {d['path']}"
assert any(p["number"] == 1 and p["isEsp"] for p in d["partitions"]), f"ESP missing: {d['partitions']}"
att = d.get("espAttestation") or {}
assert att.get("observationStatus") == "observed", f"expected verified ESP attestation: {att}"
assert att.get("rawSha256") == esp_before, f"ESP attestation mismatch: {att.get('rawSha256')} != {esp_before}"
print(f"  [OK] Initial inspect: {d['path']} ({d['sizeBytes']//(1024*1024)} MiB), stateDigest={s['stateDigest'][:12]}..., ESP SHA-256 verified")
PY

  # 2) Apply full-LVM template + OS positioning marker
  #    First verify default safe preview, 400 on missing digest, 409 on stale digest, then commit with plan_digest.
  local tpl_v1
  tpl_v1="$(cat <<'YAML'
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: generic-lvm-v1
spec:
  disk:
    byPath: /dev/vda
    minSizeMiB: 1024
  esp:
    preserve: true
    minSizeMiB: 256
  lvm:
    pvPartitionName: liferaft-lvm
    pvSize: remaining
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: 512MiB
        filesystem: ext4
        label: liferaft-root
        resizePolicy: grow-and-shrink
      - name: var
        size: 320MiB
        filesystem: xfs
        label: liferaft-var
        resizePolicy: grow-only
      - name: data
        size: 100%FREE
        filesystem: ext4
        label: liferaft-data
        resizePolicy: grow-and-shrink
  osPositioning:
    mode: kexec-lvm-root
    rootLv: vg_sys/root
    markerFiles:
      /etc/liferaft-os-release: "LIFERAFT_LVM_POSITIONED_V1"
YAML
)"
  local tmp_resp="${LOG_DIR}/last-resp.json"
  local code plan_digest

  # 2a) Default POST /v1/storage/apply must be a dry-run preview (zero disk mutations)
  code="$(curl -sS -o "${tmp_resp}" -w "%{http_code}" -X POST -H "Content-Type: application/x-yaml" --data-binary "${tpl_v1}" \
    "http://127.0.0.1:${API_PORT}/v1/storage/apply")"
  if [ "${code}" != "200" ]; then
    echo "ERROR: preview POST /v1/storage/apply returned HTTP ${code}: $(cat "${tmp_resp}")" >&2
    exit 1
  fi
  plan_digest="$(python3 - "${tmp_resp}" <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))
assert r["outcome"] == "preview", f"expected preview outcome, got {r.get('outcome')}"
assert r["report"]["dryRun"] is True, f"expected dryRun=true, got {r['report']}"
assert r["report"]["actionsExecuted"] == 0, f"expected 0 actions executed in preview, got {r['report']}"
assert r["state"]["lvs"] == [], f"preview mutated LVs: {r['state']['lvs']}"
d = r["plan"]["planDigest"]
assert len(d) == 64, f"invalid planDigest: {d}"
print(d)
PY
)"
  echo "  [OK] Default POST /v1/storage/apply returned safe preview (planDigest=${plan_digest:0:12}...)"

  # 2b) confirm=true without digest -> HTTP 400
  code="$(curl -sS -o "${tmp_resp}" -w "%{http_code}" -X POST -H "Content-Type: application/x-yaml" --data-binary "${tpl_v1}" \
    "http://127.0.0.1:${API_PORT}/v1/storage/apply?confirm=true")"
  if [ "${code}" != "400" ]; then
    echo "ERROR: expected HTTP 400 on confirm=true without digest, got ${code}: $(cat "${tmp_resp}")" >&2
    exit 1
  fi
  echo "  [OK] POST /v1/storage/apply?confirm=true without digest rejected (HTTP 400)"

  # 2c) confirm=true with stale/mismatched plan_digest -> HTTP 409 Conflict
  local bad_digest="0000000000000000000000000000000000000000000000000000000000000000"
  code="$(curl -sS -o "${tmp_resp}" -w "%{http_code}" -X POST -H "Content-Type: application/x-yaml" --data-binary "${tpl_v1}" \
    "http://127.0.0.1:${API_PORT}/v1/storage/apply?confirm=true&plan_digest=${bad_digest}")"
  if [ "${code}" != "409" ]; then
    echo "ERROR: expected HTTP 409 on mismatched plan_digest, got ${code}: $(cat "${tmp_resp}")" >&2
    exit 1
  fi
  echo "  [OK] POST /v1/storage/apply?confirm=true with stale plan_digest rejected (HTTP 409)"

  # 2d) Commit with matching plan_digest
  local apply1_json
  code="$(curl -sS -o "${tmp_resp}" -w "%{http_code}" -X POST -H "Content-Type: application/x-yaml" --data-binary "${tpl_v1}" \
    "http://127.0.0.1:${API_PORT}/v1/storage/apply?confirm=true&plan_digest=${plan_digest}")"
  if [ "${code}" != "200" ]; then
    echo "ERROR: confirmed POST /v1/storage/apply returned HTTP ${code}: $(cat "${tmp_resp}")" >&2
    exit 1
  fi
  apply1_json="$(cat "${tmp_resp}")"
  python3 - "${apply1_json}" "${esp_before}" <<'PY'
import json, sys
r = json.loads(sys.argv[1])
esp_before = sys.argv[2]
assert r["outcome"] == "committed", f"expected committed outcome, got {r.get('outcome')}"
assert r["plan"]["espPreserved"] is True
assert r["report"]["dryRun"] is False
assert r["report"]["espVerifiedUnchanged"] is True
assert r["report"]["espBefore"]["rawSha256"] == esp_before
assert r["report"]["espAfter"]["rawSha256"] == esp_before
assert r["report"]["actionsExecuted"] >= 9, f"unexpected action count: {r['report']}"
lvs = {lv["lvName"]: lv for lv in r["state"]["lvs"]}
assert set(lvs.keys()) == {"root", "var", "data"}, f"missing LVs: {lvs}"
assert lvs["root"]["detectedFs"] == "ext4"
assert lvs["var"]["detectedFs"] == "xfs"
assert lvs["data"]["detectedFs"] == "ext4"
print(f"  [OK] Initial confirmed apply: executed {r['report']['actionsExecuted']} actions; LVs={list(lvs.keys())}; ESP attested unchanged")
PY

  # 3) Idempotent re-apply check (without markerFiles)
  local tpl_idempotent
  tpl_idempotent="$(cat <<'YAML'
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: generic-lvm-v1
spec:
  disk:
    byPath: /dev/vda
  esp:
    preserve: true
    minSizeMiB: 256
  lvm:
    pvPartitionName: liferaft-lvm
    pvSize: remaining
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: 512MiB
        filesystem: ext4
        resizePolicy: grow-and-shrink
      - name: var
        size: 320MiB
        filesystem: xfs
        resizePolicy: grow-only
      - name: data
        size: 100%FREE
        filesystem: ext4
        resizePolicy: grow-and-shrink
YAML
)"
  local idemp_json
  idemp_json="$(curl -fsS -X POST -H "Content-Type: application/x-yaml" --data-binary "${tpl_idempotent}" \
    "http://127.0.0.1:${API_PORT}/v1/storage/plan")"
  python3 - "${idemp_json}" <<'PY'
import json, sys
p = json.loads(sys.argv[1])
assert p["alreadyConverged"] is True, f"expected converged no-op, got: {p}"
assert p["actions"] == [], f"expected empty actions, got: {p['actions']}"
print("  [OK] Idempotent re-apply plan: alreadyConverged=true, actions=[]")
PY

  # 4) Reject XFS shrink safely (HTTP 422)
  local tpl_bad_xfs
  tpl_bad_xfs="$(cat <<'YAML'
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: bad-xfs-shrink
spec:
  disk:
    byPath: /dev/vda
  esp:
    preserve: true
    minSizeMiB: 256
  lvm:
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: 512MiB
        filesystem: ext4
        resizePolicy: grow-and-shrink
      - name: var
        size: 128MiB
        filesystem: xfs
        resizePolicy: grow-and-shrink
      - name: data
        size: 100%FREE
        filesystem: ext4
        resizePolicy: grow-and-shrink
YAML
)"
  local bad_status
  bad_status="$(curl -sS -o "${LOG_DIR}/bad-xfs.json" -w "%{http_code}" -X POST \
    -H "Content-Type: application/x-yaml" --data-binary "${tpl_bad_xfs}" \
    "http://127.0.0.1:${API_PORT}/v1/storage/plan")"
  if [ "${bad_status}" != "422" ]; then
    echo "ERROR: expected HTTP 422 for XFS shrink, got ${bad_status}: $(cat "${LOG_DIR}/bad-xfs.json")" >&2
    exit 1
  fi
  grep -qi "XFS" "${LOG_DIR}/bad-xfs.json"
  echo "  [OK] XFS shrink rejected with HTTP 422: $(cat "${LOG_DIR}/bad-xfs.json")"

  # 5) Safe ext4 shrink (root 512 -> 384 MiB) + automatic 100%FREE data growth
  local tpl_shrink
  tpl_shrink="$(cat <<'YAML'
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: generic-lvm-shrink-root
spec:
  disk:
    byPath: /dev/vda
  esp:
    preserve: true
    minSizeMiB: 256
  lvm:
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: 384MiB
        filesystem: ext4
        resizePolicy: grow-and-shrink
      - name: var
        size: 320MiB
        filesystem: xfs
        resizePolicy: grow-only
      - name: data
        size: 100%FREE
        filesystem: ext4
        resizePolicy: grow-and-shrink
YAML
)"
  local shrink_json
  shrink_json="$(apply_confirmed_template "${tpl_shrink}")"
  python3 - "${shrink_json}" <<'PY'
import json, sys
r = json.loads(sys.argv[1])
actions = [a["action"] for a in r["plan"]["actions"]]
assert actions == ["shrinkFs", "shrinkLv", "extendLv", "growFs"], f"unexpected shrink sequence: {actions}"
lvs = {lv["lvName"]: lv["lvSizeBytes"] // (1024 * 1024) for lv in r["state"]["lvs"]}
assert lvs["root"] == 384, f"expected root=384 MiB, got {lvs}"
print(f"  [OK] Safe ext4 shrink + reclaim: actions={actions}, LV MiB={lvs}")
PY

  # 6) Simultaneous shrink data (to 512 MiB) + grow root (384 -> 512 MiB) + grow XFS var (320 -> 384 MiB)
  local tpl_rebalance
  tpl_rebalance="$(cat <<'YAML'
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: generic-lvm-rebalance
spec:
  disk:
    byPath: /dev/vda
  esp:
    preserve: true
    minSizeMiB: 256
  lvm:
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: 512MiB
        filesystem: ext4
        resizePolicy: grow-and-shrink
      - name: var
        size: 384MiB
        filesystem: xfs
        resizePolicy: grow-only
      - name: data
        size: 512MiB
        filesystem: ext4
        resizePolicy: grow-and-shrink
YAML
)"
  local rebal_json
  rebal_json="$(apply_confirmed_template "${tpl_rebalance}")"
  python3 - "${rebal_json}" <<'PY'
import json, sys
r = json.loads(sys.argv[1])
lvs = {lv["lvName"]: lv["lvSizeBytes"] // (1024 * 1024) for lv in r["state"]["lvs"]}
assert lvs["root"] == 512, f"expected root=512 MiB, got {lvs}"
assert lvs["var"] == 384, f"expected var=384 MiB (xfs_growfs), got {lvs}"
assert lvs["data"] == 512, f"expected data=512 MiB, got {lvs}"
print(f"  [OK] Rebalance (shrink ext4 data + grow ext4 root + grow xfs var): LV MiB={lvs}")
PY

  # 7) Trigger kexec into Generic Linux mounting /dev/vg_sys/root and reading marker file
  curl -fsS -X POST -H "Content-Type: application/json" \
    -d "{\"ipxeUrl\": \"http://10.0.2.2:${PORT}/52:54:00:12:34:56/hook.ipxe\"}" \
    "http://127.0.0.1:${API_PORT}/v1/boot/kexec" >/dev/null
  wait_for_marker "${serial_log}" "\[GENERIC-LINUX\] LVM_ROOT_MOUNT_SUCCESS" "LVM root mount in kexec'd OS"
  wait_for_marker "${serial_log}" "LVM_ROOT_MARKER=LIFERAFT_LVM_POSITIONED_V1" "positioned OS marker intact after resize"
  wait_for_qemu_exit

  # 8) Verify ESP SHA-256 unchanged after full provisioning + resize + kexec
  local esp_after_p1
  esp_after_p1="$(esp_sha256 "${work_disk}")"
  if [ "${esp_after_p1}" != "${esp_before}" ]; then
    echo "ERROR: ESP checksum changed! before=${esp_before} after=${esp_after_p1}" >&2
    exit 1
  fi
  echo "  [OK] ESP SHA-256 bit-for-bit identical after apply+resize+kexec (${esp_after_p1})"

  # 9) Disk expansion (2 GiB -> 3 GiB) + ExpandGptPartition + ResizePv + GrowFs
  truncate -s 3G "${work_disk}"
  local serial_log2="${LOG_DIR}/lvm-generic-expand.serial.log"
  rm -f "${serial_log2}"
  "${REPO_ROOT}/scripts/qemu-run.sh" \
    --arch "${ARCH}" \
    --disk "${work_disk}" \
    --mem 2048 \
    --api-port "${API_PORT}" \
    --ssh-port "${SSH_PORT}" \
    --serial-log "${serial_log2}" >/dev/null 2>&1 &
  QEMU_PID=$!

  wait_for_api
  local tpl_expand
  tpl_expand="$(cat <<'YAML'
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: generic-lvm-expanded
spec:
  disk:
    byPath: /dev/vda
  esp:
    preserve: true
    minSizeMiB: 256
  lvm:
    pvPartitionName: liferaft-lvm
    pvSize: remaining
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: 512MiB
        filesystem: ext4
        resizePolicy: grow-and-shrink
      - name: var
        size: 384MiB
        filesystem: xfs
        resizePolicy: grow-only
      - name: data
        size: 100%FREE
        filesystem: ext4
        resizePolicy: grow-and-shrink
YAML
)"
  local exp_json
  exp_json="$(apply_confirmed_template "${tpl_expand}")"
  python3 - "${exp_json}" <<'PY'
import json, sys
r = json.loads(sys.argv[1])
actions = [a["action"] for a in r["plan"]["actions"]]
assert "expandGptPartition" in actions and "resizePv" in actions, f"expected expand+pvresize, got {actions}"
vg = r["state"]["vgs"][0]
vg_mib = vg["vgSizeBytes"] // (1024 * 1024)
assert vg_mib >= 2700, f"expected VG >= 2700 MiB after 3 GiB disk expansion, got {vg_mib}"
lvs = {lv["lvName"]: lv["lvSizeBytes"] // (1024 * 1024) for lv in r["state"]["lvs"]}
assert lvs["data"] >= 1800, f"expected data LV to expand into new disk space, got {lvs}"
print(f"  [OK] Disk 2G->3G expansion: actions={actions}, VG={vg_mib} MiB, LV MiB={lvs}")
PY

  stop_bg
  local esp_after_exp
  esp_after_exp="$(esp_sha256 "${work_disk}")"
  if [ "${esp_after_exp}" != "${esp_before}" ]; then
    echo "ERROR: ESP checksum changed after disk expansion! before=${esp_before} after=${esp_after_exp}" >&2
    exit 1
  fi
  echo "  [OK] ESP SHA-256 bit-for-bit identical after disk expansion (${esp_after_exp})"

  # 10) Cold UEFI reboot verification after disk expansion (confirm firmware boots & GPT/LVM/ESP stay intact)
  local serial_log3="${LOG_DIR}/lvm-generic-coldreboot.serial.log"
  rm -f "${serial_log3}"
  "${REPO_ROOT}/scripts/qemu-run.sh" \
    --arch "${ARCH}" \
    --disk "${work_disk}" \
    --mem 2048 \
    --api-port "${API_PORT}" \
    --ssh-port "${SSH_PORT}" \
    --serial-log "${serial_log3}" >/dev/null 2>&1 &
  QEMU_PID=$!

  wait_for_api
  local cold_json
  cold_json="$(curl -fsS "http://127.0.0.1:${API_PORT}/v1/storage/inspect")"
  python3 - "${cold_json}" "${esp_before}" <<'PY'
import json, sys
s = json.loads(sys.argv[1])
esp_before = sys.argv[2]
att = s["disks"][0]["espAttestation"]
assert att["observationStatus"] == "observed", f"expected verified ESP after cold reboot: {att}"
assert att["rawSha256"] == esp_before, f"ESP hash drifted after cold reboot: {att['rawSha256']} != {esp_before}"
vg_mib = s["vgs"][0]["vgSizeBytes"] // (1024 * 1024)
assert vg_mib >= 2700, f"expected expanded VG after cold reboot, got {vg_mib}"
lvs = {lv["lvName"]: lv["lvSizeBytes"] // (1024 * 1024) for lv in s["lvs"]}
assert lvs["data"] >= 1800, f"expected expanded data LV after cold reboot, got {lvs}"
print(f"  [OK] Cold UEFI reboot after expansion: ESP SHA-256 verified, VG={vg_mib} MiB, LV MiB={lvs}")
PY
  stop_bg
  echo "==> PASS Scenario 1 (Generic Full-LVM) on ${ARCH}!"
}

run_talos_hybrid_scenario() {
  echo "================================================================"
  echo "==> Scenario 2: Talos Hybrid GPT + LVM Compatibility (${ARCH})"
  echo "================================================================"

  local talos_arch="arm64"
  [ "${ARCH}" = "x86_64" ] && talos_arch="amd64"
  local asset_dir="${REPO_ROOT}/.cache/talos/${TALOS_VERSION}"
  mkdir -p "${asset_dir}"
  for artifact in "vmlinuz-${talos_arch}" "initramfs-${talos_arch}.xz"; do
    if [ ! -f "${asset_dir}/${artifact}" ]; then
      echo "  Downloading Talos ${TALOS_VERSION} ${artifact}..."
      curl -fL --retry 3 -o "${asset_dir}/${artifact}.tmp" \
        "https://github.com/siderolabs/talos/releases/download/${TALOS_VERSION}/${artifact}"
      mv -f "${asset_dir}/${artifact}.tmp" "${asset_dir}/${artifact}"
    fi
  done

  local work_disk="${LOG_DIR}/lvm-talos.raw"
  local serial_log="${LOG_DIR}/lvm-talos.serial.log"
  local smee_log="${LOG_DIR}/lvm-talos.smee.log"
  rm -f "${work_disk}" "${serial_log}" "${smee_log}"
  cp -f "${BUILD_DIR}/disk.raw" "${work_disk}"
  enable_dev_api_writes "${work_disk}"
  # Expand raw image to 3 GiB so ESP (256M) + META (1M) + STATE (100M) + EPHEMERAL (1024M) + vg_data (~1.6 GiB) fit cleanly.
  truncate -s 3G "${work_disk}"

  local esp_before
  esp_before="$(esp_sha256 "${work_disk}")"
  echo "  ESP SHA-256 (before): ${esp_before}"

  python3 "${REPO_ROOT}/tools/qemu/mock-smee.py" \
    --target talos \
    --arch "${ARCH}" \
    --asset-dir "${asset_dir}" \
    --port "${PORT}" \
    --hold >"${smee_log}" 2>&1 &
  SMEE_PID=$!
  sleep 1

  "${REPO_ROOT}/scripts/qemu-run.sh" \
    --arch "${ARCH}" \
    --disk "${work_disk}" \
    --mem 3072 \
    --api-port "${API_PORT}" \
    --ssh-port "${SSH_PORT}" \
    --serial-log "${serial_log}" >/dev/null 2>&1 &
  QEMU_PID=$!

  wait_for_api
  echo "  [OK] liferaft REST API ready on :${API_PORT}"

  local tpl_talos
  tpl_talos="$(cat <<'YAML'
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: talos-hybrid-v1
spec:
  disk:
    byPath: /dev/vda
  esp:
    preserve: true
    minSizeMiB: 256
  gptPartitions:
    - name: META
      sizeMiB: 1
      filesystem: raw
    - name: STATE
      sizeMiB: 100
      filesystem: raw
      label: STATE
    - name: EPHEMERAL
      sizeMiB: 1024
      filesystem: xfs
      label: EPHEMERAL
  lvm:
    pvPartitionName: talos-lvm
    pvSize: remaining
    volumeGroup: vg_data
    logicalVolumes:
      - name: k8s_pvs
        size: 100%FREE
        filesystem: ext4
        label: k8s-pvs
        resizePolicy: grow-only
  osPositioning:
    mode: talos-hybrid
YAML
)"
  local apply_json
  apply_json="$(apply_confirmed_template "${tpl_talos}")"
  python3 - "${apply_json}" <<'PY'
import json, sys
r = json.loads(sys.argv[1])
parts = [p["name"] for p in r["state"]["disks"][0]["partitions"]]
assert parts[1:5] == ["META", "STATE", "EPHEMERAL", "talos-lvm"], f"unexpected GPT layout: {parts}"
vgs = [v["vgName"] for v in r["state"]["vgs"]]
assert "vg_data" in vgs, f"vg_data missing: {vgs}"
lvs = [lv["lvName"] for lv in r["state"]["lvs"]]
assert "k8s_pvs" in lvs, f"k8s_pvs LV missing: {lvs}"
print(f"  [OK] Talos hybrid layout applied: GPT={parts}, VGs={vgs}, LVs={lvs}")
PY

  # Kexec into Talos Linux v1.9.5 and confirm clean boot without touching ESP or vg_data
  curl -fsS -X POST -H "Content-Type: application/json" \
    -d "{\"ipxeUrl\": \"http://10.0.2.2:${PORT}/52:54:00:12:34:56/hook.ipxe\"}" \
    "http://127.0.0.1:${API_PORT}/v1/boot/kexec" >/dev/null
  wait_for_marker "${serial_log}" "this machine is reachable at|entering maintenance mode|\[talos\] machine is running in maintenance mode" "Talos v1.9.5 boot on hybrid GPT+LVM disk"
  stop_bg

  local esp_after
  esp_after="$(esp_sha256 "${work_disk}")"
  if [ "${esp_after}" != "${esp_before}" ]; then
    echo "ERROR: ESP checksum changed after Talos boot! before=${esp_before} after=${esp_after}" >&2
    exit 1
  fi
  echo "  [OK] ESP SHA-256 bit-for-bit identical after Talos v1.9.5 boot (${esp_after})"

  # Reboot liferaft briefly to confirm vg_data/k8s_pvs + GPT partitions survived Talos boot intact
  local serial_verify="${LOG_DIR}/lvm-talos-verify.serial.log"
  rm -f "${serial_verify}"
  python3 "${REPO_ROOT}/tools/qemu/mock-smee.py" \
    --target talos \
    --arch "${ARCH}" \
    --asset-dir "${asset_dir}" \
    --port "${PORT}" \
    --hold >/dev/null 2>&1 &
  SMEE_PID=$!
  sleep 1
  "${REPO_ROOT}/scripts/qemu-run.sh" \
    --arch "${ARCH}" \
    --disk "${work_disk}" \
    --mem 2048 \
    --api-port "${API_PORT}" \
    --ssh-port "${SSH_PORT}" \
    --serial-log "${serial_verify}" >/dev/null 2>&1 &
  QEMU_PID=$!
  wait_for_api
  local post_talos_json
  post_talos_json="$(curl -fsS "http://127.0.0.1:${API_PORT}/v1/storage/inspect")"
  python3 - "${post_talos_json}" "${esp_before}" <<'PY'
import json, sys
s = json.loads(sys.argv[1])
esp_before = sys.argv[2]
att = s["disks"][0]["espAttestation"]
assert att["observationStatus"] == "observed" and att["rawSha256"] == esp_before, f"ESP attestation mismatch after Talos: {att}"
parts = [p["name"] for p in s["disks"][0]["partitions"]]
assert parts[1:5] == ["META", "STATE", "EPHEMERAL", "talos-lvm"], f"GPT disturbed by Talos: {parts}"
vgs = [v["vgName"] for v in s["vgs"]]
lvs = {lv["lvName"]: lv for lv in s["lvs"]}
assert "vg_data" in vgs and "k8s_pvs" in lvs, f"vg_data disturbed by Talos: vgs={vgs} lvs={lvs}"
# Cold-boot passive inspect must never auto-activate VGs: k8s_pvs stays inactive with lv-inactive status.
assert lvs["k8s_pvs"]["active"] is False and lvs["k8s_pvs"]["fsProbeStatus"] == "lv-inactive", f"expected passive inactive LV on cold boot: {lvs['k8s_pvs']}"
print(f"  [OK] Post-Talos passive inspect: GPT={parts}, VGs={vgs}, LV=k8s_pvs (inactive, passive), ESP SHA-256 verified!")
PY
  stop_bg
  echo "==> PASS Scenario 2 (Talos Hybrid GPT + LVM) on ${ARCH}!"
}

case "${MODE}" in
  generic)
    run_generic_lvm_scenario
    ;;
  talos)
    run_talos_hybrid_scenario
    ;;
  all)
    run_generic_lvm_scenario
    run_talos_hybrid_scenario
    ;;
  *)
    echo "Unsupported mode: ${MODE} (expected generic, talos, or all)" >&2
    exit 1
    ;;
esac
