# Build Bare-Metal USB Image (`.img`)

## Purpose

Build a ready-to-flash, EFI-only, GRUB-less bare-metal USB installer image
(`build/<arch>/liferaft-usb-<profile>.img`) using the dedicated wrapper script
[`scripts/build-usb.sh`](../../scripts/build-usb.sh) with sensible defaults for
all required environment variables.

## When to Use

- Whenever you need a fresh `liferaft-usb-<profile>.img` to onboard a new
  bare-metal UEFI machine (or intentionally wipe and re-bootstrap a node).
- After rebuilding the bare-metal UKI (`build/<arch>/liferaft-baremetal-<profile>.efi`)
  or updating local SSH keys, Wi-Fi credentials, or mTLS PKI.

> **Important:** Booting the resulting USB image runs the **destructive**
> internal-drive installer (`LIFERAFT USB INSTALLER [DESTRUCTIVE]`). To upgrade
> `liferaft` on an already-provisioned node without wiping `LIFERAFT-BOOT`,
> `META`, `STATE`, or `EPHEMERAL`, use the
> [UKI Upgrade & Rollback Runbook](uki-upgrade.md) (or the manual
> [In-Place Partition 1 ESP UKI Upgrade](usb-bootstrap.md#in-place-partition-1-esp-uki-upgrade-preserve-workload-partitions)
> fallback) instead.

## Prerequisites

- Docker running locally (used by `scripts/build-uki.sh` and
  `scripts/build-usb-image.sh` to assemble the Linux UKI and FAT32 GPT image).
- For `dev` profile (optional, auto-detected if present):
  - SSH public key at `.secret/authorized_keys`, `~/.ssh/id_ed25519.pub`,
    `~/.ssh/id_ecdsa.pub`, or `~/.ssh/id_rsa.pub`
  - Gitignored Wi-Fi credentials file at `.secret/wifi` (`NETWORK=<ssid>` and
    `NETWORK_KEY=<psk>`, optional `LIFERAFT_WIFI_COUNTRY=<CC>`)
- For `prod` profile:
  - mTLS PKI directory (`ca.crt` or `ca.pem`, `node.crt`, `node.key`) at
    `.secret/pki` (auto-detected) or passed via `--pki-dir <dir>`

## Defaults Provided by `scripts/build-usb.sh`

| Setting | Env Var | CLI Flag | Default |
|---|---|---|---|
| Architecture | `ARCH` | `--arch` | `x86_64` |
| Profile | `LIFERAFT_PROFILE` | `--profile` | `dev` |
| Rebuild UKI | `LIFERAFT_REBUILD_UKI` | `--rebuild-uki` | `0` (reuses existing UKI if present; builds automatically if missing) |
| USB boot mode | `LIFERAFT_USB_MODE` | `--mode` / `--discover` | `install` (`discover` runs read-only hardware discovery and never wipes disks) |
| Network pre-flight gate | `LIFERAFT_USB_PREFLIGHT_NET` | `--preflight-net` / `--skip-preflight-net` | `1` (fail-closed if link/IPv4 missing before destructive install) |
| Pre-flight HTTP(S) probe | `LIFERAFT_PREFLIGHT_PROBE_URL` | `--preflight-probe-url` | unset (optional HTTP(S) reachability probe, e.g. Smee URL) |
| Destructive install guard | `LIFERAFT_USB_INSTALL_GUARD` | `--guard` / `--unattended` | `1` (Enter confirmation prompt on `tty0`/serial) |
| Wait mode after install | `LIFERAFT_WAIT` | `--wait` | `1` (stay in BMC mode unless `/liferaft/boot-config.json` overrides) |
| Insecure dev HTTP API | `LIFERAFT_ALLOW_INSECURE_DEV_API` | `--allow-insecure-dev-api` | `1` in `dev`, `0` in `prod` |
| SSH keys (`dev` only) | `LIFERAFT_SSH_AUTHORIZED_KEYS` | `--ssh-keys` / `--no-ssh-keys` | First readable: `.secret/authorized_keys`, `~/.ssh/id_ed25519.pub`, `~/.ssh/id_ecdsa.pub`, `~/.ssh/id_rsa.pub` |
| Wi-Fi credentials | `LIFERAFT_WIFI_FILE` | `--wifi-file` / `--no-wifi` | `.secret/wifi` if readable |
| Production PKI dir | `LIFERAFT_PKI_DIR` | `--pki-dir` | `.secret/pki` if valid bundle exists (`prod` only) |
| Pinned wired NIC MAC | `LIFERAFT_NET_MAC` | `--net-mac` | unset (pins carrier wait, static IP, and DHCP exclusively to one wired NIC; fails closed if unmatched) |
| Disk / ESP size | `LIFERAFT_USB_SIZE_MIB` / `LIFERAFT_ESP_SIZE_MIB` | `--usb-size-mib` / `--esp-mib` | `520` MiB / `512` MiB |

## Procedure

### Step 1 — Preview Resolved Defaults (`--dry-run`)

Inspect which UKI, SSH key, Wi-Fi file, and flags will be used without writing
anything:

```bash
./scripts/build-usb.sh --dry-run
```

Expected output:

```text
==> liferaft USB image build plan
    Arch:                x86_64
    Profile:             dev
    UKI:                 .../build/x86_64/liferaft-baremetal-dev.efi (reuse existing)
    Output image:        .../build/x86_64/liferaft-usb-dev.img (520 MiB disk, 512 MiB ESP)
    Install guard:       1 (1=Enter prompt, 0=unattended 5s)
    Wait mode:           1
    Insecure dev API:    1
    SSH authorized_keys: /path/to/id_ed25519.pub
    Wi-Fi credentials:   .../liferaft/.secret/wifi
    mTLS PKI dir:        <none> (embed=0)
==> Dry run requested; exiting without building.
```

### Step 2 — Build the USB Image

#### Default `dev` `x86_64` image (reuses latest UKI if already built)

```bash
./scripts/build-usb.sh
```

Or via `Makefile`:

```bash
make build-usb-img ARCH=x86_64 PROFILE=dev
```

#### Force-rebuild the bare-metal UKI and repackage the USB `.img`

Use `--rebuild-uki` after Rust, initramfs, or kernel changes:

```bash
./scripts/build-usb.sh --rebuild-uki
```

#### Common variants

```bash
# Non-destructive hardware discovery image (read-only inventory on console + GET /v1/diagnostics/hardware)
./scripts/build-usb.sh --discover

# Unattended dev auto-flash with pre-flight Smee reachability probe
./scripts/build-usb.sh --unattended --preflight-probe-url http://192.0.2.10:8080/auto.ipxe

# Air-gapped install override (explicitly disable network pre-flight gate)
./scripts/build-usb.sh --skip-preflight-net

# Pin a specific internal target disk on multi-disk hosts
./scripts/build-usb.sh --install-disk /dev/nvme0n1

# Pin a specific wired NIC by MAC address on multi-NIC servers (fail-closed)
./scripts/build-usb.sh --net-mac aa:bb:cc:dd:ee:ff --static-ip 192.0.2.50/24 --gateway 192.0.2.1

# Build without Wi-Fi credentials or SSH keys
./scripts/build-usb.sh --no-wifi --no-ssh-keys

# Build a production mTLS USB installer image (no sshd, strict HTTPS mTLS)
./scripts/build-usb.sh --profile prod --pki-dir .secret/pki/node-01 --rebuild-uki

# Build an arm64 (aarch64) generic UEFI/ACPI dev USB discovery image (e.g. NVIDIA DGX Spark GB10;
# auto-builds cached v6.18.68 4K/VA_BITS=48 kernel with r8169 RTL8127 + rtl8127a-1.fw & mlx5_core)
./scripts/build-usb.sh --arch aarch64 --discover --rebuild-uki
```

### Step 3 — Flash to a Removable USB Drive

Once the build summary prints the `.img` path and SHA-256, flash and verify it
using [`scripts/flash-usb.sh`](../../scripts/flash-usb.sh):

```bash
./scripts/flash-usb.sh --arch x86_64 --profile dev
```

See [Bare-Metal USB Auto-Installer](usb-bootstrap.md) for flashing, live
installation, and post-reboot verification steps.

## Verification

1. Confirm `scripts/build-usb.sh` exits `0` and prints both the `.img` SHA-256
   and the embedded UKI SHA-256 under `==> Build summary`.
2. Confirm the `mdir` output in the build log lists:
   - `/EFI/BOOT/BOOTX64.EFI` (or `BOOTAA64.EFI` on `aarch64`)
   - `/EFI/Linux/liferaft-baremetal-<profile>.efi`
   - `/loader/loader.conf`
   - `/liferaft/config.env`
   - `/liferaft/authorized_keys` (when enabled in `dev`)
   - `/liferaft/wifi.env` (when Wi-Fi credentials are staged)
   - `/liferaft/pki/{ca.crt,node.crt,node.key}` (when `prod` PKI is staged)
3. Optionally validate the built image end-to-end in QEMU UEFI before flashing:

   ```bash
   make test-qemu-usb ARCH=x86_64
   make test-qemu-usb-preflight ARCH=x86_64
   ```

## Rollback

Building the `.img` file only overwrites `build/<arch>/liferaft-usb-<profile>.img`
inside the gitignored `build/` directory. Re-run `./scripts/build-usb.sh` with
different flags (or `make clean` to wipe `build/`) to regenerate cleanly.

## Gotchas

- **Stale UKI inside `.img`:** By default `scripts/build-usb.sh` reuses an
  existing `build/<arch>/liferaft-baremetal-<profile>.efi` for fast (~4s)
  repackaging. Always pass `--rebuild-uki` after editing Rust code, initramfs
  scripts, or kernel configuration.
- **Keep `make build-usb` vs `make build-usb-img` distinct:** `make build-usb`
  is the hermetic builder used by QEMU E2E tests (it does not auto-inject your
  personal `~/.ssh` keys or `.secret/wifi`). Use `./scripts/build-usb.sh` or
  `make build-usb-img` for operator bare-metal images.
- **Never commit secrets:** Keep Wi-Fi credentials and mTLS private keys under
  the gitignored `.secret/` directory (`chmod 600 .secret/wifi`).
- **Existing provisioned nodes:** Do not boot this USB image on a machine whose
  workload partitions you want to preserve; upgrade only Partition 1 ESP in
  place instead.

## Related

- [Bare-Metal USB Auto-Installer (Flash, Boot & In-Place ESP Upgrade)](usb-bootstrap.md)
- [Runbooks Index](README.md) · [Wiki Index](../index.md)
- [Control Plane Architecture](../architecture/control-plane.md)
- Scripts: `scripts/build-usb.sh`, `scripts/build-usb-image.sh`, `scripts/build-uki.sh`, `scripts/flash-usb.sh`
