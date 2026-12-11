# Upgrading and Rolling Back the `liferaft` UKI

## Purpose

Safely upgrade or roll back the `liferaft` Unified Kernel Image (UKI) on Partition 1 ESP — strictly separated from OS provisioning workflows (`LIFERAFT-BOOT`, Talos `META`/`STATE`/`EPHEMERAL`, or Tinkerbell) — using either:

1. The static musl CLI (`liferaft-uki-upgrade`) directly from a running Linux or Talos host (e.g., privileged Kubernetes Job on a live Talos node without rebooting into recovery mode), or
2. The `liferaft-agent` production HTTPS mTLS API (`POST /v1/uki/upgrade`, `POST /v1/uki/rollback`, `OU=admin`).

Both entry points share the exact same fail-closed verification, board-aware layout planner, atomic swap, backup, and rollback engine in `crates/liferaft-core/src/uki_upgrade.rs`.

## When to Use

- Shipping a new `liferaft` kernel, initramfs, or `liferaft-agent` release across bare-metal nodes (`rpi5` `arm64` or standard UEFI `x86_64`/`aarch64`).
- Migrating a legacy `soft-bmc` bare-metal node (e.g., ThinkPad T490s) onto `liferaft-baremetal-prod.efi` while preserving `systemd-boot` and updating `loader/loader.conf`.
- Rolling back a UKI upgrade cleanly from `/liferaft/backups/uki/last-upgrade.json`.

## Prerequisites

- Built UKI artifact (`liferaft-rpi5-prod.efi` or `liferaft-baremetal-prod.efi`).
- Built static musl CLI (`make build-upgrader ARCH=aarch64` / `make build-upgrader ARCH=x86_64`) or OCI container (`tools/upgrader/Containerfile`, `FROM scratch`).
- Trust anchor:
  - **Recommended:** Ed25519 signing key pair (`uki-signing.key` offline/CI, `uki-signing.pub` placed at `/liferaft/pki/uki-signing.pub` or `/liferaft/pki/boot-signing.pub` on Partition 1 ESP), OR
  - Operator-pinned `--expected-sha256 <64-hex>` / `expectedSha256`.
- For API upgrades: `OU=admin` mTLS client certificate (`ca.crt`, `admin.crt`, `admin.key`).

## Procedure

### Step 1 — Build and Sign a `UkiRelease` Manifest

Generate `uki-manifest.json` (`liferaft.io/v1alpha1`, `kind: UkiRelease`), `uki-manifest.sig` (Ed25519), and optionally `uki-signing.pub`:

```shell
# Build static upgrader binaries
make build-upgrader ARCH=aarch64
make build-upgrader ARCH=x86_64

# Sign an RPi 5 prod UKI release
./build/aarch64/liferaft-uki-upgrade sign \
  --uki build/aarch64/liferaft-rpi5-prod.efi \
  --key /path/to/uki-signing.key \
  --version "0.1.0-20261211" \
  --git-commit "$(git rev-parse --short HEAD)" \
  --arch aarch64 \
  --board rpi5 \
  --profile prod \
  --remove-obsolete EFI/Linux/liferaft-rpi5-dev.efi \
  --out-dir /path/to/release/aarch64-rpi5 \
  --write-pubkey
```

Publish `liferaft-rpi5-prod.efi`, `uki-manifest.json`, and `uki-manifest.sig` to your internal HTTP artifact host (for example, `http://192.168.10.246/liferaft/<version>/`).

### Step 2 — Option A: Upgrade from a Running Target OS (`liferaft-uki-upgrade` CLI)

Works on immutable Talos Linux (inside a privileged Kubernetes Job with `/dev` hostPath and `hostPID: false`) or standard Linux over SSH:

```shell
# 1. Inspect current Partition 1 ESP UKIs (read-only mount)
liferaft-uki-upgrade inspect

# 2. Dry-run verify signature, PE Machine arch, board, cmdline profile, SHA-256, and free space
liferaft-uki-upgrade apply \
  --manifest-url http://192.168.10.246/liferaft/0.1.0/uki-manifest.json \
  --dry-run

# 3. Apply atomically with backup under /liferaft/backups/uki/
liferaft-uki-upgrade apply \
  --manifest-url http://192.168.10.246/liferaft/0.1.0/uki-manifest.json \
  --require-backup
```

Re-running `apply` when all target paths already match `sha256` and no obsolete files exist returns `{"status": "already-current", ...}` with zero flash writes.

### Step 3 — Option B: Upgrade Directly via `liferaft-agent` HTTPS mTLS API (`OU=admin`)

When a node is booted into `liferaft` (normal mode — crash-recovery mode always refuses ESP writes with `422 boot_media_unproven`):

```shell
# 1. Dry-run preview (default when confirm=true is omitted)
curl -fsS --cacert ca.crt --cert admin.crt --key admin.key \
  -X POST -H "Content-Type: application/json" \
  -d '{"manifestUrl":"http://192.168.10.246/liferaft/0.1.0/uki-manifest.json","requireBackup":true}' \
  "https://<node-ip>:8443/v1/uki/upgrade"

# 2. Confirmed atomic apply
curl -fsS --cacert ca.crt --cert admin.crt --key admin.key \
  -X POST -H "Content-Type: application/json" \
  -d '{"manifestUrl":"http://192.168.10.246/liferaft/0.1.0/uki-manifest.json","requireBackup":true}' \
  "https://<node-ip>:8443/v1/uki/upgrade?confirm=true"
```

## Verification

1. Confirm the JSON output reports `"status": "upgraded"` (or `"already-current"`), expected `"sha256"`, and backup paths under `liferaft/backups/uki/` (never under `EFI/Linux/`).
2. Run `liferaft-uki-upgrade inspect` to verify every installed ESP path matches the target SHA-256 and `isUki: true`.
3. On RPi 5 (`board=rpi5`), verify all 3 ESP paths were updated (`EFI/BOOT/BOOTAA64.EFI`, `EFI/Linux/liferaft-rpi5-prod.efi`, `EFI/Linux/liferaft-rpi5.efi`).
4. On `systemd-boot` hosts (`generic-x86_64` / `generic-aarch64`), verify `EFI/BOOT/BOOTX64.EFI` (`systemd-boot`) was preserved untouched, `EFI/Linux/liferaft-baremetal-prod.efi` matches `sha256`, and `loader/loader.conf` selects `default liferaft-*.efi`.
5. On next node reboot, verify `liferaft` boots cleanly into HTTPS mTLS (`https://<node-ip>:8443/v1/healthz`) and hands off to the target OS.

## Rollback

Restore all previously replaced ESP paths from `/liferaft/backups/uki/last-upgrade.json` (with pre-restore SHA-256 verification of the backup file):

```shell
# CLI rollback (preview first with --dry-run)
liferaft-uki-upgrade rollback --dry-run
liferaft-uki-upgrade rollback

# Or via mTLS API (OU=admin)
curl -fsS --cacert ca.crt --cert admin.crt --key admin.key \
  -X POST -H "Content-Type: application/json" -d '{}' \
  "https://<node-ip>:8443/v1/uki/rollback?confirm=true"
```

## Gotchas

- **Crash recovery mode refuses writes:** `liferaft-agent` refuses `POST /v1/uki/upgrade` and `POST /v1/uki/rollback` in `boot_mode=crash` (`422 boot_media_unproven`) to keep crash-kernel state read-only.
- **USB bootstrap stick protection:** `liferaft-agent` refuses ESP UKI writes when booted from a USB bootstrap stick (`422 booted_usb_protected`).
- **Backups never go in `EFI/Linux/`:** `systemd-boot` globs `default liferaft-*.efi` inside `EFI/Linux/`; placing backups under `/liferaft/backups/uki/` prevents stale UKIs from ever being auto-selected.
- **Free space check:** Ensure Partition 1 ESP has at least `minEspFreeMiB` free (default `64` MiB) so atomic `<target>.new` writes and backups never run out of FAT32 space.
- **Talos crash-kernel re-arming:** Upgrading the UKI on ESP updates what UEFI boots next; on a running Talos node, `liferaft-crashloader` only re-reads the ESP UKI at boot time (so a running crash kernel updates on next reboot).

## Related

- [Implementation Plan: `liferaft-uki-upgrade`](../plans/2026-12-11-uki-upgrade.md)
- [Control Plane Architecture](../architecture/control-plane.md)
- [Bare-Metal USB Bootstrap Runbook](usb-bootstrap.md)
- [API Schema: `api/v1/schemas/uki-release.v1alpha1.schema.json`](../../api/v1/schemas/uki-release.v1alpha1.schema.json)
- [Wiki Index](../index.md)
