# Plan: Raspberry Pi 5 Production mTLS UKI (`liferaft-rpi5-prod.efi`) & RTC-Less Clock Hardening

**Status:** Complete
**Ticket:** `liferaft-rpi5-prod-uki` (P1 task)
**Related:** [arm64 Kexec & FDT Architecture](../architecture/arm64-kexec-and-fdt.md) · [Control Plane Architecture](../architecture/control-plane.md) · [RPi 5 Live Talos Crash Drill](../development/2026-12-11-rpi5-talos-crash-drill.md)

## Objective

Replace `liferaft-rpi5-dev.efi` (dev SSH `:22` + plaintext HTTP `:8443`) on physical Raspberry Pi 5 control plane `rpi5-cp-01` (`192.168.10.127`) with a hardened production UKI **`liferaft-rpi5-prod.efi`** (HTTPS + mTLS `:8443` with strict X.509 `OU` RBAC, zero `sshd`, zero plaintext HTTP, `LIFERAFT_WAIT=0`), solving the **RTC-less Raspberry Pi 5 cold-boot/crash-boot clock hazard** before cutover and documenting the kernel PE signature behavior under Talos `crashkernel` arming.

## Critical Hardware Catch & Two-Layer RTC-Less Clock Design

Physical `rpi5-cp-01` has **no RTC battery**, so every cold boot and `crashkernel` boot starts at Unix epoch `1970-01-01`. `rustls`'s default `WebPkiClientVerifier` validates `notBefore <= SystemTime::now() <= notAfter`, which would reject all valid 2026 client certificates with `NotValidYet` and permanently lock out `:8443` once dev SSH is removed.

To prevent lockout both online and offline/air-gapped:

1. **Layer 1 — Zero-dependency pure-Rust RFC 4330 SNTPv4 client (`crates/liferaft-agent/src/time.rs` + `crates/liferaft-core/src/sys.rs`):**
   - Add a small `set_realtime_clock(unix_secs: u64)` wrapper in `crates/liferaft-core/src/sys.rs` (`libc::clock_settime(CLOCK_REALTIME, ...)` with explicit `// SAFETY:` invariant).
   - Add an RFC 4330 SNTPv4 UDP (`:123`) client in `crates/liferaft-agent/src/time.rs` with bounded 1.5 s per-server timeout.
   - Candidate server order: optional `LIFERAFT_NTP_SERVERS` from `/liferaft/config.env`, active IPv4 default gateway read from `/proc/net/route` (e.g., LAN UCG `192.168.10.1`), then `162.159.200.1` / `time.cloudflare.com`.
   - Runs automatically once `configure_network()` acquires IPv4 (syncing wall clock in ~200 ms on LAN), with a background retry thread if initially offline.
2. **Layer 2 — Offline / Crashkernel Floor via `rustls::time_provider::TimeProvider` (`crates/liferaft-agent/src/tls.rs`):**
   - Parse `tbsCertificate.validity.notBefore` (ASN.1 `UTCTime` / `GeneralizedTime`, RFC 5280) directly from `node.crt` in `tls.rs` (zero new dependencies).
   - Wire a `MonotonicFloorTimeProvider` into `ServerConfig::builder_with_details(provider, time_provider)` with floor `node_cert_not_before + 3600s`.
   - Whenever `SystemTime::now() >= floor` (hosts with an RTC, or RTC-less Pi 5 after SNTP sync), return real `SystemTime::now()`.
   - Whenever `SystemTime::now() < floor` (1970 offline / air-gapped / crashkernel before SNTP), return `floor + monotonic_elapsed` so valid current client certs work immediately while expired certs (`notAfter < floor`) remain rejected.

## PKI Ownership & OU RBAC Contract (Coordinated with `home-lab` `t14`)

- `home-lab` owns GitOps `cert-manager` PKI in `k8s/homelab/infrastructure/tinkerbell/liferaft-pki.yaml` (FluxCD, ECDSA P-256 PKCS#8 PEM):
  - Self-signed bootstrap Issuer -> `liferaft-ca` root CA (10y) -> `liferaft-ca-issuer` (`namespace: tinkerbell`).
  - Node server cert `liferaft-node-rpi5-cp-01` (SANs: `IP:192.168.10.127`, `DNS:rpi5-cp-01`, `DNS:rpi5-cp-01.gocy.org`; `serverAuth`, `digitalSignature`) staged onto NVMe ESP at `/liferaft/pki/{ca.crt,node.crt,node.key}` (`0600` key) so the UKI stays generic per-board with zero embedded private keys.
  - Client certs matching `crates/liferaft-agent/src/tls.rs:171-197` exact single-OU RBAC:
    - `liferaft-client-admin` (`OU=admin`)
    - `liferaft-client-bmc-automation` (`OU=bmc-automation`)
    - `liferaft-client-readonly` (`OU=readonly`)
  - Existing `/liferaft/pki/boot-signing.pub` (Ed25519) and `/liferaft/boot-config.json` remain untouched.

## Kernel PE Signature Verification Analysis (Acceptance Criterion #4)

Verified directly against `external/linux-6.18.65/kernel/kexec_file.c:175-201` and `crypto/asymmetric_keys/verify_pefile.c:102-105`:
- Talos `6.18.65-talos` compiles `CONFIG_KEXEC_SIG=y` with `# CONFIG_KEXEC_SIG_FORCE is not set`.
- On RPi 5 U-Boot without UEFI Secure Boot (`security_locked_down(LOCKDOWN_KEXEC) == 0`), `PEFILE: Unsigned PE binary` is a **strictly benign kernel warning** and `kimage_validate_signature()` returns `0` (`kexec_crash_loaded=1`).
- On hosts with **UEFI Secure Boot / `LOCKDOWN_KEXEC` enabled**, `kimage_validate_signature()` returns `-EPERM` unless the inner `.linux` PE image is signed with a key enrolled in UEFI `db`/MOK (will be documented in `doc/architecture/arm64-kexec-and-fdt.md`).

## Scope

### Included

- `crates/liferaft-core/src/sys.rs`: `set_realtime_clock(unix_secs: u64)` Linux wrapper with `// SAFETY:` comment + unit test.
- `crates/liferaft-core/src/esp.rs`: optional `LIFERAFT_NTP_SERVERS` parsing in `EspBootstrapConfig` (`config.env`).
- `crates/liferaft-agent/src/time.rs`: zero-dep pure-Rust RFC 4330 SNTPv4 client + `/proc/net/route` default-gateway discovery + unit tests.
- `crates/liferaft-agent/src/tls.rs`: X.509 `validity.notBefore` parser + `MonotonicFloorTimeProvider` wired into `build_mtls_server_config()` + live TLS 1.3 mTLS unit test proving valid 2026 cert succeeds and expired cert fails under a simulated 1970 clock.
- `crates/liferaft-agent/src/main.rs`: invoke SNTP sync after network bring-up (plus background retry on offline boot).
- Verification: `make verify` (`factory-gate` R1), `make test-qemu-prod-mtls ARCH=aarch64`, and `make test-qemu-bootloader ARCH=aarch64`.
- Build generic `build/aarch64/liferaft-rpi5-prod.efi` (`LIFERAFT_PROFILE=prod`, `LIFERAFT_WAIT=0`, `LIFERAFT_ALLOW_INSECURE_DEV_API=0`, no embedded PKI, no `dropbear`).
- Rollout onto physical `rpi5-cp-01` (`192.168.10.127`) via Option A with `t14`:
  1. `t14` deploys FluxCD `liferaft-pki.yaml` and exports `ca.crt`, `node.crt`, `node.key`, plus client certs for live testing.
  2. While `rpi5-cp-01` is still on its last dev UKI hold, stage `/liferaft/pki/{ca.crt,node.crt,node.key}`, remove stale `/liferaft/authorized_keys` and `EFI/Linux/liferaft-rpi5-dev.efi`, and atomically install `liferaft-rpi5-prod.efi` to `EFI/BOOT/BOOTAA64.EFI`, `EFI/Linux/liferaft-rpi5-prod.efi`, and `EFI/Linux/liferaft-rpi5.efi`.
  3. Reboot `rpi5-cp-01` (with `deploy/tinkerbell` at `0` first to test the prod mTLS hold window!): verify TCP `:22` refused, plaintext HTTP `:8443` fails, unauthenticated HTTPS fails, `OU=readonly` gets `200` on `GET /v1/status` and `403` on `POST /v1/boot/hold`, `OU=bmc-automation` gets `200` on `POST /v1/boot/hold` and `403` on `PUT /v1/boot/config`, `OU=admin` has full access, and SNTP syncs wall clock.
  4. Restore `deploy/tinkerbell` to `1`, trigger `POST /v1/power/reset` via `OU=bmc-automation` mTLS, and verify hands-free cold boot -> Smee `403` -> `LIFERAFT-BOOT` -> `6.18.65-talos` (`EFI v2.11`, `SMBIOS 3.7.0`, `KASLR enabled`, `kexec_crash_loaded=1`, `talos-lab` healthy).
- Update docs (`doc/architecture/arm64-kexec-and-fdt.md`, `doc/status.md`, `doc/log.md`, `doc/plans/README.md`), close `liferaft-rpi5-prod-uki`, commit and push.

### Excluded

- Automated in-place UKI upgrades from running Talos (`liferaft-uki-upgrade`, queued right after).
- ThinkPad T490s migration off `soft-bmc@3de7cd5` (handled with `liferaft-uki-upgrade`).
- UEFI Secure Boot / MOK enrollment for PE-signed `.linux` (documented as Secure Boot requirement; RPi 5 U-Boot does not enable Secure Boot).

## Tasks

- [x] Add `set_realtime_clock()` in `crates/liferaft-core/src/sys.rs` and optional `LIFERAFT_NTP_SERVERS` in `crates/liferaft-core/src/esp.rs`.
- [x] Implement pure-Rust RFC 4330 SNTPv4 client + `/proc/net/route` gateway discovery in `crates/liferaft-agent/src/time.rs` with unit tests.
- [x] Add X.509 `notBefore` parsing + `MonotonicFloorTimeProvider` in `crates/liferaft-agent/src/tls.rs` with live 1970-clock mTLS unit tests.
- [x] Wire SNTP sync into `crates/liferaft-agent/src/main.rs` after network bring-up.
- [x] Run `make verify`, `make test-qemu-prod-mtls ARCH=aarch64`, and `make test-qemu-bootloader ARCH=aarch64`.
- [x] Build `build/aarch64/liferaft-rpi5-prod.efi` (`PROFILE=prod`, `WAIT=0`, no `dropbear`, no embedded PKI).
- [x] Coordinate FluxCD `liferaft-pki.yaml` + Option A rollout onto `rpi5-cp-01` with `t14`, verifying live HTTPS+mTLS `:8443` OU RBAC, absent `:22`, SNTP clock sync, and hands-free boot into healthy `talos-lab` (`kexec_crash_loaded=1`).
- [x] Document PE signing behavior & prod rollout, close `liferaft-rpi5-prod-uki`, commit and push.

## Success Criteria

- `liferaft-rpi5-prod.efi` builds reproducibly without `dropbear` or plaintext dev API.
- On physical `rpi5-cp-01` (RTC-less): SNTP syncs wall clock AND `MonotonicFloorTimeProvider` guarantees offline/crashkernel mTLS never fails with `NotValidYet`.
- Live verification on `rpi5-cp-01`: `:22` closed, plaintext HTTP `:8443` rejected, HTTPS+mTLS enforces `OU=readonly` / `OU=bmc-automation` / `OU=admin` RBAC, and hands-free Smee `403` -> `LIFERAFT-BOOT` -> `6.18.65-talos` (`kexec_crash_loaded=1`, `talos-lab` healthy).
- `PEFILE: Unsigned PE binary` behavior under `CONFIG_KEXEC_SIG` / `LOCKDOWN_KEXEC` documented in `doc/architecture/arm64-kexec-and-fdt.md`.
