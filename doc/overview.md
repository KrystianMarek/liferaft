# Overview

The synthesis front page of the `liferaft` wiki. Kept current as architecture
spikes land and decisions are promoted to ADRs.

## What This Is

**liferaft** is a **Rust**-implemented, Unified Kernel Image (UKI) based
software BMC subsystem targeting **consumer-grade `amd64` (`x86_64`) and
`arm64` (`aarch64`) UEFI hardware without a built-in BMC or BIOS/UEFI iPXE
support**. It delivers a modern
**EFI + iPXE only** (GRUB-less) boot and recovery layer:

- **EFI-only, GRUB-less initial boot target:** Every node boots directly via
  UEFI into the `liferaft` UKI (no legacy BIOS, no GRUB), providing a uniform,
  hardware-independent pre-OS environment.
- **Dev vs production access profiles (Talos pattern):** We use **SSH** in dev
  mode by default for rapid bring-up and debugging, and an authenticated
  **REST API** (with a **dedicated CLI client** and optional Redfish/BMC
  surface) in production by default. See
  [ADR-0001](decisions/ADR-0001-rust-implementation-and-access-profiles.md).
- **OS-agnostic iPXE fronting & `kexec`:** Rather than fighting per-vendor BIOS
  menus, flaky NIC PXE ROMs, or manual iKVM navigation, `liferaft` fronts iPXE
  / network provisioning and `kexec`s cleanly into **any compatible Linux**
  provided by an iPXE server (**Talos Linux** is targeted as our first-class
  example Kubernetes node OS, not a hardcoded assumption).
- **Drive partitioning, OS positioning & LVM resizing:** `liferaft` manages
  local disk layout using a **generic LVM partitioning template** to partition
  drives into LVM, preserve the ESP (`liferaft` UKI), position the main OS, and
  resize partitions/LVs as needed. See
  [ADR-0002](decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md).
- **Crash-kernel recovery loop:** Once the target OS is running, `liferaft` is
  loaded as the Linux crash kernel (`crashkernel=` + `kexec -p`). If the main
  OS kernel panics, the host switches straight back into `liferaft` (SSH by
  default in dev mode, REST API + CLI client by default in production) instead
  of hanging at a dead console.
- **Generic `amd64` and `arm64` UEFI coverage:** Targets standard `amd64`
  (`x86_64`) and `arm64` (`aarch64`) UEFI bare-metal nodes. Because we actively
  test on Raspberry Pi 5 for `arm64` SBC bring-up, we currently optimize for
  that platform alongside generic UEFI servers, mini-PCs, and workstations.
- **Reference Kubernetes platform:** Designed to unlock a **self-managing
  bare-metal Kubernetes cluster** (for example, **Cluster API (CAPI)** +
  **Tinkerbell** (`CAPT`) + **Talos Linux**), where cluster lifecycle resources
  reside on the cluster itself.

## High-Level Architecture

```text
                       ┌──────────────────────────────────────────┐
                       │  Self-Managed Bare-Metal K8s Cluster     │
                       │  (e.g. Talos Linux + CAPI + Tinkerbell)  │
                       └──────────────────┬───────────────────────┘
                                          │ Redfish / Rufio RPC + iPXE/HTTP
                                          ▼
┌─────────────────────────────────────────────────────────────────────────┐
│ Bare-Metal Host (EFI-Only, GRUB-less: amd64 / arm64 UEFI)               │
│                                                                         │
│  UEFI ──► liferaft UKI (Rust: REST API + CLI in prod / SSH in dev)      │
│             │   │   ▲                                                   │
│             │   │   │ kexec -p (crash kernel on main-OS kernel panic)   │
│             │   ▼   │                                                   │
│             │  Generic LVM template (partition, position OS, resize)    │
│             ▼       │                                                   │
│           iPXE front / HTTP fetch ──► kexec ──► Any Compatible Linux    │
│                                                  (e.g. Talos Linux)     │
│                                                                         │
│  Optional OOB power complement: ATX smart relay / PoE switch / WoL      │
└─────────────────────────────────────────────────────────────────────────┘
```

## Supported & Reference Hardware Targets

| Target Class | Architecture | Firmware | Notes |
|---|---|---|---|
| **QEMU virtual target** *(first test target)* | `aarch64` & `x86_64` | EDK2 UEFI (AAVMF/OVMF) | Primary dev/CI test target in our automated verification pipeline |
| **Generic `amd64` UEFI nodes** | `x86_64` | UEFI | Commodity servers, workstations, mini-PCs, and PCIe/GPU passthrough hosts (`no5lvl` for 4-level target kernels such as Talos `<= v1.11`); verified live on bare-metal ThinkPad T490s (prod mTLS UKI + Talos v1.14.7 + `crashkernel=512M`) and Minisforum MS-A2 (`ms-a2-02`, AMD Ryzen 9 9955HX, UART-less `ttyS0` PID 1 `EIO` immunity, Realtek RTL8125 2.5GbE + Intel `igc`/`i40e`, prod mTLS UKI) |
| **Generic `arm64` UEFI nodes** | `aarch64` | UEFI | Standard `arm64` UEFI servers, workstations, and edge appliances |
| **Raspberry Pi 5** *(initial `arm64` SBC reference target)* | `aarch64` | U-Boot `v2026.10` UEFI ([ADR-0003](decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md)) | Verified live on 16 GiB BCM2712 D0 + NVMe HAT: SD-less NVMe cold boot, prod mTLS UKI with RTC-less SNTP/clock-floor hardening, native `SYS_kexec_load` + FDT merge + UEFI/SMBIOS + KASLR + live RP1 `ttyAMA0` console into Talos v1.14.7, zero-downtime `liferaft-uki-upgrade`, and `crashkernel=512M` recovery |

## Current Boundaries

A UKI runs on the host CPU after firmware POST and therefore complements, rather
than physically replaces, external out-of-band power hardware (ATX power-switch
boards, managed PoE switch ports, smart PDUs, or Wake-on-LAN) for cold power-on
and dead-disk recovery.

## Related

- [System Architecture Overview](architecture/system-overview.md)
- [`arm64` / Raspberry Pi 5 End-to-End Boot, FDT Merge & Native `SYS_kexec_load`](architecture/arm64-kexec-and-fdt.md)
- [Control Plane Architecture](architecture/control-plane.md)
- [ADR-0001: Rust Implementation and Dev/Prod Access Profiles](decisions/ADR-0001-rust-implementation-and-access-profiles.md)
- [ADR-0002: EFI-Only GRUB-less OS-Agnostic Boot and LVM Storage](decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
- [ADR-0003: `arm64` UEFI Firmware, Kernel, and Raspberry Pi 5 Boot Strategy](decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](considerations/boot-crash-and-capi-risks.md)
- [Ecosystem Analysis](development/2026-12-06-ecosystem-analysis.md)
- [Goals](goals.md) · [Status](status.md) · [Index](index.md) · [Log](log.md)
- [README.md](../README.md) · [AGENTS.md](../AGENTS.md)
