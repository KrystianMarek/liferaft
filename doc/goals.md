# Goals

Long-horizon (north star) and short-horizon (current cycle) goals. When a goal
is met, move it to "Achieved"; when direction changes, revise it and note the
change in [log.md](log.md).

## North Star (Long Horizon)

- **Uniform Rust software-BMC UKI on EFI-only, GRUB-less bare-metal hardware:**
  Any supported `amd64` (`x86_64`) or `arm64` (`aarch64`) UEFI node
  (with Raspberry Pi 5 actively optimized as an initial `arm64` test platform)
  boots directly into the `soft-bmc` UKI (SSH in dev mode by default;
  authenticated REST API + dedicated CLI client in production by default),
  fronts iPXE to `kexec` into any compatible Linux, manages LVM drive
  partitioning/positioning/resizing via a generic template, and returns to
  `soft-bmc` automatically on main-OS kernel panics.
- **Self-managing bare-metal Kubernetes:** Full Cluster API (CAPI) +
  Tinkerbell (`CAPT`) lifecycle with first-class support for declarative
  Kubernetes node OSes such as **Talos Linux**, where CAPI resources reside on
  the managed cluster itself, eliminating manual BIOS/USB/iKVM provisioning.

## Current Cycle (Phase 0 — Architecture Spikes & Core ADRs)

Epic: `soft-bmc-arch`

- [x] Stand up the **QEMU UEFI virtual target** as our first test target in
  the development/test pipeline and prove EFI-only, GRUB-less UKI initial
  boot, OS-agnostic iPXE fronting, and `kexec` into any compatible Linux
  (validated with Talos + a generic Linux) (`soft-bmc-arch-kexec` — results:
  [2026-12-06-qemu-kexec-spike.md](development/2026-12-06-qemu-kexec-spike.md)).
- [x] Prove loading the `soft-bmc` UKI (or Rust-extracted `.linux`, `.initrd`,
  and `.cmdline`) as the Linux crash kernel (`crashkernel=` + `kexec_file_load`) from
  Talos and generic Linux, returning to `soft-bmc` on panic
  (`soft-bmc-arch-crashkernel` — results:
  [2026-12-07-crashkernel-spike.md](development/2026-12-07-crashkernel-spike.md)).
- [x] Design and spike the generic LVM partitioning template, ESP preservation,
  main-OS positioning, partition/LV resizing, and Talos GPT-vs-LVM
  compatibility (`soft-bmc-arch-lvm` — results:
  [2026-12-07-lvm-storage-spike.md](development/2026-12-07-lvm-storage-spike.md)).
- [x] Design the Rust UKI control plane, workspace/build profiles (dev SSH vs
  no-SSH production REST API + dedicated CLI client), authentication/TLS model,
  and initramfs size budget (`soft-bmc-arch-control` — see
  [control-plane.md](architecture/control-plane.md) and
  [system-overview.md](architecture/system-overview.md)).
- [ ] Assess `arm64` UEFI platforms — including Raspberry Pi 5 as our initial
  `arm64` SBC test target (`rpi5-uefi` EDK2 vs U-Boot UEFI) — for EFI-only
  UKI + `kexec`/crash-kernel feasibility (`soft-bmc-arch-arm64`).
- [ ] Design the CAPI + Tinkerbell (`CAPT`) + Talos (`CABPT`/`CACPPT`)
  self-management architecture, Rufio BMC bridge (Redfish shim vs native Rufio
  `rpc` webhook), and cold-start recovery story (`soft-bmc-arch-capi`).
- [ ] Promote proposed ADRs ([ADR-0001](decisions/ADR-0001-rust-implementation-and-access-profiles.md),
  [ADR-0002](decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md))
  and draft the Phase 1 implementation plan in [plans/](plans/README.md).

## Achieved

- **2026-12-06:** Created `internal/soft-bmc` on `git.gocy.org`, initialized
  the repository from `ai-assisted-development` (`pre-commit`, `bd`/Dolt, LLM
  Wiki), and ingested the initial vision.
- **2026-12-06:** Cloned and `codegraph`-indexed 10 related open-source
  projects in `external/`, published
  [Ecosystem Analysis](development/2026-12-06-ecosystem-analysis.md), and
  drafted Proposed ADRs `ADR-0001` and `ADR-0002`.

## Related

- [Overview](overview.md) · [Status](status.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](considerations/boot-crash-and-capi-risks.md)
- [Initial Vision Source](sources/2026-12-06-krystian-initial-vision.md)
- [Architectural Direction Source](sources/2026-12-06-krystian-architecture-direction.md)
- [Decisions](decisions/README.md) · [Vision](vision/README.md) · [Plans](plans/README.md)
