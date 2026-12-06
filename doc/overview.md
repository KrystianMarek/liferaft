# Overview

The synthesis front page of the `soft-bmc` wiki. Kept current as architecture
spikes land and decisions are promoted to ADRs.

## What This Is

**soft-bmc** is a **Rust**-implemented, Unified Kernel Image (UKI) based
software BMC subsystem for consumer-grade bare-metal Kubernetes hardware that
lacks IPMI/Redfish BMCs. Inspired by the signed SSH + self-flashing UKI
architecture built in `claras-laptop` (`ADR-0008` / `ADR-0009`), `soft-bmc`
adapts and generalizes the concept for a heterogeneous homelab fleet:

- **EFI-only, GRUB-less initial boot target:** Every node boots directly via
  UEFI into the `soft-bmc` UKI (no legacy BIOS, no GRUB), providing a uniform,
  hardware-independent pre-OS environment.
- **Talos-style dev vs production access profiles:** Dev builds include SSH
  access for rapid bring-up and debugging; production builds omit SSH and any
  web UI, exposing an authenticated **REST API** operated via a **dedicated CLI
  client** (plus Redfish/BMC surface). See
  [ADR-0001](decisions/ADR-0001-rust-implementation-and-access-profiles.md).
- **OS-agnostic iPXE fronting & `kexec`:** Rather than fighting per-vendor BIOS
  menus, flaky NIC PXE ROMs, or manual iKVM navigation, `soft-bmc` fronts iPXE
  / network provisioning and `kexec`s cleanly into **any compatible Linux**
  provided by the iPXE server (**Talos Linux** is the default cluster OS, not a
  hardcoded assumption).
- **Drive partitioning, OS positioning & LVM resizing:** `soft-bmc` manages
  local disk layout using a **generic LVM partitioning template** to partition
  drives into LVM, preserve the ESP (`soft-bmc` UKI), position the main OS, and
  resize partitions/LVs as needed. See
  [ADR-0002](decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md).
- **Crash-kernel recovery loop:** Once the target OS is running, `soft-bmc` is
  loaded as the Linux crash kernel (`crashkernel=` + `kexec -p`). If the main
  OS kernel panics, the host switches straight back into `soft-bmc` (SSH in dev
  builds, REST API + CLI client in production builds) instead of hanging at a dead
  console.
- **Fleet-wide ambition:** Targets all homelab architectures on UEFI: x86_64
  UEFI mini-PCs/workstations, arm64 UEFI GPU nodes (DGX Spark), and Raspberry
  Pi 5 nodes (via UEFI firmware).
- **End-state platform:** Unlocks a **self-managing Kubernetes cluster** built
  with **Cluster API (CAPI)** + **Tinkerbell** (`CAPT`) + **Talos Linux**,
  where the CAPI and Tinkerbell control resources live on the cluster itself.

## High-Level Architecture

```text
                       ┌──────────────────────────────────────┐
                       │  Self-Managed Kubernetes Cluster     │
                       │  (Talos Linux + CAPI + CAPT/Tinkerbell)
                       └───────────────┬──────────────────────┘
                                       │ Redfish / Rufio RPC + iPXE/HTTP
                                       ▼
┌─────────────────────────────────────────────────────────────────────────┐
│ Bare-Metal Host (EFI-Only, GRUB-less: x86_64 / arm64 / RPi 5 UEFI)      │
│                                                                         │
│  UEFI ──► soft-bmc UKI (Rust: REST API + CLI in prod / SSH in dev)      │
│             │   │   ▲                                                   │
│             │   │   │ kexec -p (crash kernel on main-OS kernel panic)   │
│             │   ▼   │                                                   │
│             │  Generic LVM template (partition, position OS, resize)    │
│             ▼       │                                                   │
│           iPXE front / HTTP fetch ──► kexec ──► Any Compatible Linux    │
│                                                  (Talos default)        │
│                                                                         │
│  Out-of-band power complement: GL.iNet Comet X (ATX) / UniFi PoE / WoL  │
└─────────────────────────────────────────────────────────────────────────┘
```

## Target Hardware Fleet (from `home-lab`)

| Node Class | Architecture | Firmware | Notes |
|---|---|---|---|
| **QEMU virtual target** *(first test target)* | `aarch64` & `x86_64` | EDK2 UEFI (AAVMF/OVMF) | Primary dev/CI test target in our development and automated verification pipeline |
| `optiplex-zwr03`, `ms-a2-01/02` | x86_64 | UEFI | Primary amd64 validation targets (note LA57/`no5lvl` for Talos `kexec`) |
| `mind-pro` | x86_64 | UEFI | GPU passthrough host (RTX 5060 Ti); must preserve clean PCIe/IOMMU state |
| `spark-15e3`, `spark-f65e` | arm64 | UEFI | NVIDIA DGX Spark (GB10); requires arm64 kernel with GB10 drivers |
| `rpi5-nvme-01..03` | arm64 | UEFI on Pi 5 | Non-UEFI by default; Phase 0 spike evaluates `rpi5-uefi` EDK2 vs U-Boot UEFI to keep EFI-only uniformity |

## Current Boundaries

A UKI runs on the host CPU after firmware POST and therefore complements, rather
than physically replaces, out-of-band power hardware (GL.iNet Comet X ATX
boards, UniFi PoE switch ports, Wake-on-LAN) for cold power-on and dead-disk
recovery.

## Related

- [Initial Vision Source](sources/2026-12-06-krystian-initial-vision.md)
- [Architectural Direction Source](sources/2026-12-06-krystian-architecture-direction.md)
- [REST API + CLI Clarification](sources/2026-12-06-krystian-rest-api-cli-clarification.md)
- [System Architecture Overview](architecture/system-overview.md)
- [Control Plane Architecture](architecture/control-plane.md)
- [ADR-0001: Rust Implementation and Dev/Prod Access Profiles](decisions/ADR-0001-rust-implementation-and-access-profiles.md)
- [ADR-0002: EFI-Only GRUB-less OS-Agnostic Boot and LVM Storage](decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](considerations/boot-crash-and-capi-risks.md)
- [Ecosystem Analysis](development/2026-12-06-ecosystem-analysis.md)
- [Goals](goals.md) · [Status](status.md) · [Index](index.md) · [Log](log.md)
- [README.md](../README.md) · [AGENTS.md](../AGENTS.md)
