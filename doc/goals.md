# Goals

Long-horizon (north star) and short-horizon (current cycle) goals. When a goal
is met, move it to "Achieved"; when direction changes, revise it and note the
change in [log.md](log.md).

## North Star (Long Horizon)

- **Uniform software-BMC layer across consumer hardware:** Every bare-metal
  homelab node (x86_64 UEFI, arm64 UEFI, and ideally Raspberry Pi 5) boots via
  `soft-bmc` UKI with remote SSH/control, iPXE fronting, `kexec` into Talos
  Linux, and automatic crash-kernel return to `soft-bmc` on kernel panic.
- **Self-managing bare-metal Kubernetes:** Full Cluster API (CAPI) +
  Tinkerbell (`CAPT`) + Talos Linux lifecycle where CAPI resources reside on
  the managed cluster itself, eliminating manual BIOS/USB/iKVM provisioning.

## Current Cycle (Phase 0 — Architecture Spikes & Core ADRs)

Epic: `soft-bmc-arch`

- [ ] Prove UKI initial boot, iPXE fronting, and `kexec` into Talos Linux in
  QEMU/OVMF (`soft-bmc-arch-kexec`).
- [ ] Prove loading the `soft-bmc` UKI (or extracted kernel+initramfs) as the
  Linux crash kernel (`crashkernel=` + `kexec -p`) from Talos Linux and
  returning to SSH on panic (`soft-bmc-arch-crashkernel`).
- [ ] Assess arm64 UEFI (DGX Spark) and Raspberry Pi 5 boot/`kexec`/crash-kernel
  feasibility (`soft-bmc-arch-arm64`).
- [ ] Design the CAPI + Tinkerbell (`CAPT`) + Talos (`CABPT`/`CACPPT`)
  self-management architecture, Rufio/Redfish BMC bridge, and cold-start
  recovery story (`soft-bmc-arch-capi`).
- [ ] Capture settled choices as ADRs in [decisions/](decisions/README.md) and
  draft the Phase 1 implementation plan in [plans/](plans/README.md).

## Achieved

- **2026-12-06:** Created `internal/soft-bmc` on `git.gocy.org`, initialized
  the repository from `ai-assisted-development` (`pre-commit`, `bd`/Dolt, LLM
  Wiki), and ingested the initial vision.

## Related

- [Overview](overview.md) · [Status](status.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](considerations/boot-crash-and-capi-risks.md)
- [Initial Vision Source](sources/2026-12-06-krystian-initial-vision.md)
- [Vision](vision/README.md) · [Plans](plans/README.md)
