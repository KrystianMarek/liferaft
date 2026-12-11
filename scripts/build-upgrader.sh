#!/usr/bin/env bash
set -euo pipefail

# Build static musl liferaft-uki-upgrade CLI binary for aarch64 or x86_64
# using the containerized Linux builder.
#
# Usage: scripts/build-upgrader.sh [aarch64|x86_64]

ARCH="${1:-aarch64}"
case "${ARCH}" in
  aarch64)
    DOCKER_PLATFORM="linux/arm64"
    RUST_TARGET="aarch64-unknown-linux-musl"
    ;;
  x86_64)
    DOCKER_PLATFORM="linux/amd64"
    RUST_TARGET="x86_64-unknown-linux-musl"
    ;;
  *)
    echo "Unsupported ARCH: ${ARCH} (expected aarch64 or x86_64)" >&2
    exit 1
    ;;
esac

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILDER_IMAGE="liferaft-builder:${ARCH}"
OUT_DIR="build/${ARCH}"
mkdir -p "${REPO_ROOT}/${OUT_DIR}"

if ! docker image inspect "${BUILDER_IMAGE}" >/dev/null 2>&1; then
  docker build --platform "${DOCKER_PLATFORM}" \
    -t "${BUILDER_IMAGE}" \
    -f "${REPO_ROOT}/tools/builder/Dockerfile" \
    "${REPO_ROOT}/tools/builder"
fi

echo "==> Building static musl liferaft-uki-upgrade (${ARCH})..."
docker run --rm \
  --platform "${DOCKER_PLATFORM}" \
  -v "${REPO_ROOT}:/workspace" \
  -w /workspace \
  -e "RUST_TARGET=${RUST_TARGET}" \
  -e "OUT_DIR=${OUT_DIR}" \
  "${BUILDER_IMAGE}" \
  bash -euo pipefail -c '
    export CARGO_TARGET_DIR=/tmp/cargo-target
    export CC_aarch64_unknown_linux_musl=musl-gcc
    export CC_x86_64_unknown_linux_musl=musl-gcc
    cargo build --release --locked --target "${RUST_TARGET}" -p liferaft-uki-upgrade
    cp -f "${CARGO_TARGET_DIR}/${RUST_TARGET}/release/liferaft-uki-upgrade" "${OUT_DIR}/liferaft-uki-upgrade"
    chmod 0755 "${OUT_DIR}/liferaft-uki-upgrade"
    if command -v file >/dev/null 2>&1; then file "${OUT_DIR}/liferaft-uki-upgrade" || true; fi
    ls -lh "${OUT_DIR}/liferaft-uki-upgrade"
    sha256sum "${OUT_DIR}/liferaft-uki-upgrade"
  '
