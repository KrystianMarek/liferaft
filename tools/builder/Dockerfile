# Multi-arch reproducible builder for liferaft UKIs and GPT ESP disk images.
# Build natively per target arch:
#   docker build --platform linux/arm64 -t liferaft-builder:aarch64 tools/builder
#   docker build --platform linux/amd64 -t liferaft-builder:x86_64  tools/builder
FROM debian:trixie-slim

ARG DEBIAN_FRONTEND=noninteractive

RUN set -eux; \
    arch="$(dpkg --print-architecture)"; \
    case "$arch" in \
      arm64) kpkg="linux-image-cloud-arm64" ;; \
      amd64) kpkg="linux-image-cloud-amd64" ;; \
      *) echo "Unsupported arch: $arch" >&2; exit 1 ;; \
    esac; \
    apt-get update; \
    apt-get install -y --no-install-recommends \
      ca-certificates \
      curl \
      build-essential \
      musl-tools \
      pkg-config \
      cpio \
      gzip \
      xz-utils \
      zstd \
      kmod \
      busybox-static \
      dropbear-bin \
      dosfstools \
      mtools \
      gdisk \
      systemd-ukify \
      systemd-boot-efi \
      "$kpkg"; \
    rm -rf /var/lib/apt/lists/*

ARG RUST_TOOLCHAIN=1.90.0

ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:$PATH

RUN set -eux; \
    arch="$(uname -m)"; \
    musl_target="${arch}-unknown-linux-musl"; \
    curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain "${RUST_TOOLCHAIN}"; \
    rustup target add "$musl_target"

RUN set -eux; \
    apt-get update; \
    apt-get install -y --no-install-recommends squashfs-tools lvm2 e2fsprogs xfsprogs kexec-tools; \
    rm -rf /var/lib/apt/lists/*

# Full bare-metal kernels & drivers (NVMe, USB, wired/USB-C NICs, framebuffer)
# installed alongside the lean cloud kernels used for QEMU CI builds.
RUN set -eux; \
    arch="$(dpkg --print-architecture)"; \
    case "$arch" in \
      arm64) bm_kpkg="linux-image-arm64" ;; \
      amd64) bm_kpkg="linux-image-amd64" ;; \
      *) echo "Unsupported arch: $arch" >&2; exit 1 ;; \
    esac; \
    apt-get update; \
    apt-get install -y --no-install-recommends "$bm_kpkg"; \
    rm -rf /var/lib/apt/lists/*

# Bare-metal Wi-Fi & wired NIC firmware stack (wpa_supplicant, rfkill,
# regulatory DB, Intel Wi-Fi, Broadcom/RPi arm64, and Realtek rtl_nic
# RTL8125/RTL8126/RTL8168 firmware).
RUN set -eux; \
    if [ -f /etc/apt/sources.list.d/debian.sources ]; then \
      sed -i 's/^Components: main$/Components: main non-free-firmware/' /etc/apt/sources.list.d/debian.sources; \
    fi; \
    apt-get update; \
    apt-get install -y --no-install-recommends \
      wpasupplicant \
      rfkill \
      wireless-regdb \
      firmware-iwlwifi \
      firmware-brcm80211 \
      firmware-realtek; \
    rm -rf /var/lib/apt/lists/*

WORKDIR /workspace
