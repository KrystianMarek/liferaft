#!/usr/bin/env bash
set -euo pipefail

# Launch the QEMU UEFI virtual target (first test target for liferaft).
#
# Usage:
#   scripts/qemu-run.sh [--arch aarch64|x86_64] [--disk build/aarch64/disk.raw]
#                       [--mem 2048] [--cpus 2] [--ssh-port 2222] [--api-port 8443]
#                       [--serial-log /tmp/serial.log]

ARCH="aarch64"
DISK=""
MEM="2048"
CPUS="2"
SSH_PORT="2222"
API_PORT="8443"
SERIAL_LOG=""
MAC_ADDR="52:54:00:12:34:56"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --arch) ARCH="$2"; shift 2 ;;
    --disk) DISK="$2"; shift 2 ;;
    --mem) MEM="$2"; shift 2 ;;
    --cpus) CPUS="$2"; shift 2 ;;
    --ssh-port) SSH_PORT="$2"; shift 2 ;;
    --api-port) API_PORT="$2"; shift 2 ;;
    --serial-log) SERIAL_LOG="$2"; shift 2 ;;
    --mac) MAC_ADDR="$2"; shift 2 ;;
    *) echo "Unknown arg: $1" >&2; exit 1 ;;
  esac
done

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DISK="${DISK:-${REPO_ROOT}/build/${ARCH}/disk.raw}"

if [ ! -f "${DISK}" ]; then
  echo "Disk image not found: ${DISK}" >&2
  exit 1
fi

HOST_OS="$(uname -s)"
HOST_ARCH="$(uname -m)"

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

VARS_TMP="$(mktemp -t liferaft-efivars.XXXXXX.fd)"
trap 'rm -f "${VARS_TMP}"' EXIT

SERIAL_ARGS=(-serial stdio)
if [ -n "${SERIAL_LOG}" ]; then
  SERIAL_ARGS=(-serial "file:${SERIAL_LOG}")
fi

case "${ARCH}" in
  aarch64)
    QEMU_BIN="qemu-system-aarch64"
    FW_CODE="$(find_fw edk2-aarch64-code.fd || find_fw QEMU_EFI.fd)"
    dd if=/dev/zero of="${VARS_TMP}" bs=1m count=64 2>/dev/null || dd if=/dev/zero of="${VARS_TMP}" bs=1M count=64 2>/dev/null
    if [ "${QEMU_ACCEL:-auto}" = "tcg" ]; then
      ACCEL_ARGS=(-accel tcg -cpu cortex-a72)
    elif [ "${HOST_OS}" = "Darwin" ] && [ "${HOST_ARCH}" = "arm64" ]; then
      ACCEL_ARGS=(-accel hvf -cpu host)
    elif [ "${HOST_OS}" = "Linux" ] && [ "${HOST_ARCH}" = "aarch64" ] && [ -w /dev/kvm ]; then
      ACCEL_ARGS=(-accel kvm -cpu host)
    else
      ACCEL_ARGS=(-accel tcg -cpu cortex-a72)
    fi
    MACHINE_ARGS=(-machine "virt,highmem=on" "${ACCEL_ARGS[@]}")
    FW_ARGS=(
      -drive "if=pflash,format=raw,readonly=on,file=${FW_CODE}"
      -drive "if=pflash,format=raw,file=${VARS_TMP}"
    )
    ;;
  x86_64)
    QEMU_BIN="qemu-system-x86_64"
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
    FW_ARGS=(
      -drive "if=pflash,format=raw,readonly=on,file=${FW_CODE}"
      -drive "if=pflash,format=raw,file=${VARS_TMP}"
    )
    ;;
  *)
    echo "Unsupported ARCH: ${ARCH}" >&2
    exit 1
    ;;
esac

exec "${QEMU_BIN}" \
  "${MACHINE_ARGS[@]}" \
  -m "${MEM}" \
  -smp "${CPUS}" \
  -nographic \
  -no-reboot \
  "${FW_ARGS[@]}" \
  -drive "if=virtio,format=raw,file=${DISK}" \
  -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:${SSH_PORT}-:22,hostfwd=tcp:127.0.0.1:${API_PORT}-:8443" \
  -device "virtio-rng-pci" \
  -device "virtio-net-pci,netdev=net0,mac=${MAC_ADDR}" \
  "${SERIAL_ARGS[@]}"
