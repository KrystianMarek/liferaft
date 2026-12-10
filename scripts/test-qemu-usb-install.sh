#!/usr/bin/env bash
set -euo pipefail

# End-to-end QEMU UEFI verification of unattended USB auto-installer (guard=0, prod mTLS):
#   1. Prod USB build fails fast without LIFERAFT_PKI_DIR.
#   2. Ephemeral mTLS PKI staged onto prod bare-metal USB image with LIFERAFT_USB_INSTALL_GUARD=0.
#   3. Pre-populate a 2 GiB virtual NVMe with an existing GPT partition (proving destructive flush).
#   4. Phase 1: Boot QEMU UEFI (OVMF on x86_64, AAVMF on aarch64) with virtual USB + NVMe (-no-reboot).
#      Verify distinct USB INSTALLER [DESTRUCTIVE] screen, AUTO-FLASH countdown, SHA-256 verification,
#      USB_INSTALL_COMPLETE, and USB_INSTALL_REBOOTING (clean QEMU exit on reboot).
#   5. Phase 2: DETACH the USB stick completely, cold-boot from NVMe alone.
#   6. Verify distinct LIFERAFT READY [INTERNAL ESP — PROTECTED] screen, boot_mode=normal,
#      HTTPS mTLS active from /dev/nvme0n1p1, POST /v1/bootstrap/install returns HTTP 404,
#      and Partition 1 ESP raw SHA-256 matches the USB installer attestation bit-for-bit.
#
# Usage:
#   scripts/test-qemu-usb-install.sh [x86_64|aarch64]

ARCH="${1:-x86_64}"
API_PORT="${QEMU_API_PORT:-18448}"
TIMEOUT_SECS="${QEMU_TEST_TIMEOUT:-240}"
MAC_ADDR="52:54:00:12:34:57"

case "${ARCH}" in
  x86_64)
    DOCKER_PLATFORM="linux/amd64"
    QEMU_BIN="qemu-system-x86_64"
    NIC_DEVICE="e1000e,netdev=net0,mac=${MAC_ADDR}"
    ;;
  aarch64)
    DOCKER_PLATFORM="linux/arm64"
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
VARS_USB="$(mktemp -t liferaft-usb-inst-vars1.XXXXXX.fd)"
VARS_NVME="$(mktemp -t liferaft-usb-inst-vars2.XXXXXX.fd)"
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
  local allow_exit="${4:-0}"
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
    if [ "${allow_exit}" != "1" ] && [ -n "${QEMU_PID}" ] && ! kill -0 "${QEMU_PID}" 2>/dev/null; then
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
CN = liferaft-usb-install-ca

[v3_ca]
basicConstraints = critical,CA:TRUE
keyUsage = critical,keyCertSign,cRLSign
subjectKeyIdentifier = hash

[v3_server]
basicConstraints = CA:FALSE
keyUsage = critical,digitalSignature,keyEncipherment
extendedKeyUsage = serverAuth
subjectAltName = IP:127.0.0.1,IP:10.0.2.15,DNS:localhost

[v3_client]
basicConstraints = CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = clientAuth
CNF

  openssl req -x509 -newkey rsa:2048 -nodes -days 2 \
    -keyout "${dir}/ca.key" -out "${dir}/node/ca.crt" \
    -config "${dir}/openssl.cnf" -extensions v3_ca >/dev/null 2>&1

  openssl req -newkey rsa:2048 -nodes \
    -keyout "${dir}/node/node.key" -out "${dir}/node.csr" \
    -subj "/CN=liferaft-node" >/dev/null 2>&1
  openssl x509 -req -in "${dir}/node.csr" \
    -CA "${dir}/node/ca.crt" -CAkey "${dir}/ca.key" -CAcreateserial \
    -out "${dir}/node/node.crt" -days 2 \
    -extfile "${dir}/openssl.cnf" -extensions v3_server >/dev/null 2>&1

  for role in readonly admin; do
    openssl req -newkey rsa:2048 -nodes \
      -keyout "${dir}/clients/${role}.key" -out "${dir}/clients/${role}.csr" \
      -subj "/CN=test-${role}/OU=${role}" >/dev/null 2>&1
    openssl x509 -req -in "${dir}/clients/${role}.csr" \
      -CA "${dir}/node/ca.crt" -CAkey "${dir}/ca.key" -CAcreateserial \
      -out "${dir}/clients/${role}.crt" -days 2 \
      -extfile "${dir}/openssl.cnf" -extensions v3_client >/dev/null 2>&1
  done
}

# 1) Verify prod USB build fails fast without PKI
echo "==> 1) Verifying prod USB build fails fast without LIFERAFT_PKI_DIR..."
if LIFERAFT_PROFILE=prod LIFERAFT_PKI_DIR="" LIFERAFT_EMBED_PKI=0 LIFERAFT_ALLOW_NO_PKI_IMAGE=0 \
  "${REPO_ROOT}/scripts/build-usb-image.sh" "${ARCH}" >/dev/null 2>&1; then
  echo "ERROR: build-usb-image.sh succeeded for prod without PKI!" >&2
  exit 1
fi
echo "  [OK] build-usb-image.sh refused prod build without PKI"

# 2) Generate ephemeral mTLS PKI and build unattended (guard=0) prod USB installer image
echo "==> 2) Generating ephemeral PKI and building unattended prod USB installer (${ARCH}, guard=0)..."
generate_ephemeral_pki "${PKI_TMP}"
LIFERAFT_PROFILE=prod \
LIFERAFT_WAIT=1 \
LIFERAFT_USB_INSTALL_GUARD=0 \
LIFERAFT_USB_INSTALL_COUNTDOWN_SECS=2 \
LIFERAFT_REBUILD_UKI="${LIFERAFT_REBUILD_UKI:-0}" \
LIFERAFT_PKI_DIR="${PKI_TMP}/node" \
  "${REPO_ROOT}/scripts/build-usb-image.sh" "${ARCH}"

USB_IMG="${BUILD_DIR}/liferaft-usb-prod.img"
rm -f "${WORK_NVME}" "${SERIAL_USB}" "${SERIAL_NVME}" "${RESP_FILE}"
truncate -s 2G "${WORK_NVME}"

# 3) Pre-populate virtual NVMe with a stale GPT partition to prove destructive flush
echo "==> 3) Pre-populating virtual NVMe with stale GPT partition..."
WORK_NVME_REL="${WORK_NVME#"${REPO_ROOT}/"}"
docker run --rm --platform "${DOCKER_PLATFORM}" -v "${REPO_ROOT}:/workspace" -w /workspace \
  "liferaft-builder:${ARCH}" \
  sgdisk --clear --new=1:2048:+256M --typecode=1:8300 --change-name=1:OLD_OS "${WORK_NVME_REL}" >/dev/null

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

# 4) Phase 1: Boot QEMU UEFI from virtual USB stick + pre-populated NVMe (-no-reboot catches auto-reboot)
echo "==> 4) Phase 1: Booting QEMU UEFI (${ARCH}) from unattended prod USB installer..."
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
  -device nvme,serial=LIFERAFT0002,drive=nvme0,bootindex=2 \
  -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:${API_PORT}-:8443" \
  -device "${NIC_DEVICE}" \
  -device virtio-rng-pci \
  -serial "file:${SERIAL_USB}" >/dev/null 2>&1 &
QEMU_PID=$!

wait_for_marker "${SERIAL_USB}" "USB_INSTALL_REBOOTING" "Phase 1 auto-flash completion & reboot" 1
wait "${QEMU_PID}" 2>/dev/null || true
QEMU_PID=""

grep -Fq "LIFERAFT USB INSTALLER  [DESTRUCTIVE]" "${SERIAL_USB}"
grep -Fq "OLD_OS" "${SERIAL_USB}"
grep -Fq "AUTO-FLASH" "${SERIAL_USB}"
grep -Fq "LIFERAFT USB INSTALL COMPLETE  [VERIFIED]" "${SERIAL_USB}"

INSTALLED_ESP_SHA="$(grep -E "USB_INSTALL_COMPLETE " "${SERIAL_USB}" | sed -n 's/.*esp_sha256=\([0-9a-f]\{64\}\).*/\1/p' | tail -n 1)"
if [ -z "${INSTALLED_ESP_SHA}" ]; then
  echo "ERROR: could not extract esp_sha256 from Phase 1 USB_INSTALL_COMPLETE log" >&2
  tail -n 60 "${SERIAL_USB}" >&2 || true
  exit 1
fi
echo "  [OK] Phase 1 unattended USB auto-flash verified & rebooted cleanly (esp_sha256=${INSTALLED_ESP_SHA})"

# 5) Phase 2: DETACH USB completely; cold-boot from NVMe alone!
echo "==> 5) Phase 2: Cold-booting from internal NVMe ALONE (USB detached)..."
"${QEMU_BIN}" \
  "${MACHINE_ARGS[@]}" \
  -m 2048 \
  -smp 2 \
  -nographic \
  -no-reboot \
  -drive "if=pflash,format=raw,readonly=on,file=${FW_CODE}" \
  -drive "if=pflash,format=raw,file=${VARS_NVME}" \
  -drive "if=none,id=nvme0,format=raw,file=${WORK_NVME}" \
  -device nvme,serial=LIFERAFT0002,drive=nvme0,bootindex=1 \
  -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:${API_PORT}-:8443" \
  -device "${NIC_DEVICE}" \
  -device virtio-rng-pci \
  -serial "file:${SERIAL_NVME}" >/dev/null 2>&1 &
QEMU_PID=$!

wait_for_marker "${SERIAL_NVME}" "CONTROL_LOOP_ACTIVE" "Phase 2 NVMe-only prod control loop"

grep -Fq "LIFERAFT READY  [INTERNAL ESP — PROTECTED]" "${SERIAL_NVME}"
if grep -Fq "USB INSTALLER" "${SERIAL_NVME}"; then
  echo "ERROR: internal NVMe boot unexpectedly showed USB INSTALLER banner!" >&2
  exit 1
fi
echo "  [OK] Distinct internal-ESP console screen verified on NVMe boot"

RO_CURL=(curl -sS --max-time 30 --cacert "${PKI_TMP}/node/ca.crt" --cert "${PKI_TMP}/clients/readonly.crt" --key "${PKI_TMP}/clients/readonly.key")
ADMIN_CURL=(curl -sS --max-time 30 --cacert "${PKI_TMP}/node/ca.crt" --cert "${PKI_TMP}/clients/admin.crt" --key "${PKI_TMP}/clients/admin.key")

# 6) Verify boot_mode=normal, HTTPS mTLS from internal NVMe ESP, removed /v1/bootstrap/install (404), and matching ESP SHA-256
echo "==> 6) Verifying Phase 2 NVMe-only mTLS status, removed /v1/bootstrap/install (404), and ESP SHA-256..."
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

REMOVED_CODE="$("${ADMIN_CURL[@]}" -X POST -H "Content-Type: application/json" -d '{}' \
  -o "${RESP_FILE}" -w "%{http_code}" "https://127.0.0.1:${API_PORT}/v1/bootstrap/install")"
if [ "${REMOVED_CODE}" != "404" ]; then
  echo "ERROR: expected HTTP 404 for removed POST /v1/bootstrap/install, got ${REMOVED_CODE}: $(cat "${RESP_FILE}")" >&2
  exit 1
fi
echo "  [OK] Removed POST /v1/bootstrap/install returns HTTP 404"

"${RO_CURL[@]}" -f "https://127.0.0.1:${API_PORT}/v1/storage/inspect" > "${RESP_FILE}"
NVME_ESP_SHA="$(python3 -c "
import json, sys
d = json.load(open(sys.argv[1]))
nvme = [x for x in d['disks'] if x['path'] == '/dev/nvme0n1']
assert len(nvme) == 1, d['disks']
assert len(nvme[0]['partitions']) == 1, nvme[0]['partitions']
assert nvme[0]['partitions'][0]['name'] == 'EFI System Partition', nvme[0]['partitions'][0]
print(nvme[0]['espAttestation']['rawSha256'])
" "${RESP_FILE}")"

if [ "${NVME_ESP_SHA}" != "${INSTALLED_ESP_SHA}" ]; then
  echo "ERROR: NVMe cold-boot ESP SHA-256 mismatch (${NVME_ESP_SHA} != ${INSTALLED_ESP_SHA})" >&2
  exit 1
fi
echo "  [OK] Cold-boot NVMe Partition 1 ESP raw SHA-256 matches install attestation bit-for-bit (${NVME_ESP_SHA})"
echo "==> PASS QEMU UEFI Unattended USB Auto-Install E2E (${ARCH})!"
