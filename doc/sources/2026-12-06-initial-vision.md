# Source: Initial Vision for `soft-bmc`

- **Date:** 2026-12-06
- **Origin:** Project founding brief (sanitized for public publication)
- **Status:** Founding requirements source

## Core Brief

- Build a specialized Unified Kernel Image (UKI) acting as a software BMC
  subsystem for consumer-grade bare-metal hardware that ships without an
  IPMI/Redfish BMC and may not even have iPXE capability in its BIOS/UEFI.
- Provide uniform remote access across heterogeneous `amd64` and `arm64`
  hardware so operators never have to fight per-vendor firmware menus or manual
  iKVM navigation to trigger network provisioning.
- Use the UKI as the initial EFI boot target to front iPXE, `kexec` into the
  target Linux OS, and register itself as the Linux crash kernel (`kexec -p`)
  so that a main-OS kernel panic returns control directly to the UKI.
- Support both `amd64` and `arm64` UEFI architectures (actively validating and
  optimizing on Raspberry Pi 5 as an initial `arm64` SBC test target alongside
  standard UEFI machines).
- Unlock a self-managing bare-metal Kubernetes cluster (e.g., Cluster API
  (CAPI) with the Tinkerbell infrastructure provider and Talos Linux as a
  first-class example node OS), where CAPI resources reside on the cluster
  itself.

## Related

- [Overview](../overview.md)
- [Goals](../goals.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](../considerations/boot-crash-and-capi-risks.md)
