# liferaft

A **Rust**-implemented, Unified Kernel Image (UKI) based software BMC for
**consumer-grade UEFI hardware that has no built-in BMC and no BIOS/UEFI iPXE**.
It targets **`amd64` (`x86_64`)** and
**`arm64` (`aarch64`)** on an **EFI-only, GRUB-less** path. Raspberry Pi 5
(16 GiB, BCM2712 D0 + NVMe HAT) is brought up and verified end-to-end as the
initial `arm64` SBC reference target.

On every boot the UKI is the initial target. It can partition, position, and
resize disks through a generic LVM template, front iPXE (or a direct HTTPS
fetch) and `kexec` into **any compatible Linux** (Talos Linux is the first-class
example, not a hardcoded OS), and register itself as the Linux **crash kernel**
(`kexec -p`) so a main-OS panic returns to liferaft.

Access follows the Talos pattern: **SSH** in the dev profile, an authenticated
**REST API** in production (HTTPS + mTLS). A dedicated operator CLI
(`liferaft-ctl`) is specified in
[ADR-0001](doc/decisions/ADR-0001-rust-implementation-and-access-profiles.md)
and is not implemented yet. Today operators use the REST API, and SSH in dev.

The reference use case is a **self-managing bare-metal Kubernetes cluster**
(Cluster API + Tinkerbell `CAPT` + Talos) whose CAPI resources live on the
cluster itself. That integration is still a design task (`liferaft-arch-capi`).

## What works today

Proven in QEMU UEFI (`aarch64` AAVMF and `x86_64` OVMF) and verified live in
production mTLS mode across three bare-metal hardware platforms: a physical
16 GiB Raspberry Pi 5 (`arm64`), a ThinkPad T490s (`x86_64`), and a
Minisforum MS-A2 (`ms-a2-02`, AMD Ryzen 9 9955HX, `x86_64`):

- EFI-only UKI boot, Smee-compatible iPXE fronting, and `kexec` into generic
  Linux and Talos Linux (`v1.9.5` in QEMU; `v1.14.7` / `6.18.65-talos` on
  physical `arm64` and `x86_64` bare metal).
- **Production mTLS bare-metal UKIs (`arm64` + `x86_64`):** Zero SSH (`:22`
  disabled), strict fail-closed HTTPS+mTLS `:8443` with OU RBAC (`readonly`,
  `bmc-automation`, `admin`), GitOps `cert-manager` PKI on the ESP,
  two-layer RTC-less clock hardening (pure-Rust SNTPv4 +
  `MonotonicFloorTimeProvider`), PID 1 stdio `EIO`/`EPIPE` immunity with
  `console=ttyS0,115200 console=tty0` for UART-less `x86_64` boards, and
  multi-NIC bare-metal Ethernet (`realtek` MDIO PHY + `r8169` + `rtl_nic`
  firmware, `igc`, `i40e`, and 6.0 s 2.5GbE auto-negotiation carrier wait).
- **Raspberry Pi 5 `arm64` production boot path:** Patched U-Boot `v2026.10`
  UEFI, SD-less NVMe cold boot, pure-Rust live FDT board-property merge, native
  `arm64` `SYS_kexec_load` (48-byte trampoline) with UEFI/SMBIOS preservation
  and fresh `kaslr-seed`/`rng-seed` injection, automatic RP1 `arm,sbsa-uart`
  GPIO 14/15 `ttyAMA0` console fix, and hands-free Smee -> `LIFERAFT-BOOT`
  fallback into Talos v1.14.7 (~33 s cold boot; see
  [arm64 architecture](doc/architecture/arm64-kexec-and-fdt.md)).
- Crash-kernel recovery (`rdinit=/liferaft-preinit`, dual-RP1 `rpi-6.18.y` on
  RPi 5) with live REST API (`https-mtls` in prod, dev SSH in dev) and valid ELF
  `/proc/vmcore` after panic (`crashkernel=384M` floor / `512M` live fleet
  default on both `x86_64` and Raspberry Pi 5, verified live on physical
  ThinkPad T490s and `6.18.65-talos` RPi 5).
- Declarative LVM template: inspect, plan, apply, OS positioning, safe resize,
  and a Talos hybrid GPT+LVM layout.
- `dd`-able USB / microSD bootstrap media that destructively installs onto an
  internal NVMe disk (Enter guard or unattended), then cold-boots from NVMe.
  Wired and Wi-Fi bootstrap (`x86_64`), key-only SSH, and prod mTLS PKI
  staging are included.
- Versioned REST API (`api/v1/openapi.yaml`) with typed errors, bounded
  concurrency, and OU RBAC (`readonly`, `bmc-automation`, `admin`).
- Boot policy: persistent `/liferaft/boot-config.json`, fast Smee `allowPXE`
  probe, 30s interruptible local-boot countdown, Ed25519 + SHA-256 verified
  local boot target (`LIFERAFT-BOOT`, including optional `dtb`), and
  `POST /v1/power/reset`.
- Dedicated Ed25519 / SHA-256 verified in-place UKI upgrade and rollback
  (`liferaft-uki-upgrade` static musl CLI / `FROM scratch` OCI image for
  zero-downtime Talos Kubernetes Jobs + `OU=admin` `POST /v1/uki/upgrade` and
  `POST /v1/uki/rollback` mTLS endpoints; see
  [UKI upgrade runbook](doc/runbooks/uki-upgrade.md)).

## Not done yet

- CAPI + Tinkerbell + Talos BMC surface and cold-start design (`liferaft-arch-capi`).
- Native CaptainOS / `tink-agent` compatibility investigation (`liferaft-native-tink-agent`).
- Promoting proposed ADR-0001 and ADR-0002, and writing the Phase 1 plan.
- Operator CLI (`liferaft-ctl`).
- Controller check-in boot mode (`liferaft-controller`, not started).
- Crash-dump upload to `liferaft-crash-analyzer` (`liferaft-crash-upload`, not started).
- USB pre-flight network/hardware discovery that can refuse to flash (`liferaft-usb-preflight`).

## Lifecycle Model

```text
Power-on / Reboot (UEFI, GRUB-less: amd64 / arm64)
       │
       ▼
 liferaft UKI (Rust) ◄──────────────────────────┐
 (REST API in prod · SSH in dev)                │
   │                                            │
   ├─► generic LVM template                     │ crash kernel (kexec -p)
   │   (partition, position OS, resize)         │ on main-OS kernel panic
   │                                            │
   ├─► Smee allowPXE probe, or                 │
   │   verified local boot target               │
   │                                            │
   └─► kexec into any compatible Linux ─────────┘
       (e.g. Talos Linux → CAPI / Tinkerbell self-managed cluster)
```

## Quick Start (QEMU UEFI Virtual Target)

```bash
# Rust workspace unit tests, lints & factory-gate R1 verification
make test-unit
make lint
make verify

# E2E EFI-only GRUB-less boot -> iPXE -> kexec (aarch64 or x86_64)
make test-qemu-generic    ARCH=aarch64
make test-qemu-talos      ARCH=aarch64
make test-qemu-bootloader ARCH=aarch64
make test-qemu-prod-mtls  ARCH=aarch64

# E2E Ed25519/SHA-256 verified UKI upgrade & rollback + static musl CLI build
make build-upgrader        ARCH=aarch64
make test-qemu-uki-upgrade ARCH=aarch64

# E2E panic-to-liferaft crash-kernel recovery (aarch64 or x86_64)
make test-qemu-crash-generic ARCH=aarch64 CRASHKERNEL=256M
make test-qemu-crash-talos   ARCH=x86_64  CRASHKERNEL=128M

# E2E generic LVM provisioning, OS positioning, resize & Talos hybrid GPT+LVM
make test-qemu-lvm ARCH=aarch64
make test-qemu-lvm ARCH=x86_64

# Build & E2E-verify the dd-able bare-metal USB bootstrap stick (USB + NVMe + e1000e)
make build-usb     ARCH=x86_64
make test-qemu-usb ARCH=x86_64
```

## Repository layout

| Path | What it is |
|---|---|
| `crates/liferaft-core` | Boot, storage, ESP, FDT/DTB, UKI upgrade, iPXE, and `kexec` library |
| `crates/liferaft-agent` | UKI daemon: init, SNTP/mTLS networking, REST API |
| `crates/liferaft-crashloader` | PID 1 `rdinit` that arms the crash kernel before the target OS locks down `CAP_SYS_BOOT` |
| `crates/liferaft-uki-upgrade` | Static musl CLI (`inspect`, `apply`, `rollback`, `sign`) for verified ESP UKI upgrades from running OSes |
| `api/v1/` | OpenAPI spec, JSON Schemas, fixtures |
| `scripts/`, `tools/builder/`, `tools/upgrader/` | UKI, ESP, USB, and `FROM scratch` upgrader OCI image builds, plus QEMU E2E harnesses |
| `ci/` | Isolated Linux container `factory-gate` R2 verification |
| `doc/` | Design wiki (start at [doc/index.md](doc/index.md)) |

Runtime names: `LIFERAFT_*` env vars, `liferaft.*` kernel
cmdline, `/etc/liferaft`, ESP `/liferaft/`, `EFI/Linux/liferaft-*.efi`, and
partition labels `LIFERAFT-BOOT`, `LIFERAFT-USB`, `LIFERAFTESP`.

## Documentation

Design and status live in the wiki under [`doc/`](doc/index.md):

- [Overview](doc/overview.md) — architecture synthesis and hardware targets
- [Goals](doc/goals.md) — north star and what this cycle still owes
- [Status](doc/status.md) — snapshot cross-linked to `bd` (`liferaft-` prefix)
- [Decisions](doc/decisions/README.md) — accepted `ADR-0003` (`arm64` / RPi 5) and proposed `ADR-0001`, `ADR-0002`
- [Considerations](doc/considerations/boot-crash-and-capi-risks.md) — resolved spikes and open risks
- [System Architecture](doc/architecture/system-overview.md), [`arm64` / RPi 5 Boot & FDT `kexec`](doc/architecture/arm64-kexec-and-fdt.md), and [Control Plane](doc/architecture/control-plane.md) — topology, working `arm64` boot path, crates, profiles, REST API. The control-plane page still shows `liferaft-proto` and `liferaft-ctl` as the target shape; neither crate exists yet.
- [QEMU UEFI and `kexec` spike](doc/development/2026-12-06-qemu-kexec-spike.md)
- [Crash-kernel recovery spike](doc/development/2026-12-07-crashkernel-spike.md)
- [LVM storage template spike](doc/development/2026-12-07-lvm-storage-spike.md)
- [Raspberry Pi 5 UEFI bring-up spike](doc/development/2026-12-10-rpi5-uefi-spike.md) and [RPi 5 -> Talos v1.14.7 `kexec` investigation](doc/development/2026-12-10-rpi5-talos-kexec-investigation.md)
- [UKI upgrade runbook](doc/runbooks/uki-upgrade.md), [USB image build](doc/runbooks/build-usb-image.md), and [USB bootstrap](doc/runbooks/usb-bootstrap.md)
- [Workspace coverage baseline](doc/benchmarks/2026-12-11-coverage-baseline.md) and [Ecosystem analysis](doc/development/2026-12-06-ecosystem-analysis.md)
- [AGENTS.md](AGENTS.md) and [AGENTS.engineering.md](AGENTS.engineering.md) — workflow, `bd`, `factory-gate`, and wiki conventions
