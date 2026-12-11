# Threat Model — liferaft

_Last updated: 2026-12-11_

## System Boundary

`liferaft` is a Rust-implemented, Unified Kernel Image (UKI) based software BMC subsystem for bare-metal `x86_64` and `aarch64` UEFI hosts. It executes as PID 1 inside an EFI-only, GRUB-less initramfs across three operating modes:

1. **Bootstrap / USB Auto-Installer (`usb`):** Destructively formats a single unambiguous internal disk, writes Partition 1 FAT32 ESP (`systemd-boot`, UKI, runtime `config.env`, `authorized_keys`, `wifi.env`, mTLS PKI), SHA-256-verifies every file, and reboots.
2. **Normal Boot & Provisioning (`normal`):** Runs on an internal ESP, fronts iPXE / Smee `allowPXE` network provisioning or verified local `LIFERAFT-BOOT` targets, manages local GPT/LVM storage via declarative templates, and hands off via `kexec_file_load` (`x86_64`) or native `SYS_kexec_load` + live FDT merge (`aarch64`).
3. **Crash Recovery (`crash`):** Entered automatically via `kexec -p` (`crashkernel=`) when the target OS panics, mounting the ESP **read-only**, hard-blocking all storage/ESP writes (`BootMediaStatus::CrashRecovery`), exposing `/proc/vmcore` diagnostics, and holding until an authenticated operator or controller acts.

## Assets & Actors

- **Protected assets:** Partition 1 ESP integrity (UKI, bootloader, PKI private key `node.key`, Wi-Fi PSK `wifi.env`, `boot-config.json`), customer/cluster OS disks & protected LVM volume groups, `kexec` target kernel/initrd/DTB authenticity, `/proc/vmcore` crash memory dumps, and host network identity.
- **Actors:**
  - `readonly` mTLS client (`OU=readonly`): status, capabilities, storage inspect/dry-run plan, boot status/config/targets.
  - `bmc-automation` mTLS client (`OU=bmc-automation`): above plus `kexec` boot, boot hold, and power reset (e.g., CAPI/Rufio/Tinkerbell).
  - `admin` mTLS client (`OU=admin`): above plus confirmed storage apply, verified boot-target staging, and persistent boot-config updates.
  - Untrusted network / iPXE / HTTP peer on LAN or management VLAN.
  - Physical attacker with USB/SD/serial access (mitigated in `prod` profile by removing dev SSH/plaintext HTTP and requiring mTLS PKI).

## Trust Zones & Threats (STRIDE)

| Threat | Surface | Mitigation | Verification Gate / Control |
|---|---|---|---|
| **Spoofing** | REST API `:8443` / `:8080` clients | `prod` profile fails closed without mTLS PKI (`ca.crt`, `node.crt`, `node.key`), requires valid client certs chaining to CA, and enforces RFC 5280 `OU` RBAC (`readonly` / `bmc-automation` / `admin`); `dev` plaintext HTTP is read-only by default | `unit_tests`, `functional_tests`, `test-qemu-prod-mtls` |
| **Tampering (Boot / `kexec`)** | Downloaded or locally staged kernel, initrd, DTB, or UKI | SHA-256 verification on staged `LIFERAFT-BOOT` artifacts (`BootTargetManifest`), strict `deny_unknown_fields` JSON parsing, bounded streaming downloads (15s connect, 60s stall, 512 MiB cap), concurrent-boot `409 Conflict` lock | `unit_tests`, `contract_tests`, `test-qemu-boot-target`, `test-qemu-bootloader` |
| **Tampering (Storage / ESP)** | Destructive GPT/LVM writes or USB auto-installer wiping wrong disk | Passive `lvm --readonly` inspection, fail-closed `BootMediaIdentity` (`Proven`/`Ambiguous`/`Unknown`/`CrashRecovery`), Partition 1 raw ESP SHA-256 + `PARTUUID` + geometry attestation, server-side protected VG/partition policy, `confirm=true` + `plan_digest`/`state_digest` binding, USB single-disk unambiguous guard + Enter confirmation (`LIFERAFT_USB_INSTALL_GUARD=1`), hard write-block in `crash` mode | `unit_tests`, `property_based_tests`, `regression_tests`, `test-qemu-lvm`, `test-qemu-usb-install` |
| **Tampering (Supply Chain)** | Rust crate dependencies, lockfile drift, floating builder toolchain | Committed `Cargo.lock` verified via `--locked`, CycloneDX SBOM bound to built artifact SHA-256, pinned Rust toolchain in `mise.toml` / `ci/Containerfile` / `tools/builder/Dockerfile`, vulnerability checks | `dependency_vulnerability_policy`, `license_sbom_provenance`, `reproducible_build_artifact_identity` |
| **Information Disclosure** | Wi-Fi PSKs (`.secret/wifi`, `wpa_supplicant` logs), mTLS private keys, crash dumps | `.secret/` gitignored, `sanitize_wifi_log_summary` strips PSKs before logging/API exposure, static secret scanning + Evidence Envelope redaction, `/v1/diagnostics/crash` gated behind mTLS in `prod` | `secret_scanning`, `config_tests`, `test-qemu-usb` |
| **Denial of Service** | Malformed/oversized HTTP requests, slowloris, PID 1 panics | Strict HTTP framing limits (`431` > 64 KiB headers, `413` > 256 KiB body, `400` chunked/malformed), bounded worker pool (`MAX_CONCURRENT_API_CONNS=16`, `503 overloaded`), bounded Smee probe timeouts, eliminating PID 1 `Mutex::lock().unwrap()` panics (`liferaft-refine-panic-unsafe`) | `fuzz_tests`, `performance_tests`, `unit_tests` |
| **Elevation of Privilege** | Ambient host credentials during agent/CI runs; privileged container builds | Explicit environment credential scrub + non-root ephemeral container verification (`--cap-drop=ALL`, `no-new-privileges:true`) for `R2`+ gates; no SSH or shell in `prod` UKI | `agent_identity_least_privilege`, `hostile_code_isolation`, `ci/verify-isolated.sh` |
| **Repudiation / Vacuous Gates** | Silent test skips, unverified docs, or tests that pass on broken code | Empty-suite fail-closed trap, isolated seeded-defect falsification probe (`PASS -> FAIL -> PASS`), and append-only Evidence Envelope + Policy Decision Record digests | `gate_falsification`, `auditing` |

## Residual Risk & Review Cadence

- **UEFI Secure Boot / PE signing:** Not yet enforced on RPi 5 U-Boot or `x86_64` UKIs; tracked under `liferaft-rpi5-prod-uki` and `liferaft-uki-upgrade`.
- **ARM64 KASLR / early entropy across `kexec`:** Tracked under `liferaft-arm64-fdt-kaslr-seed`.
- **Crash upload transport:** Two-tier `/proc/vmcore` streaming to `liferaft-crash-analyzer` requires mTLS/TLS verification when implemented (`liferaft-crash-upload`).
- Review and update this threat model whenever `liferaft` adds new network endpoints, authentication modes, boot-chain stages, or privileged disk/syscall paths.
