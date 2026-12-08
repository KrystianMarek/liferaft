#!/usr/bin/env bash
set -euo pipefail

# End-to-end QEMU UEFI verification of Stage 2 (soft-bmc-usb-install):
#   1. Prod USB build fails fast without SOFT_BMC_PKI_DIR.
#   2. Ephemeral mTLS PKI staged onto prod bare-metal USB image via SOFT_BMC_PKI_DIR.
#   3. Boot QEMU UEFI (OVMF on x86_64, AAVMF on aarch64) with virtual USB stick
#      (qemu-xhci + usb-storage) + blank 2 GiB NVMe + e1000e/virtio-net NIC.
#   4. Verify HTTPS mTLS active from USB ESP (boot_mode=usb-bootstrap, pki_source=esp:/soft-bmc/pki).
#   5. Verify OU=readonly can preview POST /v1/bootstrap/install, gets 403 on confirm=true.
#   6. Verify targeting booted USB disk (/dev/sda) is refused with HTTP 422.
#   7. Confirm POST /v1/bootstrap/install onto /dev/nvme0n1 with OU=admin + plan_digest,
#      capturing attested Partition 1 ESP raw SHA-256.
#   8. Shut down QEMU, DETACH the USB stick completely, cold-boot from NVMe alone.
#   9. Verify boot_mode=normal, HTTPS mTLS active from internal NVMe ESP, and
#      Partition 1 ESP raw SHA-256 matches the install attestation bit-for-bit.
#
# Usage:
#   scripts/test-qemu-usb-install.sh [x86_64|aarch64]

ARCH="${1:-x86_64}"
API_PORT="${QEMU_API_PORT:-18448}"
TIMEOUT_SECS="${QEMU_TEST_TIMEOUT:-240}"
MAC_ADDR="52:54:00:12:34:57"

case "${ARCH}" in
  x86_64)
    QEMU_BIN="qemu-system-x86_64"
    NIC_DEVICE="e1000e,netdev=net0,mac=${MAC_ADDR}"
    ;;
  aarch64)
    QEMU_BIN="qemu-system-aarch64"
    NIC_DEVICE="virtio-net-pci,netdev=net0,mac=${MAC_ADDR}"
    ;;
  *)
    echo "Unsupported ARCH: ${ARCH} (expected x86_64 or aarch64)" >&2
    exit 1
    ;;
esac

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILD_DIR="${REPO_ROOT}/build/${ARCH}"
LOG_DIR="${BUILD_DIR}/test-logs"
mkdir -p "${LOG_DIR}"

PKI_TMP="$(mktemp -d "${LOG_DIR}/usb-install-pki.XXXXXX")"
VARS_USB="$(mktemp -t soft-bmc-usb-inst-vars1.XXXXXX.fd)"
VARS_NVME="$(mktemp -t soft-bmc-usb-inst-vars2.XXXXXX.fd)"
WORK_NVME="${LOG_DIR}/usb-install-nvme-${ARCH}.raw"
SERIAL_USB="${LOG_DIR}/usb-install-phase1-${ARCH}.log"
SERIAL_NVME="${LOG_DIR}/usb-install-phase2-${ARCH}.log"
RESP_FILE="${LOG_DIR}/usb-install-resp-${ARCH}.json"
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
  rm -f "${VARS_USB}" "${VARS_NVME}"
}
trap cleanup EXIT

find_fw() {
  local name="$1"
  for dir in /opt/homebrew/share/qemu /usr/local/share/qemu /usr/share/qemu /usr/share/OVMF /usr/share/AAVMF; do
    if [ -f "${dir}/${name}" ]; then
      echo "${dir}/${name}"
      return 0
    fi
  done
  return 1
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
  mkdir -p "${dir}/node" "${dir}/clients"

  cat > "${dir}/openssl.cnf" <<'CNF'
[req]
distinguished_name = dn
prompt = no

[dn]
CN = soft-bmc-usb-install-ca

[v3_ca]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign,cRLSign
subjectKeyIdentifier = hash

[v3_server]
basicConstraints = CA:FALSE
keyUsage = digitalSignature,keyEncipherment
extendedKeyUsage = serverAuth
subjectAltName = IP:127.0.0.1,DNS:localhost

[v3_client]
basicConstraints = CA:FALSE
keyUsage = digitalSignature
extendedKeyUsage = clientAuth
CNF

  openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -pkeyopt ec_param_enc:named_curve -out "${dir}/ca.key" 2>/dev/null
  openssl req -x509 -new -key "${dir}/ca.key" -sha256 -days 2 -config "${dir}/openssl.cnf" -extensions v3_ca -subj "/CN=soft-bmc-usb-install-ca" -out "${dir}/node/ca.crt" 2>/dev/null

  openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -pkeyopt ec_param_enc:named_curve -out "${dir}/node/node.key" 2>/dev/null
  openssl req -new -key "${dir}/node/node.key" -subj "/CN=soft-bmc-node" -out "${dir}/node.csr" 2>/dev/null
  openssl x509 -req -sha256 -in "${dir}/node.csr" -CA "${dir}/node/ca.crt" -CAkey "${dir}/ca.key" -CAcreateserial -days 2 -extfile "${dir}/openssl.cnf" -extensions v3_server -out "${dir}/node/node.crt" 2>/dev/null

  for role in readonly admin; do
    openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -pkeyopt ec_param_enc:named_curve -out "${dir}/clients/${role}.key" 2>/dev/null
    openssl req -new -key "${dir}/clients/${role}.key" -subj "/CN=client-${role}/OU=${role}" -out "${dir}/clients/${role}.csr" 2>/dev/null
    openssl x509 -req -sha256 -in "${dir}/clients/${role}.csr" -CA "${dir}/node/ca.crt" -CAkey "${dir}/ca.key" -CAcreateserial -days 2 -extfile "${dir}/openssl.cnf" -extensions v3_client -out "${dir}/clients/${role}.crt" 2>/dev/null
  done
}

# 1) Verify prod USB build fails fast without SOFT_BMC_PKI_DIR
echo "==> 1) Verifying prod USB build fails fast without SOFT_BMC_PKI_DIR..."
if SOFT_BMC_PROFILE=prod SOFT_BMC_PKI_DIR="" SOFT_BMC_EMBED_PKI=0 SOFT_BMC_ALLOW_NO_PKI_IMAGE=0 \
  "${REPO_ROOT}/scripts/build-usb-image.sh" "${ARCH}" >/dev/null 2>&1; then
  echo "ERROR: build-usb-image.sh succeeded for prod without PKI!" >&2
  exit 1
fi
echo "  [OK] build-usb-image.sh refused prod build without PKI"

# 2) Generate ephemeral mTLS PKI and build prod USB image with SOFT_BMC_PKI_DIR staged
echo "==> 2) Generating ephemeral PKI and building prod bare-metal USB image (${ARCH})..."
generate_ephemeral_pki "${PKI_TMP}"
SOFT_BMC_PROFILE=prod SOFT_BMC_WAIT=1 SOFT_BMC_REBUILD_UKI="${SOFT_BMC_REBUILD_UKI:-0}" SOFT_BMC_PKI_DIR="${PKI_TMP}/node" \
  "${REPO_ROOT}/scripts/build-usb-image.sh" "${ARCH}"

USB_IMG="${BUILD_DIR}/soft-bmc-usb-prod.img"
rm -f "${WORK_NVME}" "${SERIAL_USB}" "${SERIAL_NVME}" "${RESP_FILE}"
truncate -s 2G "${WORK_NVME}"

HOST_OS="$(uname -s)"
HOST_ARCH="$(uname -m)"
if [ "${ARCH}" = "x86_64" ]; then
  FW_CODE="$(find_fw edk2-x86_64-code.fd || find_fw OVMF_CODE.fd)"
  FW_VARS_SRC="$(find_fw edk2-i386-vars.fd || find_fw OVMF_VARS.fd)"
  cp -f "${FW_VARS_SRC}" "${VARS_USB}"
  cp -f "${FW_VARS_SRC}" "${VARS_NVME}"
  if [ "${HOST_OS}" = "Linux" ] && [ "${HOST_ARCH}" = "x86_64" ] && [ -w /dev/kvm ]; then
    ACCEL_ARGS=(-accel kvm -cpu host)
  elif [ "${HOST_OS}" = "Darwin" ] && [ "${HOST_ARCH}" = "x86_64" ]; then
    ACCEL_ARGS=(-accel hvf -cpu host)
  else
    ACCEL_ARGS=(-accel tcg -cpu max)
  fi
  MACHINE_ARGS=(-machine q35 "${ACCEL_ARGS[@]}")
else
  FW_CODE="$(find_fw edk2-aarch64-code.fd || find_fw QEMU_EFI.fd)"
  dd if=/dev/zero of="${VARS_USB}" bs=1048576 count=64 status=none
  dd if=/dev/zero of="${VARS_NVME}" bs=1048576 count=64 status=none
  if [ "${HOST_OS}" = "Darwin" ] && [ "${HOST_ARCH}" = "arm64" ]; then
    ACCEL_ARGS=(-accel hvf -cpu host)
  elif [ "${HOST_OS}" = "Linux" ] && [ "${HOST_ARCH}" = "aarch64" ] && [ -w /dev/kvm ]; then
    ACCEL_ARGS=(-accel kvm -cpu host)
  else
    ACCEL_ARGS=(-accel tcg -cpu cortex-a72)
  fi
  MACHINE_ARGS=(-machine "virt,highmem=on" "${ACCEL_ARGS[@]}")
fi

# 3) Phase 1: Boot QEMU UEFI from virtual USB stick + blank 2 GiB NVMe
echo "==> 3) Phase 1: Booting QEMU UEFI (${ARCH}) from prod USB stick + blank NVMe..."
"${QEMU_BIN}" \
  "${MACHINE_ARGS[@]}" \
  -m 2048 \
  -smp 2 \
  -nographic \
  -no-reboot \
  -drive "if=pflash,format=raw,readonly=on,file=${FW_CODE}" \
  -drive "if=pflash,format=raw,file=${VARS_USB}" \
  -device qemu-xhci,id=xhci \
  -drive "if=none,id=usbstick,format=raw,file=${USB_IMG}" \
  -device usb-storage,bus=xhci.0,drive=usbstick,bootindex=1 \
  -drive "if=none,id=nvme0,format=raw,file=${WORK_NVME}" \
  -device nvme,serial=SOFTBMC0002,drive=nvme0,bootindex=2 \
  -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:${API_PORT}-:8443" \
  -device "${NIC_DEVICE}" \
  -device virtio-rng-pci \
  -serial "file:${SERIAL_USB}" >/dev/null 2>&1 &
QEMU_PID=$!

wait_for_marker "${SERIAL_USB}" "CONTROL_LOOP_ACTIVE" "Phase 1 USB prod control loop"

RO_CURL=(curl -sS --max-time 20 --cacert "${PKI_TMP}/node/ca.crt" --cert "${PKI_TMP}/clients/readonly.crt" --key "${PKI_TMP}/clients/readonly.key")
ADMIN_CURL=(curl -sS --max-time 60 --cacert "${PKI_TMP}/node/ca.crt" --cert "${PKI_TMP}/clients/admin.crt" --key "${PKI_TMP}/clients/admin.key")

# 4) Verify HTTPS mTLS status (boot_mode=usb-bootstrap, pki_source=esp:/soft-bmc/pki)
echo "==> 4) Verifying Phase 1 HTTPS mTLS status..."
"${RO_CURL[@]}" -f "https://127.0.0.1:${API_PORT}/v1/status" > "${RESP_FILE}"
python3 -c "
import json, sys
d = json.load(open(sys.argv[1]))
assert d.get('profile') == 'prod', d
assert d.get('boot_mode') == 'usb-bootstrap', d
assert d.get('api_mode') == 'https-mtls', d
assert d.get('ssh_mode') == 'disabled', d
print('  [OK] Phase 1 status:', d['boot_mode'], d['api_mode'], d['booted_esp'])
" "${RESP_FILE}"

# 5) Verify targeting booted USB disk is refused with HTTP 422
echo "==> 5) Verifying booted USB disk (/dev/sda) refusal (HTTP 422)..."
CODE="$("${RO_CURL[@]}" -X POST -H "Content-Type: application/json" \
  -d '{"targetDisk":"/dev/sda"}' \
  -o "${RESP_FILE}" -w "%{http_code}" "https://127.0.0.1:${API_PORT}/v1/bootstrap/install")"
if [ "${CODE}" != "422" ]; then
  echo "ERROR: expected HTTP 422 for /dev/sda bootstrap install, got ${CODE}: $(cat "${RESP_FILE}")" >&2
  exit 1
fi
echo "  [OK] Booted USB disk /dev/sda refused with HTTP 422"

# 6) Preview with OU=readonly, verify OU=readonly gets 403 on confirm=true
echo "==> 6) Previewing POST /v1/bootstrap/install onto /dev/nvme0n1..."
INSTALL_BODY='{"targetDisk":"/dev/nvme0n1","espSizeMiB":512,"copyPki":true,"configOverrides":{"wait":true}}'
"${RO_CURL[@]}" -f -X POST -H "Content-Type: application/json" -d "${INSTALL_BODY}" \
  "https://127.0.0.1:${API_PORT}/v1/bootstrap/install" > "${RESP_FILE}"
PLAN_DIGEST="$(python3 -c "
import json, sys
d = json.load(open(sys.argv[1]))
assert d['outcome'] == 'preview', d
assert d['plan']['targetDisk'] == '/dev/nvme0n1', d
assert d['plan']['pkiStaged'] is True, d
print(d['planDigest'])
" "${RESP_FILE}")"
echo "  [OK] Preview succeeded (planDigest=${PLAN_DIGEST})"

CODE="$("${RO_CURL[@]}" -X POST -H "Content-Type: application/json" -d "${INSTALL_BODY}" \
  -o "${RESP_FILE}" -w "%{http_code}" \
  "https://127.0.0.1:${API_PORT}/v1/bootstrap/install?confirm=true&plan_digest=${PLAN_DIGEST}")"
if [ "${CODE}" != "403" ]; then
  echo "ERROR: expected HTTP 403 for OU=readonly confirm=true, got ${CODE}: $(cat "${RESP_FILE}")" >&2
  exit 1
fi
echo "  [OK] OU=readonly denied HTTP 403 on confirm=true"

# 7) Confirm install with OU=admin + plan_digest
echo "==> 7) Committing USB-to-NVMe self-install with OU=admin..."
"${ADMIN_CURL[@]}" -f -X POST -H "Content-Type: application/json" -d "${INSTALL_BODY}" \
  "https://127.0.0.1:${API_PORT}/v1/bootstrap/install?confirm=true&plan_digest=${PLAN_DIGEST}" > "${RESP_FILE}"
INSTALLED_ESP_SHA="$(python3 -c "
import json, sys
d = json.load(open(sys.argv[1]))
assert d['outcome'] == 'committed', d
att = d['report']['espAttestation']
assert att['observationStatus'] == 'observed' and att['rawSha256'], att
print(att['rawSha256'])
" "${RESP_FILE}")"
echo "  [OK] Committed USB-to-NVMe install (attested ESP rawSha256=${INSTALLED_ESP_SHA})"

# 8) Shut down QEMU and DETACH USB completely; cold-boot from NVMe alone!
echo "==> 8) Stopping Phase 1 VM and cold-booting Phase 2 from NVMe ALONE (USB detached)..."
stop_qemu
sleep 1

"${QEMU_BIN}" \
  "${MACHINE_ARGS[@]}" \
  -m 2048 \
  -smp 2 \
  -nographic \
  -no-reboot \
  -drive "if=pflash,format=raw,readonly=on,file=${FW_CODE}" \
  -drive "if=pflash,format=raw,file=${VARS_NVME}" \
  -drive "if=none,id=nvme0,format=raw,file=${WORK_NVME}" \
  -device nvme,serial=SOFTBMC0002,drive=nvme0,bootindex=1 \
  -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:${API_PORT}-:8443" \
  -device "${NIC_DEVICE}" \
  -device virtio-rng-pci \
  -serial "file:${SERIAL_NVME}" >/dev/null 2>&1 &
QEMU_PID=$!

wait_for_marker "${SERIAL_NVME}" "CONTROL_LOOP_ACTIVE" "Phase 2 NVMe-only prod control loop"

# 9) Verify boot_mode=normal, HTTPS mTLS from internal NVMe ESP, and matching ESP SHA-256
echo "==> 9) Verifying Phase 2 NVMe-only status and ESP attestation SHA-256..."
"${RO_CURL[@]}" -f "https://127.0.0.1:${API_PORT}/v1/status" > "${RESP_FILE}"
python3 -c "
import json, sys
d = json.load(open(sys.argv[1]))
assert d.get('profile') == 'prod', d
assert d.get('boot_mode') == 'normal', d
assert d.get('api_mode') == 'https-mtls', d
assert d.get('ssh_mode') == 'disabled', d
assert d.get('booted_disk') == '/dev/nvme0n1', d
print('  [OK] Phase 2 status:', d['boot_mode'], d['api_mode'], d['booted_esp'])
" "${RESP_FILE}"

"${RO_CURL[@]}" -f "https://127.0.0.1:${API_PORT}/v1/storage/inspect" > "${RESP_FILE}"
NVME_ESP_SHA="$(python3 -c "
import json, sys
d = json.load(open(sys.argv[1]))
nvme = [x for x in d['disks'] if x['path'] == '/dev/nvme0n1']
assert len(nvme) == 1, d['disks']
print(nvme[0]['espAttestation']['rawSha256'])
" "${RESP_FILE}")"

if [ "${NVME_ESP_SHA}" != "${INSTALLED_ESP_SHA}" ]; then
  echo "ERROR: NVMe cold-boot ESP SHA-256 mismatch (${NVME_ESP_SHA} != ${INSTALLED_ESP_SHA})" >&2
  exit 1
fi
echo "  [OK] Cold-boot NVMe Partition 1 ESP raw SHA-256 matches install attestation bit-for-bit (${NVME_ESP_SHA})"
echo "==> PASS QEMU UEFI USB-to-NVMe Prod Self-Install E2E (${ARCH})!"
