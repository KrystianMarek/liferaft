# Overview

The synthesis front page of the `soft-bmc` wiki. Kept current as architecture
spikes land and decisions are promoted to ADRs.

## What This Is

**soft-bmc** is a Unified Kernel Image (UKI) based software BMC subsystem for
consumer-grade bare-metal Kubernetes hardware that lacks IPMI/Redfish BMCs.
Inspired by the signed SSH + self-flashing UKI architecture built in
`claras-laptop` (`ADR-0008` / `ADR-0009`), `soft-bmc` adapts the concept for a
heterogeneous homelab cluster:

- **Initial boot target:** Every node boots into the `soft-bmc` UKI first,
  providing a uniform, hardware-independent pre-OS environment with remote SSH
  and programmatic control.
- **iPXE fronting & `kexec`:** Rather than fighting per-vendor BIOS menus,
  flaky NIC PXE ROMs, or manual iKVM navigation, `soft-bmc` fronts iPXE /
  network provisioning and transitions cleanly via `kexec` into the target OS
  (**Talos Linux** by default).
- **Crash-kernel recovery loop:** Once the target OS is running, `soft-bmc` is
  loaded as the Linux crash kernel (`crashkernel=` + `kexec -p`). If the main
  OS kernel panics, the host switches straight back into the SSH-accessible
  `soft-bmc` UKI instead of hanging at a dead console.
- **Fleet-wide ambition:** Ideally runs across all homelab architectures:
  x86_64 UEFI mini-PCs/workstations, arm64 UEFI GPU nodes (DGX Spark), and
  Raspberry Pi 5 nodes.
- **End-state platform:** Unlocks a **self-managing Kubernetes cluster** built
  with **Cluster API (CAPI)** + **Tinkerbell** (`CAPT`) + **Talos Linux**,
  where the CAPI and Tinkerbell control resources live on the cluster itself.

## High-Level Architecture

```text
                       ┌──────────────────────────────────────┐
                       │  Self-Managed Kubernetes Cluster     │
                       │  (Talos Linux + CAPI + CAPT/Tinkerbell)
                       └───────────────┬──────────────────────┘
                                       │ Redfish/BMC shim + iPXE/HTTP
                                       ▼
┌─────────────────────────────────────────────────────────────────────────┐
│ Bare-Metal Host (x86_64 UEFI / arm64 UEFI / RPi 5)                      │
│                                                                         │
│  Firmware ──► soft-bmc UKI (initial boot target, SSH + control API)     │
│                 │   ▲                                                   │
│                 │   │ kexec -p (crash kernel on main-OS kernel panic)   │
│                 ▼   │                                                   │
│               iPXE front / HTTP fetch ──► kexec ──► Talos Linux         │
│                                                                         │
│  Out-of-band power complement: GL.iNet Comet X (ATX) / UniFi PoE / WoL  │
└─────────────────────────────────────────────────────────────────────────┘
```

## Target Hardware Fleet (from `home-lab`)

| Node Class | Architecture | Firmware | Notes |
|---|---|---|---|
| `optiplex-zwr03`, `ms-a2-01/02` | x86_64 | UEFI | Primary amd64 validation targets |
| `mind-pro` | x86_64 | UEFI | GPU passthrough host (RTX 5060 Ti); must preserve clean PCIe/IOMMU state |
| `spark-15e3`, `spark-f65e` | arm64 | UEFI | NVIDIA DGX Spark (GB10); requires arm64 kernel with GB10 drivers |
| `rpi5-nvme-01..03` | arm64 | Pi EEPROM | Non-UEFI by default; Phase 0 spike evaluates UEFI vs shared-initramfs path |

## Current Boundaries

A UKI runs on the host CPU after firmware POST and therefore complements, rather
than physically replaces, out-of-band power hardware (GL.iNet Comet X ATX
boards, UniFi PoE switch ports, Wake-on-LAN) for cold power-on and dead-disk
recovery.

## Related

- [Initial Vision Source](sources/2026-12-06-krystian-initial-vision.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](considerations/boot-crash-and-capi-risks.md)
- [Goals](goals.md) · [Status](status.md) · [Index](index.md) · [Log](log.md)
- [README.md](../README.md) · [AGENTS.md](../AGENTS.md)
