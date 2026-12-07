#!/usr/bin/env bash
set -euo pipefail

# Build a soft-bmc UKI (dev profile) and a tiny generic-Linux kexec test target
# inside the containerized Linux builder for the requested architecture.
#
# Usage: scripts/build-uki.sh [aarch64|x86_64]

ARCH="${1:-aarch64}"
PROFILE="${SOFT_BMC_PROFILE:-dev}"
IPXE_URL="${SOFT_BMC_IPXE_URL:-http://10.0.2.2:18080/auto.ipxe}"
WAIT_ONLY="${SOFT_BMC_WAIT:-0}"
TALOS_VERSION="${TALOS_VERSION:-v1.9.5}"
SOFT_BMC_KERNEL="${SOFT_BMC_KERNEL:-}"

case "${ARCH}" in
  aarch64)
    DOCKER_PLATFORM="linux/arm64"
    RUST_TARGET="aarch64-unknown-linux-musl"
    EFI_STUB="/usr/lib/systemd/boot/efi/linuxaa64.efi.stub"
    CONSOLE_ARG="console=ttyAMA0,115200"
    EXTRA_KARGS=""
    DEFAULT_CUSTOM_KERNEL=".cache/talos/${TALOS_VERSION}/vmlinuz-arm64"
    ;;
  x86_64)
    DOCKER_PLATFORM="linux/amd64"
    RUST_TARGET="x86_64-unknown-linux-musl"
    EFI_STUB="/usr/lib/systemd/boot/efi/linuxx64.efi.stub"
    CONSOLE_ARG="console=ttyS0,115200"
    # Required for kexec into Talos/4-level-paging x86_64 kernels (ADR-0002)
    EXTRA_KARGS="no5lvl"
    DEFAULT_CUSTOM_KERNEL=""
    ;;
  *)
    echo "Unsupported ARCH: ${ARCH} (expected aarch64 or x86_64)" >&2
    exit 1
    ;;
esac

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILDER_IMAGE="soft-bmc-builder:${ARCH}"
OUT_DIR="build/${ARCH}"

mkdir -p "${REPO_ROOT}/${OUT_DIR}"
if [ -z "${SOFT_BMC_KERNEL}" ] && [ -f "${REPO_ROOT}/${DEFAULT_CUSTOM_KERNEL}" ]; then
  SOFT_BMC_KERNEL="${DEFAULT_CUSTOM_KERNEL}"
fi

if ! docker image inspect "${BUILDER_IMAGE}" >/dev/null 2>&1; then
  echo "==> Building ${BUILDER_IMAGE} (${DOCKER_PLATFORM})..."
  docker build --platform "${DOCKER_PLATFORM}" -t "${BUILDER_IMAGE}" "${REPO_ROOT}/tools/builder"
fi

echo "==> Building soft-bmc UKI (${ARCH}, profile=${PROFILE}) inside ${BUILDER_IMAGE}..."
docker run --rm \
  --platform "${DOCKER_PLATFORM}" \
  -v "${REPO_ROOT}:/workspace" \
  -v "soft-bmc-cargo-cache-${ARCH}:/usr/local/cargo/registry" \
  -v "soft-bmc-target-cache-${ARCH}:/tmp/cargo-target" \
  -w /workspace \
  -e "ARCH=${ARCH}" \
  -e "PROFILE=${PROFILE}" \
  -e "RUST_TARGET=${RUST_TARGET}" \
  -e "EFI_STUB=${EFI_STUB}" \
  -e "CONSOLE_ARG=${CONSOLE_ARG}" \
  -e "EXTRA_KARGS=${EXTRA_KARGS}" \
  -e "IPXE_URL=${IPXE_URL}" \
  -e "WAIT_ONLY=${WAIT_ONLY}" \
  -e "OUT_DIR=${OUT_DIR}" \
  -e "SOFT_BMC_KERNEL=${SOFT_BMC_KERNEL}" \
  "${BUILDER_IMAGE}" \
  bash -euxo pipefail -c '
    export CARGO_TARGET_DIR=/tmp/cargo-target
    export CC_aarch64_unknown_linux_musl=musl-gcc
    export CC_x86_64_unknown_linux_musl=musl-gcc

    cargo build --release --target "${RUST_TARGET}" -p soft-bmc-agent -p soft-bmc-crashloader

    AGENT_BIN="${CARGO_TARGET_DIR}/${RUST_TARGET}/release/soft-bmc-agent"
    CRASHLOADER_BIN="${CARGO_TARGET_DIR}/${RUST_TARGET}/release/soft-bmc-crashloader"
    cp -f "${CRASHLOADER_BIN}" "${OUT_DIR}/soft-bmc-crashloader"
    chmod 0755 "${OUT_DIR}/soft-bmc-crashloader"
    DEB_KERNEL="$(ls -1 /boot/vmlinuz-* | sort -V | tail -n 1)"
    DEB_KVER="$(basename "${DEB_KERNEL}" | sed "s/^vmlinuz-//")"
    if [ -n "${SOFT_BMC_KERNEL:-}" ] && [ -f "${SOFT_BMC_KERNEL}" ]; then
      KERNEL="${SOFT_BMC_KERNEL}"
      KVER=""
      echo "Using custom UKI kernel: ${KERNEL} (generic target kernel: ${DEB_KERNEL})"
    else
      KERNEL="${DEB_KERNEL}"
      KVER="${DEB_KVER}"
      echo "Using Debian kernel: ${KERNEL} (kver=${KVER})"
    fi

    # 1) Build soft-bmc initramfs
    WORK="$(mktemp -d)"
    trap "rm -rf \"${WORK}\"" EXIT
    ROOTFS="${WORK}/rootfs"
    mkdir -p "${ROOTFS}"/{bin,sbin,usr/bin,usr/sbin,etc,proc,sys,dev,run,tmp}

    cp -f "${AGENT_BIN}" "${ROOTFS}/init"
    chmod 0755 "${ROOTFS}/init"
    cp -f "${CRASHLOADER_BIN}" "${ROOTFS}/sbin/soft-bmc-crashloader"
    chmod 0755 "${ROOTFS}/sbin/soft-bmc-crashloader"

    cp -f /bin/busybox "${ROOTFS}/bin/busybox"
    chmod 0755 "${ROOTFS}/bin/busybox"
    for applet in sh ip udhcpc modprobe insmod lsmod uname cat dmesg sleep mkdir mount umount poweroff reboot; do
      ln -sf busybox "${ROOTFS}/bin/${applet}"
    done

    cat > "${ROOTFS}/etc/udhcpc.script" <<'"'"'DHCP'"'"'
#!/bin/busybox sh
case "$1" in
  bound|renew)
    /bin/busybox ip addr flush dev "$interface"
    /bin/busybox ip addr add "$ip/${mask:-24}" dev "$interface"
    if [ -n "${router:-}" ]; then
      for r in $router; do
        /bin/busybox ip route replace default via "$r" dev "$interface"
        break
      done
    fi
    if [ -n "${dns:-}" ]; then
      : > /etc/resolv.conf
      for d in $dns; do
        echo "nameserver $d" >> /etc/resolv.conf
      done
    fi
    ;;
esac
DHCP
    chmod 0755 "${ROOTFS}/etc/udhcpc.script"

    cat > "${ROOTFS}/etc/passwd" <<'"'"'PASSWD'"'"'
root::0:0:root:/root:/bin/sh
PASSWD
    cat > "${ROOTFS}/etc/group" <<'"'"'GROUP'"'"'
root:x:0:
GROUP
    mkdir -p "${ROOTFS}/root"

    copy_libs() {
      local bin="$1"
      for lib in $(ldd "${bin}" | awk "/=> \// {print \$3} /^[[:space:]]*\/lib/ {print \$1}"); do
        mkdir -p "${ROOTFS}$(dirname "${lib}")"
        cp -fL "${lib}" "${ROOTFS}${lib}"
      done
    }

    if [ "${PROFILE}" = "dev" ]; then
      cp -f /usr/sbin/dropbear "${ROOTFS}/usr/sbin/dropbear"
      copy_libs /usr/sbin/dropbear
    fi

    # Copy kmod (modprobe) + shared libs + virtio/networking kernel modules
    cp -f /usr/bin/kmod "${ROOTFS}/usr/bin/kmod"
    ln -sf /usr/bin/kmod "${ROOTFS}/sbin/modprobe"
    copy_libs /usr/bin/kmod

    if [ -n "${KVER}" ] && [ -d "/lib/modules/${KVER}" ]; then
      mkdir -p "${ROOTFS}/lib/modules/${KVER}"
      MOD_SRC="/lib/modules/${KVER}"
      MOD_DST="${ROOTFS}/lib/modules/${KVER}"
      for f in modules.order modules.builtin modules.builtin.modinfo; do
        [ -f "${MOD_SRC}/${f}" ] && cp -f "${MOD_SRC}/${f}" "${MOD_DST}/${f}"
      done

      for mod in virtio virtio_ring virtio_pci virtio_pci_modern_dev virtio_pci_legacy_dev virtio_mmio virtio_net virtio_blk virtio_rng failover net_failover efivarfs vfat fat nls_cp437 nls_ascii nls_iso8859_1 nls_utf8; do
        for dep in $(modprobe -S "${KVER}" --show-depends "${mod}" 2>/dev/null | awk "/^insmod / {print \$2}"); do
          rel="${dep#*/lib/modules/${KVER}/}"
          mkdir -p "${MOD_DST}/$(dirname "${rel}")"
          cp -f "${dep}" "${MOD_DST}/${rel}"
        done
      done
      depmod -b "${ROOTFS}" "${KVER}"
    fi

    cat > "${ROOTFS}/sbin/init-modules.sh" <<'"'"'MODSH'"'"'
#!/bin/busybox sh
for m in virtio_pci virtio_mmio virtio_net virtio_blk virtio_rng efivarfs vfat nls_cp437 nls_ascii; do
  /sbin/modprobe "$m" 2>/dev/null || true
done
MODSH
    chmod 0755 "${ROOTFS}/sbin/init-modules.sh"

    (cd "${ROOTFS}" && find . | cpio -o -H newc --quiet | zstd -19 -T0 > "${WORK}/initramfs.cpio.zst")

    CMDLINE="${CONSOLE_ARG} ${EXTRA_KARGS} quiet loglevel=4 softbmc.profile=${PROFILE} softbmc.ipxe_url=${IPXE_URL} softbmc.wait=${WAIT_ONLY}"

    ukify build \
      --linux="${KERNEL}" \
      --initrd="${WORK}/initramfs.cpio.zst" \
      --cmdline="${CMDLINE}" \
      --stub="${EFI_STUB}" \
      --os-release="ID=soft-bmc
NAME=soft-bmc
PRETTY_NAME=soft-bmc (${PROFILE} ${ARCH})" \
      --output="${OUT_DIR}/soft-bmc-${PROFILE}.efi"

    if [ "${ARCH}" = "aarch64" ]; then
      cp -f /usr/lib/systemd/boot/efi/systemd-bootaa64.efi "${OUT_DIR}/systemd-boot.efi"
    else
      cp -f /usr/lib/systemd/boot/efi/systemd-bootx64.efi "${OUT_DIR}/systemd-boot.efi"
    fi

    # 2) Build tiny generic-Linux kexec test target (kernel + minimal BusyBox initrd)
    if [ "${ARCH}" = "aarch64" ]; then
      # Debian Trixie cloud-arm64 (VA_BITS=52) panics in create_kpti_ng_temp_pgd under arm64 kexec;
      # use the 48-bit VA kernel paired with a distinct BusyBox generic Linux initrd.
      cp -f "${KERNEL}" "${OUT_DIR}/generic-vmlinuz"
    else
      cp -f "${DEB_KERNEL}" "${OUT_DIR}/generic-vmlinuz"
    fi
    GENFS="${WORK}/generic-rootfs"
    mkdir -p "${GENFS}"/{bin,sbin,usr/bin,proc,sys,dev,run,etc}
    cp -f /bin/busybox "${GENFS}/bin/busybox"
    chmod 0755 "${GENFS}/bin/busybox"
    cp -f "${CRASHLOADER_BIN}" "${GENFS}/sbin/soft-bmc-crashloader"
    chmod 0755 "${GENFS}/sbin/soft-bmc-crashloader"

    # Include kmod + block/vfat modules for modular generic kernels (e.g. Debian amd64)
    if [ "${ARCH}" = "x86_64" ] && [ -d "/lib/modules/${DEB_KVER}" ]; then
      cp -f /usr/bin/kmod "${GENFS}/usr/bin/kmod"
      ln -sf /usr/bin/kmod "${GENFS}/sbin/modprobe"
      for lib in $(ldd /usr/bin/kmod | awk "/=> \// {print \$3} /^[[:space:]]*\/lib/ {print \$1}"); do
        mkdir -p "${GENFS}$(dirname "${lib}")"
        cp -fL "${lib}" "${GENFS}${lib}"
      done
      mkdir -p "${GENFS}/lib/modules/${DEB_KVER}"
      for f in modules.order modules.builtin modules.builtin.modinfo; do
        [ -f "/lib/modules/${DEB_KVER}/${f}" ] && cp -f "/lib/modules/${DEB_KVER}/${f}" "${GENFS}/lib/modules/${DEB_KVER}/${f}"
      done
      for mod in virtio virtio_ring virtio_pci virtio_pci_modern_dev virtio_pci_legacy_dev virtio_mmio virtio_blk vfat fat nls_cp437 nls_ascii nls_iso8859_1 nls_utf8; do
        for dep in $(modprobe -S "${DEB_KVER}" --show-depends "${mod}" 2>/dev/null | awk "/^insmod / {print \$2}"); do
          rel="${dep#*/lib/modules/${DEB_KVER}/}"
          mkdir -p "${GENFS}/lib/modules/${DEB_KVER}/$(dirname "${rel}")"
          cp -f "${dep}" "${GENFS}/lib/modules/${DEB_KVER}/${rel}"
        done
      done
      depmod -b "${GENFS}" "${DEB_KVER}"
    fi

    cat > "${GENFS}/init" <<'"'"'GENINIT'"'"'
#!/bin/busybox sh
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sysfs /sys
/bin/busybox mount -t devtmpfs devtmpfs /dev
/bin/busybox mount -t tmpfs tmpfs /run
echo "========================================"
echo "[GENERIC-LINUX] KEXEC_BOOT_SUCCESS"
echo "[GENERIC-LINUX] UNAME=$(/bin/busybox uname -a)"
echo "[GENERIC-LINUX] CMDLINE=$(/bin/busybox cat /proc/cmdline)"
echo "========================================"
if /bin/busybox grep -q "softbmc.crash_test=1" /proc/cmdline; then
  if [ -x /sbin/modprobe ]; then
    for m in virtio_pci virtio_mmio virtio_blk vfat nls_cp437 nls_ascii; do
      /sbin/modprobe "$m" 2>/dev/null || true
    done
  fi
  /bin/busybox sleep 1
  echo "[GENERIC-LINUX] Running /sbin/soft-bmc-crashloader..."
  if /sbin/soft-bmc-crashloader; then
    echo "[GENERIC-LINUX] TRIGGERING_KERNEL_PANIC (sysrq c)"
    echo 1 > /proc/sys/kernel/sysrq
    /bin/busybox sync
    echo c > /proc/sysrq-trigger
  else
    echo "[SOFT-BMC-CRASHLOADER] ERROR failed inside generic init"
  fi
  /bin/busybox sleep 5
  /bin/busybox poweroff -f
fi
/bin/busybox sleep 2
/bin/busybox poweroff -f
GENINIT
    chmod 0755 "${GENFS}/init"
    (cd "${GENFS}" && find . | cpio -o -H newc --quiet | gzip -9 > "/workspace/${OUT_DIR}/generic-initrd.img")

    ls -lh "${OUT_DIR}/"
  '
