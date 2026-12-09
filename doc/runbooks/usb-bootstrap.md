# Bare-Metal USB Bootstrap

## Purpose

Build, customize, and flash a `dd`-able, EFI-only, GRUB-less USB bootstrap
image (`build/<arch>/soft-bmc-usb-<profile>.img`) that boots consumer-grade
`x86_64` or `aarch64` UEFI hardware directly into `soft-bmc`.

## When to Use

Use this procedure whenever onboarding a new bare-metal machine without a
built-in BMC or BIOS/UEFI iPXE support, or when recovering a node whose
internal storage has not yet been provisioned.

## Prerequisites

- Docker (for the reproducible multi-arch UKI and GPT image builder)
- A USB flash drive of **>= 1 GiB**
- Wired Ethernet (onboard NIC or USB-C Ethernet adapter) **or** a Wi-Fi
  network (WPA2-PSK / WPA3-SAE) with credentials in a gitignored local file
  (e.g. `.secret/wifi`)
- Optional: an SSH public key file (e.g. `~/.ssh/id_ed25519.pub`) for key-only
  SSH access in the `dev` profile

## Procedure

### Step 1 — Build the USB Bootstrap Image

```bash
# Optional: stage production mTLS PKI (ca.crt, node.crt, node.key) onto the USB ESP
# Required when building PROFILE=prod unless SOFT_BMC_ALLOW_NO_PKI_IMAGE=1
# export SOFT_BMC_PKI_DIR=".secret/pki/node-01"
# export SOFT_BMC_EMBED_PKI=0   # set 1 to embed into initramfs instead of USB ESP

# Optional: embed an SSH public key for key-only Dropbear SSH in dev mode
export SOFT_BMC_SSH_AUTHORIZED_KEYS="$HOME/.ssh/id_ed25519.pub"

# Optional: inject gitignored Wi-Fi credentials (NETWORK=... / NETWORK_KEY=...)
# export SOFT_BMC_WIFI_FILE=".secret/wifi"

# Optional: pre-populate an iPXE URL (defaults to wait mode SOFTBMC_WAIT=1)
# export SOFT_BMC_IPXE_URL="http://192.0.2.10:8080/auto.ipxe"

make build-usb ARCH=x86_64
# Production mTLS USB image:
# PROFILE=prod SOFT_BMC_PKI_DIR=".secret/pki/node-01" make build-usb ARCH=x86_64
```

Output: `build/x86_64/soft-bmc-usb-dev.img` (~520 MiB raw GPT image with a
single `512 MiB` 4 KiB-cluster FAT32 ESP labeled `SOFTBMC-USB` / `SOFTBMCUSB`).

### Step 2 — Verify in QEMU UEFI (Recommended Before Flashing)

```bash
make test-qemu-usb ARCH=x86_64
```

This boots the generated USB image in QEMU/OVMF via virtual xHCI USB storage
alongside a blank virtual NVMe disk and Intel `e1000e` NIC, validating UEFI
boot, `/soft-bmc/config.env` + `/soft-bmc/authorized_keys` overrides, key-only
SSH, wired DHCP, `/dev/nvme0n1` discovery, booted-USB wipe protection
(HTTP `422`), and mock-Smee iPXE -> `kexec`.

### Step 3 — Flash the USB Stick (`scripts/flash-usb.sh`)

Use the helper script (auto-detects external physical removable USB drives on
macOS and Linux, prompts for confirmation, verifies flashed bytes by SHA-256
read-back, and ejects cleanly):

```bash
# Inspect detected USB drives and image SHA-256 without writing
./scripts/flash-usb.sh --list

# Flash the already-built image (interactive confirmation + SHA-256 verify + eject)
./scripts/flash-usb.sh --arch x86_64 --profile dev

# Or rebuild the latest bare-metal image and flash in one command
SOFT_BMC_SSH_AUTHORIZED_KEYS="$HOME/.ssh/id_ed25519.pub" \
SOFT_BMC_WIFI_FILE=".secret/wifi" \
SOFT_BMC_ALLOW_INSECURE_DEV_API=1 \
  ./scripts/flash-usb.sh --arch x86_64 --profile dev --build
```

You can also invoke `make flash-usb ARCH=x86_64 PROFILE=dev`. The script
refuses internal, virtual, and non-USB disks and verifies the target is at
least as large as the image before writing.

### Step 4 — Customize Runtime Config Without Rebuilding (Optional)

Re-mount the `SOFTBMCUSB` FAT32 partition on macOS or Linux and edit:

- `/soft-bmc/config.env`:
  - `SOFTBMC_WAIT=1` (stay in BMC control mode) or `SOFTBMC_WAIT=0` (auto-chain
    iPXE immediately on boot)
  - `SOFTBMC_IPXE_URL="http://<smee-host>:8080/auto.ipxe"`
  - Optional static networking: `SOFTBMC_STATIC_IP`, `SOFTBMC_GATEWAY`,
    `SOFTBMC_DNS`
- `/soft-bmc/authorized_keys`:
  - One or more OpenSSH public keys. When present in the `dev` profile,
    Dropbear enforces key-only authentication (`-s -g`) and rejects password
    logins.
- `/soft-bmc/wifi.env` (optional, for Wi-Fi-only hosts):
  - Key-value Wi-Fi credentials (`NETWORK=<ssid>` / `NETWORK_KEY=<psk>` or
    `SOFTBMC_WIFI_SSID=<ssid>` / `SOFTBMC_WIFI_PSK=<psk>`, plus optional
    `SOFTBMC_WIFI_COUNTRY=<CC>`). Wired Ethernet is always preferred when
    link carrier is present; when no wired link is available, `soft-bmc`
    automatically unblocks `rfkill`, associates via `wpa_supplicant`, and runs
    DHCP (or applies static IP overrides). You may also place a raw
    `/soft-bmc/wpa_supplicant.conf` for custom networks.

Eject cleanly (`diskutil eject /dev/diskN` on macOS or `sudo sync && sudo
umount` on Linux).

### Step 5 — Boot the Bare-Metal Target

1. Disable **UEFI Secure Boot** in firmware setup (until own-key UKI signing is
   configured).
2. Connect wired Ethernet and insert the USB stick.
3. Open the UEFI boot menu (for example `F12`, `F11`, or `Esc` depending on
   vendor) and select the USB drive.
4. Wait ~10-20 seconds for the `soft-bmc` status banner to appear on the local
   display (`tty0`) and serial console (`ttyS0` / `ttyAMA0`).

## Verification

1. Read the assigned IPv4 address, MAC address, detected internal storage, and
   SSH mode from the `tty0` banner.
2. Query the status and storage API from an operator workstation:

   ```bash
   curl -s http://<node-ip>:8443/
   curl -s http://<node-ip>:8443/v1/storage/inspect
   ```

3. In `dev` profile, verify SSH access:

   ```bash
   ssh -i ~/.ssh/id_ed25519 root@<node-ip>
   ```

4. Confirm the internal disk (e.g. `/dev/nvme0n1`) appears with
   `"removable": false` and the booted USB stick appears with
   `"removable": true` (and cannot be modified via `/v1/storage/apply`).

### Step 6 — Self-Install to Internal NVMe/Disk (`POST /v1/bootstrap/install`)

Once booted from the USB stick (`isUsbBootstrap: true`), install `soft-bmc`
onto Partition 1 ESP of an internal disk (and copy `/soft-bmc/pki/*` +
sanitized `/soft-bmc/config.env`) using the two-phase preview/confirm API:

```bash
# 1. Preview (read-only; returns stateDigest, planDigest, and planned actions)
curl --cacert ca.crt --cert admin.crt --key admin.key \
  -X POST "https://<node-ip>:8443/v1/bootstrap/install" \
  -H "Content-Type: application/json" \
  -d '{"targetDisk":"/dev/nvme0n1","espSizeMiB":512,"copyPki":true}'

# 2. Commit (admin role required; bind to planDigest from preview)
curl --cacert ca.crt --cert admin.crt --key admin.key \
  -X POST "https://<node-ip>:8443/v1/bootstrap/install?confirm=true&plan_digest=<planDigest>" \
  -H "Content-Type: application/json" \
  -d '{"targetDisk":"/dev/nvme0n1","espSizeMiB":512,"copyPki":true}'
```

The installer refuses to target the booted USB disk (`422
booted_usb_protected`), refuses non-empty internal disks unless
`"wipeExisting": true` is explicitly passed (`422 policy_violation`), always
refuses disks holding protected VGs or partition labels, and returns a verified
Partition 1 ESP raw SHA-256 attestation. After commit, detach the USB stick and
cold-boot directly from the internal NVMe disk. Validate this entire flow in
QEMU/OVMF with `make test-qemu-usb-install ARCH=x86_64`.

## Rollback

Remove the USB stick and reboot the machine to return to its existing UEFI boot
order. Booting `soft-bmc` from USB in default `SOFTBMC_WAIT=1` mode makes zero
writes to internal disks until an explicit storage apply or provisioning action
is triggered.

## Gotchas

- **Why 512 MiB FAT32 with 4 KiB clusters (`-s 8`)?** Some consumer UEFI
  implementations silently skip small (~100 MiB) 512-byte-cluster FAT32 ESPs on
  large USB drives. The `512 MiB` 4 KiB-cluster ESP layout avoids this quirk.
- **No physical serial port:** The bare-metal UKI passes both `console=tty0`
  and `console=ttyS0,115200` (or `ttyAMA0` on `aarch64`), and `soft-bmc-agent`
  writes its status banner directly to `/dev/tty0` as well as stdout so
  laptops and desktops without RS-232 always display the node IP and MAC on
  screen.
- **Discrete GPUs:** The bare-metal UKI blacklists `nouveau`, `nvidia`, and
  `amdgpu` by default and relies on UEFI `simpledrm`/`efifb` for console output
  so discrete GPUs remain clean for VFIO passthrough.
- **Cable plugged in late:** If DHCP does not obtain a lease during initial
  boot, `soft-bmc-agent` continues retrying DHCP in the background every 15
  seconds across all carrier-up wired interfaces and refreshes the `tty0`
  banner once a lease arrives.

## Related

- [Implementation Plan: Bare-Metal USB Bootstrap Image](../plans/2026-12-08-bare-metal-usb-bootstrap-image.md)
- [Control Plane Architecture](../architecture/control-plane.md)
- [Runbooks Index](README.md) · [Wiki Index](../index.md)
