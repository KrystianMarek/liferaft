# Bare-Metal USB Auto-Installer

## Purpose

Build, customize, and flash a `dd`-able, EFI-only, GRUB-less USB installer
image (`build/<arch>/liferaft-usb-<profile>.img`) that destructively flushes
the target machine's internal drive, installs `liferaft` onto a protected
Partition 1 FAT32 ESP with SHA-256 verification, and auto-reboots into the
newly installed internal ESP.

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

For the dedicated image-building guide and default environment resolution, see
[Build Bare-Metal USB Image (`.img`)](build-usb-image.md) (quickest default
command: `./scripts/build-usb.sh`).

```bash
# Optional: stage production mTLS PKI (ca.crt, node.crt, node.key) onto the USB ESP
# Required when building PROFILE=prod unless LIFERAFT_ALLOW_NO_PKI_IMAGE=1
# export LIFERAFT_PKI_DIR=".secret/pki/node-01"
# export LIFERAFT_EMBED_PKI=0   # set 1 to embed into initramfs instead of USB ESP

# Optional: embed an SSH public key for key-only Dropbear SSH in dev mode
export LIFERAFT_SSH_AUTHORIZED_KEYS="$HOME/.ssh/id_ed25519.pub"

# Optional: inject gitignored Wi-Fi credentials (NETWORK=... / NETWORK_KEY=...)
# export LIFERAFT_WIFI_FILE=".secret/wifi"

# Destructive USB auto-installer guard (build-time gate):
#   1 (default) = show destructive warning screen and wait for Enter (tty0 or serial)
#   0           = unattended auto-flash after LIFERAFT_USB_INSTALL_COUNTDOWN_SECS (default 5s)
export LIFERAFT_USB_INSTALL_GUARD=1
# Optional multi-disk target pin (auto-selects when exactly one internal disk exists):
# export LIFERAFT_USB_INSTALL_DISK="/dev/nvme0n1"
# export LIFERAFT_USB_INSTALL_ESP_MIB=512

# Optional: pre-populate an iPXE URL (defaults to wait mode LIFERAFT_WAIT=1)
# export LIFERAFT_IPXE_URL="http://192.0.2.10:8080/auto.ipxe"

make build-usb ARCH=x86_64
# Production mTLS unattended auto-flash USB image:
# PROFILE=prod LIFERAFT_USB_INSTALL_GUARD=0 LIFERAFT_PKI_DIR=".secret/pki/node-01" make build-usb ARCH=x86_64
```

Output: `build/x86_64/liferaft-usb-dev.img` (~520 MiB raw GPT image with a
single `512 MiB` 4 KiB-cluster FAT32 ESP labeled `LIFERAFT-USB` / `LIFERAFTUSB`).

### Step 2 — Verify in QEMU UEFI (Recommended Before Flashing)

```bash
# Guarded dev installer (guard=1): verifies Enter prompt, install, reboot, NVMe cold boot, SSH, Wi-Fi & iPXE kexec
make test-qemu-usb ARCH=x86_64

# Unattended prod mTLS installer (guard=0): verifies destructive flush of pre-populated NVMe, auto-reboot & NVMe mTLS cold boot
make test-qemu-usb-install ARCH=x86_64

# USB pre-flight network gate, non-destructive discovery mode (--discover) & air-gapped override (--skip-preflight-net)
make test-qemu-usb-preflight ARCH=x86_64
```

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
LIFERAFT_SSH_AUTHORIZED_KEYS="$HOME/.ssh/id_ed25519.pub" \
LIFERAFT_WIFI_FILE=".secret/wifi" \
LIFERAFT_ALLOW_INSECURE_DEV_API=1 \
  ./scripts/flash-usb.sh --arch x86_64 --profile dev --build
```

You can also invoke `make flash-usb ARCH=x86_64 PROFILE=dev`. The script
refuses internal, virtual, and non-USB disks and verifies the target is at
least as large as the image before writing.

### Step 4 — Customize Runtime Config Without Rebuilding (Optional)

Re-mount the `LIFERAFTUSB` FAT32 partition on macOS or Linux and edit:

- `/liferaft/config.env`:
  - `LIFERAFT_USB_MODE=install` (default destructive installer) or `discover`
    (strictly non-destructive read-only hardware/platform discovery mode;
    never wipes internal storage)
  - `LIFERAFT_USB_PREFLIGHT_NET=1` (default fail-closed network pre-flight gate
    requiring active link + IPv4 before flashing) or `0` (explicit air-gapped
    override)
  - Optional `LIFERAFT_PREFLIGHT_PROBE_URL="http://<smee-host>:8080/auto.ipxe"`
    (verifies HTTP(S) reachability before allowing destructive flashing)
  - `LIFERAFT_USB_INSTALL_GUARD=1` (require Enter before wiping) or `0`
    (unattended auto-flash after `LIFERAFT_USB_INSTALL_COUNTDOWN_SECS`)
  - Optional `LIFERAFT_INSTALL_DISK=/dev/nvme0n1` (required only when a host has
    multiple internal non-USB disks) and `LIFERAFT_INSTALL_ESP_MIB=512`
  - `LIFERAFT_WAIT=1` (stay in BMC control mode after internal NVMe boot) or
    `LIFERAFT_WAIT=0` (auto-chain iPXE immediately on internal boot)
  - `LIFERAFT_IPXE_URL="http://<smee-host>:8080/auto.ipxe"`
  - Optional static networking & multi-NIC pinning: `LIFERAFT_STATIC_IP`,
    `LIFERAFT_GATEWAY`, `LIFERAFT_DNS`, `LIFERAFT_NET_MAC` (pins carrier wait,
    static IP, and DHCP exclusively to the matching wired NIC; fails closed if
    unmatched)
  - Optional per-node boot artifact cap: `LIFERAFT_MAX_BOOT_ARTIFACT_BYTES`
    (`16 MiB`..=`2 GiB`, accepts raw bytes or `M`/`MiB`/`G`/`GiB` suffixes;
    default `512 MiB`; overridden by `maxArtifactBytes` in `boot-config.json`)
- `/liferaft/authorized_keys`:
  - One or more OpenSSH public keys. When present in the `dev` profile,
    Dropbear enforces key-only authentication (`-s -g`) and rejects password
    logins.
- `/liferaft/wifi.env` (optional, for Wi-Fi-only hosts):
  - Key-value Wi-Fi credentials (`NETWORK=<ssid>` / `NETWORK_KEY=<psk>` or
    `LIFERAFT_WIFI_SSID=<ssid>` / `LIFERAFT_WIFI_PSK=<psk>`, plus optional
    `LIFERAFT_WIFI_COUNTRY=<CC>`). Wired Ethernet is always preferred when
    link carrier is present; when no wired link is available, `liferaft`
    automatically unblocks `rfkill`, associates via `wpa_supplicant`, and runs
    DHCP (or applies static IP overrides). You may also place a raw
    `/liferaft/wpa_supplicant.conf` for custom networks.

Eject cleanly (`diskutil eject /dev/diskN` on macOS or `sudo sync && sudo
umount` on Linux).

### Step 5 — Boot the Bare-Metal Target (Destructive USB Auto-Installer)

1. Disable **UEFI Secure Boot** in firmware setup (until own-key UKI signing is
   configured).
2. Connect wired Ethernet (or ensure `wifi.env` was staged) and insert the USB
   stick.
3. Open the UEFI boot menu (for example `F12`, `F11`, or `Esc` depending on
   vendor) and select the USB drive.
4. `liferaft` first brings up wired Ethernet (or Wi-Fi fallback), syncs SNTP
   when online, collects a passive hardware & platform inventory (CPU, RAM,
   UEFI/Secure Boot, ACPI/DT, `kexec`/`crashkernel`, IOMMU, multi-domain PCI
   devices/NIC drivers, and disks), and evaluates USB pre-flight checks:
   - **Discovery mode (`LIFERAFT_USB_MODE=discover` / `--discover`):** skips
     the installer completely without modifying any disk, displays
     **`LIFERAFT HARDWARE DISCOVERY [NON-DESTRUCTIVE — READ-ONLY]`** and the
     console inventory table, and serves the structured JSON report on
     `GET /v1/diagnostics/hardware` (plus SSH in `dev`).
   - **Pre-flight failure in `install` mode:** if any required check fails
     (for example missing link/IPv4 when `LIFERAFT_USB_PREFLIGHT_NET=1`,
     unreachable `LIFERAFT_PREFLIGHT_PROBE_URL`, or zero/ambiguous internal
     disks without `LIFERAFT_INSTALL_DISK`), the installer fails closed without
     modifying internal storage, logs `USB_PREFLIGHT_BLOCKED`, displays
     **`LIFERAFT USB INSTALLER [BLOCKED BY PRE-FLIGHT]`** + the hardware
     inventory summary, and stays online for API/SSH diagnostics.
   - **Pre-flight pass in `install` mode:** enters the
     **`LIFERAFT USB INSTALLER [DESTRUCTIVE]`** screen on `tty0` and serial,
     showing the active network, pre-flight pass summary, source USB stick,
     selected internal target drive, and any existing partitions/VGs that will
     be erased:
     - With `LIFERAFT_USB_INSTALL_GUARD=1` (default): review the target drive
       and press **Enter** on the local keyboard or serial console to erase and
       install (or power off to abort without writing anything).
     - With `LIFERAFT_USB_INSTALL_GUARD=0`: unattended mode counts down
       `LIFERAFT_USB_INSTALL_COUNTDOWN_SECS` (default 5s) and proceeds
       automatically.
5. The installer zaps existing partition headers/GPT, creates Partition 1 FAT32
   ESP (`512 MiB`), copies `systemd-boot`, the `liferaft` UKI, runtime
   `config.env`, and staged `authorized_keys` / `wifi.env` / `pki/*`, verifies
   every file and the raw ESP SHA-256, displays
   **`LIFERAFT BOOTSTRAP INSTALL COMPLETE [VERIFIED]`**, and **auto-reboots** in 5s.
   Unplug the USB stick during reboot if firmware prefers USB over internal
   NVMe.

## Verification (After Rebooting into Internal ESP)

1. Confirm the local display (`tty0`) / serial console now shows the distinct
   **`LIFERAFT READY [INTERNAL ESP — PROTECTED]`** banner with
   `booted_disk=/dev/nvme0n1`, IPv4 address, MAC address, and API/SSH status.
2. Query the status and storage API from an operator workstation:

   ```bash
   # dev profile (or with --cacert/--cert/--key over https:// in prod)
   curl -s http://<node-ip>:8443/v1/status
   curl -s http://<node-ip>:8443/v1/storage/inspect
   ```

3. In `dev` profile, verify SSH access:

   ```bash
   ssh -i ~/.ssh/id_ed25519 root@<node-ip>
   ```

4. Confirm Partition 1 ESP is attested (`espAttestation.rawSha256`) and
   protected from subsequent LVM / OS installations.

## In-Place Partition 1 ESP UKI Upgrade (Preserve Workload Partitions)

Once a host is already running `liferaft` from its internal Partition 1 ESP and
holds provisioned workload partitions (`LIFERAFT-BOOT`, `META`, `STATE`,
`EPHEMERAL`, or LVM PVs), **do not** boot the destructive USB installer to
upgrade the UKI.

> **Recommended path (production & zero-downtime):** Use the dedicated
> Ed25519/SHA-256-verified upgrade workflow in
> **[UKI Upgrade & Rollback Runbook](uki-upgrade.md)** (`liferaft-uki-upgrade`
> static CLI / Kubernetes Job from a running OS, or `OU=admin`
> `POST /v1/uki/upgrade` and `POST /v1/uki/rollback` over mTLS while booted in
> `liferaft`).

For manual recovery in a `dev` SSH session (or rescue shell), you can replace
only the UKI file on Partition 1 ESP in place:

1. Build or obtain the target UKI (for example
   `build/x86_64/liferaft-baremetal-dev.efi`) and record its SHA-256 checksum.
2. From a `dev` SSH session on the host (or a rescue shell), mount Partition 1
   ESP read-write (example assumes `/dev/nvme0n1p1`):

   ```bash
   mkdir -p /mnt/esp
   mount -t vfat -o rw /dev/nvme0n1p1 /mnt/esp
   ```

3. Back up the existing UKI **outside** `EFI/Linux/` (so `systemd-boot`'s
   `default liferaft-*.efi` glob does not match the backup), copy the new UKI
   to a temporary name, verify its SHA-256, and atomically move it into place:

   ```bash
   cp -f /mnt/esp/EFI/Linux/liferaft-baremetal-dev.efi /mnt/esp/liferaft/liferaft-baremetal-dev.efi.bak
   # Transfer new UKI to /mnt/esp/EFI/Linux/liferaft-baremetal-dev.efi.new (e.g. via scp/curl)
   sha256sum /mnt/esp/EFI/Linux/liferaft-baremetal-dev.efi.new
   mv -f /mnt/esp/EFI/Linux/liferaft-baremetal-dev.efi.new /mnt/esp/EFI/Linux/liferaft-baremetal-dev.efi
   sync
   umount /mnt/esp
   ```

4. Reboot cleanly via `POST /v1/power/reset` (`{"action":"reboot"}`) or
   `reboot -f`. Existing `/liferaft/config.env`, `/liferaft/boot-config.json`,
   `/liferaft/authorized_keys`, `/liferaft/wifi.env`, `/liferaft/pki/*`, and
   all non-ESP partitions (`LIFERAFT-BOOT`, `META`, `STATE`, `EPHEMERAL`)
   remain untouched.

## Rollback

With `LIFERAFT_USB_INSTALL_GUARD=1`, powering off or unplugging the USB stick
**before pressing Enter** leaves the internal drive completely untouched. Once
Enter is pressed (or with `LIFERAFT_USB_INSTALL_GUARD=0` after the countdown),
the internal drive is intentionally wiped and replaced with the clean
`liferaft` Partition 1 ESP.

## Gotchas

- **Why 512 MiB FAT32 with 4 KiB clusters (`-s 8`)?** Some consumer UEFI
  implementations silently skip small (~100 MiB) 512-byte-cluster FAT32 ESPs on
  large USB drives. The `512 MiB` 4 KiB-cluster ESP layout avoids this quirk.
- **No physical serial port (or dummy/unwired COM1):** On `x86_64`, the
  bare-metal UKI passes `console=ttyS0,115200 console=tty0` so `/dev/console`
  defaults to VGA `tty0` (and `aarch64` passes `console=tty0` alongside its
  board UART). At PID 1 boot, `liferaft-agent` also probes fd 1/2
  (`ensure_safe_pid1_stdio()`), rebinds unwritable stdio onto
  `/dev/tty0 -> /dev/kmsg -> /dev/null`, uses non-panicking lossy writes, and
  mirrors output to serial only when a real writable UART responds — so hosts
  with unwired COM1 (`uart:unknown`, such as AMD Ryzen Minisforum MS-A2) boot
  cleanly without PID 1 `EIO` panics while laptops/servers with working RS-232
  still receive full serial output.
- **Discrete GPUs:** The bare-metal UKI blacklists `nouveau`, `nvidia`, and
  `amdgpu` by default and relies on UEFI `simpledrm`/`efifb` for console output
  so discrete GPUs remain clean for VFIO passthrough.
- **Cable plugged in late:** If DHCP does not obtain a lease during initial
  boot, `liferaft-agent` continues retrying DHCP in the background every 15
  seconds across all carrier-up wired interfaces and refreshes the `tty0`
  banner once a lease arrives.

## Related

- [UKI Upgrade & Rollback Runbook](uki-upgrade.md)
- [Build Bare-Metal USB Image Runbook](build-usb-image.md)
- [Implementation Plan: Destructive USB Auto-Installer & Distinct Consoles](../plans/2026-12-09-usb-auto-installer-and-distinct-consoles.md)
- [Implementation Plan: Bare-Metal USB Bootstrap Image](../plans/2026-12-08-bare-metal-usb-bootstrap-image.md)
- [Control Plane Architecture](../architecture/control-plane.md)
- [Runbooks Index](README.md) · [Wiki Index](../index.md)
