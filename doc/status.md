# Status

Current progress snapshot — the narrative complement to `bd status`. Refresh on
any status change and during each [wiki-lint](runbooks/wiki-lint.md) pass. For
the live work queue, run `bd ready` and `bd status`.

_Last updated: 2026-12-10_

Nothing is claimed in `bd` (`in_progress` is empty). Phase 0 spikes that can
run in QEMU are done. What remains of `liferaft-arch` is research and design,
not implementation.

## In Progress

- _none claimed._

## Open work (`bd ready` / blocked)

Phase 0 leftovers (parent epic `liferaft-arch`, still open, 4/6 children closed):

1. `liferaft-arch-arm64` (P2) — Raspberry Pi 5 / generic `arm64` UEFI UKI + `kexec`/crashkernel feasibility. Not started.
2. `liferaft-arch-capi` (P2, assignee Krystian Marek) — CAPI + Tinkerbell (`CAPT`) + Talos self-management and Rufio BMC surface. Not started. `started_at` is set from an earlier claim; `bd ready` still lists it, and there is no design page yet.

Ready, not part of Phase 0:

- `liferaft-usb-preflight` (P2 feature) — refuse to flash until network and hardware self-check pass; non-destructive discovery mode.
- `liferaft-controller` (P2 epic) — controller check-in boot mode. Ready child: `liferaft-controller-research`. `liferaft-controller-client` is blocked on that research; `liferaft-controller-integrate` is blocked on the client.
- `liferaft-uki-upgrade` (P2) — signature/SHA-256 verified UKI upgrade from a running target OS.
- `liferaft-crash-upload` (P2 epic) — two-tier crash upload to `liferaft-crash-analyzer` inside a 512M `crashkernel` budget. Ready children: `liferaft-crash-upload-uki`, `liferaft-crash-upload-context`. `liferaft-crash-upload-agent` is blocked on those two; `liferaft-crash-upload-qemu-test` is blocked on the agent.

`bd status` on 2026-12-10: 31 issues, 14 open, 0 in progress, 4 blocked, 17 closed, 10 ready.

## Done Recently

- Completed `liferaft-crash-net-esp` (verified live on bare-metal ThinkPad T490s `x86_64`):
  - In `liferaft.mode=crash`, kept `boot_media = BootMediaStatus::CrashRecovery` (hard-blocking all storage and ESP writes) while resolving the ESP read-only via `resolve_readonly_config_esp()` / `detect_booted_esp_with_retry(20, 250)` so Wi-Fi credentials, SSH `authorized_keys`, mTLS PKI, and `config.env` still load in crash recovery.
  - Added `discover_wired_ifaces_with_carrier()` so `configure_network()` re-scans `list_wired_ifaces()` on every carrier-wait tick and brings up late-arriving USB Ethernet NICs (e.g. RTL8153 after `reset_devices`), enabled `5s` background network retry in crash mode, and stopped falling back to QEMU SLIRP `10.0.2.15/24` when no wired NIC has carrier.
  - Added unit tests (`78/78` passing), verified `make test-qemu-crash-generic ARCH=x86_64 CRASHKERNEL=192M` (`ESP_CONFIG_LOADED` + `mode=crash booted_disk=unknown`), and proved full bare-metal Gate 3 panic recovery on ThinkPad T490s with `crashkernel=384M` (`12s` panic -> `GET :8443/v1/status` `boot_mode=crash`, `ssh_mode=key-only`, USB-C RTL8153 `192.168.10.28`, Intel AX200 initialized, `16.6 GB` valid ELF `/proc/vmcore`, `45s` hold without auto-boot, clean `POST /v1/power/reset` recovery).
  - Documented the empirical bare-metal `crashkernel=384M` sizing requirement for `TARGET=baremetal` UKIs (`37.8 MiB`, `74.54 MiB` unpacked initrd vs Linux 50% tmpfs rootfs cap) in [doc/development/2026-12-07-crashkernel-spike.md](development/2026-12-07-crashkernel-spike.md).

- Completed `liferaft-bootloader` (see
  [doc/plans/2026-12-09-bootloader-smee-pull-and-countdown.md](plans/2026-12-09-bootloader-smee-pull-and-countdown.md)):
  - Added atomic persistent ESP boot config (`/liferaft/boot-config.json`,
    `liferaft-core::boot_config`) storing `defaultTarget`, optional one-shot
    `nextBoot`, and `autoBootTimeoutSecs` (default `30`, `0` = immediate,
    `null` = hold indefinitely, max `3600`), plus `${mac}` and `${arch}`
    URL template expansion.
  - Added fast bounded Smee probe (`4s` connect, `5s` read, max 2 attempts,
    instant 0-retry on HTTP `403`/`404` and `#!ipxe exit`) separate from
    the `600s` kernel/initrd downloader, implementing the Phase 1.1 decision
    matrix: HTTP `200` -> immediate `0s` iPXE `kexec`; HTTP `403`/`404`
    or `#!ipxe exit` -> immediate `0s` verified local `LIFERAFT-BOOT`
    `kexec`; Smee unreachable or standalone local -> non-blocking countdown
    (interruptible via `POST /v1/boot/hold`) with live `GET /v1/boot/status`
    and `/dev/tty0` updates; crash recovery -> always hold.
  - Added REST endpoints & RBAC: `GET /v1/boot/config` (`readonly`),
    `PUT /v1/boot/config` (`admin`), `GET /v1/boot/targets` (`readonly`),
    `POST /v1/boot/hold` (`bmc-automation`), `POST /v1/power/reset`
    (`bmc-automation`), optional `updateBootConfig: true` on
    `POST /v1/boot/target/stage`, and updated `/v1/capabilities` and
    `api/v1/openapi.yaml`.
  - Verified with `cargo fmt`, `cargo clippy -D warnings`, 76/76 workspace
    unit tests, live QEMU UEFI E2E (`scripts/test-qemu-bootloader.sh`) on
    both `aarch64` and `x86_64`, and rebuilt `x86_64` bare-metal dev UKI.

- Completed `liferaft-usb-autoflash` (see
  [doc/plans/2026-12-09-usb-auto-installer-and-distinct-consoles.md](plans/2026-12-09-usb-auto-installer-and-distinct-consoles.md)):
  - Made USB boot a destructive self-installer by design: immediately detects
    the internal target drive (auto-selecting a single internal non-USB disk or
    honoring `LIFERAFT_INSTALL_DISK`, failing closed on 0 or >1 ambiguous
    disks), zaps existing partition headers/GPT, creates Partition 1 FAT32 ESP,
    copies & SHA-256-verifies `systemd-boot`, UKI, runtime `config.env`,
    `authorized_keys`, `wifi.env`, and `pki/*`, and auto-reboots into the
    installed internal NVMe ESP.
  - Added build-time feature gate `LIFERAFT_USB_INSTALL_GUARD` (`1` default =
    destructive warning screen waiting for Enter on `tty0` or serial; `0` =
    unattended auto-flash after countdown).
  - Separated console screens across `/dev/tty0` + serial:
    `LIFERAFT USB INSTALLER [DESTRUCTIVE]` vs
    `LIFERAFT READY [INTERNAL ESP — PROTECTED]` vs
    `LIFERAFT CRASH RECOVERY`, and switched banner disk enumeration to fast
    `/sys/block` reads before serving HTTP.
  - Removed redundant `POST /v1/bootstrap/install` endpoint, capability flag,
    and OpenAPI/fixture entries.
  - Verified with 68/68 workspace unit tests, `clippy -D warnings`, and live
    `x86_64` OVMF QEMU UEFI E2E for both `guard=0` prod mTLS
    (`test-qemu-usb-install.sh`) and `guard=1` guarded dev Enter prompt +
    NVMe cold boot + SSH + Wi-Fi + iPXE `kexec` (`test-qemu-usb.sh`).
- Completed bare-metal Wi-Fi crypto module fix (`e588b7a`) and cross-platform
  USB flash/verify helper (`scripts/flash-usb.sh`, `d618332`): bundled
  Debian `6.12` mac80211 crypto modules (`ccm`, `cmac`, `gcm`, `seqiv`,
  `aesni_intel`, etc.), added `sae_pwe=2` + `WPA-PSK-SHA256`, and verified
  real bare-metal UEFI Wi-Fi association, DHCP, key-only SSH, and REST API on
  physical `x86_64` hardware.

- Completed all three stages of
  [doc/plans/2026-12-08-boot-target-usb-install-and-api-contract.md](plans/2026-12-08-boot-target-usb-install-and-api-contract.md)
  (`liferaft-boot-target`, `liferaft-usb-install`, and `liferaft-api-contract`):
  - **Verified local boot target & strict `kexec` (`liferaft-boot-target`, `e43818b`):**
    strict `POST /v1/boot/kexec` JSON validation (`deny_unknown_fields`,
    explicit `{"useDefaultIpxeUrl": true}`, HTTP `409 Conflict` guard for
    concurrent boots), streaming HTTP downloads (15s connect, 60s stall,
    configurable overall deadline, 512 MiB cap) with live byte progress on
    `GET /v1/boot/status` and `GET /v1/status`, ESP-immutable verified local
    boot target (`liferaft-core::boot_target`), `POST /v1/boot/target/stage`
    (preview -> `confirm=true` + `state_digest`), and offline local-boot
    fallback. Verified E2E via `make test-qemu-boot-target ARCH=aarch64`.
  - **Prod USB PKI staging & USB-to-NVMe self-install (`liferaft-usb-install`, `033a810`):**
    bundled `/sbin/mkfs.vfat`, added `LIFERAFT_PKI_DIR` staging
    (`::/liferaft/pki/{ca.crt,node.crt,node.key}`) and prod missing-PKI
    fail-fast to `scripts/build-usb-image.sh`, and implemented
    `POST /v1/bootstrap/install` (preview `readonly`, confirm `admin` +
    digest binding + booted-USB/non-empty-disk/protected-VG guards + raw
    Partition 1 ESP SHA-256 attestation). Verified end-to-end on real `x86_64`
    OVMF QEMU UEFI via `make test-qemu-usb-install ARCH=x86_64` (including
    USB-detached cold boot from NVMe alone into `api_mode=https-mtls`) and
    `make test-qemu-usb ARCH=x86_64`.
  - **API concurrency, strict limits, typed errors & `v1` contract (`liferaft-api-contract`, `6c15a44`):**
    bounded concurrent worker threads (`MAX_CONCURRENT_API_CONNS=16`, HTTP
    `503 overloaded`), strict HTTP framing limits (64 KiB headers `431
    headers_too_large`, 256 KiB body `413 payload_too_large`, `400
    invalid_request` for chunked/malformed framing), standardized typed JSON
    error envelopes (`{code, error, details}`) across all routes, `GET
    /v1/healthz` and `GET /v1/capabilities`, and versioned contract artifacts
    in `api/v1/openapi.yaml`, `api/v1/schemas/*.schema.json`, and
    `api/v1/fixtures/` validated against Rust parsers (66/66 workspace tests
    passing plus live `make test-qemu-prod-mtls ARCH=aarch64`).

- Completed all five P1 storage safety & API mTLS hardening tickets
  (`liferaft-storage-passive`, `liferaft-storage-attest`,
  `liferaft-storage-ownership`, `liferaft-storage-write-intent`, and
  `liferaft-api-mtls`; see
  [doc/plans/2026-12-08-p1-storage-and-api-mtls-hardening.md](plans/2026-12-08-p1-storage-and-api-mtls-hardening.md)):
  pure-Rust `512e`/`4Kn` GPT + CRC32 validation, strictly passive `lvm --readonly`
  storage inspection, fail-closed `BootMediaIdentity` (`Proven`/`Ambiguous`/
  `Unknown`/`CrashRecovery`), Partition 1 ESP raw SHA-256 + `PARTUUID` +
  geometry attestation and kernel geometry verification after reread, strict
  `disk -> PV -> VG -> LV` ownership + server-side protected VG/partition
  policy + `#[serde(deny_unknown_fields)]` + symlink-safe OS marker writes,
  opt-in `POST /v1/storage/apply` (dry-run preview by default, `confirm=true`
  and `plan_digest`/`state_digest` binding with HTTP `409 Conflict` drift/lock
  protection), and `rustls` HTTPS + mTLS with RFC 5280 client certificate `OU`
  RBAC (`readonly`, `bmc-automation`, `admin`), fail-closed `prod` listener
  when PKI is absent, read-only default `dev` plaintext HTTP, and strict
  `404`/`405` routing. Verified with 49 unit tests and live QEMU UEFI E2E
  across `make test-qemu-prod-mtls`, `make test-qemu-lvm`, and
  `make test-qemu-usb` (`aarch64`).

- Completed `liferaft-usb-wifi`: added optional bare-metal Wi-Fi bootstrap
  stack (`wpa_supplicant v2.10`, `rfkill`, `wireless-regdb`, Wi-Fi kernel
  modules including `iwlwifi`/`iwlmvm`, and latest modern Intel/Broadcom
  Wi-Fi firmware) to `TARGET=baremetal` UKIs (`37.4 MiB` `x86_64`, leaving
  `TARGET=qemu` lean), gitignored `.secret/` + `LIFERAFT_WIFI_FILE`
  injection into `/liferaft/wifi.env`, wired-first Wi-Fi fallback with 15s
  background retry, and live QEMU UKI Wi-Fi payload + zero-PSK-leakage
  verification in `make test-qemu-usb ARCH=x86_64`.

- Completed `liferaft-usb-bootstrap`: built the `dd`-able bare-metal USB
  bootstrap image pipeline (`make build-usb ARCH=x86_64`, 520 MiB raw GPT with a
  512 MiB 4 KiB-cluster FAT32 ESP `LIFERAFT-USB`), bare-metal `TARGET=baremetal`
  UKI (`26.8 MiB` `x86_64` with `linux-image-amd64`, NVMe/SATA/USB storage,
  wired/USB-C NICs, `simpledrm`/`fbcon`, keyboard, GPU blacklist),
  `LoaderDevicePartUUID`-aware runtime `/liferaft/config.env` and key-only SSH
  `/liferaft/authorized_keys`, multi-NIC carrier-aware DHCP with background
  retry, `tty0` status banner, and HTTP `422` booted-USB wipe protection.
  Passed full automated QEMU UEFI E2E (`make test-qemu-usb ARCH=x86_64`) with
  virtual xHCI USB storage, blank 2 GiB NVMe, and Intel `e1000e` NIC (see
  [doc/runbooks/usb-bootstrap.md](runbooks/usb-bootstrap.md)).

- Completed `liferaft-arch-lvm`: implemented declarative YAML/JSON
  `StorageTemplate` engine (`liferaft-core::storage`), live GPT/LVM/FS
  inspector, pure reconciliation planner (ESP preservation, idempotency,
  shrink-before-extend ordering, XFS shrink rejection), and REST endpoints
  (`GET /v1/storage/inspect`, `POST /v1/storage/{plan,apply}`,
  `POST /v1/boot/kexec`) with LVM2/e2fsprogs/xfsprogs bundled into the UKI
  (`+3.6 MiB` `aarch64`, `+5.1 MiB` `x86_64`). Passed full QEMU UEFI E2E on
  both `aarch64` and `x86_64` for full-LVM generic Linux + OS positioning +
  resize/disk expansion, Talos v1.9.5 hybrid GPT+LVM compatibility, and
  crash-kernel RAM regression (see
  [doc/development/2026-12-07-lvm-storage-spike.md](development/2026-12-07-lvm-storage-spike.md)).

- Completed `liferaft-arch-crashkernel`: built pure-Rust UKI PE/COFF extractor,
  `newc` `cpio` overlay builder, GPT ESP discovery, `liferaft-crashloader`
  (including OS-agnostic PID 1 `rdinit=/liferaft-preinit` arming that works
  with unmodified upstream Talos despite `machined` dropping `CAP_SYS_BOOT`),
  and crash-aware `liferaft-agent` (`/v1/diagnostics/crash`). Passed full E2E
  panic-to-`liferaft` recovery on both generic Linux and Talos Linux v1.9.5
  across `aarch64` (`256M`/`192M`, 15-17s) and `x86_64` OVMF (`256M`/`128M`,
  20-43s) with valid ELF `/proc/vmcore`, live API, and dev SSH (see
  [doc/development/2026-12-07-crashkernel-spike.md](development/2026-12-07-crashkernel-spike.md)).

- Completed `liferaft-arch-kexec`: built Rust workspace (`liferaft-core` +
  `liferaft-agent`), containerized `ukify` + GPT ESP builder, and reusable
  **QEMU UEFI virtual target** (`aarch64` AAVMF + `x86_64` OVMF), passing E2E
  iPXE + `kexec_file_load` into both generic Linux and Talos Linux v1.9.5 on
  both architectures (see
  [doc/development/2026-12-06-qemu-kexec-spike.md](development/2026-12-06-qemu-kexec-spike.md)).

- Completed `liferaft-arch-control`: authored detailed architecture docs and
  Mermaid diagrams in [doc/architecture/system-overview.md](architecture/system-overview.md)
  and [doc/architecture/control-plane.md](architecture/control-plane.md) covering
  fleet topology, node lifecycle, provisioning/crash-recovery flows, Rust crate
  workspace, dev SSH vs prod REST API + `liferaft-ctl`, zero-dependency mTLS,
  UKI build pipeline, and crash-kernel RAM budget.

- Bootstrapped the `liferaft` repository (pre-commit hooks, `bd` issue
  tracking, LLM Wiki).
- Captured the founding vision in
  [doc/sources/2026-12-06-initial-vision.md](sources/2026-12-06-initial-vision.md)
  and architectural direction in
  [doc/sources/2026-12-06-architecture-direction.md](sources/2026-12-06-architecture-direction.md).
- Cloned and `codegraph`-indexed 10 similar open-source projects in gitignored
  `external/` and published code-verified findings in
  [doc/development/2026-12-06-ecosystem-analysis.md](development/2026-12-06-ecosystem-analysis.md).
- Drafted Proposed ADRs:
  [ADR-0001](decisions/ADR-0001-rust-implementation-and-access-profiles.md)
  (Rust + dev SSH / prod REST API & CLI client) and
  [ADR-0002](decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
  (EFI-only GRUB-less, OS-agnostic iPXE fronting, generic LVM partitioning).
- Updated Phase 0 epic `liferaft-arch` with six unblocked spike/design tasks.

## Blocked

Four open tasks are blocked inside their epics (see Open work above). No
external wait.

## Also landed, easy to miss

- **2026-12-10 rename** (`1d7bef7`): `soft-bmc` → `liferaft` across crates, env
  vars, kernel cmdline, ESP paths, UKI names, `liferaft.io/v1alpha1` schemas,
  and the `bd` prefix. Immutable sources under `doc/sources/` still say
  `soft-bmc` on purpose. Two closed ticket titles
  (`liferaft-usb-install`, `liferaft-usb-bootstrap`) and several closed
  descriptions still use the old name; they are historical. Two **open**
  tickets (`liferaft-controller-client`, `liferaft-controller-research`) were
  updated in this lint pass to say `LIFERAFT-BOOT` instead of `SOFTBMC-BOOT`.
- Operator USB wrapper `scripts/build-usb.sh` (`make build-usb-img`) and
  [doc/runbooks/build-usb-image.md](runbooks/build-usb-image.md).

## Next Up

1. `liferaft-arch-arm64` — RPi 5 / generic `arm64` UEFI feasibility (the Phase 0 research gap).
2. `liferaft-arch-capi` — CAPI + Tinkerbell + Talos BMC surface (the Phase 0 design gap).
3. Promote proposed [ADR-0001](decisions/ADR-0001-rust-implementation-and-access-profiles.md) and [ADR-0002](decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md), then draft the Phase 1 plan. `liferaft-ctl` is still only a design crate in [control-plane.md](architecture/control-plane.md).

## Related

- [Goals](goals.md) · [Log](log.md) · [Index](index.md) · [Overview](overview.md)
