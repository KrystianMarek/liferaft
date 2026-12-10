# LVM Storage Template, OS Positioning & Resizing Spike (`liferaft-arch-lvm`)

_Date: 2026-12-07 · Ticket: `liferaft-arch-lvm` · Plan: [doc/plans/2026-12-07-lvm-storage-spike.md](../plans/2026-12-07-lvm-storage-spike.md)_

## Summary

Completed Phase 0 task `liferaft-arch-lvm`, delivering a declarative **generic
LVM partitioning, OS positioning, and safe resizing engine** inside
`liferaft-core::storage` and exposing it over the `liferaft-agent` REST API
(`GET /v1/storage/inspect`, `POST /v1/storage/plan`, `POST /v1/storage/apply`,
and `POST /v1/boot/kexec`).

All three QEMU UEFI verification scenarios passed end-to-end on both `aarch64`
(AAVMF / HVF) and `x86_64` (OVMF / TCG):

1. **Generic Full-LVM Provisioning, OS Positioning, Grow/Shrink & Disk Expansion**
   with bit-for-bit UEFI ESP SHA-256 preservation across every mutation.
2. **Talos Linux v1.9.5 Hybrid GPT + LVM Compatibility** (`ESP` + `META` +
   `STATE` + `EPHEMERAL` + `talos-lvm` -> `vg_data/k8s_pvs`), proving Talos
   boots cleanly without disturbing either `LIFERAFTESP` or `vg_data`.
3. **Crash-Kernel Regression Check**, proving the updated LVM-enabled UKI still
   recovers cleanly within existing `crashkernel=` RAM budgets (`128M`/`192M` on
   `x86_64`, `256M` on `aarch64`).

## Architecture Implemented

- **Pure-Rust Schema, Live Inspector, Reconciliation Planner & Executor**
  (`crates/liferaft-core/src/storage/`):
  - `schema.rs`: Parses YAML/JSON `StorageTemplate` (`liferaft.io/v1alpha1`),
    supports fixed sizes (`512MiB`, `10GiB`), `%VG`, `%FREE`, `remaining` PV
    sizing, `ext4`/`xfs`/`raw` filesystems, `grow-only`/`grow-and-shrink`/`fixed`
    resize policies, and unconditionally rejects any template with
    `spec.esp.preserve: false`.
  - `inspect.rs`: Reads `/sys/block`, parses primary GPT headers and partition
    entries directly in Rust (identifying UEFI ESP via mixed-endian GUID
    `C12A7328-F81F-11D2-BA4B-00A0C93EC93B`), detects `ext4`/`xfs`/`vfat`/`lvm2_pv`
    superblock magic signatures, and queries `lvm {pvs,vgs,lvs} --reportformat json`.
  - `plan.rs`: Pure, side-effect-free reconciliation planner enforcing:
    - **ESP non-destruction** on Partition 1.
    - **Idempotency** (converged layouts return `alreadyConverged: true` and an
      empty action list).
    - **Phase ordering** (`ShrinkFs` -> `ShrinkLv` before `CreateLv`/`ExtendLv`
      -> `GrowFs`, followed by `%FREE` LVs last so freed extents are immediately
      reclaimed in a single declarative apply).
    - **Filesystem safety** (rejects XFS shrink with HTTP `422`; enforces
      `resizePolicy: grow-and-shrink` before shrinking `ext4`).
  - `apply.rs`: Executes typed actions via `sgdisk`, `ioctl(BLKRRPART)`, `lvm`,
    `mke2fs`, `e2fsck -f -p`, `resize2fs -P` (enforcing >= 16 MiB headroom
    before shrink), `resize2fs`, `mkfs.xfs`, and `xfs_growfs`, plus optional
    `osPositioning` file staging on the target root LV.
- **`liferaft-agent` REST API (`crates/liferaft-agent/src/main.rs`):**
  - `GET /v1/storage/inspect`
  - `POST /v1/storage/plan`
  - `POST /v1/storage/apply` (supports `?dry_run=1`)
  - `POST /v1/boot/kexec` (accepts optional `{"ipxeUrl": "..."}` to hand off
    after storage provisioning)
  - Clean iPXE `exit` handling (`[LIFERAFT] IPXE_HOLD`) so the same UKI serves
    both auto-provision and interactive BMC storage workflows without rebuilds.

## Measured UKI Size Delta & Crash-Kernel Impact

Bundling `lvm`, `sgdisk`, `mke2fs`, `e2fsck`, `resize2fs`, `dumpe2fs`,
`mkfs.xfs`, `xfs_growfs`, shared libraries, minimal non-udev `/etc/lvm/lvm.conf`,
and modular `dm_mod`/`dm_snapshot`/`ext4`/`xfs`/`crc32c_generic` kernel modules
produced the following UKI footprint:

| Architecture | UKI Before LVM | UKI After LVM | Delta | `crashkernel=` Regression |
|---|---:|---:|---:|---|
| `aarch64` (`liferaft-dev.efi`) | `28.0 MiB` | `31.6 MiB` (`33,083,392 B`) | `+3.6 MiB` | PASS: generic `256M`, Talos `256M` |
| `x86_64` (`liferaft-dev.efi`) | `17.0 MiB` | `22.1 MiB` (`23,178,752 B`) | `+5.1 MiB` | PASS: generic `128M` & `256M`, Talos `192M` |

## End-to-End QEMU Verification Results

Command: `make test-qemu-lvm ARCH=aarch64` and `make test-qemu-lvm ARCH=x86_64`
(invoking `scripts/test-qemu-lvm.sh`).

### Scenario 1: Generic Full-LVM, OS Positioning, Resize & Disk Expansion

| Verification Step | `aarch64` (AAVMF / HVF) | `x86_64` (OVMF / TCG) |
|---|---|---|
| Initial `GET /v1/storage/inspect` (`/dev/vda`, ESP P1) | PASS | PASS |
| Initial `POST /v1/storage/apply` (`vg_sys/{root,var,data}`, 10 actions) | PASS | PASS |
| Idempotent re-apply (`alreadyConverged: true`, `actions: []`) | PASS | PASS |
| XFS shrink rejection (`var` 320 -> 128 MiB, HTTP `422`) | PASS | PASS |
| Safe `ext4` shrink (`root` 512 -> 384 MiB) + `100%FREE` `data` reclaim | PASS (`root=384`, `data=1084` MiB) | PASS (`root=384`, `data=1084` MiB) |
| Simultaneous rebalance (shrink `data` -> 512, grow `root` -> 512, `xfs_growfs` `var` -> 384 MiB) | PASS | PASS |
| `kexec` into generic Linux mounting `/dev/vg_sys/root` & reading positioned marker | PASS (`9s`, marker intact) | PASS (`11s`, marker intact) |
| ESP partition `[1 MiB..257 MiB)` SHA-256 unchanged after apply + resize + `kexec` | PASS (bit-for-bit identical) | PASS (bit-for-bit identical) |
| Disk `2 GiB -> 3 GiB` expansion (`ExpandGptPartition` + `ResizePv` + `GrowFs`) | PASS (`VG=2812`, `data=1916` MiB) | PASS (`VG=2812`, `data=1916` MiB) |
| ESP SHA-256 unchanged after disk expansion | PASS (bit-for-bit identical) | PASS (bit-for-bit identical) |

### Scenario 2: Talos Linux v1.9.5 Hybrid GPT + LVM Compatibility

| Verification Step | `aarch64` (AAVMF / HVF) | `x86_64` (OVMF / TCG) |
|---|---|---|
| Apply `talos-hybrid` (`ESP` + `META` + `STATE` + `EPHEMERAL` + `talos-lvm` -> `vg_data/k8s_pvs`) | PASS | PASS |
| `kexec` into Talos v1.9.5 onto hybrid disk (maintenance mode reached) | PASS (`11s`) | PASS (`25s`) |
| ESP SHA-256 unchanged after Talos boot | PASS (bit-for-bit identical) | PASS (bit-for-bit identical) |
| Post-Talos inspection confirms GPT partitions 1..5 and `vg_data/k8s_pvs` (`ext4`) intact | PASS | PASS |

### Scenario 3: Crash-Kernel Recovery Regression Check

All 5 runs against the new LVM-bundled UKIs passed with valid ELF `/proc/vmcore`,
`crash-context.json`, live `:8443` diagnostics API, and dev SSH:

- `generic` / `aarch64` / `crashkernel=256M`: **PASS**
- `talos` / `aarch64` / `crashkernel=256M`: **PASS**
- `generic` / `x86_64` / `crashkernel=256M`: **PASS**
- `talos` / `x86_64` / `crashkernel=192M`: **PASS**
- `generic` / `x86_64` / `crashkernel=128M`: **PASS**

## Key Empirical Findings

1. **Linux PID 1 has no `PATH` environment variable:** Linux's `init/main.c`
   only populates `HOME=/` and `TERM=linux` in `envp_init`, causing `musl`
   `execvp` to omit `/sbin` and `/usr/sbin`. Fixed via both PID 1 default
   `PATH=/sbin:/usr/sbin:/bin:/usr/bin` in `liferaft-agent` and `resolve_bin()`
   in `liferaft-core::storage`.
2. **Non-udev initramfs `lvm2` configuration:** Debian Trixie `lvm2` 2.03.x
   requires `udev_sync = 0`, `udev_rules = 0`, `obtain_device_list_from_udev = 0`,
   and `use_devicesfile = 0` in `/etc/lvm/lvm.conf`, plus `/etc/mtab -> /proc/mounts`
   for `xfs_growfs` and `e2fsck`.
3. **Debian Trixie `xfsprogs 6.x` 300 MB minimum:** `mkfs.xfs` refuses XFS
   volumes smaller than `300 MB` without `--unsupported`. For Talos hybrid
   layouts, `STATE` (`100 MiB`) is therefore created as `filesystem: raw` so
   Talos formats it natively on first boot, while `EPHEMERAL` (`>= 1024 MiB`)
   and generic Linux XFS LVs (`>= 320 MiB`) format cleanly with standard XFS.
4. **Backup GPT relocation on expanded raw disks:** Calling `sgdisk -e` before
   creating or expanding partitions ensures the backup GPT header moves to the
   true end of expanded VM/cloud/NVMe disks before partition allocation.
5. **Cross-libc `ioctl` portability:** On `musl`, `libc::Ioctl` is `i32` (not
   `u64` as on `glibc`); typing `BLKRRPART: libc::Ioctl = 0x125f` compiles
   cleanly across both `musl` and `glibc` targets.

## Related

- [Implementation Plan: Generic LVM Storage Spike](../plans/2026-12-07-lvm-storage-spike.md)
- [ADR-0002: EFI-Only GRUB-less OS-Agnostic Boot and LVM Storage](../decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
- [System Architecture Overview](../architecture/system-overview.md)
- [Control Plane Architecture](../architecture/control-plane.md)
- [Crash-Kernel Recovery Spike Report](2026-12-07-crashkernel-spike.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](../considerations/boot-crash-and-capi-risks.md)
