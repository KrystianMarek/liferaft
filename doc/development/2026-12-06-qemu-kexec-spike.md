# QEMU UEFI Virtual Target & EFI-Only iPXE/`kexec` Spike (`liferaft-arch-kexec`)

_Completed: 2026-12-06 · Ticket: `liferaft-arch-kexec` · Plan: [2026-12-06-qemu-kexec-spike.md](../plans/2026-12-06-qemu-kexec-spike.md)_

## Summary

Established the **QEMU UEFI virtual target** (`aarch64` AAVMF + `x86_64` OVMF)
as `liferaft`'s first test target and reusable dev/CI harness, and proved
end-to-end that a minimal pure-Rust `liferaft` UKI:

1. Boots **EFI-only and GRUB-less** (`EDK2 UEFI -> systemd-boot -> Type #2 UKI`)
   from a GPT FAT32 ESP virtual disk (`build/<arch>/disk.raw`).
2. Brings up networking via DHCP (`udhcpc`), launches `dropbear` SSH (`dev`
   profile only), and serves a JSON status endpoint on `:8443`.
3. Evaluates Tinkerbell Smee-compatible iPXE scripts (`set`, `${var}`, `\`,
   `:label`/`goto`/`&&`/`||`/`iseq`, `kernel`, multi-`initrd`, `imgargs`,
   `chain --autofree`, `boot`) in pure Rust (`crates/liferaft-core/src/ipxe.rs`).
4. Invokes `memfd_create` + `SYS_kexec_file_load` + `reboot(LINUX_REBOOT_CMD_KEXEC)`
   directly from Rust (`crates/liferaft-core/src/kexec.rs`) to boot **both** a
   generic Linux target and **Talos Linux v1.9.5** on `aarch64` and `x86_64`
   OVMF (with `no5lvl`).

## Developer Quick Start (QEMU Virtual Target)

```bash
# Run Rust unit tests (includes real Tinkerbell Smee HookScript fixtures)
make test-unit

# Run Rust formatting and clippy lints
make lint

# Build liferaft UKI + EFI-only GRUB-less GPT ESP disk (aarch64 or x86_64)
make build-disk ARCH=aarch64
make build-disk ARCH=x86_64

# Automated E2E kexec verification against mock Tinkerbell Smee
make test-qemu-generic ARCH=aarch64
make test-qemu-talos   ARCH=aarch64
make test-qemu-generic ARCH=x86_64
make test-qemu-talos   ARCH=x86_64

# Interactive boot (forwards guest :22 -> 127.0.0.1:2222, :8443 -> 127.0.0.1:8443)
make qemu-boot ARCH=aarch64
```

Key files created for reuse by `liferaft-arch-crashkernel` and `liferaft-arch-lvm`:

| Path | Role |
|------|------|
| `crates/liferaft-core/src/ipxe.rs` | Pure-Rust Smee-compatible iPXE parser & evaluator (unit-tested) |
| `crates/liferaft-core/src/kexec.rs` | Pure-Rust `kexec_file_load`, `EFI_ZBOOT` (`zstd`/`gzip`) decompression, multi-`initrd` 4-byte padding, `x86_64` LA57 preflight |
| `crates/liferaft-agent/src/main.rs` | Minimal static `musl` PID 1 agent (mounts, NIC bring-up, dev `dropbear`, `:8443` status, iPXE + `kexec`) |
| `tools/builder/Dockerfile` | Multi-arch Debian Trixie UKI builder (`ukify`, `systemd-boot-efi`, `musl-tools`, `dropbear-bin`, `gdisk`, `mtools`) |
| `scripts/build-uki.sh` | Builds static `musl` agent, packages initramfs + kernel via `ukify` into `build/<arch>/liferaft-dev.efi` |
| `scripts/build-esp-disk.sh` | Builds EFI-only 2 GiB GPT disk with 256 MiB FAT32 ESP (`systemd-boot` + UKI, zero GRUB) |
| `scripts/qemu-run.sh` | Reusable QEMU UEFI launcher (`aarch64` HVF/KVM/TCG, `x86_64` OVMF KVM/HVF/TCG, `virtio-rng-pci`) |
| `tools/qemu/mock-smee.py` | Mock Tinkerbell Smee HTTP server serving `/auto.ipxe` -> `/<mac>/hook.ipxe` + kernel/initrd assets |
| `scripts/test-qemu-kexec.sh` | Automated serial-log E2E verification harness |

## Measured Artifact Sizes & E2E Results

Measured on macOS `arm64` host (`qemu-system-aarch64` / `qemu-system-x86_64`
11.1.3, Docker 29.5.2, Rust 1.100.1):

### Artifact Sizes

| Artifact | `aarch64` | `x86_64` | Notes |
|----------|-----------|----------|-------|
| `liferaft-agent` (static `musl`, release) | 1.8 MiB | 2.1 MiB | Includes iPXE, `kexec`, `ruzstd`, `flate2`, `ureq`+`rustls` |
| `liferaft-dev.efi` (Type #2 UKI, `dev`) | 28 MiB | 17 MiB | `x86_64` uses 11 MiB Debian cloud kernel; `aarch64` uses 22 MiB 6.12.18 kernel |
| `systemd-boot.efi` | 112 KiB | 122 KiB | Installed as `EFI/BOOT/BOOTAA64.EFI` / `BOOTX64.EFI` |
| `disk.raw` (GPT + 256 MiB FAT32 ESP) | 2.0 GiB | 2.0 GiB | 1.7 GiB free space reserved for future LVM tests |

### End-to-End Test Matrix

| Test | Arch / Accel | UKI Kernel | Target OS / Kernel | Result | Elapsed |
|------|--------------|------------|--------------------|--------|---------|
| `test-qemu-generic` | `aarch64` (HVF) | `6.12.18-talos` | Generic BusyBox Linux (`6.12.18`) | **PASS** | 13s |
| `test-qemu-talos` | `aarch64` (HVF) | `6.12.18-talos` | Talos v1.9.5 (`arm64`, `EFI_ZBOOT` `zstd`) | **PASS** | 20s |
| `test-qemu-generic` | `x86_64` (TCG `-cpu max`) | Debian `6.12.118-cloud-amd64` (`no5lvl`) | Generic BusyBox Linux (Debian `6.12.118-cloud-amd64`) | **PASS** | 14s |
| `test-qemu-talos` | `x86_64` (TCG `-cpu max`) | Debian `6.12.118-cloud-amd64` (`no5lvl`) | Talos v1.9.5 (`amd64`, `6.12.18-talos`) | **PASS** | 36s |
| Live dev SSH + HTTP | `aarch64` (HVF) | `6.12.18-talos` | `liferaft-dev.efi` (`:2223` + `:18443`) | **PASS** | 8s |
| Rust unit tests | Host (`cargo test`) | — | 9 tests (iPXE Smee fixtures + `kexec` helpers) | **PASS** | <1s |

## Key Technical Findings & Kernel Landmines

1. **Debian `linux-image-cloud-arm64` disables `CONFIG_KEXEC_FILE` (`ENOSYS`):**
   - Verified in `/boot/config-6.12.118+deb13-cloud-arm64`: `# CONFIG_KEXEC_FILE is not set`.
     Calling `SYS_kexec_file_load` fails immediately with `ENOSYS` (errno 38).
   - Conversely, Debian `linux-image-cloud-amd64` **enables** `CONFIG_KEXEC_FILE=y`
     with `# CONFIG_KEXEC_SIG_FORCE is not set`, making it work out of the box
     for `x86_64` UKIs (and proving cross-distro `Debian 6.12.118 -> Talos 6.12.18`
     `kexec`).
   - **Action for Phase 1:** Ship a pinned, purpose-built minimal `liferaft`
     kernel config (with `CONFIG_KEXEC_FILE=y`, `CONFIG_CRASH_DUMP=y`,
     `CONFIG_DM_MOD=y`, and `VA_BITS=48` on `arm64`) rather than relying on
     distro cloud kernels.
2. **ARM64 `EFI_ZBOOT` (`zimg`) decompression is required before `kexec_file_load`:**
   - Talos `vmlinuz-arm64` (22.9 MiB) is a Linux `EFI_ZBOOT` PE/COFF container
     wrapping a `zstd`-compressed `arm64` `Image` (77.1 MiB uncompressed).
   - Linux's `arm64` `kexec_file_load` expects an uncompressed `Image` payload
     (unless `CONFIG_EFI_ZBOOT` decompression is handled in kernel or userspace).
   - `crates/liferaft-core/src/kexec.rs` transparently detects `MZ` + `zimg`
     headers, parses payload offset/size/compression (`zstd` via `ruzstd`,
     `gzip` via `flate2`), and passes the uncompressed `Image` via `memfd_create`.
3. **`libc` 0.2.x omits `SYS_kexec_file_load` on `aarch64-unknown-linux-musl`:**
   - `crates/liferaft-core/src/kexec.rs` pins the Linux ABI syscall numbers
     explicitly (`294` on `aarch64`, `320` on `x86_64`).
4. **Filter `/sys/class/net/*/device` when selecting physical NICs:**
   - Kernels built with `CONFIG_BONDING=y` (such as Talos) auto-create a virtual
     `bond0` interface that sorts alphabetically before `eth0`. Filtering
     `/sys/class/net/<if>/device` ensures `liferaft` selects the real PCI/virtio
     NIC.
5. **Debian Trixie `6.12.118+deb13-cloud-arm64` (`VA_BITS=52` / LPA2) panics on `arm64` UEFI `kexec`:**
   - When `kexec`ed under `arm64` UEFI (reproduced on both Apple HVF and QEMU
     TCG Cortex-A72), Debian Trixie `6.12.118-cloud-arm64` panics early in
     `paging_init -> __map_memblock -> create_kpti_ng_temp_pgd -> early_pgtable_alloc: Failed to allocate page table page`.
   - 48-bit VA `arm64` kernels (such as Talos `6.12.18-talos`) `kexec` cleanly
     under UEFI. Track this constraint for `liferaft-arch-arm64` and Phase 1
     kernel configuration.
6. **`x86_64` `no5lvl` prevents LA57 triple-fault, and QEMU needs `virtio-rng-pci`:**
   - Passing `no5lvl` in the `x86_64` `liferaft` UKI `.cmdline` allowed
     `qemu-system-x86_64 -cpu max` (which exposes `la57`) to `kexec` cleanly
     into Talos v1.9.5 `amd64` with zero triple-fault.
   - Without `-device virtio-rng-pci`, `dropbear` blocked on guest CRNG
     initialization (`Waiting for kernel randomness to be initialised...`).
     Adding `virtio-rng-pci` in `scripts/qemu-run.sh` (plus `virtio_rng` in the
     modular initramfs) made SSH and future TLS key generation instant.

## Related

- [Implementation Plan: QEMU Virtual Target & `kexec` Spike](../plans/2026-12-06-qemu-kexec-spike.md)
- [System Architecture Overview](../architecture/system-overview.md)
- [Control Plane Architecture](../architecture/control-plane.md)
- [Ecosystem Analysis](2026-12-06-ecosystem-analysis.md)
- [ADR-0002: EFI-Only GRUB-less OS-Agnostic Boot and LVM Storage](../decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
- `bd` ticket: `liferaft-arch-kexec`
