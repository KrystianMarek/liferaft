# ADR-0001: Rust Implementation and Dev/Prod Access Profiles

## Status

Proposed

## Date

2026-12-06

## Context

`soft-bmc` runs as a privileged Unified Kernel Image (UKI) initial boot target
and Linux crash kernel (`kexec -p`) on bare-metal Kubernetes hosts. This imposes
four tight engineering constraints:

1. **Small static footprint:** Because `soft-bmc` doubles as a `crashkernel=`
   image, its userspace initramfs must fit comfortably within a small reserved
   RAM window (target <= 128-256 MiB total kernel + initramfs).
2. **Direct low-level Linux control:** `soft-bmc` must call `kexec_file_load`,
   `memfd_create`, parse PE/COFF UKIs and EFI variables, configure netlink
   interfaces, and orchestrate block/LVM storage safely.
3. **High-privilege security posture:** An always-present pre-OS control plane
   with disk-wiping and `kexec` capabilities is a sensitive attack surface.
   Shipping interactive SSH shells in production expands that surface, whereas
   operators still need fast shell debugging during development.
4. **Remote usability without SSH:** Even when the cluster is down or after a
   kernel panic, operators need a clean, auditable interface to inspect node
   state, trigger iPXE/`kexec`, view logs/dmesg, and manage storage templates.

## Decision

1. **Implement `soft-bmc` in Rust.** Build the core UKI userspace agent,
   iPXE/`kexec` engine, storage orchestrator, Redfish/control API, and embedded
   web server as static `musl` Rust binaries cross-compiled for `x86_64` and
   `aarch64`.
2. **Separate dev and production access profiles (Talos-inspired):**
   - **Dev profile:** Includes SSH access (e.g., `dropbear` or Rust SSH server)
     plus debug shell utilities for rapid bring-up and QEMU/hardware iteration.
   - **Production profile:** Excludes SSH and interactive shells entirely. All
     human and automated interaction happens over an authenticated **control
     API** and an embedded **dedicated web app** served directly by `soft-bmc`
     (alongside the Redfish / Rufio BMC surface).

## Consequences

### Positive

- Single static Rust binaries have minimal RAM/initramfs overhead and zero
  runtime GC or interpreter dependencies, improving `crashkernel=` reliability.
- Memory safety and strict typing reduce bug classes in privileged pre-OS
  syscall, PE parsing, and disk/LVM manipulation code.
- Production nodes match Talos Linux's immutable, API-only operational model:
  no SSH daemon, no interactive root shell, auditable API actions, and a
  self-contained recovery web UI even when the Kubernetes cluster is down.
- Dev builds keep ergonomic SSH access for hardware debugging and Phase 0
  spikes.

### Negative

- Upstream bare-metal reference projects (`u-root`, `stboot`, `boot-to-talos`,
  `tinkerbell`, `bmc-shim`, `qemu-bmc`) are predominantly Go, so useful logic
  (Smee iPXE parsing, PE/ZBOOT extraction, Redfish schemas) must be
  re-implemented idiomatically in Rust rather than imported directly as Go
  packages.
- Maintaining a dedicated embedded web app requires frontend build integration
  (kept lightweight and embedded directly into the Rust binary via static
  assets) and careful authN/authZ design (mTLS / short-lived tokens / hardware
  identity) that works during cold-start and quorum-loss recovery.

### Risks

- If the production web app / API suffers a TLS, auth, or UI regression during a
  node crash, operators have no SSH fallback unless they boot a dev-profile UKI
  or use out-of-band serial/iKVM. Phase 0 must design a clear recovery escape
  hatch (e.g., signed break-glass token or serial console status output).

## Alternatives Considered

- **Go (`u-root` / `stboot` stack):** Faster reuse of existing Go packages
  (`u-root/pkg/boot`, `bmclib`), but larger runtime footprint for crash kernels
  and weaker compile-time guarantees for low-level storage/syscall code.
- **Always-on SSH in production:** Simpler initial UX, but widens the attack
  surface and breaks parity with Talos Linux's no-SSH operational model.
- **Shell scripts + BusyBox + `kexec-tools`:** Quick to prototype, but fragile
  for LVM template validation, iPXE evaluation, API/Redfish serving, and web UI
  delivery.

## References

- [Krystian's Architectural Direction](../sources/2026-12-06-krystian-architecture-direction.md)
- [Ecosystem Analysis](../development/2026-12-06-ecosystem-analysis.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](../considerations/boot-crash-and-capi-risks.md)
- `bd` task: `soft-bmc-arch-control`
