#!/usr/bin/env bash
set -euo pipefail

# End-to-end QEMU UEFI verification of USB pre-flight gate & read-only discovery mode:
#   Case A (fail-closed network pre-flight):
#     - Build unattended dev USB image (guard=0, LIFERAFT_USB_PREFLIGHT_NET=1 [default]).
#     - Boot QEMU with NO NIC (-nic none) and pre-populated NVMe (OLD_OS).
#     - Verify USB_PREFLIGHT_BLOCKED, usb-installer-fallback mode, hardware inventory on
#       console, and OLD_OS partition untouched on NVMe.
#   Case B (non-destructive hardware discovery mode):
#     - Build USB image with LIFERAFT_USB_MODE=discover (guard=0 ignored in discover mode).
#     - Boot QEMU with NIC + pre-populated NVMe (OLD_OS).
#     - Verify LIFERAFT HARDWARE DISCOVERY [NON-DESTRUCTIVE — READ-ONLY] banner,
#       GET /v1/diagnostics/hardware returns structured inventory + preflight JSON,
#       GET /v1/status reports boot_mode="usb-discovery" + preflight summary,
#       and OLD_OS partition remains untouched on NVMe.
#   Case C (explicit air-gapped network pre-flight override):
#     - Build unattended dev USB image with LIFERAFT_USB_PREFLIGHT_NET=0 (guard=0).
#     - Boot QEMU with NO NIC (-nic none) and pre-populated NVMe (OLD_OS).
#     - Verify pre-flight passes with network skipped and USB_INSTALL_COMPLETE +
#       USB_INSTALL_REBOOTING flash the NVMe cleanly.
#
# Usage:
#   scripts/test-qemu-usb-preflight.sh [x86_64|aarch64]

ARCH="${1:-x86_64}"
API_PORT="${QEMU_API_PORT:-18452}"
TIMEOUT_SECS="${QEMU_TEST_TIMEOUT:-240}"
MAC_ADDR="52:54:00:12:34:59"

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

VARS_A="$(mktemp -t liferaft-pf-vars-a.XXXXXX.fd)"
VARS_B="$(mktemp -t liferaft-pf-vars-b.XXXXXX.fd)"
VARS_C="$(mktemp -t liferaft-pf-vars-c.XXXXXX.fd)"
WORK_NVME="${LOG_DIR}/usb-preflight-nvme-${ARCH}.raw"
SERIAL_A="${LOG_DIR}/usb-preflight-caseA-${ARCH}.log"
SERIAL_B="${LOG_DIR}/usb-preflight-caseB-${ARCH}.log"
SERIAL_C="${LOG_DIR}/usb-preflight-caseC-${ARCH}.log"
RESP_HW="${LOG_DIR}/usb-preflight-hw-${ARCH}.json"
RESP_STATUS="${LOG_DIR}/usb-preflight-status-${ARCH}.json"
QEMU_PID=""

# shellcheck source=scripts/lib/qemu-common.sh
# shellcheck disable=SC1091
source "${REPO_ROOT}/scripts/lib/qemu-common.sh"

stop_qemu() {
  qemu_stop_pid "${QEMU_PID}"
  QEMU_PID=""
}

cleanup() {
  stop_qemu
  rm -f "${VARS_A}" "${VARS_B}" "${VARS_C}"
}
trap cleanup EXIT

find_fw() {
  qemu_find_fw "$1"
}

wait_for_marker() {
  qemu_wait_for_marker "$1" "$2" "$3" "${TIMEOUT_SECS}" "${QEMU_PID}" "${4:-0}" 60
}

seed_old_os_nvme() {
  rm -f "${WORK_NVME}"
  truncate -s 2G "${WORK_NVME}"
  local rel="${WORK_NVME#"${REPO_ROOT}/"}"
  docker run --rm --platform "${DOCKER_PLATFORM}" -v "${REPO_ROOT}:/workspace" -w /workspace \
    "liferaft-builder:${ARCH}" \
    sgdisk --clear --new=1:2048:+256M --typecode=1:8300 --change-name=1:OLD_OS "${rel}" >/dev/null
}

assert_old_os_intact() {
  local label="$1"
  local rel="${WORK_NVME#"${REPO_ROOT}/"}"
  local parts
  parts="$(docker run --rm --platform "${DOCKER_PLATFORM}" -v "${REPO_ROOT}:/workspace" -w /workspace \
    "liferaft-builder:${ARCH}" sgdisk -p "${rel}")"
  if ! printf '%s\n' "${parts}" | grep -Fq "OLD_OS"; then
    echo "ERROR: ${label} unexpectedly modified/erased OLD_OS on NVMe!" >&2
    printf '%s\n' "${parts}" >&2
    exit 1
  fi
  echo "  [OK] ${label}: OLD_OS partition on NVMe is 100% untouched"
}

HOST_OS="$(uname -s)"
HOST_ARCH="$(uname -m)"
if [ "${ARCH}" = "x86_64" ]; then
  FW_CODE="$(find_fw edk2-x86_64-code.fd || find_fw OVMF_CODE.fd)"
  FW_VARS_SRC="$(find_fw edk2-i386-vars.fd || find_fw OVMF_VARS.fd)"
  cp -f "${FW_VARS_SRC}" "${VARS_A}"
  cp -f "${FW_VARS_SRC}" "${VARS_B}"
  cp -f "${FW_VARS_SRC}" "${VARS_C}"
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
  dd if=/dev/zero of="${VARS_A}" bs=1048576 count=64 status=none
  dd if=/dev/zero of="${VARS_B}" bs=1048576 count=64 status=none
  dd if=/dev/zero of="${VARS_C}" bs=1048576 count=64 status=none
  if [ "${HOST_OS}" = "Darwin" ] && [ "${HOST_ARCH}" = "arm64" ]; then
    ACCEL_ARGS=(-accel hvf -cpu host)
  elif [ "${HOST_OS}" = "Linux" ] && [ "${HOST_ARCH}" = "aarch64" ] && [ -w /dev/kvm ]; then
    ACCEL_ARGS=(-accel kvm -cpu host)
  else
    ACCEL_ARGS=(-accel tcg -cpu cortex-a72)
  fi
  MACHINE_ARGS=(-machine "virt,highmem=on" "${ACCEL_ARGS[@]}")
fi

USB_IMG="${BUILD_DIR}/liferaft-usb-dev.img"
rm -f "${SERIAL_A}" "${SERIAL_B}" "${SERIAL_C}" "${RESP_HW}" "${RESP_STATUS}"

# ---------------------------------------------------------------------------
# Case A: Fail-closed network pre-flight blocks destructive install when NIC absent
# ---------------------------------------------------------------------------
echo "==> Case A: Fail-closed network pre-flight (-nic none, LIFERAFT_USB_PREFLIGHT_NET=1)..."
seed_old_os_nvme
LIFERAFT_PROFILE=dev \
LIFERAFT_WAIT=1 \
LIFERAFT_USB_MODE=install \
LIFERAFT_USB_PREFLIGHT_NET=1 \
LIFERAFT_USB_INSTALL_GUARD=0 \
LIFERAFT_USB_INSTALL_COUNTDOWN_SECS=2 \
LIFERAFT_REBUILD_UKI="${LIFERAFT_REBUILD_UKI:-0}" \
  "${REPO_ROOT}/scripts/build-usb-image.sh" "${ARCH}"

"${QEMU_BIN}" \
  "${MACHINE_ARGS[@]}" \
  -m 2048 \
  -smp 2 \
  -nographic \
  -no-reboot \
  -nic none \
  -drive "if=pflash,format=raw,readonly=on,file=${FW_CODE}" \
  -drive "if=pflash,format=raw,file=${VARS_A}" \
  -device qemu-xhci,id=xhci \
  -drive "if=none,id=usbstick,format=raw,file=${USB_IMG}" \
  -device usb-storage,bus=xhci.0,drive=usbstick,bootindex=1 \
  -drive "if=none,id=nvme0,format=raw,file=${WORK_NVME}" \
  -device nvme,serial=LIFERAFTPF01,drive=nvme0,bootindex=2 \
  -device virtio-rng-pci \
  -serial "file:${SERIAL_A}" >/dev/null 2>&1 &
QEMU_PID=$!

wait_for_marker "${SERIAL_A}" "CONTROL_LOOP_ACTIVE" "Case A pre-flight blocked fallback control loop"
stop_qemu

grep -Fq "USB_PREFLIGHT_BLOCKED" "${SERIAL_A}"
grep -Fq "BLOCKED BY PRE-FLIGHT" "${SERIAL_A}"
grep -Fq "HARDWARE & PLATFORM INVENTORY" "${SERIAL_A}"
if grep -Fq "USB_INSTALL_COMPLETE" "${SERIAL_A}"; then
  echo "ERROR: Case A flashed internal NVMe despite missing network!" >&2
  exit 1
fi
assert_old_os_intact "Case A (network pre-flight blocked)"

# ---------------------------------------------------------------------------
# Case B: Non-destructive discovery mode (LIFERAFT_USB_MODE=discover)
# ---------------------------------------------------------------------------
echo "==> Case B: Non-destructive hardware discovery mode (LIFERAFT_USB_MODE=discover)..."
LIFERAFT_PROFILE=dev \
LIFERAFT_WAIT=1 \
LIFERAFT_USB_MODE=discover \
LIFERAFT_USB_PREFLIGHT_NET=1 \
LIFERAFT_USB_INSTALL_GUARD=0 \
LIFERAFT_REBUILD_UKI=0 \
  "${REPO_ROOT}/scripts/build-usb-image.sh" "${ARCH}"

"${QEMU_BIN}" \
  "${MACHINE_ARGS[@]}" \
  -m 2048 \
  -smp 2 \
  -nographic \
  -no-reboot \
  -drive "if=pflash,format=raw,readonly=on,file=${FW_CODE}" \
  -drive "if=pflash,format=raw,file=${VARS_B}" \
  -device qemu-xhci,id=xhci \
  -drive "if=none,id=usbstick,format=raw,file=${USB_IMG}" \
  -device usb-storage,bus=xhci.0,drive=usbstick,bootindex=1 \
  -drive "if=none,id=nvme0,format=raw,file=${WORK_NVME}" \
  -device nvme,serial=LIFERAFTPF01,drive=nvme0,bootindex=2 \
  -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:${API_PORT}-:8443" \
  -device "${NIC_DEVICE}" \
  -device virtio-rng-pci \
  -serial "file:${SERIAL_B}" >/dev/null 2>&1 &
QEMU_PID=$!

wait_for_marker "${SERIAL_B}" "CONTROL_LOOP_ACTIVE" "Case B usb-discovery control loop"

grep -Fq "LIFERAFT HARDWARE DISCOVERY  [NON-DESTRUCTIVE — READ-ONLY]" "${SERIAL_B}"
grep -Fq "USB_DISCOVERY_MODE active" "${SERIAL_B}"
if grep -Fq "USB INSTALLER  [DESTRUCTIVE]" "${SERIAL_B}"; then
  echo "ERROR: Case B showed destructive USB INSTALLER screen in discover mode!" >&2
  exit 1
fi

curl -sSf --max-time 30 "http://127.0.0.1:${API_PORT}/v1/status" > "${RESP_STATUS}"
curl -sSf --max-time 30 "http://127.0.0.1:${API_PORT}/v1/diagnostics/hardware" > "${RESP_HW}"
stop_qemu

python3 -c '
import json, sys
st = json.load(open(sys.argv[1]))
hw = json.load(open(sys.argv[2]))
assert st["boot_mode"] == "usb-discovery", st
assert st["preflight"]["mode"] == "discover", st
assert st["preflight"]["passed"] is True, st
assert st["preflight"]["networkReady"] is True, st
assert hw["bootMode"] == "usb-discovery", hw
inv = hw["inventory"]
assert inv["firmware"]["uefi"] is True, inv["firmware"]
assert inv["cpu"]["logicalCores"] >= 2, inv["cpu"]
assert len(inv["networkInterfaces"]) >= 1, inv["networkInterfaces"]
assert any(d["path"] == "/dev/nvme0n1" and "OLD_OS" in d["gptLabels"] for d in inv["storageDisks"]), inv["storageDisks"]
assert hw["preflight"]["passed"] is True, hw["preflight"]
print("  [OK] Case B /v1/status & /v1/diagnostics/hardware verified:",
      "arch=" + inv["arch"],
      "cores=" + str(inv["cpu"]["logicalCores"]),
      "nics=" + str(len(inv["networkInterfaces"])),
      "pci=" + str(len(inv["pciDevices"])),
      "disks=" + str(len(inv["storageDisks"])))
' "${RESP_STATUS}" "${RESP_HW}"

assert_old_os_intact "Case B (usb-discovery mode)"

# ---------------------------------------------------------------------------
# Case C: Explicit air-gapped override (LIFERAFT_USB_PREFLIGHT_NET=0) flashes NVMe
# ---------------------------------------------------------------------------
echo "==> Case C: Air-gapped override (LIFERAFT_USB_PREFLIGHT_NET=0, -nic none) completes install..."
LIFERAFT_PROFILE=dev \
LIFERAFT_WAIT=1 \
LIFERAFT_USB_MODE=install \
LIFERAFT_USB_PREFLIGHT_NET=0 \
LIFERAFT_USB_INSTALL_GUARD=0 \
LIFERAFT_USB_INSTALL_COUNTDOWN_SECS=2 \
LIFERAFT_REBUILD_UKI=0 \
  "${REPO_ROOT}/scripts/build-usb-image.sh" "${ARCH}"

"${QEMU_BIN}" \
  "${MACHINE_ARGS[@]}" \
  -m 2048 \
  -smp 2 \
  -nographic \
  -no-reboot \
  -nic none \
  -drive "if=pflash,format=raw,readonly=on,file=${FW_CODE}" \
  -drive "if=pflash,format=raw,file=${VARS_C}" \
  -device qemu-xhci,id=xhci \
  -drive "if=none,id=usbstick,format=raw,file=${USB_IMG}" \
  -device usb-storage,bus=xhci.0,drive=usbstick,bootindex=1 \
  -drive "if=none,id=nvme0,format=raw,file=${WORK_NVME}" \
  -device nvme,serial=LIFERAFTPF01,drive=nvme0,bootindex=2 \
  -device virtio-rng-pci \
  -serial "file:${SERIAL_C}" >/dev/null 2>&1 &
QEMU_PID=$!

wait_for_marker "${SERIAL_C}" "USB_INSTALL_REBOOTING" "Case C air-gap override install & reboot" 1
wait "${QEMU_PID}" 2>/dev/null || true
QEMU_PID=""

grep -Fq "LIFERAFT USB INSTALLER  [DESTRUCTIVE]" "${SERIAL_C}"
grep -Fq "USB_INSTALL_COMPLETE" "${SERIAL_C}"
echo "  [OK] Case C: LIFERAFT_USB_PREFLIGHT_NET=0 bypassed network gate and installed cleanly"
echo "==> PASS QEMU UEFI USB Pre-Flight & Hardware Discovery E2E (${ARCH})!"
