# Source: Architectural Direction for `soft-bmc`

- **Date:** 2026-12-06
- **Origin:** Follow-up architectural direction (sanitized for public publication)
- **Status:** Founding requirements source

## Key Requirements Captured

1. **OS-agnostic iPXE fronting:** Front iPXE and `kexec` into **any compatible
   Linux** served by an iPXE server (with Talos Linux targeted as a first-class
   example Kubernetes node OS, not a hardcoded assumption in `soft-bmc`).
2. **Modern boot solution — EFI + iPXE only (GRUB-less):** Target UEFI
   exclusively; eliminate legacy BIOS and GRUB from the boot chain.
3. **Storage & LVM management in UKI:** `soft-bmc` handles drive partitioning
   into LVM, positioning the main OS, and resizing partitions/LVs as needed via
   a **generic LVM partitioning template**.
4. **Access profiles (Talos pattern):** Default to SSH in **dev mode** and an
   authenticated API in **production mode**.
5. **Implementation language:** **Rust** for `soft-bmc`.
6. **Workflow:** Keep documentation and issue tracking (`bd`) in sync as work
   proceeds.

## Related

- [Initial Vision Source](2026-12-06-initial-vision.md)
- [ADR-0001: Rust Implementation and Dev/Prod Access Profiles](../decisions/ADR-0001-rust-implementation-and-access-profiles.md)
- [ADR-0002: EFI-Only GRUB-less OS-Agnostic Boot and LVM Storage](../decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
- [Overview](../overview.md)
