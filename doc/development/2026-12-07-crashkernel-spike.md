# UKI Crash-Kernel Recovery Spike (`liferaft-arch-crashkernel`)

Empirical report for Phase 0 task `liferaft-arch-crashkernel`: proving that the
`liferaft` Type #2 Unified Kernel Image (UKI) doubles as the Linux crash kernel
(`crashkernel=` + `SYS_kexec_file_load(..., KEXEC_FILE_ON_CRASH)`), automatically
recovering panicked generic Linux and Talos Linux v1.9.5 nodes back into
`liferaft` on our **QEMU UEFI virtual target** (`aarch64` AAVMF and `x86_64`
OVMF).

## Quick Start

```bash
# Generic Linux panic-to-liferaft recovery (aarch64 or x86_64)
make test-qemu-crash-generic ARCH=aarch64 CRASHKERNEL=256M
make test-qemu-crash-generic ARCH=x86_64  CRASHKERNEL=128M

# Talos Linux v1.9.5 panic-to-liferaft recovery (aarch64 or x86_64)
make test-qemu-crash-talos   ARCH=aarch64 CRASHKERNEL=256M
make test-qemu-crash-talos   ARCH=x86_64  CRASHKERNEL=128M
```

## Components Implemented

| Component | Path | Role |
|---|---|---|
| Pure-Rust UKI extractor | `crates/liferaft-core/src/uki.rs` | Zero-dependency PE/COFF Type #2 parser extracting `.linux`, `.initrd`, and `.cmdline` via `VirtualSize` (excluding PE alignment padding) |
| Pure-Rust `newc` `cpio` builder | `crates/liferaft-core/src/cpio.rs` | Builds 4-byte-aligned SVR4 `070701` `cpio` overlays for dynamic `/etc/liferaft/crash-context.json` and pre-init injection |
| Pure-Rust GPT ESP discovery | `crates/liferaft-core/src/esp.rs` | Parses GPT primary headers directly from `/sys/block/*` (`C12A7328-F81F-11D2-BA4B-00A0C93EC93B`), mounts `vfat` read-only, locates `EFI/Linux/liferaft*.efi` |
| `KEXEC_FILE_ON_CRASH` & cmdline | `crates/liferaft-core/src/kexec.rs` | `kexec_file_load_crash()` (`flags = 0x2`), `build_crash_cmdline()` (`liferaft.mode=crash liferaft.wait=1 nr_cpus=1 reset_devices`), sysfs crash readers |
| `liferaft-crashloader` | `crates/liferaft-crashloader/src/main.rs` | Static `musl` binary (`580 KiB` `aarch64`, `597 KiB` `x86_64`) with both standalone userspace mode and PID 1 `rdinit=/liferaft-preinit` mode |
| Crash-aware `liferaft-agent` | `crates/liferaft-agent/src/main.rs` | Injects `/liferaft-preinit` + embedded UKI on `crashkernel=` `kexec`; in crash mode detects `/proc/vmcore` + `liferaft.mode=crash`, holds control loop (no auto-iPXE), serves `GET /v1/diagnostics/crash` & `GET /v1/status` |
| Talos crash test harness | `scripts/build-talos-crash-initrd.sh`, `scripts/test-qemu-crashkernel.sh` | Layers a verification + `sysrq c` test `ExtensionService` into Talos v1.9.5 `rootfs.sqsh` and verifies `/proc/vmcore` ELF magic, `crash_context`, `:8443` API, and dev SSH |

## Key Architectural Findings

### 1. Talos `machined` Drops `CAP_SYS_BOOT` for All Containers & ExtensionServices

In Talos Linux, `machined` drops `CAP_SYS_BOOT` (and `CAP_SYS_MODULES`) from
the capability bounding set of `containerd` and all child processes whenever
`kernel.kexec_load_disabled == 0`. During testing, invoking
`SYS_kexec_file_load(..., KEXEC_FILE_ON_CRASH)` from a privileged Talos
`ExtensionService` (`ext-liferaft-crashloader`) returned `EPERM` (`os error 1`)
even with `writeableSysfs: true`, `maskedPaths: []`, and `readonlyPaths: []`.

### 2. Storage Drivers Are Modular on `x86_64` Talos (`virtio_blk=m`)

While `arm64` Talos `6.12.18-talos` builds `virtio_blk` into the kernel image,
`amd64` Talos builds `virtio_blk` as a loadable module inside `rootfs.sqsh`.
Early initramfs code running before `udevd` therefore cannot rely on mounting
a local GPT ESP block device across all architectures and storage controllers.

### 3. Solution: `liferaft` `rdinit=/liferaft-preinit` Injection (OS-Agnostic & Zero-Modification)

Because `liferaft-agent` already owns the `kexec_file_load()` transition into
the target OS and already has access to the local ESP UKI before `kexec`:

1. Whenever the target kernel command line includes `crashkernel=` (and no
   explicit `rdinit=`), `liferaft-agent` reads `EFI/Linux/liferaft-*.efi` from
   the ESP and appends a single concatenated `newc` `cpio` overlay containing
   `/liferaft-preinit` (`580-597 KiB`) and `/liferaft-crash.efi` (`17-28 MiB`),
   adding `rdinit=/liferaft-preinit` to the target kernel command line.
2. The target kernel (including **100% unmodified stock upstream Talos Linux**)
   executes `/liferaft-preinit` as PID 1 **with full `CAP_SYS_BOOT`** before
   `/init` or `machined` starts.
3. `/liferaft-preinit` mounts only `/proc` and `/sys` (never touching `/dev` or
   console fds), extracts `.linux`/`.initrd`/`.cmdline` from
   `/liferaft-crash.efi`, appends a dynamic `/etc/liferaft/crash-context.json`
   `cpio` overlay, arms `SYS_kexec_file_load(..., KEXEC_FILE_ON_CRASH)`,
   verifies `/sys/kernel/kexec_crash_loaded == 1`, unlinks both temporary files
   to immediately reclaim all initramfs RAM, unmounts `/sys` and `/proc`, and
   `execv("/init")`s directly into the target OS.
4. Talos `machined` then boots normally and drops `CAP_SYS_BOOT` for all
   containers and pods, **preventing runtime workloads from disarming or
   tampering with the armed crash kernel**.

Important pitfall discovered and fixed during the spike:

- **Container PID 1 namespace collision:** Inside a container PID namespace, a
  container's entrypoint also observes `getpid() == 1`. Pre-init detection must
  key off `argv[0]` (`liferaft-preinit`) rather than `std::process::id() == 1`.
- **Clean `devtmpfs` handoff to Talos `/init`:** Mounting `devtmpfs` onto `/dev`
  or touching stdio fds in pre-init caused `EBUSY` when Talos `/init` mounted
  `devtmpfs`. Embedding the UKI in the ephemeral overlay removes any need to
  mount `/dev` in pre-init at all.

### 4. Kernel Signature Verification (`CONFIG_KEXEC_SIG`)

| Target Kernel | Kexec Signature Config | Observed Behavior on Unsigned Dev UKI |
|---|---|---|
| Talos v1.9.5 `arm64` (`6.12.18-talos`) | `CONFIG_KEXEC_IMAGE_VERIFY_SIG=y`, `CONFIG_KEXEC_SIG_FORCE` unset | Logs `PEFILE: Unsigned PE binary` and **allows** arming (`kexec_crash_loaded=1`) |
| Talos v1.9.5 `amd64` (`6.12.18-talos`) | `CONFIG_KEXEC_BZIMAGE_VERIFY_SIG=y`, `CONFIG_KEXEC_SIG_FORCE` unset | **Allows** arming (`kexec_crash_loaded=1`) |
| Debian Trixie `amd64` (`6.12.118-cloud`) | `CONFIG_KEXEC_SIG` enabled, `CONFIG_KEXEC_SIG_FORCE` unset | **Allows** arming (`kexec_crash_loaded=1`) |

For Phase 3 Secure Boot hardening (`lockdown=integrity` or `KEXEC_SIG_FORCE=y`),
the `liferaft` UKI `.linux` payload must be signed with a key enrolled in MOK /
kernel trusted keyring.

## Empirical `crashkernel=` RAM Sweep & E2E Results

### Artifact Sizes (Dev Profile)

| Artifact | `aarch64` | `x86_64` |
|---|---|---|
| `liferaft-crashloader` (static `musl`) | `580 KiB` | `597 KiB` |
| `liferaft-dev.efi` (UKI with `dropbear` + `crashloader`) | `28 MiB` (`77.1 MiB` uncompressed Talos `Image`) | `17 MiB` (`11.7 MiB` Debian `bzImage`) |
| `liferaft` initrd inside UKI | `6.1 MiB` | `5.9 MiB` |

### End-to-End Crash Recovery Matrix

All passing runs verified: (1) target OS reserved `crashkernel=`, (2)
`kexec_crash_loaded=1` armed (and verified alive inside Talos userspace after
`machined` startup), (3) real `sysrq c` kernel panic, (4) automatic jump into
`liferaft` UKI (`boot_mode=crash`, `state=crash-recovery`), (5) valid ELF
`/proc/vmcore` (`\x7fELF`), (6) dynamic `/etc/liferaft/crash-context.json`
present in `GET /v1/diagnostics/crash`, and (7) live `dropbear` SSH banner on
`:22`.

| Target OS | Arch (QEMU Accel) | VM RAM | `crashkernel=` | Result | Wall Time | `/proc/vmcore` Size | Notes |
|---|---|---|---|---|---|---|---|
| Generic Linux (`6.12.18-talos`) | `aarch64` (HVF) | 2048 MiB | `256M` | **PASS** | 15s | 1.82 GiB (`1950359552 B`) | Recommended default for stock Talos `arm64` kernel |
| Generic Linux (`6.12.18-talos`) | `aarch64` (HVF) | 2048 MiB | `192M` | **PASS** | 16s | 1.88 GiB (`2017468416 B`) | Empirical floor with 77.1 MiB uncompressed `arm64` kernel |
| Generic Linux (`6.12.18-talos`) | `aarch64` (HVF) | 2048 MiB | `128M` | **OOM** | 9s | — | Arms cleanly, OOMs in `psi_proc_init` because uncompressed Talos `arm64` `Image` alone is 77.1 MiB |
| Generic Linux (`6.12.118-deb13`) | `x86_64` (TCG `-cpu max`) | 2048 MiB | `256M` | **PASS** | 20s | 1.79 GiB (`1918169088 B`) | Clean recovery with `no5lvl` |
| Generic Linux (`6.12.118-deb13`) | `x86_64` (TCG `-cpu max`) | 2048 MiB | `192M` | **PASS** | 20s | 1.85 GiB (`1985277952 B`) | Clean recovery |
| Generic Linux (`6.12.118-deb13`) | `x86_64` (TCG `-cpu max`) | 2048 MiB | `128M` | **PASS** | 23s | 1.91 GiB (`2052386816 B`) | Full dev UKI + `dropbear` + HTTP API fits in 128 MiB |
| Talos Linux v1.9.5 (`6.12.18-talos`) | `aarch64` (HVF) | 3072 MiB | `256M` | **PASS** | 16s | 2.82 GiB (`3024101376 B`) | Pre-init armed; verified in Talos userspace; `sysrq c` panic |
| Talos Linux v1.9.5 (`6.12.18-talos`) | `aarch64` (HVF) | 3072 MiB | `192M` | **PASS** | 17s | 2.88 GiB (`3091210240 B`) | Pre-init armed; verified in Talos userspace; `sysrq c` panic |
| Talos Linux v1.9.5 (`6.12.18-talos`) | `x86_64` (TCG `-cpu max`) | 3072 MiB | `256M` | **PASS** | 43s | 2.81 GiB (`3014963200 B`) | Pre-init armed (embedded UKI); verified in Talos userspace |
| Talos Linux v1.9.5 (`6.12.18-talos`) | `x86_64` (TCG `-cpu max`) | 3072 MiB | `128M` | **PASS** | 43s | 2.93 GiB (`3149180928 B`) | Full dev UKI + Talos v1.9.5 panic recovery inside 128 MiB |

### Recommended `crashkernel=` Defaults

- **`x86_64` (`TARGET=qemu` cloud UKI, `~23 MiB`):** `crashkernel=128M` is empirically proven (`192M` or `256M` optional headroom).
- **`x86_64` (`TARGET=baremetal` full UKI with Wi-Fi firmware + bare-metal NIC/storage drivers, `~37.8 MiB`, `.initrd` unpacks to `74.54 MiB`):** Use **`crashkernel=384M`** (empirically verified live on ThinkPad T490s across Ubuntu 24.04.5 LTS and Talos `v1.14.7`, `16.6 GB` valid ELF `/proc/vmcore`, `12s` recovery). `crashkernel=192M` fails with `Initramfs unpacking failed: write error` because Linux caps rootfs `tmpfs` at 50% of usable RAM (~`70 MiB` out of `192 MiB`), truncating `/lib/modules`, `/lib/firmware`, and `dropbear`.
- **`aarch64`:** `crashkernel=256M` (`384M` recommended for `TARGET=baremetal` UKIs with Wi-Fi firmware) when using stock Talos `arm64` kernel (`77.1 MiB` uncompressed; `192M` is the empirical floor for `TARGET=qemu`).

## Related

- [Crash-Kernel Recovery Spike Plan](../plans/2026-12-07-crashkernel-spike.md)
- [QEMU Virtual Target & `kexec` Spike Report](2026-12-06-qemu-kexec-spike.md)
- [System Architecture Overview](../architecture/system-overview.md)
- [Control Plane Architecture](../architecture/control-plane.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](../considerations/boot-crash-and-capi-risks.md)
- `bd` task: `liferaft-arch-crashkernel`
