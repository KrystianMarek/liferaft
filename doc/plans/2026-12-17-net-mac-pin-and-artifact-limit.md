# Plan: Multi-NIC `LIFERAFT_NET_MAC` Pinning & Runtime `max_artifact_bytes` Override

- **Date:** 2026-12-17
- **Status:** Complete
- **Tickets:** `liferaft-net-mac-pin`, `liferaft-boot-artifact-limit`

## Objective

Close the two standalone DGX Spark GB10 / multi-NIC follow-on tasks while keeping `liferaft` a single generic UKI with safe defaults:

1. **`liferaft-net-mac-pin`:** Allow operators to pin static-IP and DHCP interface selection to a specific NIC by MAC address (`LIFERAFT_NET_MAC` in `/liferaft/config.env`, `liferaft.net_mac=` kernel cmdline fallback, and `--net-mac` in USB builders) so hosts with active fabric/peer-to-peer links (e.g. ConnectX-7 200GbE alongside RTL8127 10GbE LAN) deterministically select the intended management NIC and fail closed if the pinned MAC is absent.
2. **`liferaft-boot-artifact-limit`:** Keep `DEFAULT_MAX_BOOT_ARTIFACT_BYTES = 512 MiB` globally while enabling bounded per-node runtime overrides (`16 MiB`–`2 GiB`) via `/liferaft/boot-config.json` (`maxArtifactBytes`), `/liferaft/config.env` (`LIFERAFT_MAX_BOOT_ARTIFACT_BYTES`), and kernel cmdline (`liferaft.max_boot_artifact_bytes`), plumbed through every download, local stage, read-back verify, and local load path.

## Scope

### In Scope

1. **`liferaft-net-mac-pin` (Multi-NIC MAC selector)**
   - **`crates/liferaft-core/src/esp.rs`:**
     - Add `pub fn normalize_mac_address(raw: &str) -> Result<String, String>` accepting 6-octet hex MACs separated by `:` or `-` (case-insensitive) and returning canonical lowercase colon-delimited `aa:bb:cc:dd:ee:ff`.
     - Add `pub net_mac: Option<String>` to `EspBootstrapConfig` and parse `LIFERAFT_NET_MAC` in `parse_config_env()` (normalizing valid MACs; preserving malformed non-empty strings so selection fails closed rather than silently falling back to an unintended NIC).
   - **`crates/liferaft-agent/src/network.rs` & `main.rs`:**
     - Resolve `net_mac_cfg` from `esp_cfg.net_mac` with kernel cmdline `liferaft.net_mac` fallback.
     - Add unit-testable `select_wired_ifaces_for_mac(ifaces, pinned_mac, read_mac)` and integrate `pinned_mac: Option<&str>` into `configure_network()` and `spawn_background_network_retry()`.
     - When `pinned_mac` is set:
       - Carrier wait checks ONLY the pinned interface so an active unrelated peer-to-peer link cannot short-circuit carrier wait for the management NIC.
       - Both `LIFERAFT_STATIC_IP` and DHCP run ONLY on the matched interface.
       - If no wired interface matches `pinned_mac`, log a clear warning, refuse to bind an unpinned NIC or SLIRP fallback (`10.0.2.15/24`), and enter `dhcp-pending` / `static-pending` so background retry keeps polling for late-arriving NICs (e.g. USB-C Ethernet).
     - When `pinned_mac` is `None`: preserve existing behavior unchanged.
   - **USB Builders (`scripts/build-usb.sh`, `scripts/build-usb-image.sh`):**
     - Add `--net-mac <mac>` CLI option and `LIFERAFT_NET_MAC` environment variable with build-time regex validation (`^([0-9A-Fa-f]{2}[:-]){5}[0-9A-Fa-f]{2}$`), writing `LIFERAFT_NET_MAC="<canonical-lower-colon>"` into `/liferaft/config.env`.
   - **Docs:** Update [doc/runbooks/build-usb-image.md](../runbooks/build-usb-image.md) and [doc/runbooks/usb-bootstrap.md](../runbooks/usb-bootstrap.md).

2. **`liferaft-boot-artifact-limit` (Per-node runtime `max_artifact_bytes`)**
   - **`crates/liferaft-core/src/boot_target.rs`:**
     - Preserve `pub const DEFAULT_MAX_BOOT_ARTIFACT_BYTES: usize = 512 * 1024 * 1024;`.
     - Add `pub const MIN_MAX_BOOT_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;` (`16 MiB`) and `pub const MAX_CONFIGURABLE_BOOT_ARTIFACT_BYTES: usize = 2 * 1024 * 1024 * 1024;` (`2 GiB`).
     - Add `validate_max_boot_artifact_bytes(bytes: u64) -> Result<usize, String>` and `parse_max_boot_artifact_bytes(raw: &str) -> Result<usize, String>` (accepts raw bytes or `M`/`MiB`/`G`/`GiB` suffixes).
     - Add `pub fn write_staged_local_boot_to_dir_with_limit(..., max_artifact_bytes: usize)` and keep `write_staged_local_boot_to_dir` delegating with `DEFAULT_MAX_BOOT_ARTIFACT_BYTES` so existing callers keep compiling unchanged.
   - **`crates/liferaft-core/src/boot_config.rs` & `esp.rs`:**
     - Add optional `#[serde(default, skip_serializing_if = "Option::is_none")] pub max_artifact_bytes: Option<u64>` to `BootConfig` (`/liferaft/boot-config.json`), validated in `BootConfig::validate()` via `validate_max_boot_artifact_bytes`.
     - Add `pub max_boot_artifact_bytes: Option<usize>` to `EspBootstrapConfig`, parsed from `LIFERAFT_MAX_BOOT_ARTIFACT_BYTES` in `parse_config_env()` (failing closed to `None` / default `512 MiB` with a warning on malformed or out-of-range values).
   - **`crates/liferaft-agent/src/boot.rs`, `routes.rs`, & `api/v1/openapi.yaml`:**
     - Resolve `BootRuntimeConfig.max_artifact_bytes` with precedence: `boot-config.json` `maxArtifactBytes` > `/liferaft/config.env` `LIFERAFT_MAX_BOOT_ARTIFACT_BYTES` > cmdline `liferaft.max_boot_artifact_bytes` > `DEFAULT_MAX_BOOT_ARTIFACT_BYTES` (`512 MiB`).
     - Plumb the effective limit (also honoring live `PUT /v1/boot/config` updates to `maxArtifactBytes`) into `write_staged_local_boot_to_dir_with_limit` (`boot.rs`), `load_verified_local_boot_from_dir`, and all `http_get_bytes_streaming` calls.
     - Document optional `maxArtifactBytes` in `api/v1/openapi.yaml` `BootConfig` schema.

### Out of Scope

- Rebuilding UKI images unless needed for verification (no kernel or builder Dockerfile changes).
- Changes to `liferaft-watchdog` or `liferaft-controller`.

## Tasks

- [ ] **Phase 1 (`liferaft-net-mac-pin`):** Add `normalize_mac_address` + `LIFERAFT_NET_MAC` parsing in `liferaft-core/src/esp.rs`, MAC-pinned selection & carrier wait & background retry in `liferaft-agent/src/network.rs` + `main.rs`, `--net-mac` / `LIFERAFT_NET_MAC` in `scripts/build-usb*.sh`, USB runbook docs, and unit tests.
- [ ] **Phase 2 (`liferaft-boot-artifact-limit`):** Add bounded `validate_max_boot_artifact_bytes` / `parse_max_boot_artifact_bytes` + `write_staged_local_boot_to_dir_with_limit` in `liferaft-core/src/boot_target.rs`, `maxArtifactBytes` in `boot_config.rs`, `LIFERAFT_MAX_BOOT_ARTIFACT_BYTES` in `esp.rs`, runtime resolution + staging/loading plumbing in `liferaft-agent/src/boot.rs` + `routes.rs`, OpenAPI update, and unit tests.
- [ ] **Phase 3 (Verification & closeout):** Run `cargo fmt`, `cargo test --workspace --locked`, `cargo clippy -- -D warnings`, `make verify INTENT=liferaft-net-mac-pin`, `pre-commit run --all-files`, update `doc/status.md` + `doc/log.md`, close both `bd` tickets + `bd dolt push`, and commit + push to `origin` and `github`.

## Milestones

1. **M1:** `LIFERAFT_NET_MAC` parsing, MAC-pinned multi-NIC selection (static IP + DHCP + fail-closed missing MAC), and USB script flags unit-tested and ShellCheck-clean.
2. **M2:** Runtime `max_artifact_bytes` override (`16 MiB`–`2 GiB`, default `512 MiB`) validated across `boot-config.json`, `config.env`, cmdline, download, local staging read-back, and local boot verification.
3. **M3:** `make verify` (R1) + `pre-commit run --all-files` green, docs updated, tickets closed, and changes pushed.

## Dependencies

- None (pure Rust + Bash changes; zero new crates or container rebuilds required).

## Success Criteria

- Multi-NIC hosts with `LIFERAFT_NET_MAC` bind static IP or DHCP strictly to the matching NIC, never short-circuiting carrier wait on unrelated active fabric ports and failing closed (pending retry) if no NIC matches.
- `DEFAULT_MAX_BOOT_ARTIFACT_BYTES` remains `512 MiB`; per-node overrides between `16 MiB` and `2 GiB` work across `PUT /v1/boot/config`, `/liferaft/config.env`, staging read-back (`write_staged_local_boot_to_dir_with_limit`), and local boot load, while out-of-range/malformed values are rejected.
- `make verify` and `pre-commit run --all-files` pass with zero regressions.

## Related

- Wiki hub: [Overview](../overview.md) · [Index](../index.md) · [Goals](../goals.md) · [Status](../status.md)
- Prior Spark & USB plans: [2026-12-13-usb-preflight-and-discovery.md](2026-12-13-usb-preflight-and-discovery.md) · [2026-12-14-spark-arm64-uki.md](2026-12-14-spark-arm64-uki.md)
- USB runbooks: [build-usb-image.md](../runbooks/build-usb-image.md) · [usb-bootstrap.md](../runbooks/usb-bootstrap.md)
