# Source: Krystian's Architectural Direction for `soft-bmc`

- **Date:** 2026-12-06
- **Author / Origin:** Krystian (follow-up direction after initial ecosystem analysis)
- **Status:** Immutable raw source

## Raw Brief

> feel free to comit and push changes as we proceed.
> as for you line `2. iPXE fronting and kexec into Talos Linux.` - our goal is iPXE fronting into any compatible linux, provided by iPXE server.
> We are considering EFI only, grub less boot paths.
> I would argue our uki ( soft-bmc ) needs to handle drive partitioning, into lvm, so that it can position the main OS, performa partition resizing if needed. I suppose we need a generic lvm partitioning template.
>
> As for ssh access to the sift-bmc I wonder if we could have ssh in dev builds and a dedicated web app for the production version. Similar to how talos OS oeprates.
> I would aregue that rust would be best choice for the soft-bmc implementation.
> Ensure our documentation, bd are up to date, in sync.

## Key Requirements Captured

1. **OS-agnostic iPXE fronting:** Front iPXE and `kexec` into **any compatible Linux** served by the iPXE server (Talos Linux remains the default target OS for the homelab cluster, not a hardcoded assumption in `soft-bmc`).
2. **EFI-only, GRUB-less boot paths:** Target UEFI exclusively; eliminate legacy BIOS and GRUB from the boot chain.
3. **Storage & LVM management in UKI:** `soft-bmc` handles drive partitioning into LVM, positioning the main OS, and resizing partitions/LVs as needed via a **generic LVM partitioning template**.
4. **Access profiles (Talos-style):** SSH access in **dev builds**; no SSH in **production builds**, replaced by a **dedicated web app + control API**.
5. **Implementation language:** **Rust** for `soft-bmc`.
6. **Workflow:** Keep documentation and `bd` in sync, and commit/push changes as work proceeds.

## Related

- [Initial Vision Source](2026-12-06-krystian-initial-vision.md)
- [ADR-0001: Rust Implementation and Dev/Prod Access Profiles](../decisions/ADR-0001-rust-implementation-and-access-profiles.md)
- [ADR-0002: EFI-Only GRUB-less OS-Agnostic Boot and LVM Storage](../decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
- [Overview](../overview.md)
