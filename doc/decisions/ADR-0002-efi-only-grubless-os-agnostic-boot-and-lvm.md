# ADR-0002: EFI-Only GRUB-less OS-Agnostic Boot and LVM Storage

## Status

Proposed

## Date

2026-12-06

## Context

The initial `liferaft` brief framed `kexec` primarily around Talos Linux and
left bootloader diversity (UEFI vs legacy BIOS vs Pi EEPROM) and disk layout
orchestration open. As the design matured, three clarifying requirements emerged:

1. **OS-agnostic iPXE fronting:** `liferaft` should front iPXE and `kexec` into
   **any compatible Linux** delivered by an iPXE server, rather than coupling
   its boot engine solely to Talos Linux.
2. **EFI-only, GRUB-less boot paths:** Supporting legacy BIOS, MBR chainloading,
   and GRUB configuration parsing adds major complexity and hardware-specific
   failure modes across a heterogeneous fleet.
3. **Declarative LVM disk management in the UKI:** Rather than relying on every
   target OS installer to partition disks inconsistently (or requiring a heavy
   Docker-based HookOS workflow just to lay out partitions), `liferaft` itself
   needs to partition drives into LVM, position the main OS, and resize
   partitions/LVs when required using a **generic LVM partitioning template**.

## Decision

1. **Standardize on EFI-only, GRUB-less boot paths.** All managed nodes boot
   via UEFI directly into the `liferaft` UKI (or via `systemd-boot` / UEFI boot
   entries) and transition into target Linux kernels via `kexec_file_load` or
   UEFI `BootNext` without GRUB or legacy BIOS paths.
2. **Keep iPXE fronting and `kexec` OS-agnostic.** `liferaft` implements a
   generic iPXE/HTTP client capable of booting any compatible Linux kernel +
   initramfs + cmdline served by Tinkerbell Smee or another iPXE server (with
   Talos Linux targeted as a first-class example Kubernetes node OS, not a
   hardcoded requirement).
3. **Own drive partitioning, OS positioning, and resizing via a generic LVM
   partitioning template.** `liferaft` accepts a declarative LVM layout
   template (GPT ESP + LVM PV/VG/LV definitions, sizing rules, resize policy,
   and OS target placement) and applies/verifies it before positioning or
   booting the target OS.

## Consequences

### Positive

- Eliminates GRUB config generation, BIOS/CSM boot paths, and MBR edge cases.
- Makes `liferaft` reusable for any Linux distribution (Talos, Debian, NixOS,
  Fedora CoreOS, rescue kernels) served via standard iPXE.
- Centralizes disk layout, ESP preservation (keeping `liferaft` UKI intact!),
  OS positioning, and partition/LV resizing inside one deterministic UKI step.

### Negative

- **Non-UEFI `arm64` SBC impact (e.g., Raspberry Pi 5):** Enforcing EFI-only
  requires running UEFI firmware on boards like Raspberry Pi 5 (our current
  initial `arm64` SBC test target, using an active EDK2 `rpi5-uefi` fork such
  as `farjanatech/rpi5-uefi` or U-Boot UEFI) rather than vendor-specific boot
  configs; NVMe/PCIe/Device Tree, BCM2712 C1/D0 silicon, and OS compatibility
  are evaluated in `liferaft-arch-arm64`.
- **Initramfs storage tooling:** Including LVM/device-mapper support (`dm-mod`,
  `lvm2`, `sgdisk`, and filesystem resize tools) increases UKI size and must
  be budgeted carefully against `crashkernel=` RAM limits.

### Risks

- **Talos Linux + LVM interaction:** Talos Linux keeps its own system
  partitions (`EFI`, `BIOS`, `BOOT`, `META`, `STATE`, `EPHEMERAL`) on fixed
  GPT partitions; Talos `v1.14+` adds declarative `LVMVolumeGroupConfig` and
  `LVMLogicalVolumeConfig` for user/data volumes, but its reconciliation is
  additive-only (shrinking errors out). The generic LVM template handles both
  full-LVM layouts for generic Linux and hybrid GPT + LVM layouts for Talos
  (preserving the ESP, bounding Talos GPT system partitions, and provisioning
  or resizing LVM data VGs that Talos can consume via `UserVolumeConfig`).
- **LA57 / 5-level paging:** `kexec`ing from an `amd64` host running 5-level
  paging into a 4-level-paging target kernel (such as Talos `<= v1.11` on Linux
  6.12 or custom 4-level kernels; Talos `v1.12+` on Linux 6.18 enables
  `CONFIG_PGTABLE_LEVELS=5`) triple-faults, so `liferaft`'s `x86_64` UKI
  passes `no5lvl`.

## Alternatives Considered

- **Talos-only booter:** Simpler initially, but prevents using `liferaft` for
  generic Linux workloads, rescue systems, or other Kubernetes/bare-metal OSes.
- **GRUB / BIOS fallback support:** Broader legacy hardware support, but adds
  fragile bootloader state that contradicts the uniform UKI design.
- **Delegate all disk partitioning to Tinkerbell workflow OS actions (HookOS /
  Captain):** Works for initial provisioning, but requires booting a separate
  workflow image and does not give `liferaft` self-contained ESP preservation
  or in-place resize capabilities.

## References

- [Architectural Direction](../sources/2026-12-06-architecture-direction.md)
- [Ecosystem Analysis](../development/2026-12-06-ecosystem-analysis.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](../considerations/boot-crash-and-capi-risks.md)
- `bd` tasks: `liferaft-arch-kexec`, `liferaft-arch-lvm`, `liferaft-arch-arm64`
