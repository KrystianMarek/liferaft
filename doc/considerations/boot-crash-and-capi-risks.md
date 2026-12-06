# Consideration: Boot, Crash Kernel, Storage, Control Plane, and CAPI Risks

## Context

`soft-bmc` combines six tightly coupled requirements into one uniform,
**Rust**-implemented bare-metal lifecycle:

1. **EFI-only, GRUB-less** UKI initial boot target on every node.
2. **OS-agnostic iPXE fronting & `kexec`** into **any compatible Linux** served
   by an iPXE server (with Talos Linux as our primary cluster target).
3. **Generic LVM drive partitioning, OS positioning, and resizing** owned by
   `soft-bmc`.
4. **Dual access profiles:** SSH in dev builds; no SSH and an authenticated
   **REST API + dedicated CLI client** in production builds (Talos + `talosctl` style).
5. **Crash-kernel recovery (`crashkernel=` + `kexec -p`)**, returning control
   to `soft-bmc` on main-OS kernel panic.
6. **Uniform fleet coverage** (`x86_64` UEFI, `arm64` UEFI DGX Spark, and
   Raspberry Pi 5 UEFI) powering a **self-managing CAPI + Tinkerbell (`CAPT`) +
   Talos** cluster.

Each area carries concrete technical unknowns that must be proven in Phase 0
spikes (`soft-bmc-arch`) before committing to Phase 1 implementation.

## Key Technical Unknowns & Options

### 1. UKI as Crash Kernel (`crashkernel=` + `kexec -p`) under Talos and Generic Linux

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
    SSH. Options for loading `soft-bmc` as the crash kernel on Talos boot:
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

### 2. OS-Agnostic iPXE Fronting & `kexec` (EFI-Only, GRUB-less)

- **Option A — UKI fronts `ipxe.efi` via UEFI `BootNext`:** `soft-bmc` writes
  a one-shot UEFI `BootNext` entry pointing to a uniform `ipxe.efi` on the ESP
  and warm-reboots into iPXE/Tinkerbell. Preserves 100% upstream iPXE
  compatibility, but adds a warm UEFI reboot cycle and relies on firmware NIC
  drivers.
- **Option B — `soft-bmc` implements an OS-agnostic HTTP/iPXE client in Rust
  and `kexec`s directly (LinuxBoot / `stboot` pattern):** `soft-bmc` fetches
  iPXE scripts over HTTP(S) using full Linux NIC drivers, evaluates them,
  streams kernel + initrd(s) into `memfd`s, and calls `kexec_file_load`.
- **Ecosystem findings affecting Option B:**
  - **Smee iPXE script syntax:** `external/tinkerbell/smee/internal/ipxe/script/hook.go`
    uses `set`, `${var}` interpolation, `\` continuations, `:label` /
    `&& goto ... || iseq ...` retry expressions, `chain --autofree`, and
    multi-`initrd` concatenation (OS initramfs + per-host `BootstrapURL`). A
    naive `kernel`/`initrd`/`boot`-only parser (like `u-root/pkg/boot/netboot/ipxe`)
    is insufficient; our Rust evaluator must support this subset.
  - **LA57 / 5-level paging landmine for Talos:** `external/boot-to-talos`
    revealed that Talos kernels are compiled **without `CONFIG_X86_5LEVEL`**.
    `kexec`ing into Talos from an amd64 kernel running with 5-level paging
    causes a triple-fault. `soft-bmc`'s x86_64 UKI kernel must compile with
    `CONFIG_X86_5LEVEL=n` or pass `no5lvl`.
  - **arm64 `kexec`:** Upstream Tinkerbell HookOS documented arm64 `kexec`
    panics ([hook#334](https://github.com/tinkerbell/hook/issues/334)). Must be
    tested on arm64 QEMU/OVMF, DGX Spark (GB10), and RPi 5.
  - **GPU passthrough hosts (`mind-pro`):** Khadas Mind 2 + RTX 5060 Ti relies
    on `NO-INIT` PCIe state for KubeVirt passthrough; `soft-bmc` must blacklist
    GPU drivers (`vfio-pci` / `modprobe.blacklist=nouveau,nvidia`).

### 3. Generic LVM Partitioning Template, OS Positioning, and Resizing

- **Requirement:** `soft-bmc` owns local disk partitioning into LVM,
  positioning the main OS, and resizing partitions/LVs as needed via a generic
  LVM partitioning template, while keeping the UEFI ESP (housing `soft-bmc`)
  intact. See
  [ADR-0002](../decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md).
- **Open questions:**
  - **Template schema:** What declarative format (YAML/TOML/JSON) expresses
    disk selection rules (NVMe/SATA/by-id/size), preserved ESP partition, PV/VG
    layout, LV definitions (fixed size, percentage, `%FREE`, thin vs linear),
    filesystem types (`ext4`/`xfs`/`raw`), resize policies (grow/shrink safety
    checks), and OS image/UKI placement?
  - **Talos Linux vs LVM compatibility:** Talos Linux natively expects fixed
    GPT partitions (`EFI`, `BIOS`, `BOOT`, `META`, `STATE`, `EPHEMERAL`) rather
    than LVM for its system partitions, whereas generic Linux distros (Debian,
    NixOS, Ubuntu, Fedora) boot cleanly from LVM root/var/data LVs. How should
    the generic template accommodate both — e.g., supporting hybrid GPT + LVM
    profiles (ESP + optional dedicated OS GPT partitions + LVM VG for data/LV
    workloads) alongside full-LVM root profiles for generic Linux?
  - **GRUB-less EFI boot entries:** When `soft-bmc` positions a new OS on disk,
    how does it register/switch UEFI boot targets without GRUB (directly
    `kexec`ing the installed OS UKI/kernel from `soft-bmc`, or updating
    `systemd-boot` / UEFI `BootOrder`/`BootNext` NVRAM entries)?
  - **Tooling inside the Rust UKI:** Should `soft-bmc` invoke bundled static
    `lvm2` + `e2fsck`/`resize2fs`/`xfs_growfs`/`sgdisk` binaries from Rust, or
    perform GPT parsing in pure Rust (`gptman`) and shell out only to `lvm2` /
    fs resize tools?

### 4. Rust Control Plane: Dev SSH vs Production REST API & CLI Client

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

### 5. EFI-Only Uniformity on Raspberry Pi 5 and arm64 (DGX Spark)

- Enforcing **EFI-only, GRUB-less** boot paths tightens the RPi 5 decision:
  - Raspberry Pi 5 (`BCM2712`) boots natively via EEPROM + `config.txt`, not
    UEFI.
  - To stay strictly EFI-only, RPi 5 requires UEFI firmware (`rpi5-uefi` EDK2
    or U-Boot UEFI) on its boot media/EEPROM.
  - `soft-bmc-arch-arm64` must validate whether `rpi5-uefi` / U-Boot UEFI
    preserves NVMe, PCIe, Ethernet, Device Tree / ACPI, multicore `kexec`, and
    `kexec -p` crash kernels cleanly under both Talos and generic Linux — or
    document if RPi 5 requires an explicit exception.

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
    straight to `soft-bmc` / out-of-band power controller, zero Redfish schema
    boilerplate (Tinkerbell-specific).
- **Virtual testbed:** `external/qemu-bmc` already provides a single-binary
  Redfish + IPMI BMC over QEMU/OVMF with Tinkerbell/Rufio compatibility and
  can anchor Phase 0 validation.
- **Quorum-loss / cold-start resilience:** Because `soft-bmc` lives locally on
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
- **Open empirical choices:** UKI build pipeline (Yocto vs `ukify` +
  minimal Rust initramfs), Rufio Redfish shim vs native `rpc` webhook, Talos
  hybrid GPT+LVM template handling, and RPi 5 UEFI firmware viability — all
  queued in `soft-bmc-arch`.

## Open Questions

- Which UKI build toolchain pairs best with cross-compiled static Rust binaries
  across `x86_64` + `arm64` (Yocto `uki.bbclass` as in `claras-laptop`, vs
  `ukify` + Nix/Buildroot/Alpine minimal initramfs)?
- How should the generic LVM template express both full-LVM generic Linux
  layouts and Talos Linux's fixed GPT partitions (`STATE`/`EPHEMERAL`) cleanly?
- Does Talos Linux allow loading an arbitrary crash kernel via a System
  Extension calling `kexec_file_load` without weakening its security posture?
- Can `rpi5-uefi` (EDK2) or U-Boot UEFI reliably run EFI-only `soft-bmc` +
  `kexec` + `crashkernel=` on Raspberry Pi 5 with NVMe?

## Related

- [Initial Vision Source](../sources/2026-12-06-krystian-initial-vision.md)
- [Architectural Direction Source](../sources/2026-12-06-krystian-architecture-direction.md)
- [ADR-0001](../decisions/ADR-0001-rust-implementation-and-access-profiles.md) · [ADR-0002](../decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
- [Ecosystem Analysis](../development/2026-12-06-ecosystem-analysis.md)
- [Overview](../overview.md) · [Goals](../goals.md) · [Status](../status.md)
- `bd` epic: `soft-bmc-arch` (`soft-bmc-arch-kexec`, `soft-bmc-arch-crashkernel`, `soft-bmc-arch-lvm`, `soft-bmc-arch-control`, `soft-bmc-arch-arm64`, `soft-bmc-arch-capi`)
