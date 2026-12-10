#!/usr/bin/env bash
set -euo pipefail

# End-to-end QEMU UEFI verification of guarded bare-metal USB installer (guard=1, dev):
#   1. Inject LIFERAFT_USB_INSTALL_GUARD=1, config.env, wifi.env, and ephemeral authorized_keys onto dev USB.
#   2. Phase 1: Boot QEMU UEFI from virtual USB + blank 2 GiB NVMe with interactive serial pipe.
#      Verify distinct LIFERAFT USB INSTALLER [DESTRUCTIVE] screen and Press ENTER guard
#      (confirm it does NOT start wiping before Enter is pressed).
#   3. Send Enter over serial -> verify USB_INSTALL_CONFIRMED -> USB_INSTALL_COMPLETE -> USB_INSTALL_REBOOTING.
#   4. Phase 2: Detach USB, cold-boot from installed NVMe alone.
#   5. Verify distinct LIFERAFT READY [INTERNAL ESP — PROTECTED] screen, dev API, key-only SSH,
#      Wi-Fi stack (wpa_supplicant + crypto modules + zero PSK leakage), and mock-Smee iPXE -> kexec.
#
# Usage:
#   scripts/test-qemu-usb.sh [x86_64|aarch64]

ARCH="${1:-x86_64}"
PORT="${MOCK_SMEE_PORT:-18082}"
API_PORT="${QEMU_API_PORT:-18445}"
SSH_PORT="${QEMU_SSH_PORT:-12224}"
TIMEOUT_SECS="${QEMU_TEST_TIMEOUT:-240}"
MAC_ADDR="52:54:00:12:34:56"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILD_DIR="${REPO_ROOT}/build/${ARCH}"
LOG_DIR="${BUILD_DIR}/test-logs"
mkdir -p "${LOG_DIR}"

SRC_USB="${BUILD_DIR}/liferaft-usb-dev.img"
if [ ! -f "${SRC_USB}" ]; then
  echo "Missing ${SRC_USB} — run scripts/build-usb-image.sh ${ARCH} first" >&2
  exit 1
fi
if [ ! -f "${BUILD_DIR}/generic-vmlinuz" ] || [ ! -f "${BUILD_DIR}/generic-initrd.img" ]; then
  echo "Missing generic-vmlinuz/generic-initrd.img in ${BUILD_DIR} — run scripts/build-uki.sh ${ARCH} first" >&2
  exit 1
fi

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

WORK_USB="${LOG_DIR}/usb-bootstrap-test.img"
WORK_NVME="${LOG_DIR}/usb-nvme-target.raw"
SERIAL_PHASE1="${LOG_DIR}/usb-guarded-phase1.serial.log"
SERIAL_LOG="${LOG_DIR}/usb-bootstrap.serial.log"
SMEE_LOG="${LOG_DIR}/usb-bootstrap.smee.log"
SSH_KEY="${LOG_DIR}/usb-test-id_ed25519"
VARS_TMP1="$(mktemp -t liferaft-usb-efivars1.XXXXXX.fd)"
VARS_TMP2="$(mktemp -t liferaft-usb-efivars2.XXXXXX.fd)"
SERIAL_IN_FIFO="${LOG_DIR}/usb-guarded-serial.in"
CFG_TMP="${LOG_DIR}/usb-test-config.env"
WIFI_TMP="${LOG_DIR}/usb-test-wifi.env"
TEST_WIFI_SSID="test-bootstrap-wifi"
TEST_WIFI_PSK="test-secret-must-not-leak-98765"

rm -f "${WORK_USB}" "${WORK_NVME}" "${SERIAL_PHASE1}" "${SERIAL_LOG}" "${SMEE_LOG}" "${SSH_KEY}" "${SSH_KEY}.pub" "${CFG_TMP}" "${WIFI_TMP}" "${SERIAL_IN_FIFO}"

SMEE_PID=""
QEMU_PID=""
FEEDER_PID=""
stop_qemu() {
  if [ -n "${FEEDER_PID}" ]; then
    kill "${FEEDER_PID}" 2>/dev/null || true
    wait "${FEEDER_PID}" 2>/dev/null || true
    FEEDER_PID=""
  fi
  if [ -n "${QEMU_PID}" ]; then
    kill "${QEMU_PID}" 2>/dev/null || true
    wait "${QEMU_PID}" 2>/dev/null || true
    QEMU_PID=""
  fi
}
cleanup() {
  stop_qemu
  if [ -n "${SMEE_PID}" ]; then
    kill "${SMEE_PID}" 2>/dev/null || true
    wait "${SMEE_PID}" 2>/dev/null || true
  fi
  rm -f "${VARS_TMP1}" "${VARS_TMP2}" "${SSH_KEY}" "${SSH_KEY}.pub" "${CFG_TMP}" "${WIFI_TMP}" "${SERIAL_IN_FIFO}"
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

echo "==> Preparing guarded dev USB copy (guard=1, config.env, wifi.env, SSH key)..."
cp -f "${SRC_USB}" "${WORK_USB}"
truncate -s 2G "${WORK_NVME}"
ssh-keygen -t ed25519 -N "" -q -f "${SSH_KEY}"

cat > "${CFG_TMP}" <<CFG
# Edited post-flash without rebuilding UKI
LIFERAFT_WAIT=1
LIFERAFT_IPXE_URL="http://10.0.2.2:${PORT}/auto.ipxe"
LIFERAFT_ALLOW_INSECURE_DEV_API=1
LIFERAFT_USB_INSTALL_GUARD=1
CFG

cat > "${WIFI_TMP}" <<WIFI
NETWORK="${TEST_WIFI_SSID}"
NETWORK_KEY="${TEST_WIFI_PSK}"
WIFI

WORK_USB_REL="${WORK_USB#"${REPO_ROOT}/"}"
CFG_REL="${CFG_TMP#"${REPO_ROOT}/"}"
WIFI_REL="${WIFI_TMP#"${REPO_ROOT}/"}"
PUB_REL="${SSH_KEY#"${REPO_ROOT}/"}.pub"

docker run --rm \
  --platform "${DOCKER_PLATFORM}" \
  -v "${REPO_ROOT}:/workspace" \
  -w /workspace \
  "liferaft-builder:${ARCH}" \
  bash -euo pipefail -c "
    mcopy -o -i '${WORK_USB_REL}@@1M' '${CFG_REL}' ::/liferaft/config.env
    mcopy -o -i '${WORK_USB_REL}@@1M' '${WIFI_REL}' ::/liferaft/wifi.env
    mcopy -o -i '${WORK_USB_REL}@@1M' '${PUB_REL}' ::/liferaft/authorized_keys
  "

echo "==> Starting mock Smee server (generic/${ARCH}, port=${PORT})..."
python3 "${REPO_ROOT}/tools/qemu/mock-smee.py" \
  --target generic \
  --arch "${ARCH}" \
  --asset-dir "${BUILD_DIR}" \
  --port "${PORT}" >"${SMEE_LOG}" 2>&1 &
SMEE_PID=$!
sleep 1
if ! kill -0 "${SMEE_PID}" 2>/dev/null; then
  echo "Mock Smee failed to start:" >&2
  cat "${SMEE_LOG}" >&2
  exit 1
fi

HOST_OS="$(uname -s)"
HOST_ARCH="$(uname -m)"
if [ "${ARCH}" = "x86_64" ]; then
  FW_CODE="$(find_fw edk2-x86_64-code.fd || find_fw OVMF_CODE.fd)"
  FW_VARS_SRC="$(find_fw edk2-i386-vars.fd || find_fw OVMF_VARS.fd)"
  cp -f "${FW_VARS_SRC}" "${VARS_TMP1}"
  cp -f "${FW_VARS_SRC}" "${VARS_TMP2}"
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
  dd if=/dev/zero of="${VARS_TMP1}" bs=1048576 count=64 status=none
  dd if=/dev/zero of="${VARS_TMP2}" bs=1048576 count=64 status=none
  if [ "${HOST_OS}" = "Darwin" ] && [ "${HOST_ARCH}" = "arm64" ]; then
    ACCEL_ARGS=(-accel hvf -cpu host)
  elif [ "${HOST_OS}" = "Linux" ] && [ "${HOST_ARCH}" = "aarch64" ] && [ -w /dev/kvm ]; then
    ACCEL_ARGS=(-accel kvm -cpu host)
  else
    ACCEL_ARGS=(-accel tcg -cpu cortex-a72)
  fi
  MACHINE_ARGS=(-machine "virt,highmem=on" "${ACCEL_ARGS[@]}")
fi

echo "==> Phase 1: Booting QEMU UEFI (${ARCH}) from guarded USB installer + blank 2 GiB NVMe..."
mkfifo "${SERIAL_IN_FIFO}"
# Keep FIFO open for writing until we send Enter
sleep "${TIMEOUT_SECS}" > "${SERIAL_IN_FIFO}" &
FEEDER_PID=$!

"${QEMU_BIN}" \
  "${MACHINE_ARGS[@]}" \
  -m 2048 \
  -smp 2 \
  -nographic \
  -no-reboot \
  -monitor none \
  -drive "if=pflash,format=raw,readonly=on,file=${FW_CODE}" \
  -drive "if=pflash,format=raw,file=${VARS_TMP1}" \
  -device "qemu-xhci,id=xhci" \
  -drive "if=none,id=usbstick,format=raw,file=${WORK_USB}" \
  -device "usb-storage,bus=xhci.0,drive=usbstick,removable=on,bootindex=1" \
  -drive "if=none,id=nvme0,format=raw,file=${WORK_NVME}" \
  -device "nvme,drive=nvme0,serial=LIFERAFTNVME01,bootindex=2" \
  -netdev "user,id=net0" \
  -device "virtio-rng-pci" \
  -device "${NIC_DEVICE}" \
  -serial stdio < "${SERIAL_IN_FIFO}" > "${SERIAL_PHASE1}" 2>&1 &
QEMU_PID=$!

START_TS="$(date +%s)"
while true; do
  if [ -f "${SERIAL_PHASE1}" ] && grep -Fq "USB_INSTALL_PROMPT target=/dev/nvme0n1 mode=guarded" "${SERIAL_PHASE1}"; then
    echo "  [OK] Observed guarded USB installer prompt in $(( $(date +%s) - START_TS ))s"
    break
  fi
  if [ $(( $(date +%s) - START_TS )) -ge "${TIMEOUT_SECS}" ] || ! kill -0 "${QEMU_PID}" 2>/dev/null; then
    echo "ERROR: did not reach guarded USB installer prompt" >&2
    tail -n 60 "${SERIAL_PHASE1}" >&2 || true
    exit 1
  fi
  sleep 1
done

grep -Fq "LIFERAFT USB INSTALLER  [DESTRUCTIVE]" "${SERIAL_PHASE1}"
grep -Fq "Press ENTER to proceed" "${SERIAL_PHASE1}"

# Confirm the guard actually blocks before Enter is sent
sleep 3
if grep -Fq "USB_INSTALL_START" "${SERIAL_PHASE1}"; then
  echo "ERROR: guarded USB installer started wiping BEFORE Enter was pressed!" >&2
  exit 1
fi
echo "  [OK] Guard held cleanly before Enter keypress"

# Send Enter over serial to confirm wipe & install
printf '\n' > "${SERIAL_IN_FIFO}"

START_TS="$(date +%s)"
while true; do
  if grep -Fq "USB_INSTALL_REBOOTING" "${SERIAL_PHASE1}"; then
    echo "  [OK] Guarded USB install completed & triggered auto-reboot in $(( $(date +%s) - START_TS ))s"
    break
  fi
  if [ $(( $(date +%s) - START_TS )) -ge "${TIMEOUT_SECS}" ]; then
    echo "ERROR: timed out waiting for guarded USB install completion" >&2
    tail -n 60 "${SERIAL_PHASE1}" >&2 || true
    exit 1
  fi
  sleep 1
done
wait "${QEMU_PID}" 2>/dev/null || true
stop_qemu
grep -Fq "USB_INSTALL_CONFIRMED" "${SERIAL_PHASE1}"
grep -Fq "USB_INSTALL_COMPLETE" "${SERIAL_PHASE1}"

# Phase 2: Detach USB completely and cold-boot from installed NVMe ESP
echo "==> Phase 2: Cold-booting QEMU UEFI (${ARCH}) from installed NVMe ALONE (USB detached)..."
"${QEMU_BIN}" \
  "${MACHINE_ARGS[@]}" \
  -m 2048 \
  -smp 2 \
  -nographic \
  -no-reboot \
  -drive "if=pflash,format=raw,readonly=on,file=${FW_CODE}" \
  -drive "if=pflash,format=raw,file=${VARS_TMP2}" \
  -drive "if=none,id=nvme0,format=raw,file=${WORK_NVME}" \
  -device "nvme,drive=nvme0,serial=LIFERAFTNVME01,bootindex=1" \
  -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:${SSH_PORT}-:22,hostfwd=tcp:127.0.0.1:${API_PORT}-:8443" \
  -device "virtio-rng-pci" \
  -device "${NIC_DEVICE}" \
  -serial "file:${SERIAL_LOG}" >/dev/null 2>&1 &
QEMU_PID=$!

# 1) Wait for liferaft HTTP API
START_TS="$(date +%s)"
while true; do
  if curl -fsS --max-time 3 "http://127.0.0.1:${API_PORT}/v1/healthz" >/dev/null 2>&1; then
    break
  fi
  if [ $(( $(date +%s) - START_TS )) -ge "${TIMEOUT_SECS}" ]; then
    echo "ERROR: timed out waiting for liferaft HTTP API on :${API_PORT}" >&2
    tail -n 60 "${SERIAL_LOG}" >&2 || true
    exit 1
  fi
  if ! kill -0 "${QEMU_PID}" 2>/dev/null; then
    echo "ERROR: QEMU exited before liferaft API came up" >&2
    tail -n 60 "${SERIAL_LOG}" >&2 || true
    exit 1
  fi
  sleep 1
done
echo "  [OK] liferaft HTTP API reachable from NVMe in $(( $(date +%s) - START_TS ))s"

# 2) Verify GET /v1/status reflects normal internal NVMe boot, config.env, key-only SSH, DHCP
STATUS_JSON="$(curl -fsS "http://127.0.0.1:${API_PORT}/v1/status")"
python3 - "${STATUS_JSON}" "${PORT}" <<'PY'
import json, sys
s = json.loads(sys.argv[1])
port = sys.argv[2]
assert s["boot_mode"] == "normal", f"expected normal, got {s}"
assert s["api_mode"] == "dev-http-insecure", f"expected dev-http-insecure, got {s}"
assert s["ssh_mode"] == "key-only", f"expected key-only SSH, got {s}"
assert s["network"]["mode"] == "dhcp", f"expected dhcp, got {s['network']}"
assert s["network"]["ipv4"], f"expected IPv4 lease, got {s['network']}"
expected_url = f"http://10.0.2.2:{port}/auto.ipxe"
assert s["ipxe_url"] == expected_url, f"expected {expected_url}, got {s['ipxe_url']}"
assert s.get("booted_disk") == "/dev/nvme0n1", f"expected /dev/nvme0n1, got {s}"
PY
echo "  [OK] NVMe status verified: mode=normal, ssh=key-only, dhcp=ok, booted_disk=/dev/nvme0n1"

# 3) Verify key-only SSH works with copied key and rejects passwordless login
SSH_OUT="$(ssh -i "${SSH_KEY}" -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=10 -p "${SSH_PORT}" root@127.0.0.1 'uname -m' 2>/dev/null)"
if [ "${SSH_OUT}" != "${ARCH}" ]; then
  echo "ERROR: SSH uname -m returned '${SSH_OUT}', expected '${ARCH}'" >&2
  exit 1
fi
if ssh -o BatchMode=yes -o IdentitiesOnly=yes -o PubkeyAuthentication=no -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5 -p "${SSH_PORT}" root@127.0.0.1 'true' >/dev/null 2>&1; then
  echo "ERROR: passwordless SSH without authorized key unexpectedly succeeded!" >&2
  exit 1
fi
echo "  [OK] Key-only SSH verified (ed25519 login ok -> ${SSH_OUT}; unauthenticated login rejected)"

# 3b) Verify Wi-Fi stack binaries, crypto modules, firmware, and rendered /run/wpa_supplicant.conf
WIFI_CHECK_CMD='
  set -e
  /usr/sbin/wpa_supplicant -v | /bin/busybox head -n 1
  test -x /usr/sbin/rfkill
  test -s /lib/firmware/regulatory.db
  test -s /lib/firmware/regulatory.db.p7s
  test -s /run/wpa_supplicant.conf
  /bin/busybox grep -q "key_mgmt=WPA-PSK WPA-PSK-SHA256 SAE" /run/wpa_supplicant.conf
  /bin/busybox grep -q "sae_pwe=2" /run/wpa_supplicant.conf
  /sbin/modprobe --dry-run ccm
  /sbin/modprobe --dry-run cmac
  /sbin/modprobe --dry-run gcm
'
if [ "${ARCH}" = "x86_64" ]; then
  WIFI_CHECK_CMD="${WIFI_CHECK_CMD}
  /bin/busybox ls /lib/firmware/iwlwifi-cc-a0-*.ucode >/dev/null
  /sbin/modprobe --dry-run iwlwifi
  /sbin/modprobe --dry-run iwlmvm
"
fi
WPA_VER="$(ssh -i "${SSH_KEY}" -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=10 -p "${SSH_PORT}" root@127.0.0.1 "${WIFI_CHECK_CMD}" 2>/dev/null)"
if echo "${STATUS_JSON}" | grep -Fq "${TEST_WIFI_PSK}"; then
  echo "ERROR: Wi-Fi PSK leaked in GET /v1/status JSON!" >&2
  exit 1
fi
if grep -Fq "${TEST_WIFI_PSK}" "${SERIAL_LOG}" || grep -Fq "${TEST_WIFI_PSK}" "${SERIAL_PHASE1}"; then
  echo "ERROR: Wi-Fi PSK leaked in serial log!" >&2
  exit 1
fi
grep -Fq "wifi_ssid=${TEST_WIFI_SSID}" "${SERIAL_LOG}"
echo "  [OK] Wi-Fi stack & crypto modules verified inside installed NVMe UKI (${WPA_VER}; zero PSK leakage)"

# 4) Verify malformed POST /v1/boot/kexec returns 400, then trigger kexec via iPXE URL
BAD_KEXEC_CODE="$(curl -sS -o "${LOG_DIR}/kexec-bad.json" -w "%{http_code}" -X POST \
  -H "Content-Type: application/json" -d '{bad-json' \
  "http://127.0.0.1:${API_PORT}/v1/boot/kexec")"
if [ "${BAD_KEXEC_CODE}" != "400" ]; then
  echo "ERROR: expected HTTP 400 on malformed POST /v1/boot/kexec, got ${BAD_KEXEC_CODE}: $(cat "${LOG_DIR}/kexec-bad.json")" >&2
  exit 1
fi
KEXEC_CODE="$(curl -sS -o "${LOG_DIR}/kexec-resp.json" -w "%{http_code}" -X POST \
  -H "Content-Type: application/json" -d '{"useDefaultIpxeUrl": true}' \
  "http://127.0.0.1:${API_PORT}/v1/boot/kexec")"
if [ "${KEXEC_CODE}" != "202" ]; then
  echo "ERROR: POST /v1/boot/kexec returned HTTP ${KEXEC_CODE}: $(cat "${LOG_DIR}/kexec-resp.json")" >&2
  exit 1
fi

KEXEC_START="$(date +%s)"
while true; do
  if grep -Fq "[GENERIC-LINUX] KEXEC_BOOT_SUCCESS" "${SERIAL_LOG}"; then
    echo "  [OK] iPXE -> kexec into Generic Linux succeeded in $(( $(date +%s) - KEXEC_START ))s"
    break
  fi
  if [ $(( $(date +%s) - KEXEC_START )) -ge "${TIMEOUT_SECS}" ]; then
    echo "ERROR: timed out waiting for KEXEC_BOOT_SUCCESS" >&2
    tail -n 60 "${SERIAL_LOG}" >&2 || true
    exit 1
  fi
  sleep 1
done

# 5) Verify distinct internal-ESP console banner & LoaderDevicePartUUID match
grep -Fq "LIFERAFT READY  [INTERNAL ESP — PROTECTED]" "${SERIAL_LOG}"
grep -Fq "ESP_CONFIG_LOADED" "${SERIAL_LOG}"
grep -Fq "matched_by=LoaderDevicePartUUID" "${SERIAL_LOG}"
echo "  [OK] Distinct internal-ESP banner and LoaderDevicePartUUID match verified"

echo "==> PASS QEMU UEFI Guarded USB Installer + NVMe Boot E2E (${ARCH})!"
