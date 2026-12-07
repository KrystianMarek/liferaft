# Ecosystem Analysis: Similar Projects to `soft-bmc`

_Date: 2026-12-06_

This document synthesizes code-level findings from 10 open-source projects
closely related to `soft-bmc`, cloned into `external/` (gitignored) and indexed
with `codegraph`. Each repository was inspected against the Phase 0 architecture
questions tracked in `soft-bmc-arch`,
[ADR-0001](../decisions/ADR-0001-rust-implementation-and-access-profiles.md),
[ADR-0002](../decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md),
and
[doc/considerations/boot-crash-and-capi-risks.md](../considerations/boot-crash-and-capi-risks.md).

## Current Project Assessment (`soft-bmc`)

`soft-bmc` is in **Phase 0 (Design & Spikes)**. Its architectural direction
defines six pillars:

1. **EFI-only, GRUB-less initial boot target UKI** implemented in **Rust** for
   generic `amd64` and `arm64` UEFI bare-metal hardware (with Raspberry Pi 5 as
   an initial `arm64` SBC reference target).
2. **OS-agnostic iPXE fronting & `kexec`** into **any compatible Linux** served
   by the iPXE server (with Talos Linux as our primary/default cluster OS).
3. **Generic LVM drive partitioning, OS positioning, and resizing** handled by
   `soft-bmc` via a declarative LVM template while preserving the ESP.
4. **Dual access profiles (Talos-style):** SSH in dev builds; no SSH and an
   authenticated **REST API + dedicated CLI client** in production builds (no
   web app).
5. **Crash-kernel recovery loop (`crashkernel=` + `kexec -p`)** returning
   control to `soft-bmc` on a main-OS kernel panic.
6. **Self-managing bare-metal Kubernetes** using CAPI + Tinkerbell (`CAPT`) +
   Talos Linux (`CABPT`/`CACPPT`), with Rufio BMC control bridged to `soft-bmc`
   and external out-of-band power hardware (ATX relay / managed PoE / smart PDU / WoL).

No single existing project implements all six pillars together, and most
reference implementations in this space are written in Go. Their wire protocols,
syscall patterns, and edge cases translate cleanly into idiomatic Rust.

## Cloned & Indexed Reference Repositories

All repositories live under `external/` with local `.codegraph/` indexes:

| Local Path | Upstream | Indexed Scale (`codegraph`) | Primary Relevance to `soft-bmc` |
|---|---|---|---|
| `external/u-root` | `github.com/u-root/u-root` | 1,336 files / 20,075 nodes / 42,540 edges | Go LinuxBoot userland, `kexec_file_load`, arm64 PE/ZBOOT UKI extraction (`pkg/boot/pez`), `ipxe` parser |
| `external/stboot` | `git.glasklar.is/system-transparency/core/stboot` | 48 files / 774 nodes / 1,874 edges | Production UKI initial-boot bootloader (`u-root`-based) doing network setup, HTTPS fetch, verification, and `kexec` |
| `external/tinkerbell` | `github.com/tinkerbell/tinkerbell` | 485 files / 8,994 nodes / 25,757 edges | Unified Smee + Tink + Rufio + Tootles monorepo; exact iPXE templates and Rufio `bmclib` providers |
| `external/tinkerbell-hook` | `github.com/tinkerbell/hook` | 11 files / 63 nodes / 79 edges | Tinkerbell HookOS in-memory installation OS (`hook-bootkit`, `hook-docker`, LinuxKit templates; upstream is transitioning to `tinkerbell/captain`) |
| `external/cluster-api-provider-tinkerbell` | `github.com/tinkerbell/cluster-api-provider-tinkerbell` | 76 files / 654 nodes / 1,762 edges | `CAPT` CAPI provider: `TinkerbellMachine` -> `Hardware` / `Template` / `Workflow` / BMC orchestration |
| `external/boot-to-talos` | `github.com/cozystack/boot-to-talos` | 41 files / 740 nodes / 1,645 edges | Direct `kexec_file_load` into Talos Linux, PE UKI `.linux`/`.initrd`/`.cmdline` extractor, LA57/5-level paging check |
| `external/bmc-shim` | `github.com/ArthurVardevanyan/bmc-shim` | 13 files / 122 nodes / 272 edges | Minimal Redfish BMC server (`Systems`, `Managers`, `Reset`, boot override `PATCH`) with pluggable power backends |
| `external/qemu-bmc` | `github.com/tjst-t/qemu-bmc` | 152 files / 3,323 nodes / 10,631 edges | Single-binary Redfish + IPMI-over-LAN BMC for QEMU/OVMF, explicitly compatible with Tinkerbell/Rufio |
| `external/omni-infra-provider-bare-metal` | `github.com/siderolabs/omni-infra-provider-bare-metal` | 103 files / 1,500 nodes / 2,764 edges | Sidero Labs' own Talos bare-metal iPXE + BMC (IPMI/Redfish/HTTP API) provider |
| `external/emergency-kexec` | `github.com/dasJ/emergency-kexec` | 2 files / 37 nodes / 36 edges | Dynamic `cpio` initrd concatenation pattern for injecting keys and IP config into a `kexec` recovery kernel |

## High-Impact Technical Findings (Code-Verified)

### 1. `x86_64` `kexec` Landmine: 5-Level Paging (LA57)

In `external/boot-to-talos/internal/boot/boot.go` (`RunBootMode`) and
`internal/boot/no5lvl.go`:

- `kexec`ing from an `amd64` host running 5-level paging into a 4-level-paging
  target kernel causes a **triple-fault** during the paging transition.
- Talos `<= v1.11` (Linux 6.12) builds with `CONFIG_PGTABLE_LEVELS=4`
  (`# CONFIG_X86_5LEVEL is not set`), whereas Talos `v1.12+` (Linux 6.18)
  enables `CONFIG_PGTABLE_LEVELS=5`.
- **Implication for `soft-bmc`:** To stay OS-agnostic across both 4-level and
  5-level `x86_64` target kernels (including Talos `<= v1.11` and custom
  kernels), `soft-bmc`'s `x86_64` UKI carries `no5lvl` in its embedded
  `.cmdline`.

### 2. UKI Extraction & Zero-Disk `memfd_create` + `kexec_file_load` (Portable to Rust)

Three indexed codebases together solve UKI parsing and `kexec` across both
amd64 and arm64 without temporary disk writes or external C binaries:

- `external/boot-to-talos/internal/uki/extract.go` extracts `.linux`,
  `.initrd`, and `.cmdline` sections from a PE/COFF UKI in ~55 lines, and
  `internal/boot/boot.go` (`CreateMemfdFromReader` + `KexecLoadFromAssets`)
  loads them directly via `memfd_create` + `kexec_file_load` with explicit
  diagnostics for Secure Boot / kernel lockdown (`EPERM`, `EKEYREJECTED`).
- `external/u-root/pkg/boot/pez/pez.go` (`Extract`) and `pkg/boot/linux.go`
  (`loadImage`) handle **arm64** PE/COFF UKI `.linux` extraction **plus** Linux
  `EFI_ZBOOT` (`zimg`) zstd decompression before `kexec.FileLoad`.
- `external/emergency-kexec/kexec.nix` demonstrates concatenating a small
  runtime-generated `cpio.gz` overlay (`cat base-initrd extra.gz > final.gz`) to
  inject identity/keys and static IP configuration into a recovery initramfs at
  load time.
- **Rust implementation note:** All three map cleanly to Rust (`goblin` for
  PE/COFF sections, `zstd` for arm64 `EFI_ZBOOT`, and `rustix`/`nix`/`libc` for
  `memfd_create` + `SYS_kexec_file_load`).

### 3. Tinkerbell Smee iPXE Compatibility vs `u-root`'s Parser

Comparing `external/tinkerbell/smee/internal/ipxe/script/hook.go` against
`external/u-root/pkg/boot/netboot/ipxe/ipxe.go` clarifies what an OS-agnostic
iPXE evaluator in `soft-bmc` must support:

- `u-root`'s `ipxe.ParseConfig` **cannot** parse Smee's default `HookScript`
  unmodified: it only handles bare `kernel`, `initrd`, and `boot` lines.
- Smee's `HookScript` uses `set`, `${var}` interpolation, `\` line
  continuations, `:label` / `&& goto ... || iseq ...` retry loops, `chain
  --autofree` (in `CustomScript`), and **two** sequential `initrd` statements
  (the OS initramfs followed by an optional per-host `BootstrapURL` cpio
  archive).
- `external/omni-infra-provider-bare-metal/internal/provider/ipxe/handler.go`
  shows Sidero's minimal iPXE dialect (`chain --replace`, `imgfree`, `kernel`,
  `initrd`, `boot`, `exit`, `sanboot`).
- **Implication for `soft-bmc`:** Writing a small (~150-200 line) Rust iPXE
  subset evaluator supporting `set`/`${var}`, `\`, `chain`, `imgfree`,
  multi-`initrd` concatenation, `exit`/`sanboot` local-boot signaling, and
  stripping `&&`/`||` retry suffixes covers Tinkerbell Smee, Sidero/Omni, and
  standard Linux iPXE servers cleanly.

### 4. Rufio BMC Integration: Redfish Shim vs Native Rufio `rpc` Provider

Inspecting `external/tinkerbell/rufio/internal/controller/client.go` and
`api/v1alpha2/tinkerbell/bmc/operations.go` reveals two clean options for
bridging Rufio to `soft-bmc`:

- **Option 1 — Lightweight Redfish shim** (modeled on
  `external/bmc-shim/internal/server/server.go` and
  `external/qemu-bmc/internal/redfish/handler_systems.go`): exposes
  `/redfish/v1/Systems/{id}`, `PATCH` boot override (`BootSourceOverrideTarget`
  `Pxe`/`Hdd`/`UefiHttp`, `BootSourceOverrideEnabled` `Once`/`Continuous`), and
  `Actions/ComputerSystem.Reset` (`On`, `ForceOff`, `GracefulShutdown`,
  `ForceRestart`, `PowerCycle`). Works uniformly with Rufio (`gofish`), Metal3,
  and Omni. Note Rufio allows disabling ETag checks (`DisableEtagMatch`) and
  using basic auth (`UseBasicAuth`).
- **Option 2 — Rufio's native `rpc` HTTP provider**
  (`bmclib/v2/providers/rpc`, wired in `rufio/internal/controller/client.go`):
  Rufio sends HMAC-signed HTTP webhooks (`X-Rufio-Signature`,
  `X-Rufio-Timestamp`) directly to a custom HTTP consumer URL, avoiding Redfish
  schema boilerplate altogether (at the cost of being Tinkerbell-specific).
  Rufio also natively supports `bmclib/v2/providers/homeassistant` for smart
  plugs/switches.

### 5. CAPT (`cluster-api-provider-tinkerbell`) & Talos

Inspecting `external/cluster-api-provider-tinkerbell/controller/machine/`:

- `template.go` (`workflowTemplate`) defaults to an `oci2disk` + `ext4`
  `cloud-init` + `waitdaemon`/`kexec` workflow aimed at Ubuntu/cloud-init OSes.
- For Talos Linux, `soft-bmc` must supply a Talos-compatible template via
  `TinkerbellMachine.Spec.TemplateOverride`,
  `TinkerbellCluster.Spec.TemplateOverrideRef`, or the
  `hardware.tinkerbell.org/capt-template-override` Hardware annotation.
- `workflow.go` (`createWorkflow`) sets `BootOptions.ToggleAllowNetboot = true`
  and delegates BMC boot actions to Tinkerbell's `Workflow` controller whenever
  `Hardware.Spec.BMCRef != nil`.

### 6. Ready-Made QEMU/OVMF Test Harness for Phase 0 Spikes

`external/qemu-bmc` is a single binary that wraps QEMU/OVMF with both Redfish
(HTTPS, `ETag`/`If-Match`, `BootSourceOverride`, `HttpBootUri`, `VirtualMedia`,
`uefiOrderDirty` OVMF boot-order cleanup) and IPMI-over-LAN, plus fault
injection (`internal/fault/`). It is explicitly designed to test
Tinkerbell/Rufio against virtual bare-metal nodes and can directly power the
Phase 0 EFI-only QEMU/OVMF spikes (`soft-bmc-arch-kexec` and
`soft-bmc-arch-capi`).

### 7. Lean Bootloader UKI (`stboot`) vs Heavy Workflow OS (`tinkerbell-hook`)

- `external/stboot` (`stboot.go`, `host/network/network.go`) validates keeping
  the initial-boot UKI minimal: DHCP/static networking, HTTPS fetch with
  retries/deadlines, signature verification, `kexec`, and an explicit recovery
  fallback when normal boot fails.
- By contrast, `external/tinkerbell-hook` (`images/hook-bootkit`,
  `images/hook-docker`, now being succeeded upstream by
  `github.com/tinkerbell/captain`) runs a container runtime inside an in-memory
  installation OS to execute Tinkerbell actions. Building `soft-bmc` as a
  static Rust binary keeps the UKI small enough to serve as a `crashkernel=`
  image with its production REST API and LVM tooling (no web UI or container
  runtime needed), while still allowing `kexec` into HookOS or Captain when
  needed.

## Recommended Next Actions for Phase 0 Spikes

| `bd` Ticket | Action Informed by This Analysis |
|---|---|
| `soft-bmc-arch-kexec` | Use `qemu-bmc` + QEMU/OVMF (EFI-only, GRUB-less) to prove a Rust UKI (`no5lvl` on amd64) with a Smee-compatible iPXE subset evaluator and `memfd_create` + `kexec_file_load` into both Talos and a generic Linux kernel. |
| `soft-bmc-arch-crashkernel` | Prototype extracting `.linux`/`.initrd`/`.cmdline` from the ESP UKI in Rust (`boot-to-talos/internal/uki` + `u-root/pkg/boot/pez` patterns), appending dynamic recovery `cpio` (`emergency-kexec` pattern), and invoking `kexec_file_load(..., KEXEC_FILE_ON_CRASH)`. |
| `soft-bmc-arch-lvm` | Design the generic LVM partitioning template (ESP preservation, PV/VG/LV sizing, resizing, OS positioning) and validate both generic Linux LVM root and Talos GPT-vs-LVM coexistence in QEMU/OVMF. |
| `soft-bmc-arch-control` | Design the Rust workspace, dev-SSH vs prod-no-SSH build profiles, REST API + dedicated CLI client auth/TLS model, and UKI memory footprint budget. |
| `soft-bmc-arch-arm64` | Validate generic `arm64` UEFI + `EFI_ZBOOT` extraction + `kexec_file_load`, including Raspberry Pi 5 (active EDK2 `rpi5-uefi` forks vs U-Boot UEFI) as initial `arm64` SBC test hardware. |
| `soft-bmc-arch-capi` | Decide between a portable Redfish shim (`bmc-shim`/`qemu-bmc` pattern) vs Rufio's native `rpc` webhook provider, and define the CAPT `TemplateOverride` for Talos + `soft-bmc`. |

## Related

- [Overview](../overview.md)
- [ADR-0001](../decisions/ADR-0001-rust-implementation-and-access-profiles.md) · [ADR-0002](../decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](../considerations/boot-crash-and-capi-risks.md)
- [Initial Vision Source](../sources/2026-12-06-initial-vision.md)
- [Architectural Direction Source](../sources/2026-12-06-architecture-direction.md)
- [Goals](../goals.md) · [Status](../status.md) · [Index](../index.md) · [Log](../log.md)
