# Plan: UKI as Linux Crash Kernel (`crashkernel=` + `kexec_file_load`) Spike (`soft-bmc-arch-crashkernel`)

## Objective

Complete `soft-bmc-arch-crashkernel` on our **QEMU UEFI virtual target**
(`aarch64` AAVMF + `x86_64` OVMF) by proving end-to-end that:

1. A small pure-Rust **`soft-bmc-crashloader`** binary running inside **both
   generic Linux and Talos Linux v1.9.5** reads the local `soft-bmc` Type #2
   UKI from the UEFI ESP, extracts `.linux`, `.initrd`, and `.cmdline` from
   PE/COFF (with transparent `EFI_ZBOOT` decompression on `arm64`), optionally
   appends a dynamic recovery `cpio` overlay, and arms it via
   `SYS_kexec_file_load(..., KEXEC_FILE_ON_CRASH)`.
2. A real kernel panic in the target OS (`sysrq` `c`) jumps directly into the
   reserved `crashkernel=` RAM region and boots `soft-bmc` in **crash recovery
   mode** (`softbmc.mode=crash` + `/proc/vmcore`), where `soft-bmc-agent`
   captures crash diagnostics, exposes them on `:8443` (`/v1/diagnostics/crash`
   and `/v1/status`), and stays reachable without looping back into iPXE.
3. The minimum reliable `crashkernel=` RAM reservation is empirically measured
   across `256M`, `192M`, and `128M` on both `aarch64` and `x86_64` (target
   <= `128-256 MiB`).

## Pre-Plan Kernel Verification Findings

Direct inspection of the target kernels already cached in this repository
confirmed the kernel prerequisites before writing code:

| Kernel | `CONFIG_CRASH_RESERVE` | `CONFIG_CRASH_DUMP` | `CONFIG_PROC_VMCORE` | `CONFIG_KEXEC` (legacy) | `CONFIG_KEXEC_FILE` | `CONFIG_MAGIC_SYSRQ` |
|--------|------------------------|---------------------|----------------------|-------------------------|---------------------|----------------------|
| Talos v1.9.5 `arm64` (`6.12.18-talos`) | `y` | `y` | `y` | **not set** | `y` (`KEXEC_SIG=y`) | `y` (default `0x0`) |
| Talos v1.9.5 `amd64` (`6.12.18-talos`) | `y` | `y` | `y` | **not set** | `y` (`SIG_FORCE` unset) | `y` (default `0x0`) |
| Debian Trixie `amd64` (`6.12.118-cloud`) | `y` | `y` | `y` | `y` | `y` (`SIG_FORCE` unset) | `y` (default `0x1b6`) |

Key architectural consequence: because Talos disables legacy `CONFIG_KEXEC`,
classic `kexec -p` (`kexec_load(2)`) cannot work on Talos. Pure-Rust
`SYS_kexec_file_load` with `KEXEC_FILE_ON_CRASH` (`0x2`) is **required** and
matches our architecture in
[doc/architecture/control-plane.md](../architecture/control-plane.md).

## End-to-End Crash Recovery Flow (QEMU Virtual Target)

```mermaid
sequenceDiagram
    participant UEFI as EDK2 UEFI + systemd-boot
    participant BMC as soft-bmc UKI (Normal)
    participant Smee as Mock Smee HTTP
    participant Target as Target OS (Generic / Talos)
    participant Loader as soft-bmc-crashloader
    participant Crash as soft-bmc UKI (Crash Mode)

    UEFI->>BMC: Boot EFI/Linux/soft-bmc-dev.efi
    BMC->>Smee: Fetch /auto.ipxe + target kernel/initrd
    BMC->>Target: kexec_file_load (crashkernel=256M ...)
    Target->>Target: Reserve crashkernel= RAM region
    Target->>Loader: Run crashloader (init / Talos ExtensionService)
    Loader->>Loader: Mount ESP, extract .linux/.initrd/.cmdline from UKI
    Loader->>Loader: Append dynamic cpio recovery overlay + crash cmdline
    Loader->>Target: SYS_kexec_file_load(..., KEXEC_FILE_ON_CRASH)
    Target--xCrash: Kernel panic (sysrq c) jumps to crashkernel RAM
    Crash->>Crash: Detect /proc/vmcore + softbmc.mode=crash
    Crash->>Crash: Hold in control loop (no auto-iPXE)
    Note over Crash: Expose /v1/diagnostics/crash on :8443 + dev SSH :22
```

## Scope

### Included

- **Core library extensions (`crates/soft-bmc-core`):**
  - `src/uki.rs`: Pure-Rust PE/COFF Type #2 UKI section extractor reading
    `.linux`, `.initrd`, and `.cmdline` using `VirtualSize` (excluding PE
    alignment padding, matching `external/boot-to-talos`).
  - `src/cpio.rs`: Minimal pure-Rust SVR4 `newc` `cpio` archive builder for
    injecting dynamic crash-recovery metadata (`/etc/soft-bmc/crash-context.json`,
    optional static fallback network config) concatenated onto the base
    `.initrd` on 4-byte boundaries.
  - `src/kexec.rs`: Add `kexec_file_load_crash()` (`KEXEC_FILE_ON_CRASH = 0x2`,
    no `reboot(KEXEC)`), `build_crash_cmdline()` (strips conflicting args,
    appends `softbmc.mode=crash softbmc.wait=1 nr_cpus=1 reset_devices`), and
    sysfs helpers (`is_crash_kernel_loaded()`, `crash_reserved_bytes()`).
- **New crash-loader binary (`crates/soft-bmc-crashloader`):**
  - Static `musl` binary (`aarch64` + `x86_64`) that locates the ESP (auto-detect
    GPT ESP partition GUID `C12A7328-F81F-11D2-BA4B-00A0C93EC93B` or explicit
    `--esp-device` / `--uki-path`), mounts it read-only if needed, extracts the
    `soft-bmc` UKI, builds the dynamic recovery overlay, arms
    `KEXEC_FILE_ON_CRASH`, and verifies `/sys/kernel/kexec_crash_loaded == 1`.
- **Crash-mode handling in `soft-bmc-agent` (`crates/soft-bmc-agent`):**
  - Detect crash recovery mode via `/proc/vmcore` or `softbmc.mode=crash`.
  - Automatically hold in control loop (`wait_only = true`, never auto-iPXE).
  - Collect structured `CrashReport` (`/proc/vmcore` presence/size/ELF magic,
    `/sys/fs/pstore` files if present, `/etc/soft-bmc/crash-context.json` from
    the dynamic overlay, and kernel ring buffer summary).
  - Serve `GET /v1/status` (including `boot_mode`) and
    `GET /v1/diagnostics/crash` on `:8443`, and print
    `[SOFT-BMC] CRASH_RECOVERY_READY` on serial console.
- **Talos System Extension packaging & QEMU E2E harness:**
  - Add `squashfs-tools` to `tools/builder/Dockerfile` so the builder can
    produce a test Talos System Extension (`ExtensionService`) layering
    `soft-bmc-crashloader` into Talos v1.9.5's `rootfs.sqsh` (running early
    under `machined` before Kubernetes starts).
  - Extend `scripts/build-uki.sh`, `tools/qemu/mock-smee.py`, and `Makefile`
    with `scripts/test-qemu-crashkernel.sh` (`make test-qemu-crash-generic`,
    `make test-qemu-crash-talos`) to automate panic-to-`soft-bmc` recovery tests
    and `crashkernel=` RAM sweeps (`256M`, `192M`, `128M`) across `aarch64` and
    `x86_64`.

### Excluded (Follow-up Tickets)

- Production mTLS + `soft-bmc-ctl crash inspect` CLI implementation (Phase 1).
- Shipping a signed/published Talos Image Factory OCI extension image to an
  external registry (we validate the exact `ExtensionService` layout locally in
  QEMU and document the Image Factory build spec).
- Real hardware PCIe/NVMe/GPU DMA reset validation on physical `amd64` / `arm64` (e.g., RPi 5) hosts
  (`soft-bmc-arch-arm64` and hardware bring-up).

## Tasks

- [x] **M1 — Pure-Rust UKI Extractor, Dynamic `cpio` Overlay & `KEXEC_FILE_ON_CRASH` (`soft-bmc-core`):**
  - Implement `crates/soft-bmc-core/src/uki.rs` (PE/COFF `.linux`, `.initrd`,
    `.cmdline` extraction) and `crates/soft-bmc-core/src/cpio.rs` (`newc`
    overlay writer).
  - Extend `crates/soft-bmc-core/src/kexec.rs` with `kexec_file_load_crash()`,
    crash cmdline builder, and `/sys/kernel/kexec_crash_*` readers.
  - Add unit tests covering PE UKI parsing, `newc` `cpio` alignment/trailer,
    and crash cmdline rewriting.
- [x] **M2 — `soft-bmc-crashloader` Static `musl` Crate:**
  - Add `crates/soft-bmc-crashloader` to workspace `Cargo.toml`.
  - Implement ESP discovery/mount, UKI extraction, dynamic recovery overlay
    generation, `KEXEC_FILE_ON_CRASH` arming, and verification logging.
- [x] **M3 — Crash-Mode Detection & Diagnostics Endpoint (`soft-bmc-agent`):**
  - Detect `/proc/vmcore` or `softbmc.mode=crash`, suppress auto-iPXE, capture
    `CrashReport` (`vmcore` metadata, `pstore`, dynamic `crash-context.json`,
    `dmesg` tail), and serve `GET /v1/diagnostics/crash` + updated
    `GET /v1/status` on `:8443`.
- [x] **M4 — Generic Linux Panic-to-`soft-bmc` E2E Test (`aarch64` & `x86_64`):**
  - Bake `soft-bmc-crashloader` into `generic-initrd.img`, add `--crash-test`
    to `tools/qemu/mock-smee.py`, and implement `scripts/test-qemu-crashkernel.sh`.
  - Prove full cycle on `aarch64` (HVF) and `x86_64` (OVMF + `no5lvl`): boot
    `soft-bmc` -> `kexec` generic Linux (`crashkernel=...`) -> arm
    `soft-bmc` UKI -> `sysrq c` panic -> boot `soft-bmc` in crash mode ->
    verify `/proc/vmcore`, `GET /v1/diagnostics/crash`, and `crash-context.json`.
- [x] **M5 — Talos Linux v1.9.5 Crash-Kernel E2E Test & RAM Footprint Sweep:**
  - Layer `soft-bmc-crashloader` as a Talos `ExtensionService` in a test Talos
    initramfs overlay (`squashfs-tools` in `tools/builder/Dockerfile`).
  - Prove Talos v1.9.5 (`aarch64` + `x86_64` OVMF) reserves `crashkernel=`,
    arms `soft-bmc` UKI via `SYS_kexec_file_load(KEXEC_FILE_ON_CRASH)`, and
    recovers cleanly into `soft-bmc` on kernel panic (`sysrq` `c`).
  - Sweep `crashkernel=256M`, `192M`, and `128M` (plus `prod` vs `dev` UKI
    footprint) on both architectures to measure the empirical minimum RAM floor.
- [x] **M6 — Spike Report, Wiki Sync & Ticket Closure:**
  - Write `doc/development/2026-12-07-crashkernel-spike.md` with RAM footprint
    measurements, panic-to-ready timings, Talos `ExtensionService` findings,
    and `CONFIG_KEXEC_SIG` notes.
  - Update wiki docs, run all quality gates (`cargo test`, `pre-commit`), close
    `soft-bmc-arch-crashkernel`, commit, and push.

## Milestones

1. **M1–M3:** `soft-bmc-core` (UKI + `cpio` + `KEXEC_FILE_ON_CRASH`),
   `soft-bmc-crashloader`, and crash-aware `soft-bmc-agent` compile cleanly and
   pass all unit tests.
2. **M4:** Automated generic Linux panic-to-`soft-bmc` recovery passes on both
   `aarch64` and `x86_64` OVMF with verified `/proc/vmcore` and `:8443` crash
   diagnostics.
3. **M5–M6:** Talos Linux v1.9.5 panic-to-`soft-bmc` recovery passes, minimum
   `crashkernel=` RAM budget is measured, and findings are documented.

## Dependencies

- Existing QEMU UEFI virtual target harness from `soft-bmc-arch-kexec`
  (`scripts/build-uki.sh`, `scripts/build-esp-disk.sh`, `scripts/qemu-run.sh`,
  `tools/qemu/mock-smee.py`).
- `squashfs-tools` added to `tools/builder/Dockerfile` for Talos test
  extension overlay packaging.
- Cached Talos v1.9.5 artifacts in `.cache/talos/v1.9.5/`.

## Success Criteria

- `cargo test --workspace` passes all unit tests (iPXE, `kexec`, PE UKI
  extraction, `newc` `cpio` overlay, crash cmdline builder).
- `make test-qemu-crash-generic ARCH=aarch64` and `ARCH=x86_64` pass end-to-end:
  target OS arms `soft-bmc` UKI from ESP (`kexec_crash_loaded=1`), panics via
  `sysrq c`, boots `soft-bmc` in `mode=crash`, detects `/proc/vmcore`, and
  returns valid JSON from `GET /v1/diagnostics/crash` (including injected
  dynamic overlay context).
- `make test-qemu-crash-talos ARCH=aarch64` and `ARCH=x86_64` prove Talos v1.9.5
  reserves `crashkernel=`, arms `soft-bmc` via `SYS_kexec_file_load`, and
  recovers into `soft-bmc` on panic (or documents any upstream Talos kernel
  signature restriction with concrete kernel evidence and mitigation).
- Empirical `crashkernel=` RAM sweep (`256M` / `192M` / `128M`) is recorded in
  `doc/development/2026-12-07-crashkernel-spike.md`.
- `pre-commit run --all-files` passes all 10 hooks cleanly.

## Related

- [QEMU Virtual Target & `kexec` Spike Report](../development/2026-12-06-qemu-kexec-spike.md)
- [System Architecture Overview](../architecture/system-overview.md)
- [Control Plane Architecture](../architecture/control-plane.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](../considerations/boot-crash-and-capi-risks.md)
- `bd` task: `soft-bmc-arch-crashkernel`
