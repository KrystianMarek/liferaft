#!/usr/bin/env bash
set -euo pipefail

# Build a liferaft UKI (dev profile) and a tiny generic-Linux kexec test target
# inside the containerized Linux builder for the requested architecture.
#
# Usage: scripts/build-uki.sh [aarch64|x86_64]

ARCH="${1:-aarch64}"
PROFILE="${LIFERAFT_PROFILE:-dev}"
BOARD="${LIFERAFT_BOARD:-generic}"
if [ "${BOARD}" = "rpi5" ]; then
  TARGET="${LIFERAFT_TARGET:-baremetal}"
else
  TARGET="${LIFERAFT_TARGET:-qemu}"
fi
if [ "${TARGET}" = "baremetal" ]; then
  IPXE_URL="${LIFERAFT_IPXE_URL-}"
  WAIT_ONLY="${LIFERAFT_WAIT:-1}"
else
  IPXE_URL="${LIFERAFT_IPXE_URL-http://10.0.2.2:18080/auto.ipxe}"
  WAIT_ONLY="${LIFERAFT_WAIT:-0}"
fi
TALOS_VERSION="${TALOS_VERSION:-v1.9.5}"
LIFERAFT_KERNEL="${LIFERAFT_KERNEL:-}"
LIFERAFT_PKI_DIR="${LIFERAFT_PKI_DIR:-}"
LIFERAFT_ALLOW_INSECURE_DEV_API="${LIFERAFT_ALLOW_INSECURE_DEV_API:-0}"

case "${PROFILE}" in
  dev|prod) ;;
  *)
    echo "Unsupported LIFERAFT_PROFILE: ${PROFILE} (expected dev or prod)" >&2
    exit 1
    ;;
esac

if [ "${PROFILE}" = "prod" ] && { [ "${LIFERAFT_ALLOW_INSECURE_DEV_API}" = "1" ] || [ "${LIFERAFT_ALLOW_INSECURE_DEV_API}" = "true" ]; }; then
  echo "ERROR: LIFERAFT_ALLOW_INSECURE_DEV_API cannot be enabled for prod profile" >&2
  exit 1
fi

case "${TARGET}" in
  qemu|baremetal) ;;
  *)
    echo "Unsupported LIFERAFT_TARGET: ${TARGET} (expected qemu or baremetal)" >&2
    exit 1
    ;;
esac

case "${BOARD}" in
  generic|rpi5) ;;
  *)
    echo "Unsupported LIFERAFT_BOARD: ${BOARD} (expected generic or rpi5)" >&2
    exit 1
    ;;
esac

if [ "${BOARD}" = "rpi5" ] && [ "${ARCH}" != "aarch64" ]; then
  echo "ERROR: LIFERAFT_BOARD=rpi5 requires ARCH=aarch64" >&2
  exit 1
fi

case "${ARCH}" in
  aarch64)
    DOCKER_PLATFORM="linux/arm64"
    RUST_TARGET="aarch64-unknown-linux-musl"
    EFI_STUB="/usr/lib/systemd/boot/efi/linuxaa64.efi.stub"
    if [ "${BOARD}" = "rpi5" ]; then
      CONSOLE_ARG="console=tty0 console=ttyAMA0,115200"
      # Stock RPi 5 EEPROM BL31 permanently powers down secondary CPUs on PSCI CPU_OFF
      # (fixed upstream in raspberrypi/arm-trusted-firmware#2). Booting the liferaft BMC
      # UKI with nr_cpus=1 leaves CPUs 1-3 parked in the cold-boot hold pen so the target
      # OS booted via kexec wakes all 4 cores cleanly on any stock EEPROM.
      EXTRA_KARGS="nr_cpus=1"
      DEFAULT_CUSTOM_KERNEL=".cache/rpi5/vmlinuz.efi"
    elif [ "${TARGET}" = "baremetal" ]; then
      CONSOLE_ARG="console=tty0 console=ttyAMA0,115200"
      EXTRA_KARGS="modprobe.blacklist=nouveau,nvidia,amdgpu"
      DEFAULT_CUSTOM_KERNEL=".cache/arm64-generic/vmlinuz.efi"
    else
      CONSOLE_ARG="console=ttyAMA0,115200"
      EXTRA_KARGS=""
      DEFAULT_CUSTOM_KERNEL=".cache/talos/${TALOS_VERSION}/vmlinuz-arm64"
    fi
    ;;
  x86_64)
    DOCKER_PLATFORM="linux/amd64"
    RUST_TARGET="x86_64-unknown-linux-musl"
    EFI_STUB="/usr/lib/systemd/boot/efi/linuxx64.efi.stub"
    if [ "${TARGET}" = "baremetal" ]; then
      # Put tty0 last so /dev/console binds to the guaranteed framebuffer/iKVM
      # even on hosts whose BIOS exposes a phantom uart:unknown ttyS0 (EIO),
      # while still mirroring kernel logs to ttyS0 when a real UART exists.
      CONSOLE_ARG="console=ttyS0,115200 console=tty0"
      # Keep 4-level paging (ADR-0002) and avoid binding discrete GPUs for VFIO safety
      EXTRA_KARGS="no5lvl modprobe.blacklist=nouveau,nvidia,amdgpu"
    else
      CONSOLE_ARG="console=ttyS0,115200"
      # Required for kexec into Talos/4-level-paging x86_64 kernels (ADR-0002)
      EXTRA_KARGS="no5lvl"
    fi
    DEFAULT_CUSTOM_KERNEL=""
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
RPI5_MOD_ARGS=()
RPI5_KVER=""
ARM64_BM_MOD_ARGS=()
ARM64_BM_KVER=""
if [ "${BOARD}" = "rpi5" ]; then
  if [ ! -f "${REPO_ROOT}/.cache/rpi5/vmlinuz.efi" ] || [ ! -f "${REPO_ROOT}/.cache/rpi5/kver" ]; then
    echo "ERROR: Missing RPi 5 artifacts in .cache/rpi5/. Run ./scripts/build-rpi5-artifacts.sh first." >&2
    exit 1
  fi
  RPI5_KVER="$(cat "${REPO_ROOT}/.cache/rpi5/kver")"
  if [ -d "${REPO_ROOT}/.cache/rpi5/modules" ]; then
    RPI5_MOD_ARGS=(-v "${REPO_ROOT}/.cache/rpi5/modules:/tmp/rpi5-modroot:ro")
  fi
elif [ "${ARCH}" = "aarch64" ] && [ "${BOARD}" = "generic" ] && [ "${TARGET}" = "baremetal" ] && [ -z "${LIFERAFT_KERNEL}" ]; then
  if [ ! -f "${REPO_ROOT}/.cache/arm64-generic/vmlinuz.efi" ] || [ ! -f "${REPO_ROOT}/.cache/arm64-generic/kver" ]; then
    echo "==> Generic arm64 bare-metal kernel not cached; building via scripts/build-arm64-kernel.sh..."
    "${REPO_ROOT}/scripts/build-arm64-kernel.sh"
  fi
  ARM64_BM_KVER="$(cat "${REPO_ROOT}/.cache/arm64-generic/kver")"
  if [ -d "${REPO_ROOT}/.cache/arm64-generic/modules" ]; then
    ARM64_BM_MOD_ARGS=(-v "${REPO_ROOT}/.cache/arm64-generic/modules:/tmp/arm64-generic-modroot:ro")
  fi
fi

if [ -z "${LIFERAFT_KERNEL}" ] && [ -n "${DEFAULT_CUSTOM_KERNEL}" ] && [ -f "${REPO_ROOT}/${DEFAULT_CUSTOM_KERNEL}" ]; then
  LIFERAFT_KERNEL="${DEFAULT_CUSTOM_KERNEL}"
fi

if command -v sha256sum >/dev/null 2>&1; then
  DOCKERFILE_SHA="$(sha256sum "${REPO_ROOT}/tools/builder/Dockerfile" | awk '{print $1}')"
else
  DOCKERFILE_SHA="$(shasum -a 256 "${REPO_ROOT}/tools/builder/Dockerfile" | awk '{print $1}')"
fi
CURRENT_LABEL="$(docker image inspect --format '{{index .Config.Labels "liferaft.dockerfile-sha256"}}' "${BUILDER_IMAGE}" 2>/dev/null || true)"

if [ "${CURRENT_LABEL}" != "${DOCKERFILE_SHA}" ]; then
  echo "==> Building ${BUILDER_IMAGE} (${DOCKER_PLATFORM})..."
  docker build --platform "${DOCKER_PLATFORM}"     --label "liferaft.dockerfile-sha256=${DOCKERFILE_SHA}"     -t "${BUILDER_IMAGE}" "${REPO_ROOT}/tools/builder"
fi

PKI_MOUNT_ARGS=()
PKI_EMBEDDED="0"
if [ -n "${LIFERAFT_PKI_DIR}" ]; then
  for f in ca.crt node.crt node.key; do
    if [ ! -f "${LIFERAFT_PKI_DIR}/${f}" ]; then
      echo "ERROR: LIFERAFT_PKI_DIR=${LIFERAFT_PKI_DIR} is missing ${f}" >&2
      exit 1
    fi
  done
  PKI_ABS="$(cd "${LIFERAFT_PKI_DIR}" && pwd)"
  PKI_MOUNT_ARGS=(-v "${PKI_ABS}:/tmp/liferaft-pki:ro")
  PKI_EMBEDDED="1"
fi

echo "==> Building liferaft UKI (${ARCH}, board=${BOARD}, target=${TARGET}, profile=${PROFILE}, embedded_pki=${PKI_EMBEDDED}) inside ${BUILDER_IMAGE}..."
docker run --rm \
  --platform "${DOCKER_PLATFORM}" \
  -v "${REPO_ROOT}:/workspace" \
  -v "liferaft-cargo-cache-${ARCH}:/usr/local/cargo/registry" \
  -v "liferaft-target-cache-${ARCH}:/tmp/cargo-target" \
  ${PKI_MOUNT_ARGS[@]+"${PKI_MOUNT_ARGS[@]}"} \
  ${RPI5_MOD_ARGS[@]+"${RPI5_MOD_ARGS[@]}"} \
  ${ARM64_BM_MOD_ARGS[@]+"${ARM64_BM_MOD_ARGS[@]}"} \
  -w /workspace \
  -e "ARCH=${ARCH}" \
  -e "BOARD=${BOARD}" \
  -e "RPI5_KVER=${RPI5_KVER}" \
  -e "ARM64_BM_KVER=${ARM64_BM_KVER}" \
  -e "PROFILE=${PROFILE}" \
  -e "TARGET=${TARGET}" \
  -e "RUST_TARGET=${RUST_TARGET}" \
  -e "EFI_STUB=${EFI_STUB}" \
  -e "CONSOLE_ARG=${CONSOLE_ARG}" \
  -e "EXTRA_KARGS=${EXTRA_KARGS}" \
  -e "IPXE_URL=${IPXE_URL}" \
  -e "WAIT_ONLY=${WAIT_ONLY}" \
  -e "OUT_DIR=${OUT_DIR}" \
  -e "LIFERAFT_KERNEL=${LIFERAFT_KERNEL}" \
  -e "PKI_EMBEDDED=${PKI_EMBEDDED}" \
  -e "LIFERAFT_ALLOW_INSECURE_DEV_API=${LIFERAFT_ALLOW_INSECURE_DEV_API}" \
  -e "LIFERAFT_MAX_INITRAMFS_MIB=${LIFERAFT_MAX_INITRAMFS_MIB:-}" \
  "${BUILDER_IMAGE}" \
  bash -euxo pipefail -c '
    export CARGO_TARGET_DIR=/tmp/cargo-target
    export CC_aarch64_unknown_linux_musl=musl-gcc
    export CC_x86_64_unknown_linux_musl=musl-gcc

    cargo build --release --target "${RUST_TARGET}" -p liferaft-agent -p liferaft-crashloader

    AGENT_BIN="${CARGO_TARGET_DIR}/${RUST_TARGET}/release/liferaft-agent"
    CRASHLOADER_BIN="${CARGO_TARGET_DIR}/${RUST_TARGET}/release/liferaft-crashloader"
    cp -f "${CRASHLOADER_BIN}" "${OUT_DIR}/liferaft-crashloader"
    chmod 0755 "${OUT_DIR}/liferaft-crashloader"

    CLOUD_KERNEL="$(find /boot -maxdepth 1 -name "vmlinuz-*-cloud-*" | sort -V | tail -n 1 || true)"
    FULL_KERNEL="$(find /boot -maxdepth 1 -name "vmlinuz-*" ! -name "*-cloud-*" | sort -V | tail -n 1 || true)"
    DEB_KERNEL="${CLOUD_KERNEL:-${FULL_KERNEL}}"
    DEB_KVER="$(basename "${DEB_KERNEL}" | sed "s/^vmlinuz-//")"

    MOD_ROOT="/"
    if [ "${BOARD}" = "rpi5" ] && [ -n "${LIFERAFT_KERNEL:-}" ] && [ -f "${LIFERAFT_KERNEL}" ]; then
      KERNEL="${LIFERAFT_KERNEL}"
      KVER="${RPI5_KVER}"
      MOD_ROOT="/tmp/rpi5-modroot"
      echo "Using custom RPi 5 UKI kernel: ${KERNEL} (kver=${KVER})"
    elif [ "${ARCH}" = "aarch64" ] && [ "${BOARD}" = "generic" ] && [ "${TARGET}" = "baremetal" ] && [ -n "${ARM64_BM_KVER:-}" ] && [ -f "${LIFERAFT_KERNEL}" ]; then
      KERNEL="${LIFERAFT_KERNEL}"
      KVER="${ARM64_BM_KVER}"
      MOD_ROOT="/tmp/arm64-generic-modroot"
      echo "Using generic arm64 bare-metal UKI kernel: ${KERNEL} (kver=${KVER})"
    elif [ -n "${LIFERAFT_KERNEL:-}" ] && [ -f "${LIFERAFT_KERNEL}" ]; then
      KERNEL="${LIFERAFT_KERNEL}"
      KVER=""
      echo "Using custom UKI kernel: ${KERNEL} (generic target kernel: ${DEB_KERNEL})"
    elif [ "${TARGET}" = "baremetal" ] && [ -n "${FULL_KERNEL}" ]; then
      KERNEL="${FULL_KERNEL}"
      KVER="$(basename "${FULL_KERNEL}" | sed "s/^vmlinuz-//")"
      echo "Using Debian bare-metal kernel: ${KERNEL} (kver=${KVER})"
    else
      KERNEL="${DEB_KERNEL}"
      KVER="${DEB_KVER}"
      echo "Using Debian cloud kernel: ${KERNEL} (kver=${KVER})"
    fi

    # 1) Build liferaft initramfs
    WORK="$(mktemp -d)"
    trap "rm -rf \"${WORK}\"" EXIT
    ROOTFS="${WORK}/rootfs"
    mkdir -p "${ROOTFS}"/{bin,sbin,usr/bin,usr/sbin,etc,proc,sys,dev,run,tmp}

    cp -f "${AGENT_BIN}" "${ROOTFS}/init"
    chmod 0755 "${ROOTFS}/init"
    cp -f "${CRASHLOADER_BIN}" "${ROOTFS}/sbin/liferaft-crashloader"
    chmod 0755 "${ROOTFS}/sbin/liferaft-crashloader"

    cp -f /bin/busybox "${ROOTFS}/bin/busybox"
    chmod 0755 "${ROOTFS}/bin/busybox"
    for applet in sh ip udhcpc modprobe insmod lsmod uname cat dmesg sleep mkdir mount umount poweroff reboot grep ls sync blkid sha256sum dd df find tr cut head; do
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
    ln -sf /proc/mounts "${ROOTFS}/etc/mtab"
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

    if [ "${PKI_EMBEDDED}" = "1" ]; then
      mkdir -p "${ROOTFS}/etc/liferaft/pki"
      cp -f /tmp/liferaft-pki/ca.crt "${ROOTFS}/etc/liferaft/pki/ca.crt"
      cp -f /tmp/liferaft-pki/node.crt "${ROOTFS}/etc/liferaft/pki/node.crt"
      cp -f /tmp/liferaft-pki/node.key "${ROOTFS}/etc/liferaft/pki/node.key"
      chmod 0644 "${ROOTFS}/etc/liferaft/pki/ca.crt" "${ROOTFS}/etc/liferaft/pki/node.crt"
      chmod 0600 "${ROOTFS}/etc/liferaft/pki/node.key"
    fi

    if [ "${TARGET}" = "baremetal" ]; then
      for wbin in /usr/sbin/wpa_supplicant /usr/sbin/rfkill; do
        if [ -x "${wbin}" ]; then
          cp -fL "${wbin}" "${ROOTFS}${wbin}"
          chmod 0755 "${ROOTFS}${wbin}"
          copy_libs "${wbin}"
        fi
      done
    fi

    # Minimal LVM2 configuration for non-udev initramfs operation
    mkdir -p "${ROOTFS}/etc/lvm" "${ROOTFS}/run/lvm" "${ROOTFS}/run/lock/lvm" "${ROOTFS}/mnt"
    cat > "${ROOTFS}/etc/lvm/lvm.conf" <<'"'"'LVMCONF'"'"'
global {
    locking_type = 1
    use_lvmetad = 0
    use_lvmpolld = 0
    system_id_source = "none"
    obtain_device_list_from_udev = 0
}
activation {
    udev_sync = 0
    udev_rules = 0
    verify_udev_operations = 0
    checks = 0
}
devices {
    obtain_device_list_from_udev = 0
    scan_lvs = 0
    use_devicesfile = 0
}
LVMCONF

    # Copy storage management binaries (GPT, LVM2, ext4, xfs, FAT32 ESP) + shared libs.
    # On non-aarch64 hosts, also bundle kexec-tools for external --dtb fallback; aarch64
    # uses native Rust SYS_kexec_load in liferaft-core exclusively.
    tools_to_copy="lvm sgdisk mke2fs e2fsck resize2fs dumpe2fs mkfs.xfs xfs_growfs mkfs.vfat makedumpfile"
    if [ "${ARCH}" != "aarch64" ]; then
      tools_to_copy="${tools_to_copy} kexec"
    fi
    for tool in ${tools_to_copy}; do
      src="$(command -v "${tool}")"
      cp -fL "${src}" "${ROOTFS}/sbin/${tool}"
      chmod 0755 "${ROOTFS}/sbin/${tool}"
      copy_libs "${src}"
    done

    # Copy kmod (modprobe) + shared libs + virtio/networking/storage kernel modules
    cp -f /usr/bin/kmod "${ROOTFS}/usr/bin/kmod"
    ln -sf /usr/bin/kmod "${ROOTFS}/sbin/modprobe"
    copy_libs /usr/bin/kmod

    MOD_SRC="${MOD_ROOT%/}/lib/modules/${KVER}"
    if [ -n "${KVER}" ] && [ -d "${MOD_SRC}" ]; then
      mkdir -p "${ROOTFS}/lib/modules/${KVER}"
      MOD_DST="${ROOTFS}/lib/modules/${KVER}"
      for f in modules.order modules.builtin modules.builtin.modinfo; do
        [ -f "${MOD_SRC}/${f}" ] && cp -f "${MOD_SRC}/${f}" "${MOD_DST}/${f}"
      done

      BASE_MODS="virtio virtio_ring virtio_pci virtio_pci_modern_dev virtio_pci_legacy_dev virtio_mmio virtio_net virtio_blk virtio_scsi virtio_rng failover net_failover efivarfs vfat fat nls_cp437 nls_ascii nls_iso8859_1 nls_utf8 dm_mod dm_snapshot ext4 xfs crc32c_generic libcrc32c"
      if [ "${BOARD}" = "rpi5" ]; then
        # RPi 5 is wired RP1 Gigabit Ethernet + NVMe/microSD/USB only (no Wi-Fi drivers or firmware).
        RPI5_MODS="macb pcie_brcmstb sdhci_brcmstb mmc_block nvme nvme_core sd_mod usb_storage uas xhci_pci xhci_hcd usbhid hid_generic r8152 cdc_ether cdc_ncm ax88179_178a asix simpledrm efifb fbcon nvmem_rmem"
        ALL_MODS="${BASE_MODS} ${RPI5_MODS}"
      elif [ "${TARGET}" = "baremetal" ]; then
        # Wi-Fi crypto transforms (ccm/cmac/gcm/ghash/seqiv/michael_mic) are requested dynamically
        # by mac80211 at key installation time, so modprobe --show-depends mac80211 does not pull them.
        WIFI_CRYPTO_MODS="ccm cmac gcm ghash_generic ghash_clmulni_intel seqiv echainiv michael_mic aesni_intel sha256_ssse3 aes_ce_blk aes_ce_cipher ghash_ce sha2_ce af_alg algif_hash algif_skcipher algif_aead"
        BM_MODS="nvme nvme_core ahci libahci sd_mod sr_mod usb_storage uas xhci_pci xhci_plat_hcd xhci_hcd ehci_pci ehci_hcd ohci_pci uhci_hcd usbhid hid_generic hid_multitouch e1000e e1000 igb igc ixgbe i40e mlx5_core realtek r8169 r8152 cdc_ether cdc_ncm ax88179_178a asix aqc111 smsc95xx alx tg3 bnx2 simpledrm efifb fbcon atkbd i8042 psmouse crc32c_intel ${WIFI_CRYPTO_MODS} rfkill cfg80211 mac80211 iwlwifi iwlmvm iwldvm ath9k ath10k_pci ath11k_pci rtw88_pci rtw88_8822ce mt7921e mt7925e"
        ALL_MODS="${BASE_MODS} ${BM_MODS}"
      else
        ALL_MODS="${BASE_MODS}"
      fi

      for mod in ${ALL_MODS}; do
        for dep in $(modprobe -d "${MOD_ROOT}" -S "${KVER}" --show-depends "${mod}" 2>/dev/null | awk "/^insmod / {print \$2}"); do
          rel="${dep#*/lib/modules/${KVER}/}"
          mkdir -p "${MOD_DST}/$(dirname "${rel}")"
          cp -f "${dep}" "${MOD_DST}/${rel}"
        done
      done
      depmod -b "${ROOTFS}" "${KVER}"
    fi

    if [ "${TARGET}" = "baremetal" ] && [ "${BOARD}" != "rpi5" ]; then
      mkdir -p "${ROOTFS}/lib/firmware"
      for reg in /lib/firmware/regulatory.db /lib/firmware/regulatory.db.p7s; do
        [ -e "${reg}" ] && cp -fL "${reg}" "${ROOTFS}/lib/firmware/$(basename "${reg}")"
      done

      # Bundle latest API revision per modern Intel Wi-Fi family (AX200/AX201/AX210/AX211/BE200/9260/8265/7265D)
      for fam in cc-a0 Qu- QuZ- ty-a0 so-a0 ma-b0 bz-b0 9000 9260 8265 7265D; do
        for pnvm in /lib/firmware/iwlwifi-"${fam}"*.pnvm; do
          [ -e "${pnvm}" ] && cp -fL "${pnvm}" "${ROOTFS}/lib/firmware/"
        done
        prefixes="$(find /lib/firmware -maxdepth 1 -name "iwlwifi-${fam}*.ucode" -printf "%f\n" 2>/dev/null | sed -E "s/-[0-9]+\.ucode$//" | sort -u || true)"
        for prefix in ${prefixes}; do
          latest="$(find /lib/firmware -maxdepth 1 -name "${prefix}-*.ucode" 2>/dev/null | sort -V | tail -n 1 || true)"
          [ -n "${latest}" ] && cp -fL "${latest}" "${ROOTFS}/lib/firmware/"
        done
      done

      # Bundle Realtek wired NIC firmware (RTL8125/RTL8126/RTL8168 for r8169)
      if [ -d /lib/firmware/rtl_nic ]; then
        mkdir -p "${ROOTFS}/lib/firmware/rtl_nic"
        for rfw in /lib/firmware/rtl_nic/*.fw*; do
          [ -e "${rfw}" ] && cp -fL "${rfw}" "${ROOTFS}/lib/firmware/rtl_nic/"
        done
      fi

      if [ "${ARCH}" = "aarch64" ] && [ -d /lib/firmware/brcm ]; then
        mkdir -p "${ROOTFS}/lib/firmware/brcm"
        for bfw in /lib/firmware/brcm/brcmfmac43455-* /lib/firmware/brcm/brcmfmac43456-*; do
          [ -e "${bfw}" ] && cp -fL "${bfw}" "${ROOTFS}/lib/firmware/brcm/"
        done
      fi
    fi

    if [ "${BOARD}" = "rpi5" ]; then
      cat > "${ROOTFS}/sbin/init-modules.sh" <<'"'"'MODSH'"'"'
#!/bin/busybox sh
for m in pcie_brcmstb nvme mmc_block sdhci_brcmstb macb xhci_pci usb_storage uas sd_mod efivarfs vfat nls_cp437 nls_ascii nls_utf8 dm_mod crc32c_generic ext4 xfs simpledrm efifb fbcon usbhid hid_generic nvmem_rmem r8152 cdc_ether cdc_ncm ax88179_178a asix; do
  /sbin/modprobe -b "$m" 2>/dev/null || true
done
for bus in pci platform; do
  for alias in $(/bin/busybox cat /sys/bus/"$bus"/devices/*/modalias 2>/dev/null); do
    /sbin/modprobe -b "$alias" 2>/dev/null || true
  done
done
MODSH
    elif [ "${TARGET}" = "baremetal" ]; then
      cat > "${ROOTFS}/sbin/init-modules.sh" <<'"'"'MODSH'"'"'
#!/bin/busybox sh
for m in xhci_pci xhci_plat_hcd ehci_pci usb_storage uas sd_mod nvme ahci virtio_pci virtio_mmio virtio_blk virtio_scsi virtio_rng efivarfs vfat nls_cp437 nls_ascii nls_utf8 dm_mod crc32c_generic ext4 xfs simpledrm efifb fbcon i8042 atkbd usbhid hid_generic e1000e e1000 igb igc ixgbe i40e mlx5_core realtek r8169 r8152 cdc_ether cdc_ncm ax88179_178a asix tg3 virtio_net ccm cmac gcm ghash_generic seqiv michael_mic aesni_intel aes_ce_blk ghash_ce sha2_ce rfkill cfg80211 mac80211 iwlwifi iwlmvm mt7921e mt7925e; do
  /sbin/modprobe -b "$m" 2>/dev/null || true
done
for bus in pci; do
  for alias in $(/bin/busybox cat /sys/bus/"$bus"/devices/*/modalias 2>/dev/null); do
    /sbin/modprobe -b "$alias" 2>/dev/null || true
  done
done
/bin/busybox sleep 1
for alias in $(/bin/busybox cat /sys/bus/usb/devices/*/modalias 2>/dev/null); do
  /sbin/modprobe -b "$alias" 2>/dev/null || true
done
MODSH
    else
      cat > "${ROOTFS}/sbin/init-modules.sh" <<'"'"'MODSH'"'"'
#!/bin/busybox sh
for m in virtio_pci virtio_mmio virtio_net virtio_blk virtio_rng efivarfs vfat nls_cp437 nls_ascii dm_mod crc32c_generic ext4 xfs; do
  /sbin/modprobe "$m" 2>/dev/null || true
done
MODSH
    fi
    chmod 0755 "${ROOTFS}/sbin/init-modules.sh"

    # Enforce unpacked-initramfs RAM budget for crashkernel=512M (Linux tmpfs caps at 50% RAM ~256 MiB,
    # so keeping unpacked rootfs <= 160 MiB bare-metal / <= 128 MiB qemu leaves headroom for makedumpfile).
    ROOTFS_MIB="$(du -sm "${ROOTFS}" | awk "{print \$1}")"
    if [ "${TARGET}" = "baremetal" ] && [ "${BOARD}" != "rpi5" ]; then
      MAX_ROOTFS_MIB="${LIFERAFT_MAX_INITRAMFS_MIB:-160}"
    else
      MAX_ROOTFS_MIB="${LIFERAFT_MAX_INITRAMFS_MIB:-128}"
    fi
    echo "==> Unpacked initramfs size: ${ROOTFS_MIB} MiB (budget <= ${MAX_ROOTFS_MIB} MiB for 512M crashkernel)"
    if [ "${ROOTFS_MIB}" -gt "${MAX_ROOTFS_MIB}" ]; then
      echo "ERROR: unpacked initramfs (${ROOTFS_MIB} MiB) exceeds ${MAX_ROOTFS_MIB} MiB crashkernel budget!" >&2
      du -sm "${ROOTFS}"/* | sort -rn | head -n 15 >&2 || true
      exit 1
    fi

    (cd "${ROOTFS}" && find . | cpio -o -H newc --quiet | zstd -19 -T0 > "${WORK}/initramfs.cpio.zst")

    if [ "${BOARD}" = "rpi5" ]; then
      CMDLINE="${CONSOLE_ARG} ${EXTRA_KARGS} loglevel=7 liferaft.profile=${PROFILE} liferaft.wait=${WAIT_ONLY}"
    else
      CMDLINE="${CONSOLE_ARG} ${EXTRA_KARGS} quiet loglevel=4 liferaft.profile=${PROFILE} liferaft.wait=${WAIT_ONLY}"
    fi
    if [ -n "${IPXE_URL}" ]; then
      CMDLINE="${CMDLINE} liferaft.ipxe_url=${IPXE_URL}"
    fi
    if [ "${PROFILE}" = "dev" ] && { [ "${LIFERAFT_ALLOW_INSECURE_DEV_API}" = "1" ] || [ "${LIFERAFT_ALLOW_INSECURE_DEV_API}" = "true" ]; }; then
      CMDLINE="${CMDLINE} liferaft.allow_insecure_dev_api=1"
    fi

    if [ "${BOARD}" = "rpi5" ]; then
      UKI_OUT="${OUT_DIR}/liferaft-rpi5-${PROFILE}.efi"
    elif [ "${TARGET}" = "baremetal" ]; then
      UKI_OUT="${OUT_DIR}/liferaft-baremetal-${PROFILE}.efi"
    else
      UKI_OUT="${OUT_DIR}/liferaft-${PROFILE}.efi"
    fi

    ukify build \
      --linux="${KERNEL}" \
      --initrd="${WORK}/initramfs.cpio.zst" \
      --cmdline="${CMDLINE}" \
      --stub="${EFI_STUB}" \
      --os-release="ID=liferaft
NAME=liferaft
PRETTY_NAME=liferaft (${TARGET} ${PROFILE} ${ARCH})" \
      --output="${UKI_OUT}"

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
    cp -f "${CRASHLOADER_BIN}" "${GENFS}/sbin/liferaft-crashloader"
    chmod 0755 "${GENFS}/sbin/liferaft-crashloader"

    # Copy lvm + lvm.conf into generic-Linux target so kexec-onto-LVM-root tests can activate VGs
    mkdir -p "${GENFS}/etc/lvm" "${GENFS}/run/lvm" "${GENFS}/run/lock/lvm" "${GENFS}/mnt/root"
    cp -f "${ROOTFS}/etc/lvm/lvm.conf" "${GENFS}/etc/lvm/lvm.conf"
    LVM_SRC="$(command -v lvm)"
    cp -fL "${LVM_SRC}" "${GENFS}/sbin/lvm"
    chmod 0755 "${GENFS}/sbin/lvm"
    for lib in $(ldd "${LVM_SRC}" | awk "/=> \// {print \$3} /^[[:space:]]*\/lib/ {print \$1}"); do
      mkdir -p "${GENFS}$(dirname "${lib}")"
      cp -fL "${lib}" "${GENFS}${lib}"
    done

    # Include kmod + block/vfat/dm/fs modules for modular generic kernels (e.g. Debian amd64)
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
      for mod in virtio virtio_ring virtio_pci virtio_pci_modern_dev virtio_pci_legacy_dev virtio_mmio virtio_blk vfat fat nls_cp437 nls_ascii nls_iso8859_1 nls_utf8 dm_mod dm_snapshot ext4 xfs crc32c_generic libcrc32c; do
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
/bin/busybox mkdir -p /run/lvm /run/lock/lvm /mnt/root
echo "========================================"
echo "[GENERIC-LINUX] KEXEC_BOOT_SUCCESS"
echo "[GENERIC-LINUX] UNAME=$(/bin/busybox uname -a)"
echo "[GENERIC-LINUX] CMDLINE=$(/bin/busybox cat /proc/cmdline)"
echo "========================================"
LVM_ROOT="$(/bin/busybox tr " " "\n" < /proc/cmdline | /bin/busybox grep "^liferaft.lvm_root=" | /bin/busybox head -n 1 | /bin/busybox cut -d= -f2-)"
if [ -n "${LVM_ROOT}" ]; then
  if [ -x /sbin/modprobe ]; then
    for m in virtio_pci virtio_mmio virtio_blk dm_mod crc32c_generic ext4 xfs; do
      /sbin/modprobe "$m" 2>/dev/null || true
    done
  fi
  /bin/busybox sleep 1
  /sbin/lvm vgscan --mknodes >/dev/null 2>&1 || true
  /sbin/lvm vgchange -ay >/dev/null 2>&1 || true
  /sbin/lvm vgmknodes >/dev/null 2>&1 || true
  echo "[GENERIC-LINUX] LVM_LVS=$(/sbin/lvm lvs --noheadings -o vg_name,lv_name,lv_size --units m 2>&1 | /bin/busybox tr "\n" ";")"
  if /bin/busybox mount "${LVM_ROOT}" /mnt/root; then
    echo "[GENERIC-LINUX] LVM_ROOT_MOUNT_SUCCESS dev=${LVM_ROOT}"
    if [ -f /mnt/root/etc/liferaft-os-release ]; then
      echo "[GENERIC-LINUX] LVM_ROOT_MARKER=$(/bin/busybox cat /mnt/root/etc/liferaft-os-release)"
    fi
    /bin/busybox umount /mnt/root || true
  else
    echo "[GENERIC-LINUX] LVM_ROOT_MOUNT_FAILED dev=${LVM_ROOT}"
  fi
fi
if /bin/busybox grep -q "liferaft.crash_test=1" /proc/cmdline; then
  if [ -x /sbin/modprobe ]; then
    for m in virtio_pci virtio_mmio virtio_blk vfat nls_cp437 nls_ascii; do
      /sbin/modprobe "$m" 2>/dev/null || true
    done
  fi
  /bin/busybox sleep 1
  echo "[GENERIC-LINUX] Running /sbin/liferaft-crashloader..."
  if /sbin/liferaft-crashloader; then
    echo "[GENERIC-LINUX] TRIGGERING_KERNEL_PANIC (sysrq c)"
    echo 1 > /proc/sys/kernel/sysrq
    /bin/busybox sync
    echo c > /proc/sysrq-trigger
  else
    echo "[LIFERAFT-CRASHLOADER] ERROR failed inside generic init"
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
