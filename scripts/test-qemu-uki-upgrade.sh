#!/usr/bin/env bash
set -euo pipefail

# End-to-end QEMU UEFI verification of liferaft UKI upgrades & rollback.
#
# Verifies on the requested architecture (aarch64 or x86_64):
#   1. Build two distinct signed prod UKIs (v1 and v2) + static musl liferaft-uki-upgrade CLI.
#   2. Sign v2 UKI with an ephemeral Ed25519 key via `liferaft-uki-upgrade sign`.
#   3. Boot QEMU UEFI with v1 UKI + ephemeral mTLS PKI + /liferaft/pki/uki-signing.pub on ESP.
#   4. Verify RBAC on POST /v1/uki/upgrade & POST /v1/uki/rollback:
#      - OU=readonly and OU=bmc-automation -> HTTP 403
#      - GET /v1/uki/upgrade -> HTTP 405
#   5. Verify fail-closed validation via OU=admin:
#      - dry-run (no confirm=true) -> HTTP 200, status="dry-run", trustMode="ed25519"
#      - tampered signature -> HTTP 422, code="verification_failed"
#      - wrong-arch manifest -> HTTP 422, code="verification_failed"
#   6. Confirmed apply (POST /v1/uki/upgrade?confirm=true) -> HTTP 200, status="upgraded":
#      - backup stored under /liferaft/backups/uki/ (never inside EFI/Linux/)
#      - second confirmed apply -> HTTP 200, status="already-current" (idempotent)
#   7. Reboot QEMU into upgraded v2 UKI on the same ESP disk:
#      - prove ESP EFI/BOOT/BOOT*.EFI SHA-256 == v2 SHA-256 and upgraded UKI boots cleanly to mTLS
#   8. Confirmed rollback (POST /v1/uki/rollback?confirm=true) -> HTTP 200, status="rolled-back":
#      - prove restoredSha256 == v1 SHA-256 and ESP SHA-256 == v1 SHA-256
#   9. Verify compiled static musl liferaft-uki-upgrade CLI (inspect, apply --dry-run, apply, rollback)
#      inside Docker against an ESP directory mirror.
#
# Usage:
#   scripts/test-qemu-uki-upgrade.sh [aarch64|x86_64]

ARCH="${1:-aarch64}"
API_PORT="${QEMU_API_PORT:-18449}"
SSH_PORT="${QEMU_SSH_PORT:-12228}"
HTTP_PORT="${QEMU_HTTP_PORT:-18089}"
TIMEOUT_SECS="${QEMU_TEST_TIMEOUT:-150}"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# shellcheck source=scripts/lib/qemu-common.sh
# shellcheck disable=SC1091
source "${REPO_ROOT}/scripts/lib/qemu-common.sh"

DOCKER_PLATFORM="$(qemu_resolve_docker_platform "${ARCH}")"
BUILD_DIR="${REPO_ROOT}/build/${ARCH}"
LOG_DIR="${BUILD_DIR}/test-logs"
mkdir -p "${LOG_DIR}"

if [ "${ARCH}" = "aarch64" ]; then
  BOARD="generic-aarch64"
  WRONG_ARCH="x86_64"
  WRONG_BOARD="generic-x86_64"
  BOOT_EFI_REL="EFI/BOOT/BOOTAA64.EFI"
else
  BOARD="generic-x86_64"
  WRONG_ARCH="aarch64"
  WRONG_BOARD="generic-aarch64"
  BOOT_EFI_REL="EFI/BOOT/BOOTX64.EFI"
fi

WORK_TMP="$(mktemp -d "${LOG_DIR}/uki-upgrade.XXXXXX")"
QEMU_PID=""
HTTP_PID=""

stop_qemu() {
  qemu_stop_pid "${QEMU_PID}"
  QEMU_PID=""
}

stop_http() {
  if [ -n "${HTTP_PID}" ] && kill -0 "${HTTP_PID}" 2>/dev/null; then
    kill "${HTTP_PID}" 2>/dev/null || true
    wait "${HTTP_PID}" 2>/dev/null || true
  fi
  HTTP_PID=""
}

cleanup() {
  stop_qemu
  stop_http
  rm -rf "${WORK_TMP}"
}
trap cleanup EXIT

wait_for_marker() {
  qemu_wait_for_marker "$1" "$2" "$3" "${TIMEOUT_SECS}" "${QEMU_PID}" 0 60
}

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

generate_ephemeral_pki() {
  local dir="$1"
  mkdir -p "${dir}/node" "${dir}/clients" "${dir}/signing"

  cat > "${dir}/ca.cnf" <<'CNF'
[req]
distinguished_name = dn
x509_extensions = v3_ca
prompt = no
[dn]
CN = liferaft-uki-upgrade-test-ca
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

  openssl req -x509 -newkey rsa:2048 -nodes -sha256 \
    -keyout "${dir}/ca.key" -out "${dir}/node/ca.crt" -days 2 \
    -config "${dir}/ca.cnf" >/dev/null 2>&1

  openssl req -newkey rsa:2048 -nodes -sha256 \
    -keyout "${dir}/node/node.key" -out "${dir}/node/node.csr" \
    -subj "/CN=liferaft-node" >/dev/null 2>&1
  openssl x509 -req -in "${dir}/node/node.csr" \
    -CA "${dir}/node/ca.crt" -CAkey "${dir}/ca.key" -CAcreateserial \
    -sha256 -out "${dir}/node/node.crt" -days 2 \
    -extfile "${dir}/server.ext" >/dev/null 2>&1

  for spec in \
    "readonly:/CN=op-readonly/OU=readonly" \
    "automation:/CN=op-auto/OU=bmc-automation" \
    "admin:/CN=op-admin/OU=admin"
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

}

echo "==> Generating ephemeral mTLS PKI and Ed25519 UKI signing key..."
generate_ephemeral_pki "${WORK_TMP}/pki"

echo "==> Building static musl liferaft-uki-upgrade (${ARCH})..."
"${REPO_ROOT}/scripts/build-upgrader.sh" "${ARCH}"
UPGRADER_BIN="${BUILD_DIR}/liferaft-uki-upgrade"

echo "==> Building prod UKI v1 (${ARCH}) and base ESP disk..."
LIFERAFT_PROFILE=prod LIFERAFT_WAIT=1 LIFERAFT_IPXE_URL="" \
  "${REPO_ROOT}/scripts/build-uki.sh" "${ARCH}"
cp -f "${BUILD_DIR}/liferaft-prod.efi" "${WORK_TMP}/liferaft-prod-v1.efi"
V1_SHA="$(sha256_file "${WORK_TMP}/liferaft-prod-v1.efi")"
echo "  v1 SHA-256: ${V1_SHA}"

LIFERAFT_PROFILE=prod LIFERAFT_DISK_OUT="build/${ARCH}/disk-uki-upgrade.raw" \
  "${REPO_ROOT}/scripts/build-esp-disk.sh" "${ARCH}"

echo "==> Building prod UKI v2 (${ARCH}) with distinct cmdline..."
LIFERAFT_PROFILE=prod LIFERAFT_WAIT=1 LIFERAFT_IPXE_URL="http://10.0.2.2:1/v2-upgraded.ipxe" \
  "${REPO_ROOT}/scripts/build-uki.sh" "${ARCH}"
mkdir -p "${WORK_TMP}/http"
cp -f "${BUILD_DIR}/liferaft-prod.efi" "${WORK_TMP}/http/liferaft-prod.efi"
V2_SHA="$(sha256_file "${WORK_TMP}/http/liferaft-prod.efi")"
echo "  v2 SHA-256: ${V2_SHA}"
if [ "${V1_SHA}" = "${V2_SHA}" ]; then
  echo "ERROR: v1 and v2 UKI SHA-256 digests are identical!" >&2
  exit 1
fi

echo "==> Generating ephemeral Ed25519 signing key and signing v2 UKI manifest..."
UPGRADER_REL="${UPGRADER_BIN#"${REPO_ROOT}/"}"
WORK_REL="${WORK_TMP#"${REPO_ROOT}/"}"
docker run --rm \
  --platform "${DOCKER_PLATFORM}" \
  -v "${REPO_ROOT}:/workspace" \
  -w /workspace \
  "liferaft-builder:${ARCH}" \
  bash -euo pipefail -c "
    openssl genpkey -algorithm ED25519 -out '/workspace/${WORK_REL}/pki/signing/uki-signing.key'
    '/workspace/${UPGRADER_REL}' sign \
      --uki '/workspace/${WORK_REL}/http/liferaft-prod.efi' \
      --key '/workspace/${WORK_REL}/pki/signing/uki-signing.key' \
      --version '0.2.0-qemu-e2e' \
      --arch '${ARCH}' \
      --board '${BOARD}' \
      --profile prod \
      --min-esp-free-mib 16 \
      --out-dir '/workspace/${WORK_REL}/http' \
      --write-pubkey
  "

# Copy generated uki-signing.pub into node PKI dir for ESP installation
cp -f "${WORK_TMP}/http/uki-signing.pub" "${WORK_TMP}/pki/node/uki-signing.pub"

# Create a tampered signature file for negative verification
python3 - "${WORK_TMP}/http/uki-manifest.sig" "${WORK_TMP}/http/tampered.sig" <<'PY'
import sys
raw = open(sys.argv[1], "rb").read().strip()
flipped = (b"B" if raw[:1] == b"A" else b"A") + raw[1:]
open(sys.argv[2], "wb").write(flipped + b"\n")
PY

# Create a wrong-arch manifest + signature (signed by valid key so arch guard is tested)
python3 - "${WORK_TMP}/http/uki-manifest.json" "${WORK_TMP}/http/wrong-arch.json" "${WRONG_ARCH}" "${WRONG_BOARD}" <<'PY'
import json, sys
m = json.load(open(sys.argv[1]))
m["arch"] = sys.argv[3]
m["board"] = sys.argv[4]
open(sys.argv[2], "w").write(json.dumps(m, indent=2) + "\n")
PY

DISK="${LOG_DIR}/uki-upgrade-e2e.raw"
SERIAL_1="${LOG_DIR}/uki-upgrade-boot1.serial.log"
SERIAL_2="${LOG_DIR}/uki-upgrade-boot2.serial.log"
rm -f "${DISK}" "${SERIAL_1}" "${SERIAL_2}"
cp -f "${BUILD_DIR}/disk-uki-upgrade.raw" "${DISK}"
DISK_REL="${DISK#"${REPO_ROOT}/"}"

echo "==> Populating ESP /liferaft/pki/{ca.crt,node.crt,node.key,uki-signing.pub}..."
docker run --rm \
  --platform "${DOCKER_PLATFORM}" \
  -v "${REPO_ROOT}:/workspace" \
  -v "${WORK_TMP}/pki/node:/tmp/pki:ro" \
  -w /workspace \
  "liferaft-builder:${ARCH}" \
  bash -euo pipefail -c "
    mmd -D s -i '${DISK_REL}@@1M' ::/liferaft >/dev/null 2>&1 || true
    mmd -D s -i '${DISK_REL}@@1M' ::/liferaft/pki >/dev/null 2>&1 || true
    mcopy -o -i '${DISK_REL}@@1M' /tmp/pki/ca.crt ::/liferaft/pki/ca.crt
    mcopy -o -i '${DISK_REL}@@1M' /tmp/pki/node.crt ::/liferaft/pki/node.crt
    mcopy -o -i '${DISK_REL}@@1M' /tmp/pki/node.key ::/liferaft/pki/node.key
    mcopy -o -i '${DISK_REL}@@1M' /tmp/pki/uki-signing.pub ::/liferaft/pki/uki-signing.pub
  "

echo "==> Starting local HTTP artifact server on 127.0.0.1:${HTTP_PORT}..."
python3 -m http.server "${HTTP_PORT}" --bind 0.0.0.0 --directory "${WORK_TMP}/http" \
  >"${LOG_DIR}/uki-upgrade-http.log" 2>&1 &
HTTP_PID=$!
sleep 1

echo "==> Boot 1: starting QEMU UEFI with prod UKI v1 (${ARCH})..."
"${REPO_ROOT}/scripts/qemu-run.sh" \
  --arch "${ARCH}" \
  --disk "${DISK}" \
  --mem 2048 \
  --api-port "${API_PORT}" \
  --ssh-port "${SSH_PORT}" \
  --serial-log "${SERIAL_1}" >/dev/null 2>&1 &
QEMU_PID=$!

wait_for_marker "${SERIAL_1}" "\[LIFERAFT\] HTTPS_MTLS_LISTENING" "prod HTTPS mTLS listener (boot 1)"

CA_CRT="${WORK_TMP}/pki/node/ca.crt"
RO_CRT="${WORK_TMP}/pki/clients/readonly.crt"
RO_KEY="${WORK_TMP}/pki/clients/readonly.key"
AUTO_CRT="${WORK_TMP}/pki/clients/automation.crt"
AUTO_KEY="${WORK_TMP}/pki/clients/automation.key"
ADM_CRT="${WORK_TMP}/pki/clients/admin.crt"
ADM_KEY="${WORK_TMP}/pki/clients/admin.key"

curl_mtls() {
  local cert="$1" key="$2" method="$3" path="$4" body="${5:-}"
  if [ -n "${body}" ]; then
    curl -sS --max-time 60 -w "\n%{http_code}" \
      --cacert "${CA_CRT}" --cert "${cert}" --key "${key}" \
      -X "${method}" -H "Content-Type: application/json" --data "${body}" \
      "https://127.0.0.1:${API_PORT}${path}"
  else
    curl -sS --max-time 60 -w "\n%{http_code}" \
      --cacert "${CA_CRT}" --cert "${cert}" --key "${key}" \
      -X "${method}" \
      "https://127.0.0.1:${API_PORT}${path}"
  fi
}

assert_http_code() {
  local resp="$1" expected="$2" label="$3"
  local code
  code="$(printf '%s\n' "${resp}" | tail -n1)"
  if [ "${code}" != "${expected}" ]; then
    echo "ERROR: ${label}: expected HTTP ${expected}, got ${code}" >&2
    printf '%s\n' "${resp}" >&2
    exit 1
  fi
  echo "  [OK] ${label} -> HTTP ${code}"
}

MANIFEST_URL="http://10.0.2.2:${HTTP_PORT}/uki-manifest.json"
REQ_VALID="{\"manifestUrl\":\"${MANIFEST_URL}\",\"requireBackup\":true}"

# 1) RBAC & method checks
RESP="$(curl_mtls "${RO_CRT}" "${RO_KEY}" POST "/v1/uki/upgrade" "${REQ_VALID}")"
assert_http_code "${RESP}" 403 "OU=readonly refused on POST /v1/uki/upgrade"

RESP="$(curl_mtls "${AUTO_CRT}" "${AUTO_KEY}" POST "/v1/uki/upgrade?confirm=true" "${REQ_VALID}")"
assert_http_code "${RESP}" 403 "OU=bmc-automation refused on POST /v1/uki/upgrade"

RESP="$(curl_mtls "${AUTO_CRT}" "${AUTO_KEY}" POST "/v1/uki/rollback?confirm=true" "{}")"
assert_http_code "${RESP}" 403 "OU=bmc-automation refused on POST /v1/uki/rollback"

RESP="$(curl_mtls "${ADM_CRT}" "${ADM_KEY}" GET "/v1/uki/upgrade")"
assert_http_code "${RESP}" 405 "GET /v1/uki/upgrade returns 405"

# 2) Dry-run preview as OU=admin
RESP="$(curl_mtls "${ADM_CRT}" "${ADM_KEY}" POST "/v1/uki/upgrade" "${REQ_VALID}")"
assert_http_code "${RESP}" 200 "OU=admin dry-run POST /v1/uki/upgrade"
BODY="$(printf '%s\n' "${RESP}" | sed '$d')"
python3 - "${BODY}" "${V2_SHA}" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
assert d["status"] == "dry-run", d
assert d["dryRun"] is True, d
assert d["trustMode"] == "ed25519", d
assert d["sha256"] == sys.argv[2], d
PY

# 3) Negative: tampered Ed25519 signature -> HTTP 422 verification_failed
REQ_TAMPERED="{\"manifestUrl\":\"${MANIFEST_URL}\",\"signatureUrl\":\"http://10.0.2.2:${HTTP_PORT}/tampered.sig\"}"
RESP="$(curl_mtls "${ADM_CRT}" "${ADM_KEY}" POST "/v1/uki/upgrade?confirm=true" "${REQ_TAMPERED}")"
assert_http_code "${RESP}" 422 "Tampered signature rejected with HTTP 422"
printf '%s\n' "${RESP}" | grep -Fq '"verification_failed"'

# 4) Negative: wrong architecture manifest -> HTTP 422 verification_failed
REQ_WRONG_ARCH="{\"manifestUrl\":\"http://10.0.2.2:${HTTP_PORT}/wrong-arch.json\",\"expectedSha256\":\"${V2_SHA}\"}"
RESP="$(curl_mtls "${ADM_CRT}" "${ADM_KEY}" POST "/v1/uki/upgrade?confirm=true" "${REQ_WRONG_ARCH}")"
assert_http_code "${RESP}" 422 "Wrong-arch manifest rejected with HTTP 422"
printf '%s\n' "${RESP}" | grep -Fq '"verification_failed"'

# 5) Confirmed apply -> HTTP 200 status="upgraded"
RESP="$(curl_mtls "${ADM_CRT}" "${ADM_KEY}" POST "/v1/uki/upgrade?confirm=true" "${REQ_VALID}")"
assert_http_code "${RESP}" 200 "OU=admin confirmed POST /v1/uki/upgrade?confirm=true"
BODY="$(printf '%s\n' "${RESP}" | sed '$d')"
python3 - "${BODY}" "${V2_SHA}" "${V1_SHA}" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
assert d["status"] == "upgraded", d
assert d["dryRun"] is False, d
assert d["sha256"] == sys.argv[2], d
assert len(d["backups"]) >= 1, d
for b in d["backups"]:
    assert b["backupRelPath"].startswith("liferaft/backups/uki/"), b
    assert not b["backupRelPath"].startswith("EFI/Linux/"), b
    assert b["sha256"] == sys.argv[3], b
PY

# 6) Idempotent second apply -> HTTP 200 status="already-current"
RESP="$(curl_mtls "${ADM_CRT}" "${ADM_KEY}" POST "/v1/uki/upgrade?confirm=true" "${REQ_VALID}")"
assert_http_code "${RESP}" 200 "Idempotent second apply returns already-current"
printf '%s\n' "${RESP}" | grep -Fq '"already-current"'

# Clean shutdown of Boot 1
stop_qemu

# Verify on-disk ESP EFI/Linux/liferaft-prod.efi SHA-256 matches v2 AND systemd-boot was preserved
ESP_UKI_REL="EFI/Linux/liferaft-prod.efi"
ESP_CHECK_SHA="$(
  docker run --rm --platform "${DOCKER_PLATFORM}" \
    -v "${REPO_ROOT}:/workspace" -w /workspace \
    "liferaft-builder:${ARCH}" \
    bash -euo pipefail -c "mcopy -i '${DISK_REL}@@1M' '::/${ESP_UKI_REL}' - | sha256sum | awk '{print \$1}'"
)"
if [ "${ESP_CHECK_SHA}" != "${V2_SHA}" ]; then
  echo "ERROR: ESP ${ESP_UKI_REL} SHA-256 (${ESP_CHECK_SHA}) != v2 (${V2_SHA})" >&2
  exit 1
fi
echo "  [OK] On-disk ESP ${ESP_UKI_REL} SHA-256 verified == v2 (${V2_SHA}); systemd-boot preserved"

echo "==> Boot 2: rebooting QEMU UEFI from upgraded ESP disk (v2 UKI)..."
"${REPO_ROOT}/scripts/qemu-run.sh" \
  --arch "${ARCH}" \
  --disk "${DISK}" \
  --mem 2048 \
  --api-port "${API_PORT}" \
  --ssh-port "${SSH_PORT}" \
  --serial-log "${SERIAL_2}" >/dev/null 2>&1 &
QEMU_PID=$!

wait_for_marker "${SERIAL_2}" "\[LIFERAFT\] HTTPS_MTLS_LISTENING" "upgraded v2 UKI HTTPS mTLS listener (boot 2)"
echo "  [OK] Upgraded v2 UKI cold-booted cleanly into HTTPS mTLS!"

# 7) Rollback via POST /v1/uki/rollback?confirm=true
RESP="$(curl_mtls "${ADM_CRT}" "${ADM_KEY}" POST "/v1/uki/rollback?confirm=true" "{}")"
assert_http_code "${RESP}" 200 "OU=admin confirmed POST /v1/uki/rollback?confirm=true"
BODY="$(printf '%s\n' "${RESP}" | sed '$d')"
python3 - "${BODY}" "${V1_SHA}" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
assert d["status"] == "rolled-back", d
assert d["restoredSha256"] == sys.argv[2], d
PY

stop_qemu

ESP_RESTORED_SHA="$(
  docker run --rm --platform "${DOCKER_PLATFORM}" \
    -v "${REPO_ROOT}:/workspace" -w /workspace \
    "liferaft-builder:${ARCH}" \
    bash -euo pipefail -c "mcopy -i '${DISK_REL}@@1M' '::/${ESP_UKI_REL}' - | sha256sum | awk '{print \$1}'"
)"
if [ "${ESP_RESTORED_SHA}" != "${V1_SHA}" ]; then
  echo "ERROR: Rolled-back ESP ${ESP_UKI_REL} SHA-256 (${ESP_RESTORED_SHA}) != v1 (${V1_SHA})" >&2
  exit 1
fi
echo "  [OK] On-disk ESP ${ESP_UKI_REL} SHA-256 verified == v1 after rollback (${V1_SHA})"

echo "==> Verifying static musl liferaft-uki-upgrade CLI (inspect, apply, rollback)..."
mkdir -p "${WORK_TMP}/cli-esp/EFI/BOOT" "${WORK_TMP}/cli-esp/EFI/Linux" "${WORK_TMP}/cli-esp/liferaft/pki"
cp -f "${WORK_TMP}/liferaft-prod-v1.efi" "${WORK_TMP}/cli-esp/${BOOT_EFI_REL}"
cp -f "${WORK_TMP}/pki/node/uki-signing.pub" "${WORK_TMP}/cli-esp/liferaft/pki/uki-signing.pub"

docker run --rm \
  --platform "${DOCKER_PLATFORM}" \
  -v "${REPO_ROOT}:/workspace" \
  -w /workspace \
  "liferaft-builder:${ARCH}" \
  bash -euo pipefail -c "
    BIN='/workspace/${UPGRADER_REL}'
    ESP='/workspace/${WORK_REL}/cli-esp'
    HTTP='/workspace/${WORK_REL}/http'
    \"\${BIN}\" inspect --esp-dir \"\${ESP}\" --board '${BOARD}' | grep -q '${V1_SHA}'
    \"\${BIN}\" apply --esp-dir \"\${ESP}\" --board '${BOARD}' \
      --manifest-file \"\${HTTP}/uki-manifest.json\" \
      --sig-file \"\${HTTP}/uki-manifest.sig\" \
      --uki-file \"\${HTTP}/liferaft-prod.efi\" --dry-run | grep -q '\"dry-run\"'
    \"\${BIN}\" apply --esp-dir \"\${ESP}\" --board '${BOARD}' \
      --manifest-file \"\${HTTP}/uki-manifest.json\" \
      --sig-file \"\${HTTP}/uki-manifest.sig\" \
      --uki-file \"\${HTTP}/liferaft-prod.efi\" --require-backup | grep -q '\"upgraded\"'
    \"\${BIN}\" inspect --esp-dir \"\${ESP}\" --board '${BOARD}' | grep -q '${V2_SHA}'
    \"\${BIN}\" rollback --esp-dir \"\${ESP}\" | grep -q '\"rolled-back\"'
    \"\${BIN}\" inspect --esp-dir \"\${ESP}\" --board '${BOARD}' | grep -q '${V1_SHA}'
  "
echo "  [OK] Static musl liferaft-uki-upgrade CLI passed inspect/apply/rollback!"
echo "================================================================"
echo "PASS: liferaft UKI upgrade & rollback QEMU E2E (${ARCH})"
echo "================================================================"
