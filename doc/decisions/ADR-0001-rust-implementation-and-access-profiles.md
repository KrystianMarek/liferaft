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
4. **Remote usability without SSH or web-UI bloat:** Even when the cluster is
   down or after a kernel panic, operators need a clean, scriptable, auditable
   interface to inspect node state, trigger iPXE/`kexec`, stream logs/dmesg,
   and manage storage templates without embedding frontend assets in the UKI.

## Decision

1. **Implement `soft-bmc` in Rust.** Build the core UKI userspace agent,
   iPXE/`kexec` engine, storage orchestrator, Redfish/REST API server, and
   dedicated CLI client as Rust crates in a single workspace (static `musl`
   binaries cross-compiled for `x86_64` and `aarch64` on nodes, plus a native
   operator CLI binary).
2. **Separate dev and production access profiles (Talos + `talosctl` model):**
   - **Dev profile:** Includes SSH access (e.g., `dropbear` or Rust SSH server)
     plus debug shell utilities alongside the REST API for rapid bring-up and
     QEMU/hardware iteration.
   - **Production profile:** Excludes SSH, interactive shells, and any web UI.
     All human and automated interaction happens over an authenticated **REST
     API** served by the UKI (alongside the Redfish / Rufio BMC surface),
     operated via a **dedicated CLI client**.

## Consequences

### Positive

- Single static Rust binaries with no web-UI/frontend assets minimize UKI RAM
  and storage footprint, improving `crashkernel=` reliability.
- Memory safety and strict typing reduce bug classes in privileged pre-OS
  syscall, PE parsing, and disk/LVM manipulation code.
- Production nodes match Talos Linux's immutable, API-only operational model:
  no SSH daemon, no interactive root shell, auditable REST actions, and
  ergonomic automation/recovery through a dedicated CLI client even when the
  Kubernetes cluster is down.
- Shared Rust request/response types between the UKI REST server and the CLI
  client guarantee compile-time API contract parity.
- Dev builds keep ergonomic SSH access for hardware debugging and Phase 0
  spikes.

### Negative

- Upstream bare-metal reference projects (`u-root`, `stboot`, `boot-to-talos`,
  `tinkerbell`, `bmc-shim`, `qemu-bmc`) are predominantly Go, so useful logic
  (Smee iPXE parsing, PE/ZBOOT extraction, Redfish schemas) must be
  re-implemented idiomatically in Rust rather than imported directly as Go
  packages.
- Authentication/TLS (mTLS client certs or signed tokens) must work cleanly
  between the CLI client and nodes during cold-start and quorum-loss recovery
  without depending on an external identity provider.

### Risks

- If the production REST API suffers a TLS, auth, or runtime regression during
  a node crash, operators have no SSH fallback unless they boot a dev-profile
  UKI or use out-of-band serial/iKVM. Phase 0 must design clear serial-console
  diagnostics and a break-glass recovery procedure.

## Alternatives Considered

- **Embedded Web App / Web UI in the UKI:** Rejected — adds unnecessary
  frontend build complexity, attack surface, and UKI size when a REST API +
  dedicated CLI client covers both human operations and automation cleanly.
- **Go (`u-root` / `stboot` stack):** Faster reuse of existing Go packages
  (`u-root/pkg/boot`, `bmclib`), but larger runtime footprint for crash kernels
  and weaker compile-time guarantees for low-level storage/syscall code.
- **Always-on SSH in production:** Simpler initial UX, but widens the attack
  surface and breaks parity with Talos Linux's no-SSH operational model.
- **Shell scripts + BusyBox + `kexec-tools`:** Quick to prototype, but fragile
  for LVM template validation, iPXE evaluation, and typed REST/Redfish serving.

## References

- [Krystian's Architectural Direction](../sources/2026-12-06-krystian-architecture-direction.md)
- [Clarification: REST API + Dedicated CLI Client](../sources/2026-12-06-krystian-rest-api-cli-clarification.md)
- [Control Plane Architecture](../architecture/control-plane.md)
- [System Architecture Overview](../architecture/system-overview.md)
- [Ecosystem Analysis](../development/2026-12-06-ecosystem-analysis.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](../considerations/boot-crash-and-capi-risks.md)
- `bd` task: `soft-bmc-arch-control`
