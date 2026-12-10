#!/usr/bin/env bash
set -euo pipefail

# Build an EFI-only, GRUB-less GPT virtual disk image containing:
#   - Partition 1: 256 MiB FAT32 ESP with systemd-boot + liferaft UKI
#   - Remaining space (up to 2 GiB): unallocated free space for future LVM tests
#
# Usage: scripts/build-esp-disk.sh [aarch64|x86_64]

ARCH="${1:-aarch64}"
PROFILE="${LIFERAFT_PROFILE:-dev}"
LIFERAFT_DISK_OUT="${LIFERAFT_DISK_OUT:-}"

case "${ARCH}" in
  aarch64)
    DOCKER_PLATFORM="linux/arm64"
    BOOT_EFI_NAME="BOOTAA64.EFI"
    ;;
  x86_64)
    DOCKER_PLATFORM="linux/amd64"
    BOOT_EFI_NAME="BOOTX64.EFI"
    ;;
  *)
    echo "Unsupported ARCH: ${ARCH}" >&2
    exit 1
    ;;
esac

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILDER_IMAGE="liferaft-builder:${ARCH}"
OUT_DIR="build/${ARCH}"

if [ ! -f "${REPO_ROOT}/${OUT_DIR}/liferaft-${PROFILE}.efi" ]; then
  echo "Missing ${OUT_DIR}/liferaft-${PROFILE}.efi — run scripts/build-uki.sh ${ARCH} first" >&2
  exit 1
fi

DISK_OUT="${LIFERAFT_DISK_OUT:-${OUT_DIR}/disk.raw}"
echo "==> Building EFI-only GPT ESP disk image (${DISK_OUT})..."
docker run --rm \
  --platform "${DOCKER_PLATFORM}" \
  -v "${REPO_ROOT}:/workspace" \
  -w /workspace \
  -e "OUT_DIR=${OUT_DIR}" \
  -e "DISK_OUT=${DISK_OUT}" \
  -e "PROFILE=${PROFILE}" \
  -e "BOOT_EFI_NAME=${BOOT_EFI_NAME}" \
  "${BUILDER_IMAGE}" \
  bash -euxo pipefail -c '
    DISK="${DISK_OUT}"
    ESP_IMG="${DISK}.esp.fat"

    rm -f "${DISK}" "${ESP_IMG}"
    truncate -s 256M "${ESP_IMG}"
    mkfs.vfat -F 32 -n "LIFERAFTESP" "${ESP_IMG}"

    mmd -i "${ESP_IMG}" ::/EFI ::/EFI/BOOT ::/EFI/systemd ::/EFI/Linux ::/loader
    mcopy -i "${ESP_IMG}" "${OUT_DIR}/systemd-boot.efi" "::/EFI/BOOT/${BOOT_EFI_NAME}"
    mcopy -i "${ESP_IMG}" "${OUT_DIR}/systemd-boot.efi" "::/EFI/systemd/systemd-boot.efi"
    mcopy -i "${ESP_IMG}" "${OUT_DIR}/liferaft-${PROFILE}.efi" "::/EFI/Linux/liferaft-${PROFILE}.efi"

    LOADER_CONF="$(mktemp)"
    cat > "${LOADER_CONF}" <<'"'"'LOADER'"'"'
default liferaft-*.efi
timeout 0
console-mode keep
LOADER
    mcopy -i "${ESP_IMG}" "${LOADER_CONF}" ::/loader/loader.conf
    rm -f "${LOADER_CONF}"

    truncate -s 2G "${DISK}"
    sgdisk --clear \
      --new=1:2048:+256M \
      --typecode=1:EF00 \
      --change-name=1:"EFI System Partition" \
      "${DISK}"

    dd if="${ESP_IMG}" of="${DISK}" bs=1M seek=1 conv=notrunc status=none
    rm -f "${ESP_IMG}"

    sgdisk -p "${DISK}"
    ls -lh "${DISK}"
  '
