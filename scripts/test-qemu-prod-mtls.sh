#!/usr/bin/env bash
set -euo pipefail

# End-to-end QEMU UEFI verification of production profile fail-closed & mTLS + OU RBAC.
#
# Verifies three phases on the requested architecture (aarch64 or x86_64):
#   Phase A: prod UKI without PKI fails closed (API_LISTENER_DISABLED, ssh=disabled, no :8443 listener)
#   Phase B: prod UKI with ephemeral PKI on ESP /liferaft/pki/ serves HTTPS + mTLS:
#            - rejects plaintext HTTP, missing client cert, untrusted CA cert
#            - rejects valid-CA cert without role OU (HTTP 403)
#            - enforces OU=readonly / OU=bmc-automation / OU=admin RBAC across endpoints
#            - returns 404 on unknown routes and 405 on wrong HTTP methods
#            - succeeds on admin confirmed POST /v1/storage/apply with verified ESP attestation
#   Phase C: prod UKI with ephemeral PKI embedded in initramfs via LIFERAFT_PKI_DIR
#            boots from a clean ESP (no /liferaft/pki/) and serves HTTPS + mTLS
#            (pki_source=initramfs:/etc/liferaft/pki)
#
# Usage:
#   scripts/test-qemu-prod-mtls.sh [aarch64|x86_64]

ARCH="${1:-aarch64}"
API_PORT="${QEMU_API_PORT:-18446}"
SSH_PORT="${QEMU_SSH_PORT:-12225}"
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

PKI_TMP="$(mktemp -d "${LOG_DIR}/mtls-pki.XXXXXX")"
QEMU_PID=""

stop_qemu() {
  if [ -n "${QEMU_PID}" ]; then
    kill "${QEMU_PID}" 2>/dev/null || true
    wait "${QEMU_PID}" 2>/dev/null || true
    QEMU_PID=""
  fi
}

cleanup() {
  stop_qemu
  rm -rf "${PKI_TMP}"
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

generate_ephemeral_pki() {
  local dir="$1"
  mkdir -p "${dir}/node" "${dir}/clients" "${dir}/untrusted"

  cat > "${dir}/ca.cnf" <<'CNF'
[req]
distinguished_name = dn
x509_extensions = v3_ca
prompt = no
[dn]
CN = liferaft-test-ca
[v3_ca]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign,cRLSign
subjectKeyIdentifier = hash
CNF

  cat > "${dir}/server.ext" <<'EXT'
basicConstraints = CA:FALSE
keyUsage = digitalSignature,keyEncipherment
extendedKeyUsage = serverAuth
subjectAltName = IP:127.0.0.1,DNS:localhost
EXT

  cat > "${dir}/client.ext" <<'EXT'
basicConstraints = CA:FALSE
keyUsage = digitalSignature
extendedKeyUsage = clientAuth
EXT

  # Primary CA
  openssl req -x509 -newkey rsa:2048 -nodes -sha256 \
    -keyout "${dir}/ca.key" -out "${dir}/node/ca.crt" -days 2 \
    -config "${dir}/ca.cnf" >/dev/null 2>&1

  # Node server cert + key
  openssl req -newkey rsa:2048 -nodes -sha256 \
    -keyout "${dir}/node/node.key" -out "${dir}/node.csr" \
    -subj "/CN=liferaft-node" >/dev/null 2>&1
  openssl x509 -req -in "${dir}/node.csr" \
    -CA "${dir}/node/ca.crt" -CAkey "${dir}/ca.key" -CAcreateserial \
    -sha256 -out "${dir}/node/node.crt" -days 2 \
    -extfile "${dir}/server.ext" >/dev/null 2>&1

  # Client certs for each role + missing-OU client cert
  for spec in \
    "readonly:/CN=op-readonly/OU=readonly" \
    "automation:/CN=op-auto/OU=bmc-automation" \
    "admin:/CN=op-admin/OU=admin" \
    "norole:/CN=op-norole"
  do
    local name="${spec%%:*}"
    local subj="${spec#*:}"
    openssl req -newkey rsa:2048 -nodes -sha256 \
      -keyout "${dir}/clients/${name}.key" -out "${dir}/clients/${name}.csr" \
      -subj "${subj}" >/dev/null 2>&1
    openssl x509 -req -in "${dir}/clients/${name}.csr" \
      -CA "${dir}/node/ca.crt" -CAkey "${dir}/ca.key" -CAcreateserial \
      -sha256 -out "${dir}/clients/${name}.crt" -days 2 \
      -extfile "${dir}/client.ext" >/dev/null 2>&1
  done

  # Untrusted CA + untrusted client cert
  openssl req -x509 -newkey rsa:2048 -nodes -sha256 \
    -keyout "${dir}/untrusted/ca.key" -out "${dir}/untrusted/ca.crt" -days 2 \
    -config "${dir}/ca.cnf" >/dev/null 2>&1
  openssl req -newkey rsa:2048 -nodes -sha256 \
    -keyout "${dir}/untrusted/client.key" -out "${dir}/untrusted/client.csr" \
    -subj "/CN=evil-admin/OU=admin" >/dev/null 2>&1
  openssl x509 -req -in "${dir}/untrusted/client.csr" \
    -CA "${dir}/untrusted/ca.crt" -CAkey "${dir}/untrusted/ca.key" -CAcreateserial \
    -sha256 -out "${dir}/untrusted/client.crt" -days 2 \
    -extfile "${dir}/client.ext" >/dev/null 2>&1
}

echo "==> Generating ephemeral mTLS PKI in ${PKI_TMP}..."
generate_ephemeral_pki "${PKI_TMP}"

echo "================================================================"
echo "==> Phase A: prod UKI without PKI must fail closed (${ARCH})"
echo "================================================================"

LIFERAFT_PROFILE=prod LIFERAFT_WAIT=1 LIFERAFT_IPXE_URL="" \
  "${REPO_ROOT}/scripts/build-uki.sh" "${ARCH}"
LIFERAFT_PROFILE=prod LIFERAFT_DISK_OUT="build/${ARCH}/disk-prod-nopki.raw" \
  "${REPO_ROOT}/scripts/build-esp-disk.sh" "${ARCH}"

DISK_A="${LOG_DIR}/prod-nopki.raw"
SERIAL_A="${LOG_DIR}/prod-nopki.serial.log"
rm -f "${DISK_A}" "${SERIAL_A}"
cp -f "${BUILD_DIR}/disk-prod-nopki.raw" "${DISK_A}"

"${REPO_ROOT}/scripts/qemu-run.sh" \
  --arch "${ARCH}" \
  --disk "${DISK_A}" \
  --mem 2048 \
  --api-port "${API_PORT}" \
  --ssh-port "${SSH_PORT}" \
  --serial-log "${SERIAL_A}" >/dev/null 2>&1 &
QEMU_PID=$!

wait_for_marker "${SERIAL_A}" "\[LIFERAFT\] CONTROL_LOOP_ACTIVE" "prod agent startup (no PKI)"
grep -Fq "API_LISTENER_DISABLED" "${SERIAL_A}"
grep -Fq "profile=prod" "${SERIAL_A}"
grep -Fq "ssh=disabled" "${SERIAL_A}"
grep -Fq "DISABLED (missing/invalid mTLS PKI)" "${SERIAL_A}"

if curl -fsS --max-time 3 "http://127.0.0.1:${API_PORT}/v1/status" >/dev/null 2>&1; then
  echo "ERROR: plaintext HTTP unexpectedly answered on prod UKI without PKI!" >&2
  exit 1
fi
if curl -fsSk --max-time 3 "https://127.0.0.1:${API_PORT}/v1/status" >/dev/null 2>&1; then
  echo "ERROR: HTTPS unexpectedly answered on prod UKI without PKI!" >&2
  exit 1
fi
echo "  [OK] Phase A verified: prod UKI without PKI disabled :8443 listener and SSH"
stop_qemu

echo "================================================================"
echo "==> Phase B: prod UKI with ESP /liferaft/pki mTLS + OU RBAC (${ARCH})"
echo "================================================================"

DISK_B="${LOG_DIR}/prod-esp-pki.raw"
SERIAL_B="${LOG_DIR}/prod-esp-pki.serial.log"
rm -f "${DISK_B}" "${SERIAL_B}"
cp -f "${BUILD_DIR}/disk-prod-nopki.raw" "${DISK_B}"

# Copy ephemeral node PKI into ESP /liferaft/pki/
DISK_B_REL="${DISK_B#"${REPO_ROOT}/"}"
docker run --rm \
  --platform "${DOCKER_PLATFORM}" \
  -v "${REPO_ROOT}:/workspace" \
  -v "${PKI_TMP}/node:/tmp/pki:ro" \
  -w /workspace \
  "liferaft-builder:${ARCH}" \
  bash -euo pipefail -c "
    mmd -D s -i '${DISK_B_REL}@@1M' ::/liferaft >/dev/null 2>&1 || true
    mmd -D s -i '${DISK_B_REL}@@1M' ::/liferaft/pki >/dev/null 2>&1 || true
    mcopy -o -i '${DISK_B_REL}@@1M' /tmp/pki/ca.crt ::/liferaft/pki/ca.crt
    mcopy -o -i '${DISK_B_REL}@@1M' /tmp/pki/node.crt ::/liferaft/pki/node.crt
    mcopy -o -i '${DISK_B_REL}@@1M' /tmp/pki/node.key ::/liferaft/pki/node.key
  "

"${REPO_ROOT}/scripts/qemu-run.sh" \
  --arch "${ARCH}" \
  --disk "${DISK_B}" \
  --mem 2048 \
  --api-port "${API_PORT}" \
  --ssh-port "${SSH_PORT}" \
  --serial-log "${SERIAL_B}" >/dev/null 2>&1 &
QEMU_PID=$!

wait_for_marker "${SERIAL_B}" "\[LIFERAFT\] HTTPS_MTLS_LISTENING" "prod HTTPS mTLS listener (ESP PKI)"
grep -Fq "pki_source=esp:/liferaft/pki" "${SERIAL_B}"
if grep -Fq "PRIVATE KEY" "${SERIAL_B}"; then
  echo "ERROR: private key material leaked into serial log!" >&2
  exit 1
fi

CA_CRT="${PKI_TMP}/node/ca.crt"
RO_CRT="${PKI_TMP}/clients/readonly.crt"
RO_KEY="${PKI_TMP}/clients/readonly.key"
AUTO_CRT="${PKI_TMP}/clients/automation.crt"
AUTO_KEY="${PKI_TMP}/clients/automation.key"
ADM_CRT="${PKI_TMP}/clients/admin.crt"
ADM_KEY="${PKI_TMP}/clients/admin.key"
NOROLE_CRT="${PKI_TMP}/clients/norole.crt"
NOROLE_KEY="${PKI_TMP}/clients/norole.key"
BAD_CRT="${PKI_TMP}/untrusted/client.crt"
BAD_KEY="${PKI_TMP}/untrusted/client.key"

# 1) Plaintext HTTP, missing client cert, and untrusted-CA client cert must fail
if curl -fsS --max-time 5 "http://127.0.0.1:${API_PORT}/v1/status" >/dev/null 2>&1; then
  echo "ERROR: plaintext HTTP unexpectedly succeeded against mTLS endpoint!" >&2
  exit 1
fi
if curl -fsS --max-time 5 --cacert "${CA_CRT}" "https://127.0.0.1:${API_PORT}/v1/status" >/dev/null 2>&1; then
  echo "ERROR: HTTPS without client cert unexpectedly succeeded!" >&2
  exit 1
fi
if curl -fsS --max-time 5 --cacert "${CA_CRT}" --cert "${BAD_CRT}" --key "${BAD_KEY}" \
  "https://127.0.0.1:${API_PORT}/v1/status" >/dev/null 2>&1; then
  echo "ERROR: untrusted-CA client cert unexpectedly succeeded!" >&2
  exit 1
fi
echo "  [OK] Rejected plaintext HTTP, missing client cert, and untrusted-CA client cert"

# 2) Valid-CA cert missing role OU -> HTTP 403
RESP_FILE="${LOG_DIR}/mtls-resp.json"
CODE="$(curl -sS --max-time 10 --cacert "${CA_CRT}" --cert "${NOROLE_CRT}" --key "${NOROLE_KEY}" \
  -o "${RESP_FILE}" -w "%{http_code}" "https://127.0.0.1:${API_PORT}/v1/status")"
if [ "${CODE}" != "403" ]; then
  echo "ERROR: expected HTTP 403 for cert without role OU, got ${CODE}: $(cat "${RESP_FILE}")" >&2
  exit 1
fi
echo "  [OK] Valid-CA cert without role OU rejected (HTTP 403)"

# 3) OU=readonly checks: status/inspect/preview allowed, 404/405 enforced, kexec/commit denied (403)
STATUS_JSON="$(curl -fsS --max-time 10 --cacert "${CA_CRT}" --cert "${RO_CRT}" --key "${RO_KEY}" \
  "https://127.0.0.1:${API_PORT}/v1/status")"
python3 - "${STATUS_JSON}" <<'PY'
import json, sys
s = json.loads(sys.argv[1])
assert s["profile"] == "prod", f"expected prod profile: {s}"
assert s["api_mode"] == "https-mtls", f"expected https-mtls: {s}"
assert s["ssh_mode"] == "disabled", f"expected ssh disabled: {s}"
print(f"  [OK] OU=readonly GET /v1/status: profile={s['profile']} api_mode={s['api_mode']} ssh_mode={s['ssh_mode']}")
PY

CODE="$(curl -sS --max-time 10 --cacert "${CA_CRT}" --cert "${RO_CRT}" --key "${RO_KEY}" \
  -o "${RESP_FILE}" -w "%{http_code}" "https://127.0.0.1:${API_PORT}/does-not-exist")"
if [ "${CODE}" != "404" ]; then
  echo "ERROR: expected HTTP 404 on unknown route, got ${CODE}: $(cat "${RESP_FILE}")" >&2
  exit 1
fi

CODE="$(curl -sS --max-time 10 --cacert "${CA_CRT}" --cert "${RO_CRT}" --key "${RO_KEY}" \
  -X DELETE -o "${RESP_FILE}" -w "%{http_code}" "https://127.0.0.1:${API_PORT}/v1/status")"
if [ "${CODE}" != "405" ]; then
  echo "ERROR: expected HTTP 405 on DELETE /v1/status, got ${CODE}: $(cat "${RESP_FILE}")" >&2
  exit 1
fi
echo "  [OK] Unknown route -> HTTP 404, wrong method -> HTTP 405"

CODE="$(curl -sS --max-time 10 --cacert "${CA_CRT}" --cert "${RO_CRT}" --key "${RO_KEY}" \
  -X POST -H "Content-Type: application/json" -d '{}' \
  -o "${RESP_FILE}" -w "%{http_code}" "https://127.0.0.1:${API_PORT}/v1/boot/kexec")"
if [ "${CODE}" != "403" ]; then
  echo "ERROR: expected HTTP 403 for OU=readonly POST /v1/boot/kexec, got ${CODE}: $(cat "${RESP_FILE}")" >&2
  exit 1
fi

TPL_MTLS="$(cat <<'YAML'
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: prod-mtls-lvm
spec:
  disk:
    byPath: /dev/vda
  esp:
    preserve: true
    minSizeMiB: 256
  lvm:
    pvPartitionName: prod-lvm
    pvSize: remaining
    volumeGroup: vg_prod
    logicalVolumes:
      - name: root
        size: 512MiB
        filesystem: ext4
YAML
)"

# readonly can preview POST /v1/storage/apply
CODE="$(curl -sS --max-time 15 --cacert "${CA_CRT}" --cert "${RO_CRT}" --key "${RO_KEY}" \
  -X POST -H "Content-Type: application/x-yaml" --data-binary "${TPL_MTLS}" \
  -o "${RESP_FILE}" -w "%{http_code}" "https://127.0.0.1:${API_PORT}/v1/storage/apply")"
if [ "${CODE}" != "200" ]; then
  echo "ERROR: expected HTTP 200 for OU=readonly preview apply, got ${CODE}: $(cat "${RESP_FILE}")" >&2
  exit 1
fi
PLAN_DIGEST="$(python3 -c 'import json, sys; r=json.load(open(sys.argv[1])); assert r["outcome"]=="preview"; d=r["plan"]["planDigest"]; assert len(d)==64; print(d)' "${RESP_FILE}")"

# readonly CANNOT commit POST /v1/storage/apply?confirm=true
CODE="$(curl -sS --max-time 15 --cacert "${CA_CRT}" --cert "${RO_CRT}" --key "${RO_KEY}" \
  -X POST -H "Content-Type: application/x-yaml" --data-binary "${TPL_MTLS}" \
  -o "${RESP_FILE}" -w "%{http_code}" "https://127.0.0.1:${API_PORT}/v1/storage/apply?confirm=true&plan_digest=${PLAN_DIGEST}")"
if [ "${CODE}" != "403" ]; then
  echo "ERROR: expected HTTP 403 for OU=readonly confirmed apply, got ${CODE}: $(cat "${RESP_FILE}")" >&2
  exit 1
fi
echo "  [OK] OU=readonly RBAC verified (preview 200, kexec 403, confirmed apply 403)"

# 4) OU=bmc-automation checks: kexec authorized (returns 400 with empty body & no default ipxe_url), storage commit denied (403)
CODE="$(curl -sS --max-time 10 --cacert "${CA_CRT}" --cert "${AUTO_CRT}" --key "${AUTO_KEY}" \
  -X POST -H "Content-Type: application/json" -d '{}' \
  -o "${RESP_FILE}" -w "%{http_code}" "https://127.0.0.1:${API_PORT}/v1/boot/kexec")"
if [ "${CODE}" != "400" ]; then
  echo "ERROR: expected HTTP 400 (authorized, missing ipxeUrl) for OU=bmc-automation kexec, got ${CODE}: $(cat "${RESP_FILE}")" >&2
  exit 1
fi

CODE="$(curl -sS --max-time 15 --cacert "${CA_CRT}" --cert "${AUTO_CRT}" --key "${AUTO_KEY}" \
  -X POST -H "Content-Type: application/x-yaml" --data-binary "${TPL_MTLS}" \
  -o "${RESP_FILE}" -w "%{http_code}" "https://127.0.0.1:${API_PORT}/v1/storage/apply?confirm=true&plan_digest=${PLAN_DIGEST}")"
if [ "${CODE}" != "403" ]; then
  echo "ERROR: expected HTTP 403 for OU=bmc-automation confirmed apply, got ${CODE}: $(cat "${RESP_FILE}")" >&2
  exit 1
fi
echo "  [OK] OU=bmc-automation RBAC verified (kexec authorized -> 400 missing URL, confirmed apply -> 403)"

# 5) OU=admin checks: confirmed apply commits cleanly with verified ESP attestation
CODE="$(curl -sS --max-time 30 --cacert "${CA_CRT}" --cert "${ADM_CRT}" --key "${ADM_KEY}" \
  -X POST -H "Content-Type: application/x-yaml" --data-binary "${TPL_MTLS}" \
  -o "${RESP_FILE}" -w "%{http_code}" "https://127.0.0.1:${API_PORT}/v1/storage/apply?confirm=true&plan_digest=${PLAN_DIGEST}")"
if [ "${CODE}" != "200" ]; then
  echo "ERROR: expected HTTP 200 for OU=admin confirmed apply, got ${CODE}: $(cat "${RESP_FILE}")" >&2
  exit 1
fi
python3 - "${RESP_FILE}" <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))
assert r["outcome"] == "committed", f"expected committed, got {r.get('outcome')}"
assert r["report"]["espVerifiedUnchanged"] is True, f"expected espVerifiedUnchanged=true: {r['report']}"
vgs = [v["vgName"] for v in r["state"]["vgs"]]
assert "vg_prod" in vgs, f"expected vg_prod in {vgs}"
print(f"  [OK] OU=admin confirmed apply succeeded: VGs={vgs}, espVerifiedUnchanged=true")
PY

stop_qemu

echo "================================================================"
echo "==> Phase C: prod UKI with embedded initramfs PKI via LIFERAFT_PKI_DIR (${ARCH})"
echo "================================================================"

LIFERAFT_PROFILE=prod LIFERAFT_WAIT=1 LIFERAFT_IPXE_URL="" LIFERAFT_PKI_DIR="${PKI_TMP}/node" \
  "${REPO_ROOT}/scripts/build-uki.sh" "${ARCH}"
LIFERAFT_PROFILE=prod LIFERAFT_DISK_OUT="build/${ARCH}/disk-prod-embedded-pki.raw" \
  "${REPO_ROOT}/scripts/build-esp-disk.sh" "${ARCH}"

DISK_C="${LOG_DIR}/prod-embedded-pki.raw"
SERIAL_C="${LOG_DIR}/prod-embedded-pki.serial.log"
rm -f "${DISK_C}" "${SERIAL_C}"
cp -f "${BUILD_DIR}/disk-prod-embedded-pki.raw" "${DISK_C}"

"${REPO_ROOT}/scripts/qemu-run.sh" \
  --arch "${ARCH}" \
  --disk "${DISK_C}" \
  --mem 2048 \
  --api-port "${API_PORT}" \
  --ssh-port "${SSH_PORT}" \
  --serial-log "${SERIAL_C}" >/dev/null 2>&1 &
QEMU_PID=$!

wait_for_marker "${SERIAL_C}" "\[LIFERAFT\] HTTPS_MTLS_LISTENING" "prod HTTPS mTLS listener (embedded PKI)"
grep -Fq "pki_source=initramfs:/etc/liferaft/pki" "${SERIAL_C}"

STATUS_C="$(curl -fsS --max-time 10 --cacert "${CA_CRT}" --cert "${RO_CRT}" --key "${RO_KEY}" \
  "https://127.0.0.1:${API_PORT}/v1/status")"
python3 - "${STATUS_C}" <<'PY'
import json, sys
s = json.loads(sys.argv[1])
assert s["profile"] == "prod" and s["api_mode"] == "https-mtls" and s["ssh_mode"] == "disabled", s
print("  [OK] Phase C verified: embedded initramfs PKI served HTTPS+mTLS from clean ESP")
PY

stop_qemu
echo "==> PASS QEMU UEFI Prod Fail-Closed & mTLS RBAC E2E (${ARCH})!"
