# System Architecture: `liferaft` Overview

## Purpose

This document defines the end-to-end architecture of `liferaft`
(`liferaft-arch`): how a **Rust**-implemented Unified Kernel Image (UKI) acts as
the uniform EFI-only, GRUB-less initial boot target for `amd64` and `arm64`
UEFI bare-metal hosts, manages local LVM disk layouts, fronts OS-agnostic
iPXE/`kexec` provisioning, doubles as the Linux crash kernel (`kexec -p`), and
integrates with self-managing Cluster API (CAPI) + Tinkerbell (`CAPT` /
`Smee` / `Rufio`).

## Context

Commodity and edge bare-metal hosts (`amd64` servers/workstations/mini-PCs and
`arm64` UEFI systems, with Raspberry Pi 5 currently optimized as an initial
`arm64` SBC test target) often lack uniform IPMI/Redfish BMCs. `liferaft`
provides a consistent, host-resident software BMC layer on every node's UEFI
System Partition (ESP), optionally paired with external out-of-band power
hardware (ATX relay boards, managed PoE switch ports, smart PDUs, or
Wake-on-LAN) for cold power-on and hard resets.

## End-to-End Fleet & Control-Plane Topology

```mermaid
flowchart TB
    subgraph K8S["Self-Managed K8s Cluster (Talos + CAPI)"]
        CAPI["CAPI + CABPT/CACPPT"]
        CAPT["CAPT Provider"]
        TINK["Tinkerbell Tink + Smee"]
        RUFIO["Tinkerbell Rufio BMC"]
        CAPI --> CAPT
        CAPT --> TINK
        CAPT --> RUFIO
    end

    OP["Operator: liferaft-ctl CLI"]

    subgraph OOB["Out-of-Band Power Layer"]
        SHIM["BMC Bridge / Redfish Shim"]
        PWR["ATX Relay / PoE / PDU / WoL"]
        SHIM --> PWR
    end

    subgraph NODE["Bare-Metal Host (EFI-Only, GRUB-less)"]
        UEFI["UEFI + systemd-boot"]
        subgraph ESP["GPT ESP (FAT32, 1 GiB)"]
            UKI_A["liferaft UKI Slot A"]
            UKI_B["liferaft UKI Slot B"]
        end
        subgraph RUNTIME["Host CPU Runtime"]
            AGENT["liferaft-agent (Rust)"]
            TARGET["Target Linux OS (Talos / Any)"]
            CRASH["Reserved crashkernel RAM"]
        end
        subgraph DISK["Local NVMe / Disk"]
            LVM["LVM PV / VG / LVs"]
        end
        UEFI --> UKI_A
        UEFI -. fallback .-> UKI_B
        UKI_A --> AGENT
        AGENT -- "partition / resize" --> LVM
        AGENT -- "kexec_file_load + preinit overlay" --> TARGET
        TARGET -- "PID 1 preinit arms KEXEC_FILE_ON_CRASH" --> CRASH
        TARGET -. "kernel panic" .-> CRASH
        CRASH -. "boot crash UKI" .-> AGENT
    end

    RUFIO -- "Redfish / Rufio RPC" --> SHIM
    SHIM -- "mTLS REST API" --> AGENT
    OP -- "mTLS REST API (prod) / SSH (dev)" --> AGENT
    TINK -- "iPXE Script + Kernel/Initrd (HTTP)" --> AGENT
    PWR -. "cold power / hard reset" .-> NODE
```

## Node Lifecycle State Machine

```mermaid
stateDiagram-v2
    [*] --> UEFI_Boot: Power-on / Reset
    UEFI_Boot --> Liferaft_Init: systemd-boot loads liferaft UKI
    Liferaft_Init --> DetectMode: Network up (DHCP + static fallback)

    state DetectMode <<choice>>
    DetectMode --> CrashRecovery: /proc/vmcore or crash cmdline
    DetectMode --> ControlWait: Normal boot

    CrashRecovery --> CollectDiag: Capture vmcore summary, pstore, dmesg
    CollectDiag --> ControlWait: Expose crash report via REST API

    ControlWait --> ApplyStorage: LVM template requested (API / workflow)
    ApplyStorage --> ControlWait: ESP preserved, PV/VG/LV ready

    ControlWait --> FetchIPXE: Auto-boot timer or API/Rufio trigger
    FetchIPXE --> KexecLoad: Parse iPXE, stream kernel + initrd(s) to memfd
    FetchIPXE --> ControlWait: Network / iPXE error (stay reachable)

    KexecLoad --> TargetOS: SYS_kexec_file_load + LINUX_REBOOT_CMD_KEXEC
    TargetOS --> TargetArmed: crashloader arms ESP UKI via kexec -p

    TargetArmed --> CrashRecovery: Main OS kernel panic
    TargetArmed --> UEFI_Boot: Planned reboot / OOB reset
```

## Provisioning & Crash-Recovery Sequence

```mermaid
sequenceDiagram
    participant CAPI as CAPI / CAPT
    participant Rufio as Rufio + BMC Bridge
    participant Smee as Tinkerbell Smee
    participant UKI as liferaft UKI (Node)
    participant OS as Target Linux (e.g. Talos)
    participant CLI as liferaft-ctl (Operator)

    Note over CAPI,OS: Flow A — Automated Provisioning via iPXE + kexec
    CAPI->>Rufio: Reconcile Machine (set netboot + reset)
    Rufio->>UKI: REST/Redfish: SetBootOverride(Pxe, Once) + Reset
    Note right of Rufio: If node is off/wedged, fallback to OOB power (ATX/PoE/PDU/WoL)
    UKI->>Smee: GET /<mac>/auto.ipxe (HTTP/HTTPS)
    Smee-->>UKI: #!ipxe script (kernel, initrd, bootstrap, cmdline)
    UKI->>UKI: Optional LVM template apply / resize
    UKI->>Smee: Stream kernel + initrd(s) into memfd
    UKI->>OS: kexec_file_load (+ /liferaft-preinit & ESP UKI overlay)
    OS->>OS: PID 1 preinit arms KEXEC_FILE_ON_CRASH, frees overlay, execv(/init)
    OS->>OS: Main OS boots (Talos machined drops CAP_SYS_BOOT, locking crash kernel)

    Note over UKI,CLI: Flow B — Main-OS Kernel Panic Recovery
    OS--xUKI: Kernel panic jumps into reserved crashkernel= RAM
    UKI->>UKI: Detect crash mode; snapshot dmesg / pstore / vmcore
    UKI-->>CLI: Reachable via mTLS REST API (no cluster dependency)
    CLI->>UKI: liferaft-ctl status / crash report / dmesg
    CLI->>UKI: liferaft-ctl boot ipxe (or kexec / reboot)
```

## EFI-Only, GRUB-less Storage & Boot Layout

Following a lean UEFI-only boot pattern, `systemd-boot` reads only the FAT32
ESP and never touches LVM or ext4:

```mermaid
flowchart LR
    subgraph GPT["GPT Disk (NVMe / SATA)"]
        subgraph P1["Partition 1: ESP (1 GiB, FAT32)"]
            SDBOOT["EFI/systemd/systemd-boot*.efi"]
            LOADER["loader/loader.conf"]
            UKIA["EFI/Linux/liferaft-a+3.efi"]
            UKIB["EFI/Linux/liferaft-b+3.efi"]
            CFG["liferaft/node.toml + certs"]
        end
        subgraph P2["Partition 2+: Managed by Generic LVM Template"]
            subgraph GEN["Profile 1: Generic Linux (Full LVM)"]
                PV1["LVM PV -> VG vg_sys"]
                LV_ROOT["LV root (resizable)"]
                LV_VAR["LV var (resizable)"]
                LV_DATA["LV data (%FREE)"]
                PV1 --> LV_ROOT
                PV1 --> LV_VAR
                PV1 --> LV_DATA
            end
            subgraph TALOS["Profile 2: Talos Hybrid (Phase 0 Spike)"]
                TGPT["Talos GPT: META / STATE / EPHEMERAL"]
                TPV["Optional LVM PV -> VG vg_data"]
            end
        end
    end
```

Key invariants enforced across all templates:

1. **ESP immutability by default:** `liferaft` never wipes Partition 1 (ESP)
   during OS reprovisioning, guaranteeing `liferaft` survives bad OS installs.
2. **A/B UKI boot counting:** `systemd-boot` counts attempts (`+3`) on
   `liferaft-a` and falls back automatically to `liferaft-b` if a UKI upgrade
   fails to reach ready state.
3. **No GRUB / no legacy BIOS:** All nodes boot UEFI Type #2 UKIs directly;
   installed Linux OSes are entered via `kexec_file_load` or UEFI `BootNext`.

## Subsystem Boundaries

| Subsystem | Owner / Location | Primary Responsibility | Phase 0 Ticket |
|---|---|---|---|
| Control Plane & Profiles | [control-plane.md](control-plane.md) | Rust workspace, dev SSH vs prod REST API + `liferaft-ctl`, mTLS, UKI build, RAM budget | `liferaft-arch-control` (done) |
| iPXE Fronting & `kexec` | `liferaft-core` (`ipxe`, `kexec`, `fdt`) | Smee-compatible iPXE evaluator, `SYS_kexec_file_load` (ACPI/no-DTB), native `arm64` `SYS_kexec_load` + live FDT merge + RP1 SBSA UART rewrite (per-target DTB), `no5lvl` guard | `liferaft-arch-kexec`, `liferaft-per-target-dtb`, `liferaft-rpi5-talos-kexec` (done — [QEMU report](../development/2026-12-06-qemu-kexec-spike.md), [arm64 arch](arm64-kexec-and-fdt.md)) |
| Crash-Kernel Loop | `liferaft-crashloader` + `liferaft-agent` | PE/UKI & `EFI_ZBOOT` extraction, PID 1 `rdinit` pre-init `KEXEC_FILE_ON_CRASH`, crash diagnostics | `liferaft-arch-crashkernel` (done — [report](../development/2026-12-07-crashkernel-spike.md)) |
| Storage & LVM Engine | `liferaft-core` (`storage`) | Generic LVM template parser, ESP protection, PV/VG/LV creation, resize, OS positioning, Talos hybrid GPT+LVM | `liferaft-arch-lvm` (done — [report](../development/2026-12-07-lvm-storage-spike.md)) |
| Multi-Arch UEFI | Build pipeline + kernel config + U-Boot | Generic `amd64` & `arm64` UEFI support, plus RPi 5 U-Boot `v2026.10` UEFI + NVMe + `rpi-6.12.y` 4K UKI verified into Talos v1.14.7 | `liferaft-arch-arm64` (done — [ADR-0003](../decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md), [arm64 arch](arm64-kexec-and-fdt.md)) |
| CAPI / Tinkerbell Bridge | Redfish shim or Rufio `rpc` adapter | Translates Rufio BMC operations to `liferaft` REST API + out-of-band power fallback | `liferaft-arch-capi` |

## References

- [Control Plane Architecture](control-plane.md)
- [`arm64` / Raspberry Pi 5 End-to-End Boot, FDT Merge & Native `SYS_kexec_load`](arm64-kexec-and-fdt.md)
- [ADR-0001: Rust Implementation and Dev/Prod Access Profiles](../decisions/ADR-0001-rust-implementation-and-access-profiles.md)
- [ADR-0002: EFI-Only GRUB-less OS-Agnostic Boot and LVM Storage](../decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
- [ADR-0003: `arm64` UEFI Firmware, Kernel, and Raspberry Pi 5 Boot Strategy](../decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](../considerations/boot-crash-and-capi-risks.md)
- [Ecosystem Analysis](../development/2026-12-06-ecosystem-analysis.md)
- [Overview](../overview.md)
