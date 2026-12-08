# soft-bmc

A **Rust**-implemented, Unified Kernel Image (UKI) based software BMC subsystem
targeting **consumer-grade UEFI hardware without a built-in BMC or BIOS/UEFI
iPXE support**. Supporting
both **`amd64` (`x86_64`)** and **`arm64` (`aarch64`)** architectures (with
Raspberry Pi 5 currently optimized as an initial `arm64` test platform),
`soft-bmc` delivers a modern **EFI + iPXE only** (GRUB-less) boot solution:
it acts as the uniform initial boot target, handles **LVM drive partitioning,
OS positioning, and resizing** via a generic template, fronts iPXE to `kexec`
into **any compatible Linux** served by an iPXE server (with **Talos Linux**
targeted as a first-class example Kubernetes node OS), and registers itself as
the Linux **crash kernel** (`kexec -p`) so that a main-OS kernel panic returns
control directly to `soft-bmc`.

We use **SSH** in dev mode by default and an authenticated **REST API** (with a
dedicated CLI client) in production by default, following the Talos pattern.

A primary reference use case is a **self-managing bare-metal Kubernetes
cluster** driven by **Cluster API (CAPI)** with the **Tinkerbell**
infrastructure provider (`CAPT`) and a declarative node OS such as **Talos
Linux**, where CAPI resources reside on the cluster itself across mixed `amd64`
and `arm64` UEFI hardware.

## Lifecycle Model

```text
Power-on / Reboot (UEFI, GRUB-less: amd64 / arm64)
       │
       ▼
 soft-bmc UKI (Rust) ◄──────────────────────────┐
 (REST API + CLI in prod · SSH in dev)          │
   │                                            │
   ├─► generic LVM template                     │ crash kernel (kexec -p)
   │   (partition, position OS, resize)         │ on main-OS kernel panic
   │                                            │
   ├─► front iPXE / Tinkerbell boot             │
   │   or direct HTTPS fetch                    │
   │                                            │
   └─► kexec into any compatible Linux ─────────┘
       (e.g. Talos Linux → CAPI / Tinkerbell self-managed cluster)
```

## Quick Start (QEMU UEFI Virtual Target)

```bash
# Rust workspace unit tests & lints
make test-unit
make lint

# E2E EFI-only GRUB-less boot -> iPXE -> kexec (aarch64 or x86_64)
make test-qemu-generic ARCH=aarch64
make test-qemu-talos   ARCH=aarch64

# E2E panic-to-soft-bmc crash-kernel recovery (aarch64 or x86_64)
make test-qemu-crash-generic ARCH=aarch64 CRASHKERNEL=256M
make test-qemu-crash-talos   ARCH=x86_64  CRASHKERNEL=128M

# E2E generic LVM provisioning, OS positioning, resize & Talos hybrid GPT+LVM
make test-qemu-lvm ARCH=aarch64
make test-qemu-lvm ARCH=x86_64

# Build & E2E-verify the dd-able bare-metal USB bootstrap stick (USB + NVMe + e1000e)
make build-usb     ARCH=x86_64
make test-qemu-usb ARCH=x86_64
```

## Documentation

This repository maintains its design and knowledge base as a development-focused
LLM Wiki under [`doc/`](doc/index.md):

- [Overview](doc/overview.md) — architecture synthesis and supported hardware targets
- [Goals](doc/goals.md) — north star and current-cycle milestones
- [Status](doc/status.md) — current snapshot (cross-linked with `bd`)
- [Decisions](doc/decisions/README.md) — ADRs (`ADR-0001`, `ADR-0002`)
- [Considerations](doc/considerations/boot-crash-and-capi-risks.md) — open architectural risks and Phase 0 spikes
- [System Architecture](doc/architecture/system-overview.md) & [Control Plane](doc/architecture/control-plane.md) — topology, Rust crates, dev/prod profiles, REST API + `soft-bmc-ctl`
- [QEMU UEFI & `kexec` Spike](doc/development/2026-12-06-qemu-kexec-spike.md) — E2E EFI-only iPXE/`kexec` results (`aarch64` & `x86_64`)
- [Crash-Kernel Recovery Spike](doc/development/2026-12-07-crashkernel-spike.md) — `rdinit` pre-init `KEXEC_FILE_ON_CRASH` and `crashkernel=` RAM sweep
- [LVM Storage Template Spike](doc/development/2026-12-07-lvm-storage-spike.md) — declarative LVM engine, OS positioning, safe resize & Talos hybrid GPT+LVM
- [Bare-Metal USB Bootstrap Runbook](doc/runbooks/usb-bootstrap.md) — build, customize, `dd`-flash, and verify the bare-metal USB bootstrap stick
- [Ecosystem Analysis](doc/development/2026-12-06-ecosystem-analysis.md) — code-level review of 10 related open-source projects
- [AGENTS.md](AGENTS.md) — workflow, issue tracking (`bd`), and wiki conventions
