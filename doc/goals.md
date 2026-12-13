# Goals

Long-horizon (north star) and short-horizon (current cycle) goals. When a goal
is met, move it to "Achieved"; when direction changes, revise it and note the
change in [log.md](log.md).

## North Star (Long Horizon)

- **Uniform Rust software-BMC UKI on EFI-only, GRUB-less bare-metal hardware:**
  Any supported `amd64` (`x86_64`) or `arm64` (`aarch64`) UEFI node
  (with Raspberry Pi 5 actively optimized as an initial `arm64` test platform)
  boots directly into the `liferaft` UKI (SSH in dev mode by default;
  authenticated REST API + dedicated CLI client in production by default),
  fronts iPXE to `kexec` into any compatible Linux, manages LVM drive
  partitioning/positioning/resizing via a generic template, and returns to
  `liferaft` automatically on main-OS kernel panics.
- **Self-managing bare-metal Kubernetes:** Full Cluster API (CAPI) +
  Tinkerbell (`CAPT`) lifecycle with first-class support for declarative
  Kubernetes node OSes such as **Talos Linux**, where CAPI resources reside on
  the managed cluster itself, eliminating manual BIOS/USB/iKVM provisioning.

## Current Cycle

Phase 0 QEMU spikes, physical Raspberry Pi 5 UEFI bring-up, per-target DTB
native `arm64` `SYS_kexec_load` into Talos v1.14.7, live `6.18.65-talos` crash
recovery, UEFI/SMBIOS + KASLR preservation, the production mTLS UKI rollout
(`liferaft-rpi5-prod-uki`), and verified UKI upgrades across both `arm64` and
`amd64` bare-metal nodes (`liferaft-uki-upgrade`) are done. The open work is
the one remaining Phase 0 design task (`liferaft-arch-capi`), promoting the
proposed ADRs, and the queued follow-on features/epics filed in `bd`.

### Phase 0 leftovers

Epic: `liferaft-arch`

- [x] Stand up the **QEMU UEFI virtual target** as our first test target in
  the development/test pipeline and prove EFI-only, GRUB-less UKI initial
  boot, OS-agnostic iPXE fronting, and `kexec` into any compatible Linux
  (validated with Talos + a generic Linux) (`liferaft-arch-kexec` — results:
  [2026-12-06-qemu-kexec-spike.md](development/2026-12-06-qemu-kexec-spike.md)).
- [x] Prove loading the `liferaft` UKI (or Rust-extracted `.linux`, `.initrd`,
  and `.cmdline`) as the Linux crash kernel (`crashkernel=` + `kexec_file_load`) from
  Talos and generic Linux, returning to `liferaft` on panic
  (`liferaft-arch-crashkernel` — results:
  [2026-12-07-crashkernel-spike.md](development/2026-12-07-crashkernel-spike.md)).
- [x] Design and spike the generic LVM partitioning template, ESP preservation,
  main-OS positioning, partition/LV resizing, and Talos GPT-vs-LVM
  compatibility (`liferaft-arch-lvm` — results:
  [2026-12-07-lvm-storage-spike.md](development/2026-12-07-lvm-storage-spike.md)).
- [x] Design the Rust UKI control plane, workspace/build profiles (dev SSH vs
  no-SSH production REST API + dedicated CLI client), authentication/TLS model,
  and initramfs size budget (`liferaft-arch-control` — see
  [control-plane.md](architecture/control-plane.md) and
  [system-overview.md](architecture/system-overview.md)).
- [x] Assess `arm64` UEFI platforms — including Raspberry Pi 5 as our initial
  `arm64` SBC test target (U-Boot UEFI vs EDK2) — and verify EFI-only UKI +
  SD-less NVMe boot + `kexec` + `crashkernel=512M` on physical RPi 5 hardware
  (`liferaft-arch-arm64` — results:
  [2026-12-10-rpi5-uefi-spike.md](development/2026-12-10-rpi5-uefi-spike.md),
  decision: [ADR-0003](decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md)).
- [ ] Design the CAPI + Tinkerbell (`CAPT`) + Talos (`CABPT`/`CACPPT`)
  self-management architecture, Rufio BMC bridge (Redfish shim vs native Rufio
  `rpc` webhook), and cold-start recovery story (`liferaft-arch-capi`).
- [ ] Promote proposed ADRs ([ADR-0001](decisions/ADR-0001-rust-implementation-and-access-profiles.md),
  [ADR-0002](decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md))
  and draft the Phase 1 implementation plan in [plans/](plans/README.md).
  `liferaft-ctl` (the production CLI in ADR-0001) is not in the workspace yet;
  production access today is the REST API only.

### Follow-on (filed, open)

- [ ] `liferaft-native-tink-agent` — investigate native CaptainOS / `tink-agent` compatibility inside `liferaft` to eliminate the CaptainOS `kexec` hop.
- [ ] `liferaft-usb-preflight` — network and hardware gate before a destructive USB flash, plus a non-destructive discovery boot.
- [ ] `liferaft-controller` — controller check-in boot mode (research, then client, then home-lab integration).
- [ ] `liferaft-crash-upload` — two-tier crash upload inside a 512M `crashkernel` budget.

## Achieved

- **2026-12-06:** Bootstrapped the `liferaft` repository (`pre-commit`,
  `bd`/Dolt, LLM Wiki) and captured the founding vision.
- **2026-12-06:** Cloned and `codegraph`-indexed 10 related open-source
  projects in `external/`, published
  [Ecosystem Analysis](development/2026-12-06-ecosystem-analysis.md), and
  drafted Proposed ADRs `ADR-0001` and `ADR-0002`.
- **2026-12-06 – 2026-12-09:** Shipped the QEMU-proven path: EFI-only iPXE/`kexec`,
  crash-kernel recovery, LVM template, USB install (including destructive
  auto-flash), Wi-Fi bootstrap, storage safety, HTTPS mTLS, versioned REST
  contract, and the Phase 1.1 bootloader (Smee `allowPXE` pull, persistent
  boot config, 30s countdown).
- **2026-12-10:** Closed `liferaft-crash-net-esp` (crash-mode ESP config
  and late USB NIC discovery, verified on a ThinkPad T490s).
- **2026-12-10:** Closed `liferaft-arch-arm64` (physical 16 GiB Raspberry Pi 5
  EFI-only U-Boot UEFI bring-up, microSD-to-NVMe auto-install, SD-less NVMe
  cold boot, 4-core `SYS_kexec_file_load`, `crashkernel=512M` panic recovery
  with 15.5 GiB ELF `/proc/vmcore`, and accepted `ADR-0003`).
- **2026-12-11:** Closed `liferaft-per-target-dtb` and
  `liferaft-rpi5-talos-kexec` (native Rust `arm64` `SYS_kexec_load` + pure-Rust
  live FDT merge with cell-width translation + automatic RP1 `arm,sbsa-uart`
  `ttyAMA0` console & `amba_console` lockout resolution, verified hands-free
  booting upstream Talos v1.14.7 `6.18.65-talos` on Raspberry Pi 5 — see
  [arm64-kexec-and-fdt.md](architecture/arm64-kexec-and-fdt.md)).
- **2026-12-11:** Closed `liferaft-eng-baseline` (`factory-gate` v0.2.0 R1/R2
  policy-as-code verification) and `liferaft-refine` (module decomposition,
  PID 1 safety & `unsafe` consolidation, workspace coverage `62.50%` lines).
- **2026-12-11:** Closed `liferaft-rpi5-talos-crash-drill` (`rpi-6.18.y`
  dual-RP1 crash kernel verified live on `6.18.65-talos` `sysrq c` -> 16.71 GB
  valid ELF `/proc/vmcore` -> clean reset), `liferaft-arm64-kexec-uefi-smbios`
  and `liferaft-arm64-fdt-kaslr-seed` (`EFI v2.11`, `SMBIOS 3.7.0`, populated
  `talosctl get systeminformations`, `KASLR enabled`), and `liferaft-rpi5-prod-uki`
  (generic `liferaft-rpi5-prod.efi` with SNTPv4 + `MonotonicFloorTimeProvider`
  RTC-less clock hardening, `:22` removed, GitOps `cert-manager` mTLS OU RBAC,
  live cutover on `rpi5-cp-01`), and `liferaft-uki-upgrade` (shared
  Ed25519/SHA-256 ESP upgrade/rollback engine, static musl
  `liferaft-uki-upgrade` CLI + `FROM scratch` OCI image, `OU=admin`
  `POST /v1/uki/{upgrade,rollback}` mTLS API, QEMU E2E, live zero-downtime
  Talos Job on `rpi5-cp-01`, and zero-wipe `thinkpad-t490s` cutover off legacy
  `soft-bmc@3de7cd5`).
- **2026-12-13:** Closed `liferaft-pid1-stdio-eio` and
  `liferaft-r8169-realtek-phy` (PID 1 `EIO`/`EPIPE` stdio immunity via
  `ensure_safe_pid1_stdio()` + non-panicking lossy logging + probed
  healthy-serial mirroring, `console=ttyS0,115200 console=tty0` on `x86_64`,
  bundled `i40e` + `firmware-realtek` `rtl_nic/*.fw*`, explicit `realtek` MDIO
  PHY load before `r8169`, and 6.0 s normal wired carrier wait for 2.5GbE
  auto-negotiation; verified live on physical AMD Ryzen 9 9955HX Minisforum
  MS-A2 `ms-a2-02` in prod mTLS mode over RTL8125 2.5GbE `eth3`).

## Related

- [Overview](overview.md) · [Status](status.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](considerations/boot-crash-and-capi-risks.md)
- [Initial Vision Source](sources/2026-12-06-initial-vision.md)
- [Architectural Direction Source](sources/2026-12-06-architecture-direction.md)
- [Decisions](decisions/README.md) · [Vision](vision/README.md) · [Plans](plans/README.md)
