# Plan: Dedicated Bare-Metal USB Bootstrap Image (`liferaft-usb-bootstrap`)

## Objective

Build a `dd`-able, EFI-only, GRUB-less **USB bootstrap image**
(`build/<arch>/liferaft-usb-<profile>.img`) that boots consumer-grade `x86_64`
and `aarch64` UEFI hardware straight into `liferaft` from a dedicated USB stick
— establishing the standard bootstrap flow for onboarding new bare-metal nodes
without a built-in BMC or BIOS/UEFI iPXE support.

## Scope

### Included

1. **Bare-metal kernel & driver bundle (`tools/builder/Dockerfile`, `scripts/build-uki.sh`):**
   - Keep `TARGET=qemu` (default) lean for existing QEMU CI suites, and add
     `TARGET=baremetal` using Debian Trixie's full bare-metal kernel
     (`linux-image-amd64` on `x86_64`, plus 48-bit VA bare-metal kernel on
     `aarch64`) with real-hardware modules:
     - **Storage:** `nvme`, `nvme_core`, `ahci`, `libahci`, `sd_mod`,
       `usb_storage`, `uas`, `xhci_pci`, `xhci_hcd`, `ehci_pci`, `dm_mod`,
       `dm_snapshot`, `ext4`, `xfs`, `vfat`, `nls_cp437`, `nls_ascii`,
       `nls_utf8`, `efivarfs`.
     - **Wired Ethernet & USB-C Ethernet:** `e1000e`, `igb`, `igc`, `r8169`,
       `r8152`, `cdc_ether`, `cdc_ncm`, `ax88179_178a`, `asix`, plus
       `virtio_net`/`virtio_pci`/`virtio_blk` so the exact same USB image also
       boots in QEMU/OVMF verification.
     - **Display console & keyboard:** `simpledrm`/`efifb`, `fbcon`, `atkbd`,
       `i8042`, `usbhid`, `hid_generic` with `console=tty0 console=ttyS0,115200`
       on `x86_64` (`console=tty0 console=ttyAMA0,115200` on `aarch64`) and
       `modprobe.blacklist=nouveau,nvidia,amdgpu` for VFIO/GPU passthrough
       safety.
2. **USB-aware networking, runtime config & safety in `liferaft-agent`:**
   - **Multi-NIC wired bring-up:** Bring up all wired physical interfaces
     (skipping wireless `/sys/class/net/<iface>/wireless`), prefer carrier-up
     interfaces, retry DHCP (`udhcpc`) across link negotiation/STP delays, and
     support static IP/gateway/DNS overrides without hardcoding QEMU SLIRP
     (`10.0.2.2`).
   - **Editable runtime USB config on the FAT32 ESP:** Identify the booted ESP
     (via `LoaderDevicePartUUID` efivar when present, falling back to GPT ESP
     discovery) and read optional `/liferaft/config.env` (`LIFERAFT_IPXE_URL`,
     `LIFERAFT_WAIT`, `LIFERAFT_STATIC_IP`, `LIFERAFT_GATEWAY`, `LIFERAFT_DNS`)
     and `/liferaft/authorized_keys` (enforcing key-only Dropbear `-s -g` in
     `dev` profile whenever authorized keys are present), so operators can
     reconfigure a flashed USB stick from macOS/Linux without rebuilding the
     UKI.
   - **Boot-mode detection & booted-disk protection:** Detect USB live boot
     (`boot_mode=usb-bootstrap` via removable block attribute / booted ESP) and
     expose it in `GET /` and on the `tty0` status banner (NIC, MAC, IPv4,
     API URL, SSH mode, iPXE URL). Refuse destructive `storage/apply` plans
     targeting the booted USB disk.
3. **`dd`-able USB stick image builder (`scripts/build-usb-image.sh`, `Makefile`):**
   - Generate `build/<arch>/liferaft-usb-<profile>.img` (~520 MiB raw GPT):
     - Partition 1: **`512 MiB` FAT32 ESP** (`EF00`, `PARTLABEL=LIFERAFT-USB`,
       4 KiB clusters via `mkfs.vfat -F 32 -s 8 -n LIFERAFTUSB`) to avoid
       firmware failures seen on consumer UEFI systems with small 512-byte
       cluster ESPs on large USB drives.
     - Contains `EFI/BOOT/BOOTX64.EFI` (or `BOOTAA64.EFI`),
       `EFI/systemd/systemd-boot.efi`, `EFI/Linux/liferaft-<profile>.efi`,
       `loader/loader.conf`, `/liferaft/config.env` (default wait/iPXE template),
       and optional `/liferaft/authorized_keys` injected from
       `LIFERAFT_SSH_AUTHORIZED_KEYS`.
   - Add `Makefile` targets: `build-usb` and `test-qemu-usb`.
4. **Automated QEMU UEFI USB + NVMe verification (`scripts/test-qemu-usb.sh`):**
   - Boot the exact `build/x86_64/liferaft-usb-dev.img` attached as a virtual
     USB drive (`-device qemu-xhci -device usb-storage`) alongside a blank
     virtual NVMe drive (`-device nvme`) in QEMU/OVMF.
   - Verify UEFI boot from USB, `/liferaft/config.env` and key-only SSH
     loading, wired DHCP acquisition, `/v1/storage/inspect` seeing `/dev/nvme0n1`,
     refusal to wipe the booted USB disk, and mock-Smee iPXE -> `kexec`
     transition.

### Excluded (Follow-Up)

- Wi-Fi (`iwlwifi`/`iwd`) bootstrap inside `liferaft` (wired Ethernet / USB-C
  Ethernet only for this milestone).
- Self-installing `liferaft` onto the internal NVMe ESP + `efibootmgr` entry
  creation (Phase 1 follow-up once USB bootstrap + live CAPI/Tinkerbell
  provisioning is verified on bare metal).
- UEFI Secure Boot signing (`sbsign` + own-key enrollment).

## Tasks

- [x] **M1 — Bare-metal kernel & module builder:** Update
  `tools/builder/Dockerfile` and `scripts/build-uki.sh` to support
  `TARGET=baremetal` with `linux-image-amd64` (and `aarch64` 48-bit VA),
  NVMe/SATA/USB/wired-NIC/framebuffer/keyboard modules, and `console=tty0`.
- [x] **M2 — USB-aware `liferaft-agent` & booted-disk guard:** Implement
  multi-NIC carrier-aware DHCP + static config, `LoaderDevicePartUUID` ESP
  config loader (`/liferaft/config.env` + key-only `authorized_keys`), `tty0`
  status banner, and booted-USB protection in `liferaft-core` / `liferaft-agent`
  with unit tests.
- [x] **M3 — `dd`-able USB image builder:** Create `scripts/build-usb-image.sh`
  (512 MiB 4 KiB-cluster FAT32 ESP GPT image) and wire `make build-usb`.
- [x] **M4 — Automated QEMU UEFI USB + NVMe verification & regression:** Add
  `scripts/test-qemu-usb.sh` (`make test-qemu-usb`), verify zero regressions on
  `cargo test`, `test-qemu-kexec`, `test-qemu-crashkernel`, and `test-qemu-lvm`,
  and document the USB `dd` flashing workflow in
  [doc/runbooks/usb-bootstrap.md](../runbooks/usb-bootstrap.md).

## Milestones

1. **M1–M2:** Bare-metal `x86_64` UKI builds cleanly and workspace unit tests
   pass (`cargo test`, `cargo clippy`).
2. **M3–M4:** `make build-usb ARCH=x86_64` produces a `dd`-ready
   `build/x86_64/liferaft-usb-dev.img` and `make test-qemu-usb ARCH=x86_64`
   passes E2E in QEMU/OVMF with virtual USB + NVMe before physical hardware
   flashing.

## Dependencies

- Existing containerized Docker builder (`tools/builder/Dockerfile`) and QEMU
  UEFI test harness (`scripts/qemu-run.sh`).
- Completed Phase 0 spikes (`liferaft-arch-kexec`, `liferaft-arch-crashkernel`,
  `liferaft-arch-lvm`).

## Success Criteria

- `make build-usb ARCH=x86_64` outputs a ~520 MiB raw GPT image ready to write
  via `dd` to any USB stick (>= 1 GiB) with a 512 MiB 4 KiB-cluster FAT32 ESP.
- Editing `/liferaft/config.env` or `/liferaft/authorized_keys` on the flashed
  USB partition changes the iPXE URL, wait mode, static IP, or SSH keys without
  rebuilding the UKI.
- `make test-qemu-usb ARCH=x86_64` passes end-to-end (USB UEFI boot, config
  load, wired DHCP, NVMe visibility, booted-USB wipe protection, and iPXE
  `kexec`), with existing QEMU suites and `pre-commit` remaining green.

## Related

- [Overview](../overview.md) · [Index](../index.md) · [Goals](../goals.md) · [Status](../status.md)
- [ADR-0001](../decisions/ADR-0001-rust-implementation-and-access-profiles.md) · [ADR-0002](../decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
- [Control Plane Architecture](../architecture/control-plane.md)
- `bd` ticket: `liferaft-usb-bootstrap`
