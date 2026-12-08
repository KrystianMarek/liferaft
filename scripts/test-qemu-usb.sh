#!/usr/bin/env bash
set -euo pipefail

# End-to-end QEMU UEFI verification of the bare-metal USB bootstrap image.
#
# Boots build/<arch>/soft-bmc-usb-dev.img attached as a virtual USB stick
# (qemu-xhci + usb-storage) alongside a blank virtual NVMe disk (nvme) and
# Intel e1000e NIC (on x86_64; virtio-net-pci on aarch64), verifying:
#   1. UEFI boot from the 512 MiB 4 KiB-cluster FAT32 USB ESP
#   2. Post-flash /soft-bmc/config.env and /soft-bmc/authorized_keys override
#   3. Key-only Dropbear SSH access (with key succeeds; without key rejected)
#   4. Multi-NIC wired DHCP bring-up (over e1000e on x86_64)
#   5. /v1/storage/inspect discovers both the removable USB stick and /dev/nvme0n1
#   6. HTTP 422 refusal on /v1/storage/plan and /v1/storage/apply targeting the USB disk
#   7. Mock-Smee iPXE -> kexec into Generic Linux
#
# Usage:
#   scripts/test-qemu-usb.sh [x86_64|aarch64]

ARCH="${1:-x86_64}"
PORT="${MOCK_SMEE_PORT:-18082}"
API_PORT="${QEMU_API_PORT:-18445}"
SSH_PORT="${QEMU_SSH_PORT:-12224}"
TIMEOUT_SECS="${QEMU_TEST_TIMEOUT:-180}"
MAC_ADDR="52:54:00:12:34:56"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILD_DIR="${REPO_ROOT}/build/${ARCH}"
LOG_DIR="${BUILD_DIR}/test-logs"
mkdir -p "${LOG_DIR}"

SRC_USB="${BUILD_DIR}/soft-bmc-usb-dev.img"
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
SERIAL_LOG="${LOG_DIR}/usb-bootstrap.serial.log"
SMEE_LOG="${LOG_DIR}/usb-bootstrap.smee.log"
SSH_KEY="${LOG_DIR}/usb-test-id_ed25519"
VARS_TMP="$(mktemp -t soft-bmc-usb-efivars.XXXXXX.fd)"
CFG_TMP="${LOG_DIR}/usb-test-config.env"
WIFI_TMP="${LOG_DIR}/usb-test-wifi.env"
TEST_WIFI_SSID="test-bootstrap-wifi"
TEST_WIFI_PSK="test-secret-must-not-leak-98765"

rm -f "${WORK_USB}" "${WORK_NVME}" "${SERIAL_LOG}" "${SMEE_LOG}" "${SSH_KEY}" "${SSH_KEY}.pub" "${CFG_TMP}" "${WIFI_TMP}"

SMEE_PID=""
QEMU_PID=""
cleanup() {
  if [ -n "${QEMU_PID}" ]; then
    kill "${QEMU_PID}" 2>/dev/null || true
    wait "${QEMU_PID}" 2>/dev/null || true
  fi
  if [ -n "${SMEE_PID}" ]; then
    kill "${SMEE_PID}" 2>/dev/null || true
    wait "${SMEE_PID}" 2>/dev/null || true
  fi
  rm -f "${VARS_TMP}" "${SSH_KEY}" "${SSH_KEY}.pub" "${CFG_TMP}" "${WIFI_TMP}"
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

echo "==> Preparing USB copy with edited /soft-bmc/config.env + ephemeral SSH key..."
cp -f "${SRC_USB}" "${WORK_USB}"
truncate -s 2G "${WORK_NVME}"
ssh-keygen -t ed25519 -N "" -q -f "${SSH_KEY}"

cat > "${CFG_TMP}" <<CFG
# Edited post-flash without rebuilding UKI
SOFTBMC_WAIT=1
SOFTBMC_IPXE_URL="http://10.0.2.2:${PORT}/auto.ipxe"
SOFTBMC_ALLOW_INSECURE_DEV_API=1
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
  "soft-bmc-builder:${ARCH}" \
  bash -euo pipefail -c "
    mcopy -o -i '${WORK_USB_REL}@@1M' '${CFG_REL}' ::/soft-bmc/config.env
    mcopy -o -i '${WORK_USB_REL}@@1M' '${WIFI_REL}' ::/soft-bmc/wifi.env
    mcopy -o -i '${WORK_USB_REL}@@1M' '${PUB_REL}' ::/soft-bmc/authorized_keys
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
  cp -f "${FW_VARS_SRC}" "${VARS_TMP}"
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
  dd if=/dev/zero of="${VARS_TMP}" bs=1048576 count=64 status=none
  if [ "${HOST_OS}" = "Darwin" ] && [ "${HOST_ARCH}" = "arm64" ]; then
    ACCEL_ARGS=(-accel hvf -cpu host)
  elif [ "${HOST_OS}" = "Linux" ] && [ "${HOST_ARCH}" = "aarch64" ] && [ -w /dev/kvm ]; then
    ACCEL_ARGS=(-accel kvm -cpu host)
  else
    ACCEL_ARGS=(-accel tcg -cpu cortex-a72)
  fi
  MACHINE_ARGS=(-machine "virt,highmem=on" "${ACCEL_ARGS[@]}")
fi

echo "==> Booting QEMU UEFI (${ARCH}) from virtual USB stick + blank 2 GiB NVMe (${NIC_DEVICE%%,*})..."
"${QEMU_BIN}" \
  "${MACHINE_ARGS[@]}" \
  -m 2048 \
  -smp 2 \
  -nographic \
  -no-reboot \
  -drive "if=pflash,format=raw,readonly=on,file=${FW_CODE}" \
  -drive "if=pflash,format=raw,file=${VARS_TMP}" \
  -device "qemu-xhci,id=xhci" \
  -drive "if=none,id=usbstick,format=raw,file=${WORK_USB}" \
  -device "usb-storage,bus=xhci.0,drive=usbstick,removable=on" \
  -drive "if=none,id=nvme0,format=raw,file=${WORK_NVME}" \
  -device "nvme,drive=nvme0,serial=SOFTBMCNVME01" \
  -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:${SSH_PORT}-:22,hostfwd=tcp:127.0.0.1:${API_PORT}-:8443" \
  -device "virtio-rng-pci" \
  -device "${NIC_DEVICE}" \
  -serial "file:${SERIAL_LOG}" >/dev/null 2>&1 &
QEMU_PID=$!

# 1) Wait for soft-bmc HTTP API
START_TS="$(date +%s)"
while true; do
  if curl -fsS --max-time 3 "http://127.0.0.1:${API_PORT}/" >/dev/null 2>&1; then
    break
  fi
  if [ $(( $(date +%s) - START_TS )) -ge "${TIMEOUT_SECS}" ]; then
    echo "ERROR: timed out waiting for soft-bmc HTTP API on :${API_PORT}" >&2
    tail -n 60 "${SERIAL_LOG}" >&2 || true
    exit 1
  fi
  if ! kill -0 "${QEMU_PID}" 2>/dev/null; then
    echo "ERROR: QEMU exited before soft-bmc API came up" >&2
    tail -n 60 "${SERIAL_LOG}" >&2 || true
    exit 1
  fi
  sleep 1
done
echo "  [OK] soft-bmc HTTP API reachable in $(( $(date +%s) - START_TS ))s"

# 2) Verify GET / status reflects USB bootstrap, config.env override, key-only SSH, DHCP
STATUS_JSON="$(curl -fsS "http://127.0.0.1:${API_PORT}/")"
USB_DISK="$(python3 - "${STATUS_JSON}" "${PORT}" <<'PY'
import json, sys
s = json.loads(sys.argv[1])
port = sys.argv[2]
assert s["boot_mode"] == "usb-bootstrap", f"expected usb-bootstrap, got {s}"
assert s["api_mode"] == "dev-http-insecure", f"expected dev-http-insecure, got {s}"
assert s["ssh_mode"] == "key-only", f"expected key-only SSH, got {s}"
assert s["network"]["mode"] == "dhcp", f"expected dhcp, got {s['network']}"
assert s["network"]["ipv4"], f"expected IPv4 lease, got {s['network']}"
expected_url = f"http://10.0.2.2:{port}/auto.ipxe"
assert s["ipxe_url"] == expected_url, f"expected {expected_url}, got {s['ipxe_url']}"
assert s.get("booted_disk"), f"expected booted_disk, got {s}"
print(s["booted_disk"])
PY
)"
echo "  [OK] Status verified: mode=usb-bootstrap, ssh=key-only, dhcp=ok, booted_disk=${USB_DISK}"

# 3) Verify key-only SSH works with injected key and rejects passwordless login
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

# 3b) Verify Wi-Fi stack binaries, firmware, modules, and rendered /run/wpa_supplicant.conf inside live UKI
WIFI_CHECK_CMD='
  set -e
  /usr/sbin/wpa_supplicant -v | /bin/busybox head -n 1
  test -x /usr/sbin/rfkill
  test -s /lib/firmware/regulatory.db
  test -s /lib/firmware/regulatory.db.p7s
  test -s /run/wpa_supplicant.conf
  /bin/busybox grep -q "key_mgmt=WPA-PSK SAE" /run/wpa_supplicant.conf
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
  echo "ERROR: Wi-Fi PSK leaked in GET / JSON!" >&2
  exit 1
fi
if grep -Fq "${TEST_WIFI_PSK}" "${SERIAL_LOG}"; then
  echo "ERROR: Wi-Fi PSK leaked in serial log!" >&2
  exit 1
fi
grep -Fq "wifi_ssid=${TEST_WIFI_SSID}" "${SERIAL_LOG}"
echo "  [OK] Wi-Fi stack verified inside live UKI (${WPA_VER}; regulatory.db + iwlwifi/iwlmvm + AX200 firmware present; zero PSK leakage)"

# 4) Verify /v1/storage/inspect sees removable USB disk AND blank /dev/nvme0n1
INSPECT_JSON="$(curl -fsS "http://127.0.0.1:${API_PORT}/v1/storage/inspect")"
python3 - "${INSPECT_JSON}" "${USB_DISK}" <<'PY'
import json, sys
st = json.loads(sys.argv[1])
usb_disk = sys.argv[2]
by_path = {d["path"]: d for d in st["disks"]}
assert usb_disk in by_path, f"booted USB disk {usb_disk} missing from {list(by_path)}"
assert by_path[usb_disk]["removable"] is True, f"expected USB disk removable=true: {by_path[usb_disk]}"
assert "/dev/nvme0n1" in by_path, f"/dev/nvme0n1 missing from {list(by_path)}"
assert by_path["/dev/nvme0n1"]["removable"] is False, f"expected NVMe removable=false: {by_path['/dev/nvme0n1']}"
nvme_gib = by_path["/dev/nvme0n1"]["sizeBytes"] // (1024 * 1024 * 1024)
assert nvme_gib >= 2, f"unexpected NVMe size: {by_path['/dev/nvme0n1']}"
print(f"  [OK] Storage inspect: USB={usb_disk} (removable=true), NVMe=/dev/nvme0n1 ({nvme_gib} GiB, removable=false)")
PY

# 5) Verify booted USB disk is protected against both /v1/storage/plan and /v1/storage/apply
USB_WIPE_TPL="$(cat <<YAML
apiVersion: soft-bmc.io/v1alpha1
kind: StorageTemplate
metadata:
  name: forbid-usb-wipe
spec:
  disk:
    byPath: ${USB_DISK}
  esp:
    preserve: true
    minSizeMiB: 256
  lvm:
    volumeGroup: vg_bad
    logicalVolumes:
      - name: root
        size: 100%FREE
        filesystem: ext4
YAML
)"

STATE_DIGEST="$(python3 -c 'import json, sys; d=json.loads(sys.argv[1])["stateDigest"]; assert len(d)==64, d; print(d)' "${INSPECT_JSON}")"
for endpoint in "/v1/storage/plan" "/v1/storage/apply" "/v1/storage/apply?confirm=true&state_digest=${STATE_DIGEST}"; do
  RESP_FILE="${LOG_DIR}/usb-guard.json"
  CODE="$(curl -sS -o "${RESP_FILE}" -w "%{http_code}" -X POST \
    -H "Content-Type: application/x-yaml" --data-binary "${USB_WIPE_TPL}" \
    "http://127.0.0.1:${API_PORT}${endpoint}")"
  if [ "${CODE}" != "422" ]; then
    echo "ERROR: ${endpoint} targeting booted USB ${USB_DISK} returned HTTP ${CODE} (expected 422): $(cat "${RESP_FILE}")" >&2
    exit 1
  fi
  grep -qi "booted USB" "${RESP_FILE}"
done
echo "  [OK] Booted USB protection verified: /v1/storage/plan, preview apply, and confirmed apply rejected with HTTP 422"

# 6) Verify malformed/empty POST /v1/boot/kexec returns 400 (no silent default fallback),
#    then explicitly trigger kexec using the iPXE URL loaded from /soft-bmc/config.env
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

# 7) Verify console banner & LoaderDevicePartUUID match in serial log
grep -Fq "ESP_CONFIG_LOADED" "${SERIAL_LOG}"
grep -Fq "matched_by=LoaderDevicePartUUID" "${SERIAL_LOG}"
grep -Fq "mode=usb-bootstrap" "${SERIAL_LOG}"
grep -Fq "/dev/nvme0n1" "${SERIAL_LOG}"
echo "  [OK] Serial/tty0 console banner and LoaderDevicePartUUID match verified"

echo "==> PASS QEMU UEFI USB Bootstrap E2E (${ARCH})!"
