# Control Plane Architecture (`liferaft-arch-control`)

## Purpose

This document specifies the **Rust UKI control plane** for `liferaft`: crate
layout, dev vs production build profiles (SSH in dev builds; no SSH and no web
UI in production builds — authenticated **REST API + dedicated CLI client**),
zero-dependency mTLS authentication, UKI build pipeline, and crash-kernel RAM
budget.

## Context

`liferaft` runs both as the initial UEFI boot target and as the Linux crash
kernel (`kexec -p`). It must remain tiny, static, memory-safe, and operable
when the Kubernetes cluster, external DNS, and identity providers are completely
offline. This design implements
[ADR-0001](../decisions/ADR-0001-rust-implementation-and-access-profiles.md).

## Rust Workspace & Crate Architecture

```mermaid
flowchart TB
    subgraph WS["Cargo Workspace (liferaft)"]
        PROTO["liferaft-proto\n(DTOs, REST schema,\nLVM template types)"]
        CORE["liferaft-core\n(kexec, PE/UKI/ZBOOT,\niPXE eval, netlink, LVM)"]
        AGENT["liferaft-agent\n(PID 1 / UKI daemon:\nAxum HTTPS REST + Redfish)"]
        CTL["liferaft-ctl\n(Operator CLI client:\ncontexts, mTLS, commands)"]
        CRASH["liferaft-crashloader\n(Tiny static kexec -p\nloader for Talos/Linux)"]

        AGENT --> PROTO
        AGENT --> CORE
        CTL --> PROTO
        CRASH --> CORE
    end

    subgraph TARGETS["Compiled Artifacts"]
        T1["liferaft-agent\nx86_64 / aarch64-unknown-linux-musl"]
        T2["liferaft-crashloader\nx86_64 / aarch64-unknown-linux-musl"]
        T3["liferaft-ctl\ndarwin-arm64 / linux-amd64 / linux-arm64"]
    end

    AGENT --> T1
    CRASH --> T2
    CTL --> T3
```

### Crate Responsibilities

| Crate | Runs Where | Key Dependencies (Target) | Responsibility |
|---|---|---|---|
| `liferaft-proto` *(planned)* | Shared lib | `serde`, `serde_json`, `schemars` | Planned shared DTO crate once `liferaft-ctl` is added; currently the `v1` REST API types live in `liferaft-core` / `liferaft-agent` with contract schemas in `api/v1/` |
| `liferaft-core` | UKI + crashloader + upgrader | `libc`, `flate2`, `ruzstd`, `ed25519-dalek`, `sha2`, `thiserror` (zero-dep PE/COFF, FDT, `cpio`, GPT) | `memfd_create` + `SYS_kexec_file_load` / native `arm64` `SYS_kexec_load`, PID 1 stdio `EIO` hardening, PE/COFF UKI + `EFI_ZBOOT` extraction, pure-Rust live FDT merge, `newc` `cpio` overlay, GPT ESP discovery, Ed25519/SHA-256 UKI upgrade/rollback engine, Smee-compatible iPXE evaluator, LVM orchestration |
| `liferaft-agent` | UKI initramfs | `liferaft-core`, `rustls`, `x509-parser`, `serde_json` | Minimal PID 1 init/supervisor inside UKI, DHCP/Wi-Fi + SNTPv4 clock hardening, strict fail-closed HTTPS mTLS REST API with OU RBAC, USB auto-installer, crash-mode detector, `tty0` + probed serial beacon |
| `liferaft-crashloader` | Injected PID 1 `rdinit=/liferaft-preinit` (or standalone systemd unit) | `liferaft-core` + `libc` (`580-597 KiB` static `musl`) | Arms `SYS_kexec_file_load(..., KEXEC_FILE_ON_CRASH)` before target `/init` drops `CAP_SYS_BOOT` (Talos-safe, OS-agnostic), appends dynamic `/etc/liferaft/crash-context.json` `cpio` overlay, reclaims overlay RAM, and hands PID 1 to `/init` |
| `liferaft-uki-upgrade` | Running OS / Talos K8s Job (`FROM scratch` OCI) | `liferaft-core`, `ed25519-dalek`, `sha2` (static `musl`) | Standalone verified ESP UKI upgrade/rollback/signing CLI (`inspect`, `apply`, `rollback`, `sign`) for zero-downtime Partition 1 ESP upgrades from running OSes |
| `liferaft-ctl` *(planned)* | Operator workstation / CI | `clap`, `reqwest` (`rustls`), `serde_yaml` | Planned dedicated CLI client (`talosctl`-style node contexts, mTLS certs, human & `--json` output, streaming logs/dmesg, boot/iPXE/LVM/power control) |

## Dev vs Production Build Profiles & UKI Assembly Pipeline

```mermaid
flowchart LR
    subgraph BUILD["Containerized Multi-Arch Build (x86_64 & aarch64)"]
        K["Linux Kernel\n(no5lvl, 48-bit VA arm64,\nKEXEC_FILE, CRASH_DUMP,\nDM_MOD, EFIVAR_FS,\nGPU drivers blacklisted)"]
        RUST["Cargo Static musl\n(liferaft-agent)"]
        BASE["Base Initramfs\n(lvm2, sgdisk, fs resize,\nNIC firmware, CA cert)"]

        subgraph PROFILES["Profile Overlay"]
            DEV["dev profile\n+ dropbear SSHD\n+ busybox shell\n+ dev authorized_keys\n+ liferaft.profile=dev"]
            PROD["prod profile\n- NO sshd, NO shell\n- strict mTLS REST only\n- Secure Boot signed\n+ liferaft.profile=prod"]
        end

        UKIFY["ukify / PE UKI Assembler\n(.linux + .initrd + .cmdline + .osrel)"]
        SIGN["sbsign / pesign\n(Own Secure Boot DB key)"]
    end

    K --> UKIFY
    RUST --> BASE
    BASE --> DEV
    BASE --> PROD
    DEV --> UKIFY
    PROD --> UKIFY
    UKIFY --> SIGN
    SIGN --> OUT_DEV["liferaft-dev-<arch>.efi"]
    SIGN --> OUT_PROD["liferaft-prod-<arch>.efi"]
```

### Build Profile Matrix

| Capability | `dev` Profile | `prod` Profile |
|---|---|---|
| `liferaft-agent` HTTPS REST API | Enabled (mTLS; optional dev cert) | Enabled (strict mTLS only) |
| `liferaft-ctl` CLI compatibility | Full | Full |
| SSH server (`dropbear`) | Enabled (`authorized_keys` baked in) | **Omitted from initramfs** |
| Interactive shell (`/bin/sh`, BusyBox) | Included | **Omitted from initramfs** |
| Kernel lockdown / Secure Boot signing | Optional (QEMU/dev iteration) | Signed with cluster UEFI DB key (under lockdown, `kexec_file_load` targets must also be signed; TPM-sealed volumes require cold UEFI reboot instead of `kexec`) |
| Serial console output | Verbose logs + shell on ttyS0/tty0 | Structured read-only status banner + kernel logs (no getty) |

### UKI Build Toolchain Choice

- **Phase 0 & Phase 1 primary builder: Containerized `ukify` + Cargo `musl` +
  pinned kernel/initramfs assembly** (run inside a reproducible Linux Docker
  container on macOS/Linux hosts, since `ukify`/`objcopy`/`mtools` are Linux
  native and Docker + `cargo` + `zig` are already available locally).
  - *Why:* Rebuilding `liferaft-agent` and repackaging the UKI takes **seconds**
    instead of minutes/hours, which is essential for rapid QEMU/OVMF iteration
    across `liferaft-arch-kexec`, `liferaft-arch-crashkernel`, and
    `liferaft-arch-lvm`.
- **Optional Phase 2 path:** Wrap the exact same `liferaft-agent` static binary
  and kernel config into a Yocto `uki.bbclass` recipe if full source-level BSP
  reproducibility or board-specific `arm64` kernel patches (e.g., Raspberry Pi
  5 or custom SoC BSPs) justify BitBake overhead.

## Zero-Dependency mTLS Authentication & Identity Flow

Production `liferaft` nodes must authenticate `liferaft-ctl` and Rufio/BMC
bridge calls even when Kubernetes, DNS, and any external IdP are completely
down (cold-start or post-panic crash recovery).

```mermaid
sequenceDiagram
    participant CA as Offline Cluster PKI (liferaft-ctl pki)
    participant UKI as UKI Build (Shared per Arch)
    participant ESP as Per-Node ESP (/efi/liferaft/)
    participant Agent as liferaft-agent (Node)
    participant Client as liferaft-ctl / Rufio Bridge

    Note over CA,ESP: Provisioning Time (One-Time Enrollment)
    CA->>UKI: Embed cluster-ca.pem (trust anchor only — UKI stays identical per arch!)
    CA->>ESP: Provision node.crt + node.key + node.toml (hostname, static fallback IP)
    CA->>Client: Issue client cert with Role OU (role=admin or role=bmc-automation)

    Note over Agent,Client: Runtime & Post-Panic Recovery (Zero External Dependencies)
    Agent->>ESP: Mount ESP read-only; load node.crt + node.key + node.toml
    Note right of Agent: Prod fail-closed: if PKI missing/unreadable,\nrefuse unauthenticated listener & print diagnostic
    Client->>Agent: TLS 1.3 handshake + client certificate (mTLS)
    Agent->>Agent: Verify client cert against embedded cluster-ca.pem + check Role OU
    Agent-->>Client: Authorized REST response (JSON / chunked stream)
```

### Role-Based Access Control (Client Certificate `OU`)

| Client Cert Role (`OU`) | Consumer | Allowed Endpoints |
|---|---|---|
| `admin` | Operator (`liferaft-ctl`) | All endpoints: status, diagnostics, crash dump, network, LVM plan/apply, iPXE, `kexec`, reboot, UKI A/B update |
| `bmc-automation` | Rufio / Redfish BMC Bridge | Read-only status + power/reset + one-time boot override (`Pxe`/`Hdd`/`UefiHttp`) — **cannot** wipe or repartition disks directly |
| `readonly` | Monitoring / Audit | `GET /v1/status`, `GET /v1/diagnostics/*`, `GET /v1/storage/disks` |

## REST API Surface & `v1` Contract

All endpoints live under HTTPS (default port `8443`, strict mTLS in `prod`;
fail-closed when PKI is absent) with bounded concurrency (`16` concurrent
connections, HTTP `503 overloaded`), strict framing caps (`64 KiB` headers ->
`431 headers_too_large`, `256 KiB` body -> `413 payload_too_large`, chunked or
malformed framing -> `400 invalid_request`), and standardized typed error
envelopes (`{"code", "error", "details"}`).

The machine-readable OpenAPI 3.1 contract, `v1alpha1` JSON Schemas, and
Rust-validated cross-language fixtures live under `api/v1/`
(`api/v1/openapi.yaml`, `api/v1/schemas/`, `api/v1/fixtures/`).

### Implemented `v1` Endpoints

| Method & Path | Role | Purpose |
|---|---|---|
| `GET /v1/healthz` | `readonly`+ | Fast non-blocking liveness probe |
| `GET /v1/capabilities` | `readonly`+ | Machine-readable API version, limits, roles, features, endpoints, and error codes |
| `GET /v1/status` | `readonly`+ | Node identity, arch, profile, boot media identity, network status, and observed boot state |
| `GET /v1/boot/status` | `readonly`+ | Live boot/kexec phase, streaming byte progress, target, and error details |
| `GET /v1/diagnostics/crash` | `readonly`+ | Post-panic crash report when booted in crash-recovery mode (`404` otherwise) |
| `GET /v1/diagnostics/hardware` | `readonly`+ | Passive hardware/platform inventory (CPU, RAM, UEFI/Secure Boot, ACPI/DT, `kexec`, IOMMU, multi-domain PCI/NICs, disks) and USB pre-flight report |
| `GET /v1/storage/inspect` | `readonly`+ | Strictly passive GPT/LVM/FS inventory with Partition 1 ESP raw SHA-256 attestation and `stateDigest` |
| `POST /v1/storage/plan` | `readonly`+ | Side-effect-free `StorageTemplate` dry-run reconciliation plan |
| `POST /v1/storage/apply` | `readonly` (preview) / `admin` (`confirm=true`) | Preview by default; digest-bound (`state_digest`/`plan_digest`) commit with `409` drift/lock protection |
| `GET /v1/boot/config` | `readonly`+ | Inspect persisted `/liferaft/boot-config.json` (`defaultTarget`, one-shot `nextBoot`, `autoBootTimeoutSecs`) |
| `PUT /v1/boot/config` | `admin` | Validate and atomically persist `/liferaft/boot-config.json` onto proven non-USB ESP |
| `GET /v1/boot/targets` | `readonly`+ | Passively inspect staged local `BootTarget` manifest(s) and verification status without touching ESP |
| `POST /v1/boot/hold` | `bmc-automation`+ | Cancel/pause an active auto-boot countdown and hold in BMC control mode |
| `POST /v1/boot/target/stage` | `readonly` (preview) / `admin` (`confirm=true`) | Preview or commit ESP-immutable verified local boot target (`LIFERAFT-BOOT` partition or LV; optional `updateBootConfig: true` refreshes `expectedManifestSha256`) |
| `POST /v1/boot/kexec` | `bmc-automation`+ | Cancel active countdown and run strict iPXE or verified local `kexec_file_load` (`deny_unknown_fields`, `409 boot_in_progress` guard) |
| `POST /v1/power/reset` | `bmc-automation`+ | Flush filesystems (`sync()`) and cleanly reboot or power off the host |
| `POST /v1/uki/upgrade` | `admin` | Verify Ed25519 signature or pinned SHA-256, PE arch/board/profile, and atomically upgrade Partition 1 ESP UKIs with backup under `/liferaft/backups/uki/` (dry-run unless `confirm=true`; refuses crash mode & USB bootstrap) |
| `POST /v1/uki/rollback` | `admin` | Verify backup SHA-256 and restore previous Partition 1 ESP UKIs from `/liferaft/backups/uki/last-upgrade.json` (dry-run unless `confirm=true`) |

### Planned Endpoints (Future Milestones)

| Method & Path | Role | Purpose | Planned `liferaft-ctl` Command |
|---|---|---|---|
| `GET /v1/diagnostics/dmesg` | `readonly`+ | Kernel ring buffer (`?follow=true` stream) | `liferaft-ctl dmesg [-f]` |
| `/redfish/v1/*` (optional) | `bmc-automation`+ | Optional Redfish subset (`Systems/1`, `Reset`, `BootSourceOverride`) | Driven by Rufio / BMC Bridge |

### `liferaft-ctl` Configuration (`~/.config/liferaft/config.yaml`)

Modeled directly on `talosctl`:

- Supports named **contexts** (e.g., `prod`, `qemu-dev`) holding `ca.pem`,
  client `cert.pem`/`key.pem`, default node endpoints, and per-node aliases
  (`node-amd64-01`, `node-arm64-01`, `rpi5-01`).
- Accepts `--nodes <host1,host2>` for fan-out status/diagnostics queries and
  `--output json|yaml|table` for scripting.

## Crash-Kernel Memory & Size Budget

Because `liferaft` doubles as the Linux `crashkernel=` image, every MiB inside
the initramfs directly affects the contiguous RAM reserved on the host:

| Component | Compressed (zstd) | Uncompressed in RAM | Notes |
|---|---|---|---|
| Linux kernel (`vmlinuz` / `Image`, `no5lvl`) | ~12-16 MiB | ~25-35 MiB | Stripped bare-metal config, no GPU/sound/BT |
| `liferaft-agent` (static `musl`, stripped, LTO) | ~3-5 MiB | ~8-12 MiB | `axum` + `rustls` + `goblin` + `rtnetlink` |
| Storage tools (`lvm2` static, `sgdisk`, `e2fsck`/`resize2fs`) | ~4-8 MiB | ~12-20 MiB | Needed for LVM positioning & resizing |
| NIC + NVMe firmware (`/lib/firmware` filtered) | ~8-18 MiB | ~15-30 MiB | Only fleet NIC/NVMe firmware (no GPU/Wi-Fi blobs) |
| `dev` profile overlay (`dropbear` + `busybox`) | +1-2 MiB | +3-4 MiB | **0 MiB in `prod` profile** |
| Kernel + userspace runtime heap & page tables | — | ~48-64 MiB | Bounded; `memfd` streaming freed before `kexec` |
| **Estimated Total** | **~28-49 MiB** | **~110-165 MiB** | **Empirically verified (dev UKI): `128M` on `x86_64`, `192M` floor / `256M` default on `aarch64`** ([spike report](../development/2026-12-07-crashkernel-spike.md)) |

*Optimization valve:* If any low-RAM host (e.g., 4-8 GiB RPi 5) needs a smaller
crash reservation, `liferaft-crashloader` can arm a crash-only kernel cmdline
flag (`liferaft.mode=crash`) that skips loading optional storage modules and
limits `tokio` worker threads to `1` (`nr_cpus=1 reset_devices` is standard for
`kdump`).

## Operational Notes & Failure Modes

| Failure Scenario | Behavior & Recovery Path |
|---|---|
| **Cluster down / quorum lost** | `liferaft` uses local ESP `node.toml` static fallback IP + embedded `cluster-ca.pem`; operator connects directly via `liferaft-ctl --nodes <ip>`. |
| **Bad `liferaft` UKI upgrade** | `systemd-boot` decrements `+3` counter on inactive slot; after 3 failed boots without blessing, firmware automatically falls back to previous known-good UKI slot. |
| **Bad / missing ESP certs in prod** | **Fail-closed:** `liferaft-agent` refuses to open an unauthenticated or self-signed listener, prints a clear diagnostic banner on serial/VGA (`tty0`), and holds until valid PKI is restored via recovery/dev media (verified in `scripts/test-qemu-prod-mtls.sh`). |
| **Host hard-wedged / powered off** | External out-of-band power layer (ATX relay board / managed PoE / smart PDU / WoL) power-cycles the host back into UEFI -> `liferaft` UKI. |
| **Prod API regression during bring-up** | Boot `dev` profile UKI via UEFI one-shot / USB / iPXE for full `dropbear` SSH + BusyBox shell diagnostics. |

## References

- [System Architecture Overview](system-overview.md)
- [ADR-0001: Rust Implementation and Dev/Prod Access Profiles](../decisions/ADR-0001-rust-implementation-and-access-profiles.md)
- [ADR-0002: EFI-Only GRUB-less OS-Agnostic Boot and LVM Storage](../decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
- [Considerations: Boot, Crash Kernel, and CAPI Risks](../considerations/boot-crash-and-capi-risks.md)
- [Ecosystem Analysis](../development/2026-12-06-ecosystem-analysis.md)
- `bd` task: `liferaft-arch-control`
