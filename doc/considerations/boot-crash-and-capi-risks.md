# Consideration: Boot, Crash Kernel, Storage, Control Plane, and CAPI Risks

## Context

`liferaft` combines six tightly coupled requirements into one uniform,
**Rust**-implemented bare-metal lifecycle:

1. **EFI-only, GRUB-less** UKI initial boot target on every node.
2. **OS-agnostic iPXE fronting & `kexec`** into **any compatible Linux** served
   by an iPXE server (with Talos Linux as a first-class example Kubernetes node
   OS).
3. **Generic LVM drive partitioning, OS positioning, and resizing** owned by
   `liferaft`.
4. **Dual access profiles:** SSH in dev mode by default; an authenticated
   **REST API + dedicated CLI client** in production by default (following the
   Talos pattern).
5. **Crash-kernel recovery (`crashkernel=` + `kexec -p`)**, returning control
   to `liferaft` on main-OS kernel panic.
6. **Generic `amd64` & `arm64` UEFI coverage** (actively tested and optimized
   on Raspberry Pi 5 as an initial `arm64` SBC target alongside standard UEFI
   nodes) supporting reference platforms such as a **self-managing CAPI +
   Tinkerbell (`CAPT`) + Talos** cluster.

Each area carries concrete technical unknowns that must be proven in Phase 0
spikes (`liferaft-arch`) before committing to Phase 1 implementation.

## Key Technical Unknowns & Options

### 1. UKI as Crash Kernel (`crashkernel=` + `KEXEC_FILE_ON_CRASH`) — Resolved in Phase 0

> **Status: Resolved** in `liferaft-arch-crashkernel` — see [Crash-Kernel Recovery Spike Report](../development/2026-12-07-crashkernel-spike.md).
>
> - **Talos `CAP_SYS_BOOT` drop solved OS-agnostically:** Talos `machined` drops `CAP_SYS_BOOT` for all `ExtensionService` containers (causing `EPERM` on `kexec_file_load`) and `amd64` Talos builds `virtio_blk` as a module. `liferaft-agent` now injects `rdinit=/liferaft-preinit` + embedded ESP UKI at `kexec` time so PID 1 arms `KEXEC_FILE_ON_CRASH` before `/init`, reclaims the overlay RAM, and lets Talos lock down `CAP_SYS_BOOT` afterwards.
> - **Verified RAM floors:** Full dev UKI recovers cleanly inside `crashkernel=128M` on `x86_64` (generic & Talos v1.9.5) and `crashkernel=192M` floor / `256M` default on `aarch64` (using stock 77.1 MiB uncompressed Talos `arm64` kernel).
> - **Physical hardware validation complete:** Both physical ThinkPad T490s (`x86_64`, `liferaft-crash-net-esp`) and physical 16 GiB Raspberry Pi 5 (`arm64` `6.18.65-talos`, `liferaft-rpi5-talos-crash-drill`) passed live panic drills yielding valid ELF64 `/proc/vmcore`, live network/API access, zero ESP writes, and hands-free `POST /v1/power/reset` recovery.

Original pre-spike notes retained for context:

- **Mechanism:** Linux `kdump` requires (a) reserving contiguous RAM at boot via
  `crashkernel=<size>` on the target OS kernel command line, and (b) userspace
  loading a crash kernel + initramfs into that region via `kexec_file_load`
  (`KEXEC_FILE_ON_CRASH`) or `kexec -p`.
- **Open questions:**
  - **Memory footprint:** Including Rust binaries, LVM/device-mapper tools,
    and NIC firmware in the UKI must still stay within a
    practical `crashkernel=` reservation (target <= 128-256 MiB). Can the
    crash-kernel initramfs share the exact same production UKI or trim optional
    assets?
  - **Talos integration:** Talos Linux is immutable and ships no shell or host
    SSH. Options for loading `liferaft` as the crash kernel on Talos boot:
    - A custom **Talos System Extension** (via Talos Image Factory) running a
      small Rust `kexec-loader` service that reads the UKI from the ESP at boot.
    - A privileged **DaemonSet** mounting `/sys/firmware/efi` and the ESP to
      call `kexec_file_load` (faster to iterate, leaves a brief unprotected
      window before kubelet starts).
  - **PE/UKI extraction & arm64 ZBOOT:** `kexec_file_load` expects raw kernel
    and initrd descriptors, not a raw PE UKI stub. Ecosystem analysis
    (`external/boot-to-talos/internal/uki/extract.go` and
    `external/u-root/pkg/boot/pez/pez.go`) confirmed that extracting `.linux` +
    `.initrd` + `.cmdline` from PE/COFF (plus `EFI_ZBOOT` zstd decompression on
    arm64) and loading via `memfd_create` + `kexec_file_load` is straightforward
    in Rust (e.g., `goblin` + `nix`/`rustix`).
  - **Dynamic crash context injection:** `external/emergency-kexec` shows
    concatenating a small runtime `cpio.gz` onto the base initrd before `kexec`
    load to inject node identity, TLS/auth state, or static fallback IP config.
  - **PCIe / NIC reset after crash:** After a real kernel panic, devices (NVMe,
    NICs, GPUs) may be in dirty DMA states; `reset_devices` and driver reset
    behavior inside the crash kernel must be tested on real hardware.

### 2. OS-Agnostic iPXE Fronting & `kexec` (EFI-Only, GRUB-less) — Resolved in Phase 0

> **Status: Resolved** in `liferaft-arch-kexec`, `liferaft-arch-arm64`, and `liferaft-rpi5-talos-kexec` — see [QEMU Virtual Target & `kexec` Spike Report](../development/2026-12-06-qemu-kexec-spike.md) and [`arm64` / RPi 5 Boot & FDT `kexec`](../architecture/arm64-kexec-and-fdt.md). Option B (direct pure-Rust Smee-compatible iPXE evaluator + `SYS_kexec_file_load` / native `arm64` `SYS_kexec_load`) passed E2E on both QEMU (`aarch64` AAVMF and `x86_64` OVMF) and physical bare-metal nodes (Raspberry Pi 5 `arm64`, ThinkPad T490s `x86_64`, and Minisforum MS-A2 `x86_64`). Discrete PCIe/GPU passthrough host validation remains deferred until dedicated GPU hardware bring-up.

Original pre-spike notes retained for context:

- **Option A — UKI fronts `ipxe.efi` via UEFI `BootNext`:** `liferaft` writes
  a one-shot UEFI `BootNext` entry pointing to a uniform `ipxe.efi` on the ESP
  and warm-reboots into iPXE/Tinkerbell. Preserves 100% upstream iPXE
  compatibility, but adds a warm UEFI reboot cycle and relies on firmware NIC
  drivers.
- **Option B — `liferaft` implements an OS-agnostic HTTP/iPXE client in Rust
  and `kexec`s directly (LinuxBoot / `stboot` pattern):** `liferaft` fetches
  iPXE scripts over HTTP(S) using full Linux NIC drivers, evaluates them,
  streams kernel + initrd(s) into `memfd`s, and calls `kexec_file_load`.
- **Ecosystem findings affecting Option B:**
  - **Smee iPXE script syntax:** `external/tinkerbell/smee/internal/ipxe/script/hook.go`
    uses `set`, `${var}` interpolation, `\` continuations, `:label` /
    `&& goto ... || iseq ...` retry expressions, `chain --autofree`, and
    multi-`initrd` concatenation (OS initramfs + per-host `BootstrapURL`). A
    naive `kernel`/`initrd`/`boot`-only parser (like `u-root/pkg/boot/netboot/ipxe`)
    is insufficient; our Rust evaluator must support this subset.
  - **LA57 / 5-level paging compatibility:** `kexec`ing from an `amd64` host
    running 5-level paging into a 4-level-paging target kernel causes a
    triple-fault. Talos `<= v1.11` (Linux 6.12) builds with
    `CONFIG_PGTABLE_LEVELS=4` (`# CONFIG_X86_5LEVEL is not set`), while Talos
    `v1.12+` (Linux 6.18) enables `CONFIG_PGTABLE_LEVELS=5`. Passing
    `no5lvl` in `liferaft`'s `x86_64` UKI keeps `kexec` compatible with both
    4-level and 5-level target kernels.
  - **arm64 `kexec` hazards:** Two upstream `arm64` issues guide kernel
    selection: (1) [tinkerbell/hook#334](https://github.com/tinkerbell/hook/issues/334)
    hit panics `kexec`ing from HookOS (now succeeded by
    [tinkerbell/captain](https://github.com/tinkerbell/captain)) into Ubuntu
    arm64 due to a missing `/chosen/linux,uefi-secure-boot` DT property
    (Debian's kernel stub patch already populates it); and (2)
    `CONFIG_ARM64_VA_BITS_52` kernels on `!FEAT_LPA2` hosts fail `kexec`
    page-table setup, so `liferaft` stays on 48-bit VA `arm64` kernels (matching
    Talos's `CONFIG_ARM64_VA_BITS_48=y`).
  - **UEFI Secure Boot, kernel lockdown, and TPM-sealed volumes:** With Secure
    Boot enabled, Linux activates kernel lockdown
    (`CONFIG_LOCK_DOWN_IN_EFI_SECURE_BOOT=y`) and requires signed
    `kexec_file_load` images trusted by the platform/MOK keyring. In addition,
    `kexec` does not reset TPM PCRs, so Secure Boot + TPM-sealed Talos
    installations cannot unlock sealed volumes across a `kexec` reboot
    ([siderolabs/talos#14680](https://github.com/siderolabs/talos/issues/14680))
    and require cold UEFI reboots when PCR state changes.
  - **GPU passthrough hosts:** Bare-metal nodes dedicated to VFIO/KubeVirt GPU
    passthrough rely on clean `NO-INIT` PCIe state; `liferaft` should
    blacklist discrete GPU drivers (`modprobe.blacklist=nouveau,nvidia,amdgpu`).

### 3. Generic LVM Partitioning Template, OS Positioning, and Resizing — Resolved in Phase 0

> **Status: Resolved** in `liferaft-arch-lvm` — see [LVM Storage Template Spike Report](../development/2026-12-07-lvm-storage-spike.md).
>
> - **Declarative YAML/JSON engine:** `liferaft-core::storage` enforces ESP non-destruction on Partition 1, idempotent reconciliation, shrink-before-extend phase ordering, `e2fsck` + `resize2fs` headroom checks, and HTTP `422` refusal for XFS shrinks.
> - **Full-LVM & Talos hybrid GPT+LVM verified E2E:** Both profiles passed on `aarch64` AAVMF and `x86_64` OVMF with bit-for-bit ESP SHA-256 preservation, generic Linux `kexec` mounting `/dev/vg_sys/root`, `2 GiB -> 3 GiB` disk/`pvresize` expansion, and Talos v1.9.5 booting cleanly alongside `vg_data/k8s_pvs`.
> - **Zero crash-kernel regression:** Bundling `lvm2`/`sgdisk`/`e2fsprogs`/`xfsprogs` added `+3.6 MiB` (`aarch64`) / `+5.1 MiB` (`x86_64`) while keeping `crashkernel=128M`/`192M` (`x86_64`) and `256M` (`aarch64`) green.

Original pre-spike notes retained for context:

- **Requirement:** `liferaft` owns local disk partitioning into LVM,
  positioning the main OS, and resizing partitions/LVs as needed via a generic
  LVM partitioning template, while keeping the UEFI ESP (housing `liferaft`)
  intact. See
  [ADR-0002](../decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md).
- **Open questions:**
  - **Template schema:** What declarative format (YAML/TOML/JSON) expresses
    disk selection rules (NVMe/SATA/by-id/size), preserved ESP partition, PV/VG
    layout, LV definitions (fixed size, percentage, `%FREE`, thin vs linear),
    filesystem types (`ext4`/`xfs`/`raw`), resize policies (grow/shrink safety
    checks), and OS image/UKI placement?
  - **Talos Linux vs LVM compatibility:** Talos Linux keeps its system
    partitions (`EFI`, `BIOS`, `BOOT`, `META`, `STATE`, `EPHEMERAL`) on fixed
    GPT partitions; Talos `v1.14+` adds declarative `LVMVolumeGroupConfig` /
    `LVMLogicalVolumeConfig` for user/data volumes, but its reconciliation is
    additive-only (shrinking errors out). Generic Linux distros (Debian, NixOS,
    Ubuntu, Fedora) boot cleanly from LVM root/var/data LVs. Supporting both
    hybrid GPT + LVM profiles (ESP + Talos GPT system partitions + LVM data VG
    consumable via Talos `UserVolumeConfig`) and full-LVM root profiles covers
    both cases while letting `liferaft` own ESP preservation and shrinking.
  - **GRUB-less EFI boot entries:** When `liferaft` positions a new OS on disk,
    how does it register/switch UEFI boot targets without GRUB (directly
    `kexec`ing the installed OS UKI/kernel from `liferaft`, or updating
    `systemd-boot` / UEFI `BootOrder`/`BootNext` NVRAM entries)?
  - **Tooling inside the Rust UKI:** Should `liferaft` invoke bundled static
    `lvm2` + `e2fsck`/`resize2fs`/`xfs_growfs`/`sgdisk` binaries from Rust, or
    perform GPT parsing in pure Rust (`gptman`) and shell out only to `lvm2` /
    fs resize tools?

### 4. Rust Control Plane: Dev SSH vs Production REST API & CLI Client

> **Status: Production REST API & mTLS Live; `liferaft-ctl` CLI Open** — Zero-SSH fail-closed HTTPS+mTLS `:8443`, 3-tier `OU` RBAC (`readonly`, `bmc-automation`, `admin`), versioned `api/v1/` contract, RTC-less SNTPv4 + `MonotonicFloorTimeProvider` clock hardening, crash report API (`GET /v1/diagnostics/crash`), and `POST /v1/uki/{upgrade,rollback}` are implemented and verified live across Raspberry Pi 5 (`arm64`), ThinkPad T490s (`x86_64`), and Minisforum MS-A2 (`x86_64`). The dedicated `liferaft-ctl` operator CLI and streaming `GET /v1/diagnostics/dmesg` remain open follow-on work.

- **Requirement:** Dev builds include SSH; production builds exclude SSH and
  any web UI, providing an authenticated **REST API** on the UKI operated via a
  **dedicated CLI client** (Talos + `talosctl` style). See
  [ADR-0001](../decisions/ADR-0001-rust-implementation-and-access-profiles.md).
- **Open questions:**
  - **Authentication & zero-dependency recovery:** Production REST API + CLI
    client must authenticate (e.g., mTLS client certificates or Ed25519-signed
    tokens provisioned at build/enrollment time) **without** depending on an
    external IdP that might be down during a cluster outage.
  - **REST API & CLI ergonomics:** Define shared Rust API types and CLI
    subcommands (status, dmesg/log streaming, disk/LVM inspect & apply, iPXE
    trigger, `kexec`, power/reboot, node context/profiles similar to
    `talosctl`).
  - **Break-glass diagnostics:** Without SSH in production, what read-only
    diagnostics should the REST API expose after a crash-kernel transition
    (`/proc/vmcore` summary, `pstore`/ramoops, last dmesg, network status, disk
    health)?

### 5. EFI-Only Uniformity on `arm64` Platforms (Initial Test Target: Raspberry Pi 5) — Resolved in Phase 0

> **Status: Resolved** in `liferaft-arch-arm64` (→ [ADR-0003](../decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md)) — see [Raspberry Pi 5 UEFI Bring-Up Spike Report](../development/2026-12-10-rpi5-uefi-spike.md) and [ARM64 UEFI Bring-Up Feasibility](arm64-rpi5-uefi-feasibility.md).
>
> - **Verified on physical 16 GiB RPi 5 (BCM2712 D0) + Lexar NM620 1TB NVMe HAT:** Upstream **U-Boot `v2026.10`** (with `tools/builder/patch-uboot-rpi5.py` for BCM2712 NVMe inbound DMA + RP1 PCIe skip) -> `systemd-boot` -> `liferaft-rpi5-dev.efi` (`22.4 MiB`, Ethernet-only, `4K` + `VA_BITS=48` `raspberrypi/linux` `6.12.121-v8-4k+`) passed microSD-to-NVMe auto-install, **SD-less NVMe cold boot**, 4-core `SYS_kexec_file_load` (`ONLINE_CPUS=0-3` via `nr_cpus=1` BMC UKI workaround for stock EEPROM BL31 PSCI `CPU_OFF`), and zero-touch `liferaft-preinit` + `KEXEC_FILE_ON_CRASH` recovery inside `crashkernel=512M` (with `tools/builder/patch-kernel-rpi5.py` fixing `rp1.c` crash-shutdown NULL dereference) yielding a valid 15.5 GiB ELF `/proc/vmcore`, live `:8443` API, dev SSH, and clean `POST /v1/power/reset`.
> - **Per-target DTB, UEFI/SMBIOS, KASLR & prod mTLS verified on physical RPi 5:** Follow-on `liferaft-per-target-dtb`, `liferaft-rpi5-talos-kexec`, `liferaft-arm64-kexec-uefi-smbios`, `liferaft-arm64-fdt-kaslr-seed`, `liferaft-rpi5-prod-uki`, and `liferaft-uki-upgrade` added pure-Rust live FDT merge, native `arm64` `SYS_kexec_load` (48-byte trampoline), validated `/chosen/linux,uefi-*` + `smbios3-entrypoint` preservation, fresh `kaslr-seed`/`rng-seed` injection, automatic RP1 `arm,sbsa-uart` `ttyAMA0` console resolution, RTC-less SNTP/clock-floor mTLS hardening, and verified in-place UKI upgrades (~33 s cold boot into Talos v1.14.7 `rpi5-cp-01` with `EFI v2.11`, `SMBIOS 3.7.0`, `KASLR enabled`, and `crashkernel=512M`; see [arm64-kexec-and-fdt.md](../architecture/arm64-kexec-and-fdt.md)).
> - **NVIDIA DGX Spark (GB10):** Native UEFI + ACPI + SMBIOS; covered by the generic `4K` + `VA_BITS=48` `arm64` UKI design in [ADR-0003](../decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md) (physical silicon validation deferred until hardware access).

### 6. Self-Managing CAPI + Tinkerbell (`CAPT`) + Talos

- **Bootstrap & Pivot:** Temporary bootstrap cluster (`kind`) provisions the
  initial control plane via Tinkerbell, then `clusterctl move` pivots CAPI +
  CAPT + Tinkerbell onto the cluster itself.
- **CAPT + Talos templates:** `external/cluster-api-provider-tinkerbell`
  defaults to `oci2disk` + `ext4` `cloud-init`. Talos requires a custom
  template via `TemplateOverride`, `TemplateOverrideRef`, or
  `hardware.tinkerbell.org/capt-template-override`.
- **Rufio BMC bridge (two verified options from `external/tinkerbell`):**
  - **Option A — Portable Redfish shim** (modeled on `external/bmc-shim` and
    `external/qemu-bmc`): works across Rufio (`gofish`), Metal3, and Omni.
  - **Option B — Rufio's native `rpc` HTTP provider**
    (`bmclib/v2/providers/rpc`): HMAC-signed HTTP webhooks (`X-Rufio-Signature`)
    straight to `liferaft` / out-of-band power controller, zero Redfish schema
    boilerplate (Tinkerbell-specific).
- **Virtual testbed:** `external/qemu-bmc` already provides a single-binary
  Redfish + IPMI BMC over QEMU/OVMF with Tinkerbell/Rufio compatibility and
  can anchor Phase 0 validation.
- **Quorum-loss / cold-start resilience:** Because `liferaft` lives locally on
  each node's ESP with static fallback networking and its REST API (operated
  via the dedicated CLI client, or SSH in dev builds), operators retain uniform
  recovery access even if
  the self-managed cluster loses quorum.

## Leaning

- **Language & access profiles:** Rust + dev-SSH / prod-REST-API+CLI (proposed in
  [ADR-0001](../decisions/ADR-0001-rust-implementation-and-access-profiles.md)).
- **Boot & storage model:** EFI-only, GRUB-less, OS-agnostic iPXE fronting +
  generic LVM partitioning template (proposed in
  [ADR-0002](../decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)).
- **ARM64 / Raspberry Pi 5 boot strategy:** Upstream U-Boot UEFI + 4K/`VA_BITS=48`
  kernel + `nr_cpus=1` BMC UKI + `crashkernel=512M` (accepted in
  [ADR-0003](../decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md)).
- **Open empirical choice:** Rufio Redfish shim vs native `rpc` webhook
  (`liferaft-arch-capi`).

## Open Questions

- Should the Tinkerbell Rufio bridge expose a portable Redfish shim or Rufio's
  native HMAC-signed `rpc` webhook? *(Queued in `liferaft-arch-capi`.)*

## Related

- [Initial Vision Source](../sources/2026-12-06-initial-vision.md)
- [Architectural Direction Source](../sources/2026-12-06-architecture-direction.md)
- [ADR-0001](../decisions/ADR-0001-rust-implementation-and-access-profiles.md) · [ADR-0002](../decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
- [Ecosystem Analysis](../development/2026-12-06-ecosystem-analysis.md)
- [Overview](../overview.md) · [Goals](../goals.md) · [Status](../status.md)
- `bd` epic: `liferaft-arch` (`liferaft-arch-kexec`, `liferaft-arch-crashkernel`, `liferaft-arch-lvm`, `liferaft-arch-control`, `liferaft-arch-arm64`, `liferaft-arch-capi`)
