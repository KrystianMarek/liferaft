# Plan: Generic LVM Partitioning Template, OS Positioning & Resizing Spike (`liferaft-arch-lvm`)

## Objective

Complete Phase 0 task `liferaft-arch-lvm` by designing and prototyping a
declarative **generic LVM partitioning template engine** inside `liferaft`
(validated end-to-end on our **QEMU UEFI virtual target** for both `aarch64`
and `x86_64`) that:

1. **Preserves the UEFI ESP (`liferaft` UKI)** unconditionally on every apply
   or resize operation so a bad OS layout can never brick `liferaft`.
2. **Creates, verifies, and idempotently reconciles** GPT partitions, LVM PVs,
   VGs, and LVs (fixed size, percentage, `%FREE`, `ext4` / `xfs` / `raw`) from
   a single declarative YAML/JSON template.
3. **Positions a main OS** (EFI-only, GRUB-less: writing kernel/initrd/UKI
   artifacts to the ESP or `/boot` and populating an LVM root LV, then booting
   it via `kexec_file_load` directly from `liferaft` onto the LVM root).
4. **Safely resizes partitions and LVs** (growing the backing GPT LVM PV
   partition when a disk grows, extending/shrinking LVs with mandatory pre-shrink
   `e2fsck -f` + `resize2fs` ordering and refusal to shrink XFS or undersize
   below used filesystem bytes).
5. **Resolves Talos Linux GPT-vs-LVM compatibility** by supporting both a
   **full-LVM generic Linux profile** and a **Talos hybrid GPT + LVM profile**
   (preserved ESP + Talos GPT `META`/`STATE`/`EPHEMERAL` partitions + LVM VG
   for Kubernetes storage workloads) validated live with Talos v1.9.5 in QEMU.

## Pre-Plan Verification Findings

Direct inspection of our `aarch64` and `x86_64` UKI kernels and Debian Trixie
builder packages confirmed all storage prerequisites before coding:

| Target Kernel / Package | `BLK_DEV_DM` | `DM_SNAPSHOT` | `DM_THIN` | `EXT4` | `XFS` | `VFAT` |
|---|---|---|---|---|---|---|
| `aarch64` (`6.12.18-talos`) | `y` (built-in) | `y` (built-in) | `m` | `y` | `y` | `y` |
| `x86_64` (`6.12.118-deb13-cloud`) | `m` (1 module) | `m` (3 mods) | `m` (7 mods) | `y` | `m` (3 mods) | `m` |

- Debian Trixie package footprint: `lvm2` (`1.28 MiB` `.deb`), `e2fsprogs`
  (`0.59 MiB`), `xfsprogs` (`1.16 MiB`), `gdisk` (`0.23 MiB`) — adding the
  required binaries (`lvm`, `sgdisk`, `mke2fs`, `e2fsck`, `resize2fs`,
  `mkfs.xfs`, `xfs_growfs`) + shared libs adds roughly `~3-4 MiB` compressed to
  the `liferaft` UKI initramfs, staying well inside our proven `crashkernel=`
  budgets (`128M` `x86_64`, `192M-256M` `aarch64`).
- **Talos v1.9.5 volume management:** Talos natively manages `META`, `STATE`,
  and `EPHEMERAL` as GPT partitions (via `VolumeConfig` with `maxSize` / `grow`
  in `v1alpha1`), and explicitly refuses to wipe disks/partitions owned by an
  active LVM PV (`lvm2_pv` signature). Pre-creating bounded Talos GPT partitions
  or reserving a dedicated LVM PV partition alongside `META`/`STATE`/`EPHEMERAL`
  lets Talos coexist cleanly with LVM-backed Kubernetes data volumes while
  keeping Partition 1 (`LIFERAFTESP`) untouched.

## Generic LVM Template Architecture & Layout Profiles

```mermaid
flowchart TB
    TPL["Declarative Storage Template (YAML/JSON)"]
    PLAN["Rust Storage Planner (liferaft-core::storage)\n- Validate schema & invariants\n- Enforce ESP preservation (Partition 1)\n- Compute deterministic diff / action plan"]
    EXEC["Execution Engine (dry-run or apply)\n- GPT ops (sgdisk + partx/BLKRRPART)\n- LVM ops (lvm pvcreate/pvresize/vgcreate/lvcreate/lvextend/lvreduce)\n- FS ops (mkfs.ext4/mkfs.xfs, e2fsck, resize2fs, xfs_growfs)"]
    OS["OS Positioner (EFI-Only, GRUB-less)\n- Stage kernel/initrd/UKI or rootfs\n- Hand off via kexec_file_load or systemd-boot entry"]

    TPL --> PLAN --> EXEC --> OS

    subgraph P1["Profile A: Generic Linux (Full LVM)"]
        A1["P1: ESP (preserved, liferaft UKI)"]
        A2["P2: LVM PV -> VG vg_sys"]
        A3["LV root (ext4, resizable)\nLV var (ext4/xfs, resizable)\nLV data (100%FREE)"]
        A1 --- A2 --> A3
    end

    subgraph P2["Profile B: Talos Hybrid (GPT + LVM)"]
        B1["P1: ESP (preserved, liferaft UKI)"]
        B2["P2..P4: Talos GPT (META 1M / STATE 100M / EPHEMERAL bounded)"]
        B3["P5: LVM PV -> VG vg_data (K8s TopoLVM/OpenEBS/VM disks)"]
        B1 --- B2 --- B3
    end

    EXEC -.-> P1
    EXEC -.-> P2
```

### Declarative Template Schema (v1)

The template schema (`liferaft_core::storage::StorageTemplate`) supports both
YAML and JSON:

```yaml
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: generic-lvm-default
spec:
  disk:
    match:
      byPath: /dev/vda          # optional explicit path or transport/minSize selector
      minSizeMiB: 1024
  esp:
    preserve: true              # hard invariant: never wipe/shrink existing ESP
    minSizeMiB: 256
  gptPartitions:                # optional fixed GPT partitions (e.g. Talos hybrid)
    - name: META
      sizeMiB: 1
      typeGuid: "0FC63DAF-8483-4772-8E79-3D69D8477DE4"
      filesystem: raw
    - name: STATE
      sizeMiB: 100
      typeGuid: "0FC63DAF-8483-4772-8E79-3D69D8477DE4"
      filesystem: xfs
    - name: EPHEMERAL
      sizeMiB: 1024
      typeGuid: "0FC63DAF-8483-4772-8E79-3D69D8477DE4"
      filesystem: xfs
  lvm:
    pvPartitionName: liferaft-lvm
    pvSize: remaining           # fills remaining GPT space (grows on disk expand)
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: 512MiB
        filesystem: ext4
        label: liferaft-root
        resizePolicy: grow-and-shrink
      - name: var
        size: 256MiB
        filesystem: xfs
        label: liferaft-var
        resizePolicy: grow-only
      - name: data
        size: 100%FREE
        filesystem: ext4
        label: liferaft-data
        resizePolicy: grow-only
  osPositioning:
    mode: kexec-lvm-root        # or "talos-hybrid" / "none"
    rootLv: vg_sys/root
```

### Core Safety Invariants

1. **ESP Non-Destruction:** Before executing any partition mutation, the planner
   verifies Partition 1 has GPT Type GUID `C12A7328-F81F-11D2-BA4B-00A0C93EC93B`,
   records its exact start/end LBA and `liferaft*.efi` SHA-256 checksum, and
   forbids any plan that deletes, moves, or shrinks the ESP.
2. **Resize Safety Ordering:**
   - **Grow LV:** `lvextend` first -> `e2fsck -f -p` + `resize2fs` (`ext4`) or
     mount + `xfs_growfs` (`xfs`).
   - **Shrink LV (`ext4` only):** Refuse if `resizePolicy != grow-and-shrink` or
     if `filesystem == xfs` (XFS cannot shrink); run `e2fsck -f -p`, query
     minimum block size (`resize2fs -P`), refuse if target size `< min_size +
     16 MiB` headroom, then `resize2fs <dev> <target>` **before** `lvreduce -y`.
   - **Disk expansion (`pvresize`):** Move GPT backup header (`sgdisk -e`),
     extend the final LVM PV partition preserving its exact start sector, reload
     partition table, run `pvresize`, then extend LVs per template.
3. **Idempotent Dry-Run & Re-Apply:** Running `plan()` on a disk that already
   matches the template yields an empty no-op action list without rewriting
   filesystems or wiping data.

## Scope

### Included

- **`crates/liferaft-core/src/storage/` (pure-Rust schema, planner & executor):**
  - `schema.rs`: `StorageTemplate` YAML/JSON parser (`serde_yaml` / `serde_json`),
    size expressions (`512MiB`, `10GiB`, `50%VG`, `100%FREE`), validation rules.
  - `inspect.rs`: Read live GPT partition table (reusing `esp.rs`), `lvm`
    `pvs`/`vgs`/`lvs` JSON reports (`--reportformat json`), and filesystem type/
    usage (`blkid` / `dumpe2fs`).
  - `plan.rs`: Pure, side-effect-free reconciliation planner computing typed
    `StorageAction` steps (`CreateGptPartition`, `ExpandGptPartition`,
    `CreatePv`, `ResizePv`, `CreateVg`, `CreateLv`, `ExtendLv`, `ShrinkLv`,
    `FormatFs`, `GrowFs`, `ShrinkFs`) + comprehensive unit tests covering
    idempotency, ESP protection, grow/shrink safety, and XFS shrink rejection.
  - `apply.rs`: Action executor calling `sgdisk`, `lvm`, `mke2fs`, `e2fsck`,
    `resize2fs`, `mkfs.xfs`, `xfs_growfs` with structured logging and `--dry-run`.
- **REST API & CLI entrypoints in `liferaft-agent`:**
  - `GET /v1/storage/inspect`: Live JSON snapshot of block devices, GPT
    partitions (with ESP marker), PVs, VGs, and LVs.
  - `POST /v1/storage/plan` & `POST /v1/storage/apply`: Accept a
    `StorageTemplate` JSON/YAML payload, return the computed plan, and apply it
    with ESP preservation checks.
- **Builder & UKI integration:**
  - Add `lvm2`, `e2fsprogs`, `xfsprogs` to `tools/builder/Dockerfile` (both
    `aarch64` and `x86_64`).
  - Bundle static/minimal `lvm`, `sgdisk`, `mke2fs`, `e2fsck`, `resize2fs`,
    `mkfs.xfs`, `xfs_growfs`, plus `dm_mod`/`xfs` kernel modules into the
    `liferaft` UKI initramfs (`scripts/build-uki.sh`) and measure exact UKI &
    `crashkernel=` RAM impact (confirming our `crashkernel=` tests still pass!).
- **QEMU UEFI End-to-End Verification (`scripts/test-qemu-lvm.sh` + `Makefile`):**
  - **Scenario 1 (Full-LVM Generic Linux + OS Positioning + Grow & Shrink):**
    Boot `liferaft` UKI in QEMU (`aarch64` & `x86_64`) on a 2 GiB disk with ESP
    -> apply `generic-lvm` template via `POST /v1/storage/apply` -> verify ESP
    SHA-256 unchanged, `vg_sys/{root,var,data}` created & formatted -> position
    marker rootfs files onto `vg_sys/root` -> `kexec` into generic Linux mounting
    `/dev/vg_sys/root` cleanly! Then reboot into `liferaft`, grow `root` and
    shrink `data` (and verify XFS shrink is safely rejected), verifying data
    integrity and ESP intactness across every step.
  - **Scenario 2 (Talos Hybrid GPT + LVM Compatibility):**
    Apply `talos-hybrid` template (preserved ESP + `META` + `STATE` + bounded
    `EPHEMERAL` + `vg_data` LVM PV) -> `kexec` into Talos Linux v1.9.5 -> verify
    Talos boots cleanly, discovers the `META`/`STATE`/`EPHEMERAL` GPT volumes
    without touching the `LIFERAFTESP` or `vg_data` LVM PV!
  - **Scenario 3 (Crash-Kernel Regression Check):**
    Re-run `test-qemu-crashkernel.sh` after bundling LVM tools to verify the
    larger UKI still recovers cleanly within `crashkernel=256M` (`aarch64`) and
    `crashkernel=128M` / `192M` (`x86_64`).

### Excluded (Follow-up Tickets)

- LUKS2 / TPM2 disk encryption and RAID/mdadm support (Phase 2).
- Dedicated `liferaft-ctl storage` CLI wrapper binary (Phase 1 control-plane
  implementation).
- Real hardware NVMe/SATA testing on physical `amd64` / `arm64` (e.g., RPi 5) hosts (`liferaft-arch-arm64`).

## Tasks

- [x] **M1 — Declarative Schema & Pure Planner (`crates/liferaft-core/src/storage/`):**
  - Implement `schema.rs`, `inspect.rs`, `plan.rs`, `apply.rs`.
  - Add thorough unit tests for schema parsing, ESP protection, idempotent
    re-apply, disk/PV expansion, LV grow/shrink ordering, and XFS shrink refusal.
- [x] **M2 — Storage Endpoints in `liferaft-agent`:**
  - Expose `GET /v1/storage/inspect`, `POST /v1/storage/plan`, and
    `POST /v1/storage/apply` on `:8443` (plus optional `liferaft.storage_wait=1`
    / boot integration).
- [x] **M3 — Bundle LVM & Filesystem Tools into `liferaft` UKI:**
  - Add `lvm2`, `e2fsprogs`, `xfsprogs` to `tools/builder/Dockerfile` and copy
    minimal storage binaries + `dm_mod`/`xfs` modules in `scripts/build-uki.sh`.
  - Measure exact UKI size delta and verify `dm_mod` + `lvm` run cleanly inside
    the initramfs (`lvm.conf` with `use_lvmetad = 0`, `udev_sync = 0`,
    `udev_rules = 0`).
- [x] **M4 — QEMU E2E: Full-LVM Provisioning, OS Positioning & Resize (`aarch64` & `x86_64`):**
  - Create `scripts/test-qemu-lvm.sh` and `make test-qemu-lvm` proving apply,
    idempotent re-apply, OS positioning onto `/dev/vg_sys/root` + `kexec` mount,
    LV grow & safe `ext4` shrink, XFS shrink rejection, and ESP preservation.
- [x] **M5 — QEMU E2E: Talos Hybrid GPT + LVM Compatibility & Crash-Kernel Regression:**
  - Prove Talos v1.9.5 boots onto a `talos-hybrid` disk without disturbing
    `LIFERAFTESP` or `vg_data`, and re-verify `crashkernel=` recovery fits within
    budget after adding LVM tooling.
- [x] **M6 — Spike Report, Wiki Sync & Ticket Closure:**
  - Write `doc/development/2026-12-07-lvm-storage-spike.md` documenting the
    template schema, Talos hybrid GPT+LVM pattern, UKI size/RAM delta, and E2E
    results.
  - Update wiki pages, run `cargo test` + `pre-commit`, close
    `liferaft-arch-lvm`, commit, and push.

## Milestones

1. **M1–M2:** `liferaft-core::storage` + `liferaft-agent` storage API compile
   cleanly and pass all unit tests.
2. **M3–M4:** UKI bundles LVM/FS tools cleanly and full-LVM E2E (apply,
   idempotency, OS positioning + `kexec` root mount, LV grow/shrink, ESP
   integrity) passes on `aarch64` and `x86_64`.
3. **M5–M6:** Talos hybrid GPT+LVM E2E and crash-kernel RAM regression pass,
   and all docs/tickets are updated and pushed.

## Dependencies

- Existing QEMU UEFI virtual target harness (`scripts/build-uki.sh`,
  `scripts/build-esp-disk.sh`, `scripts/qemu-run.sh`, `tools/qemu/mock-smee.py`).
- Existing `crates/liferaft-core/src/esp.rs` GPT ESP discovery helpers.
- `lvm2`, `e2fsprogs`, and `xfsprogs` packages in `tools/builder/Dockerfile`.

## Success Criteria

- `cargo test --workspace` passes all unit tests (including storage schema,
  ESP-preservation invariant, idempotency, LV grow/shrink ordering, and XFS
  shrink rejection).
- `make test-qemu-lvm ARCH=aarch64` and `ARCH=x86_64` pass end-to-end:
  - Generic LVM template creates `vg_sys/{root,var,data}`, preserves ESP
    SHA-256, re-applies as a no-op, positions OS rootfs on `vg_sys/root` and
    boots generic Linux mounting `/dev/vg_sys/root`, and safely grows/shrinks
    LVs without data loss.
  - Talos hybrid template (`META`/`STATE`/`EPHEMERAL` + `vg_data` LVM PV)
    boots Talos v1.9.5 cleanly while preserving both `LIFERAFTESP` and `vg_data`.
- `make test-qemu-crash-generic` / `test-qemu-crash-talos` confirm UKI with LVM
  tools still recovers within the `crashkernel=` RAM budget (documenting any
  delta).
- `pre-commit run --all-files` passes all hooks cleanly.

## Related

- [ADR-0002: EFI-Only GRUB-less OS-Agnostic Boot and LVM Storage](../decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
- [System Architecture Overview](../architecture/system-overview.md)
- [Control Plane Architecture](../architecture/control-plane.md)
- [Crash-Kernel Recovery Spike Report](../development/2026-12-07-crashkernel-spike.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](../considerations/boot-crash-and-capi-risks.md)
- `bd` task: `liferaft-arch-lvm`
