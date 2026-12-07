# ADR-0002: EFI-Only GRUB-less OS-Agnostic Boot and LVM Storage

## Status

Proposed

## Date

2026-12-06

## Context

The initial `soft-bmc` brief framed `kexec` primarily around Talos Linux and
left bootloader diversity (UEFI vs legacy BIOS vs Pi EEPROM) and disk layout
orchestration open. As the design matured, three clarifying requirements emerged:

1. **OS-agnostic iPXE fronting:** `soft-bmc` should front iPXE and `kexec` into
   **any compatible Linux** delivered by an iPXE server, rather than coupling
   its boot engine solely to Talos Linux.
2. **EFI-only, GRUB-less boot paths:** Supporting legacy BIOS, MBR chainloading,
   and GRUB configuration parsing adds major complexity and hardware-specific
   failure modes across a heterogeneous fleet.
3. **Declarative LVM disk management in the UKI:** Rather than relying on every
   target OS installer to partition disks inconsistently (or requiring a heavy
   Docker-based HookOS workflow just to lay out partitions), `soft-bmc` itself
   needs to partition drives into LVM, position the main OS, and resize
   partitions/LVs when required using a **generic LVM partitioning template**.

## Decision

1. **Standardize on EFI-only, GRUB-less boot paths.** All managed nodes boot
   via UEFI directly into the `soft-bmc` UKI (or via `systemd-boot` / UEFI boot
   entries) and transition into target Linux kernels via `kexec_file_load` or
   UEFI `BootNext` without GRUB or legacy BIOS paths.
2. **Keep iPXE fronting and `kexec` OS-agnostic.** `soft-bmc` implements a
   generic iPXE/HTTP client capable of booting any compatible Linux kernel +
   initramfs + cmdline served by Tinkerbell Smee or another iPXE server (with
   Talos Linux targeted as a first-class example Kubernetes node OS, not a
   hardcoded requirement).
3. **Own drive partitioning, OS positioning, and resizing via a generic LVM
   partitioning template.** `soft-bmc` accepts a declarative LVM layout
   template (GPT ESP + LVM PV/VG/LV definitions, sizing rules, resize policy,
   and OS target placement) and applies/verifies it before positioning or
   booting the target OS.

## Consequences

### Positive

- Eliminates GRUB config generation, BIOS/CSM boot paths, and MBR edge cases.
- Makes `soft-bmc` reusable for any Linux distribution (Talos, Debian, NixOS,
  Fedora CoreOS, rescue kernels) served via standard iPXE.
- Centralizes disk layout, ESP preservation (keeping `soft-bmc` UKI intact!),
  OS positioning, and partition/LV resizing inside one deterministic UKI step.

### Negative

- **Non-UEFI `arm64` SBC impact (e.g., Raspberry Pi 5):** Enforcing EFI-only
  requires running UEFI firmware on boards like Raspberry Pi 5 (our current
  initial `arm64` SBC test target, using `rpi5-uefi` EDK2 or U-Boot UEFI)
  rather than vendor-specific boot configs; NVMe/PCIe/Device Tree and OS
  compatibility are evaluated in `soft-bmc-arch-arm64`.
- **Initramfs storage tooling:** Including LVM/device-mapper support (`dm-mod`,
  `lvm2` or native `dm-ioctl`/GPT/filesystem resize tools) increases UKI size
  and must be budgeted carefully against `crashkernel=` RAM limits.

### Risks

- **Talos Linux + LVM interaction:** Talos Linux natively expects fixed GPT
  partitions (`EFI`, `BIOS`, `BOOT`, `META`, `STATE`, `EPHEMERAL`) and does not
  mount its own system partitions from LVM out of the box. Phase 0
  (`soft-bmc-arch-lvm`) must define how the generic LVM template handles both
  LVM-native Linux OSes and Talos Linux (for example: reserving the ESP +
  optional Talos raw/GPT region or exposing an LVM-backed secondary/data VG
  while supporting full LVM root/var/data layouts for generic Linux).
- **LA57 / 5-level paging:** `kexec`ing from `soft-bmc` into Talos on amd64
  requires disabling `CONFIG_X86_5LEVEL` / passing `no5lvl` (discovered in
  `boot-to-talos`).

## Alternatives Considered

- **Talos-only booter:** Simpler initially, but prevents using `soft-bmc` for
  generic Linux workloads, rescue systems, or other Kubernetes/bare-metal OSes.
- **GRUB / BIOS fallback support:** Broader legacy hardware support, but adds
  fragile bootloader state that contradicts the uniform UKI design.
- **Delegate all disk partitioning to Tinkerbell HookOS actions:** Works for
  initial provisioning, but requires booting a heavy Docker-based HookOS image
  and does not give `soft-bmc` self-contained ESP preservation or in-place
  resize capabilities.

## References

- [Krystian's Architectural Direction](../sources/2026-12-06-krystian-architecture-direction.md)
- [Ecosystem Analysis](../development/2026-12-06-ecosystem-analysis.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](../considerations/boot-crash-and-capi-risks.md)
- `bd` tasks: `soft-bmc-arch-kexec`, `soft-bmc-arch-lvm`, `soft-bmc-arch-arm64`
