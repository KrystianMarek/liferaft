#!/usr/bin/env bash
set -euo pipefail

# Layer liferaft-crashloader into a Talos Linux initramfs as a Talos
# ExtensionService (/usr/local/etc/containers/liferaft-crashloader.yaml)
# for end-to-end crash-kernel verification in QEMU UEFI.
#
# Usage:
#   scripts/build-talos-crash-initrd.sh [aarch64|x86_64]

ARCH="${1:-aarch64}"
TALOS_VERSION="${TALOS_VERSION:-v1.9.5}"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILD_DIR="${REPO_ROOT}/build/${ARCH}"
CACHE_DIR="${REPO_ROOT}/.cache/talos/${TALOS_VERSION}"
OUT_DIR="${BUILD_DIR}/talos-crash"

case "${ARCH}" in
  aarch64)
    TALOS_ARCH="arm64"
    DOCKER_PLATFORM="linux/arm64"
    BUILDER_IMAGE="liferaft-builder:aarch64"
    ;;
  x86_64)
    TALOS_ARCH="amd64"
    DOCKER_PLATFORM="linux/amd64"
    BUILDER_IMAGE="liferaft-builder:x86_64"
    ;;
  *)
    echo "Unsupported ARCH: ${ARCH} (expected aarch64 or x86_64)" >&2
    exit 1
    ;;
esac

if [ ! -f "${BUILD_DIR}/liferaft-crashloader" ]; then
  echo "Missing ${BUILD_DIR}/liferaft-crashloader — run ./scripts/build-uki.sh ${ARCH} first" >&2
  exit 1
fi

mkdir -p "${CACHE_DIR}" "${OUT_DIR}"

for artifact in "vmlinuz-${TALOS_ARCH}" "initramfs-${TALOS_ARCH}.xz"; do
  if [ ! -f "${CACHE_DIR}/${artifact}" ]; then
    echo "==> Downloading Talos ${TALOS_VERSION} ${artifact}..."
    curl -fL --retry 3 -o "${CACHE_DIR}/${artifact}.tmp" \
      "https://github.com/siderolabs/talos/releases/download/${TALOS_VERSION}/${artifact}"
    mv -f "${CACHE_DIR}/${artifact}.tmp" "${CACHE_DIR}/${artifact}"
  fi
done

cp -f "${CACHE_DIR}/vmlinuz-${TALOS_ARCH}" "${OUT_DIR}/vmlinuz-${TALOS_ARCH}"

echo "==> Layering liferaft-crashloader ExtensionService into Talos ${TALOS_VERSION} (${TALOS_ARCH})..."
docker run --rm --platform "${DOCKER_PLATFORM}" \
  -v "${REPO_ROOT}:/workspace" \
  -e "ARCH=${ARCH}" \
  -e "TALOS_ARCH=${TALOS_ARCH}" \
  -e "TALOS_VERSION=${TALOS_VERSION}" \
  "${BUILDER_IMAGE}" bash -euo pipefail -c '
    WORK="$(mktemp -d)"
    trap "rm -rf \"${WORK}\"" EXIT
    cd "${WORK}"

    mkdir -p cpio_stage
    cd cpio_stage
    zstd -dc "/workspace/.cache/talos/${TALOS_VERSION}/initramfs-${TALOS_ARCH}.xz" | cpio -id --quiet

    unsquashfs -no-xattrs -q -d "${WORK}/rootfs" rootfs.sqsh
    rm -f rootfs.sqsh

    EXT_ROOT="${WORK}/rootfs/usr/local/lib/containers/liferaft-crashloader"
    EXT_CFG_DIR="${WORK}/rootfs/usr/local/etc/containers"
    mkdir -p "${EXT_ROOT}" "${EXT_ROOT}/dev" "${EXT_ROOT}/proc" "${EXT_ROOT}/sys" "${EXT_ROOT}/run" "${EXT_CFG_DIR}"

    install -m 0755 "/workspace/build/${ARCH}/liferaft-crashloader" "${EXT_ROOT}/liferaft-crashloader"

    cat > "${EXT_CFG_DIR}/liferaft-crashloader.yaml" <<YAML
name: liferaft-crashloader
container:
  entrypoint: ./liferaft-crashloader
  args:
    - --verify-and-crash-test
  security:
    writeableRootfs: true
    writeableSysfs: true
    maskedPaths: []
    readonlyPaths: []
depends:
  - service: udevd
restart: never
logToConsole: true
YAML

    mksquashfs "${WORK}/rootfs" "${WORK}/cpio_stage/rootfs.sqsh" \
      -comp zstd -Xcompression-level 3 -b 131072 -noappend -quiet

    OUT_INITRD="/workspace/build/${ARCH}/talos-crash/initramfs-${TALOS_ARCH}-crash.xz"
    (
      cd "${WORK}/cpio_stage"
      printf ".\ninit\nrootfs.sqsh\n" | cpio -o -H newc --quiet | zstd -3 -T0 -f -o "${OUT_INITRD}.tmp"
    )
    mv -f "${OUT_INITRD}.tmp" "${OUT_INITRD}"
    ls -lh "${OUT_INITRD}"
  '

echo "==> Built ${OUT_DIR}/initramfs-${TALOS_ARCH}-crash.xz"
