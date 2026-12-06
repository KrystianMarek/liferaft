# Plan: QEMU Virtual Target & EFI-Only iPXE/`kexec` Spike (`soft-bmc-arch-kexec`)

## Objective

Establish the **QEMU UEFI virtual target** as `soft-bmc`'s first-class
development and automated test target, and complete `soft-bmc-arch-kexec` by
proving a minimal **Rust** `soft-bmc` UKI:

1. Boots EFI-only and GRUB-less (`UEFI -> systemd-boot -> Type #2 UKI`) from a
   GPT FAT32 ESP virtual disk in QEMU (`aarch64` HVF/KVM and `x86_64`
   OVMF/KVM/TCG).
2. Comes up with networking and dev SSH / basic status endpoint.
3. Fronts a Tinkerbell Smee-compatible iPXE HTTP server (evaluating `set`,
   `${var}` interpolation, `\`, `:label`/`goto`/`&&`/`||`/`iseq`, `kernel`,
   multi-`initrd`, `chain`, `boot`).
4. `kexec_file_load`s cleanly into **any compatible Linux** served by iPXE —
   validated end-to-end against **both** a generic Linux kernel+initramfs and
   **Talos Linux** (including the `x86_64` `no5lvl` / LA57 guard).

## QEMU Virtual Target Pipeline Architecture

```mermaid
flowchart LR
    subgraph BUILD["Containerized Linux Builder (Docker)"]
        CARGO["Cargo static musl\n(soft-bmc-agent)"]
        INITRD["Initramfs\n(agent + dev dropbear\n+ virtio modules)"]
        UKIFY["ukify\n(.linux + .initrd + .cmdline)"]
        ESP["GPT Disk Builder\n(1 GiB FAT32 ESP +\nsystemd-boot + UKI)"]
        CARGO --> INITRD --> UKIFY --> ESP
    end

    subgraph HOST["Dev / CI Host"]
        SMEE["Mock Smee HTTP Server\n(/<mac>/auto.ipxe +\nGeneric Linux & Talos assets)"]
        TEST["Automated Test Harness\n(scripts/test-qemu-kexec.sh)"]
    end

    subgraph QEMU["QEMU UEFI Virtual Target (First Test Target)"]
        FW["EDK2 UEFI\n(AAVMF aarch64 / OVMF x86_64)"]
        DISK["virtio-blk GPT Disk\n(ESP + free space for LVM)"]
        VM["soft-bmc UKI -> kexec -> Target OS"]
        FW --> DISK --> VM
    end

    ESP --> DISK
    VM -- "HTTP (10.0.2.2)" --> SMEE
    TEST -- "serial log + SSH :2222 + REST :8443" --> VM
```

## Scope

### Included

- **Initial Rust workspace (`Cargo.toml`):**
  - `crates/soft-bmc-core`:
    - Pure-Rust Smee-compatible iPXE subset parser & evaluator with unit tests
      covering real Tinkerbell Smee `HookScript` fixtures.
    - Pure-Rust `kexec_file_load` module (`memfd_create`, multi-`initrd`
      concatenation, `SYS_kexec_file_load`, `LINUX_REBOOT_CMD_KEXEC`, and
      `x86_64` 5-level paging / `no5lvl` pre-flight check).
  - `crates/soft-bmc-agent`:
    - Minimal PID 1 spike daemon: mounts virtual filesystems (`/proc`, `/sys`,
      `/dev`, `/dev/pts`, `/run`), configures `virtio-net` via DHCP/static
      fallback, optionally starts `dropbear` SSH (`dev` profile), emits
      structured serial readiness markers, exposes a minimal health/status
      endpoint, fetches iPXE from configured URL, and performs
      `kexec_file_load`.
- **Containerized UKI & GPT ESP image builder (`tools/builder/`):**
  - Reproducible Linux Docker image with `systemd-ukify` (`ukify`),
    `systemd-boot` EFI binaries, `dosfstools`, `mtools`, `sgdisk`, `cpio`,
    `zstd`, `dropbear`, and `musl` cross-toolchains (`x86_64` + `aarch64`).
  - `scripts/build-uki.sh`: builds static `musl` `soft-bmc-agent`, packages
    initramfs + pinned kernel (`no5lvl` on `x86_64`), outputs
    `build/<arch>/soft-bmc-dev.efi`.
  - `scripts/build-esp-disk.sh`: creates a GPT virtual disk (`raw`/`qcow2`)
    with a 1 GiB FAT32 ESP (`systemd-boot` + `EFI/Linux/soft-bmc-dev.efi` +
    empty space reserved for future LVM tests) — **zero GRUB**.
- **Reusable QEMU Virtual Target harness (`tools/qemu/` + `scripts/`):**
  - `scripts/qemu-run.sh`: launches QEMU UEFI (`--arch aarch64|x86_64`, auto
    HVF on Apple Silicon / KVM on Linux / TCG fallback) with EDK2 pflash,
    virtio-blk disk, virtio-net user networking (`hostfwd` SSH `2222`, API
    `8443`), and serial console capture (`ttyAMA0` / `ttyS0`).
  - `tools/qemu/mock-smee.py`: lightweight HTTP server simulating Tinkerbell
    Smee (`/auto.ipxe` with Smee variables/macros + serving kernel/initrd
    assets for both generic Linux and Talos Linux).
  - `scripts/test-qemu-kexec.sh`: non-interactive E2E smoke test verifying the
    complete boot -> iPXE -> `kexec` chain for both targets and failing with
    captured serial logs on timeout or error.
- **Dev/CI ergonomics:**
  - Top-level `Makefile` targets (`build-builder`, `build-uki`, `build-disk`,
    `qemu-boot`, `test-unit`, `test-qemu-generic`, `test-qemu-talos`) plus
    `.gitignore` rules for `build/`, `.cache/`, and `target/`.

### Excluded (Follow-up Tickets Reusing This QEMU Target)

- Crash-kernel `kexec -p` panic loop (`soft-bmc-arch-crashkernel`).
- Generic LVM partitioning, OS positioning, and LV resizing
  (`soft-bmc-arch-lvm`).
- Full production mTLS REST API, `soft-bmc-proto`, and `soft-bmc-ctl` CLI
  (Phase 1 implementation plan).
- `qemu-bmc` Redfish/Rufio CAPI integration (`soft-bmc-arch-capi`).

## Tasks

- [ ] **M1 — Workspace & Core Logic (`soft-bmc-core`):**
  - Scaffold Cargo workspace (`Cargo.toml`, `crates/soft-bmc-core`,
    `crates/soft-bmc-agent`) and add Rust checks to `.pre-commit-config.yaml` /
    `Makefile`.
  - Implement and unit-test Smee-compatible iPXE parser/evaluator (`set`,
    `${var}`, `\`, `:label`, `goto`, `&&`/`||`, `iseq`, `kernel`, multi-`initrd`,
    `imgargs`, `chain`, `boot`).
  - Implement `kexec_file_load` wrapper (`memfd_create`, multi-`initrd`
    concatenation, `SYS_kexec_file_load`, `reboot(KEXEC)`, `no5lvl` check).
- [ ] **M2 — Minimal PID 1 Agent (`soft-bmc-agent`):**
  - Implement minimal Linux init (virtual FS mounts, loopback + virtio NIC
    bring-up, `dev` `dropbear` launch, serial banner, minimal HTTP status,
    iPXE fetch + `kexec` trigger).
- [ ] **M3 — Containerized UKI & GPT ESP Disk Builder:**
  - Create `tools/builder/Dockerfile` (multi-arch `aarch64` + `x86_64` support)
    and `scripts/build-uki.sh` + `scripts/build-esp-disk.sh`.
  - Verify `soft-bmc-dev.efi` and GPT ESP image build cleanly with `systemd-boot`
    and zero GRUB.
- [ ] **M4 — QEMU Virtual Target Harness & Mock Smee Server:**
  - Implement `scripts/qemu-run.sh` (supporting `aarch64` HVF/KVM and `x86_64`
    OVMF/KVM/TCG) and `tools/qemu/mock-smee.py`.
  - Verify UEFI -> `systemd-boot` -> `soft-bmc` UKI boot and dev SSH access in
    QEMU.
- [ ] **M5 — End-to-End `kexec` Validation (Generic Linux + Talos Linux):**
  - Implement `scripts/test-qemu-kexec.sh`.
  - Run and record passing E2E logs for:
    1. `aarch64` UEFI -> `soft-bmc` UKI -> mock Smee iPXE -> `kexec` ->
       Generic Linux (Alpine/Debian kernel+initrd).
    2. `aarch64` UEFI -> `soft-bmc` UKI -> mock Smee iPXE -> `kexec` -> Talos
       Linux (`arm64` kernel+initramfs).
    3. `x86_64` OVMF (`no5lvl`) -> `soft-bmc` UKI -> mock Smee iPXE -> `kexec`
       -> Talos Linux (`amd64` kernel+initramfs) confirming no LA57 triple-fault.
- [ ] **M6 — Spike Findings & Wiki/ADR Update:**
  - Document observed timings, UKI/initramfs sizes, kernel flags, and any
    edge cases in `doc/development/2026-12-06-qemu-kexec-spike.md` and close
    `soft-bmc-arch-kexec`.

## Milestones

1. **M1–M2:** Pure-Rust `soft-bmc-core` (iPXE + `kexec`) unit-tested;
   `soft-bmc-agent` compiles to static `musl` for `aarch64` and `x86_64`.
2. **M3–M4:** QEMU UEFI virtual target boots `soft-bmc` UKI via `systemd-boot`
   with working networking and dev SSH.
3. **M5–M6:** Automated `scripts/test-qemu-kexec.sh` passes end-to-end against
   both generic Linux and Talos Linux on `aarch64` and `x86_64` OVMF.

## Dependencies

- Local host tools (verified installed): `qemu-system-aarch64` /
  `qemu-system-x86_64` 11.1.3 with EDK2 UEFI firmware (`edk2-aarch64-code.fd`,
  `edk2-x86_64-code.fd`), `qemu-img`, Docker 29.5.2, Rust 1.100.1.
- Network access during builder image creation and one-time download of Talos
  Linux release `vmlinuz` + `initramfs.xz` assets into gitignored `.cache/`.

## Success Criteria

- `cargo test` passes all unit tests (including real Tinkerbell Smee iPXE
  script fixtures).
- `make test-qemu-generic` boots QEMU UEFI (`systemd-boot` -> `soft-bmc` UKI,
  no GRUB), fetches iPXE from mock Smee, `kexec_file_load`s into generic Linux,
  and prints target kernel boot marker on serial console.
- `make test-qemu-talos` boots QEMU UEFI (`aarch64` and `x86_64` OVMF with
  `no5lvl`), fetches Smee-formatted Talos iPXE, `kexec_file_load`s into Talos
  Linux, and reaches Talos userspace (`machined` / maintenance mode) without
  triple-faulting.
- All scripts pass `shellcheck` and all docs pass `pre-commit run --all-files`.
- QEMU virtual target is documented and reusable for `soft-bmc-arch-crashkernel`
  and `soft-bmc-arch-lvm`.

## Related

- [System Architecture Overview](../architecture/system-overview.md)
- [Control Plane Architecture](../architecture/control-plane.md)
- [ADR-0002: EFI-Only GRUB-less OS-Agnostic Boot and LVM Storage](../decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
- [Ecosystem Analysis](../development/2026-12-06-ecosystem-analysis.md)
- `bd` task: `soft-bmc-arch-kexec`
