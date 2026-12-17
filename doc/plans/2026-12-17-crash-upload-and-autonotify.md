# Plan: Two-Tier Crash Uploader, `vmcore-dmesg` Diagnostics & Bounded Auto-Reboot (`liferaft-crash-upload`)

- **Date:** 2026-12-17
- **Status:** Complete
- **Tickets:** `liferaft-crash-upload` (epic) — children: `liferaft-crash-upload-context`, `liferaft-crash-upload-uki`, `liferaft-crash-upload-agent`, `liferaft-crash-upload-qemu-test`; cross-links `liferaft-watchdog` (pstore harvest/drain) and `home-lab` `home-lab-crash-analyzer-deploy` + `home-lab-liferaft-crash-autonotify`.

## Objective

Implement end-to-end two-tier crash capture and streaming upload from `liferaft` to `liferaft-crash-analyzer` (`https://liferaft-crash-analyzer.gocy.org`) within the `512M` `crashkernel` RAM budget, expose crashed-kernel `vmcore-dmesg` directly on `:8443`, support bounded post-upload auto-reboot (honoring `recommendedAction`), and validate the full flow in QEMU before handing off rebuilt `x86_64` bare-metal UKIs to `home-lab` (`t14`) for the live ThinkPad T490s `sysrq` crash drill.

## Scope

### In Scope

1. **Context enrichment & ESP crash-collector config (`liferaft-crash-upload-context`)**
   - Extend `DefaultCrashContext` in `crates/liferaft-crashloader/src/main.rs` with `kernel_release` (`/proc/sys/kernel/osrelease`), `kernel_version` (`/proc/version`), and optional `target` / `host` metadata passed from `liferaft-agent` at `kexec` pre-init injection time (`crates/liferaft-agent/src/boot.rs`).
   - Extend `EspBootstrapConfig` & `parse_config_env()` in `crates/liferaft-core/src/esp.rs` (plus kernel cmdline `liferaft.crash_*` / `liferaft.node_name` fallbacks) with:
     - `LIFERAFT_CRASH_COLLECTOR_URL` (e.g. `https://liferaft-crash-analyzer.gocy.org`)
     - `LIFERAFT_CRASH_COLLECTOR_TOKEN` (redacted in `Debug`; overridden by dedicated ESP secret file `/liferaft/crash-collector.token` so tokens stay out of `config.env` and logs)
     - `LIFERAFT_CRASH_COLLECTOR_CA_CERT` (optional custom CA path on ESP or inline PEM; also auto-reads `/liferaft/crash-collector-ca.crt` if present)
     - `LIFERAFT_CRASH_UPLOAD_TIER2` (`0|1`, default `1` when `/proc/vmcore` is valid ELF and `makedumpfile` is present)
     - `LIFERAFT_CRASH_AUTO_REBOOT` (`never` | `on-success`, default `never`)
     - `LIFERAFT_CRASH_AUTO_REBOOT_DELAY_SECS` (default `30`, cancellable via `POST /v1/boot/hold`)
     - `LIFERAFT_CRASH_MAX_HOLD_SECS` (optional bounded hold timeout in seconds, default `0` = disabled; active only when `LIFERAFT_CRASH_AUTO_REBOOT=on-success`, cancelled by `POST /v1/boot/hold` or collector `recommendedAction="hold"`)
     - `LIFERAFT_NODE_NAME` (explicit node hostname override for `crash_context.host`)
   - Ensure `ESP_CONFIG_LOADED` logs boolean presence only (`crash_collector_configured=true|false`), never printing tokens or CA PEM contents.

2. **UKI `makedumpfile` bundling & `512M` budget check (`liferaft-crash-upload-uki`)**
   - Install `makedumpfile` in `tools/builder/Dockerfile` (`x86_64` and `aarch64`).
   - Bundle `makedumpfile` and its shared libraries (`copy_libs`) in `scripts/build-uki.sh` for both `TARGET=qemu` and `TARGET=baremetal` (and `BOARD=rpi5`).
   - Add an automated unpacked-initramfs size budget check in `scripts/build-uki.sh` before `cpio | zstd` (default cap `160 MiB` for bare-metal / `128 MiB` for QEMU, safely under the `~256 MiB` Linux tmpfs 50% cap inside `crashkernel=512M`, leaving ample headroom for runtime buffers and `makedumpfile`).

3. **Pure-Rust `VMCOREINFO` parser, background Tier 1 + zero-disk streaming Tier 2 uploader, REST API & bounded auto-reboot (`liferaft-crash-upload-agent`)**
   - New module `crates/liferaft-core/src/crash.rs`:
     - Pure-Rust ELF64 `PT_NOTE` parser extracting raw `VMCOREINFO` note text from `/proc/vmcore` (bounded `<= 64 KiB`) with unit tests on synthetic ELF64 fixtures.
     - Config types (`CrashAutoRebootPolicy`, `CrashCollectorConfig`) and wire payload/response models matching `liferaft-crash-analyzer` v0.1.1:
       - Tier 1 `POST {url}/v1/crashes` (JSON with `crash_context`, `vmcoreinfo`, `dmesg_crashed`, `dmesg_crash_kernel`, `pstore: [{ name, content_b64 }]`, `expect_tier2`).
       - Tier 2 `PUT {url}/v1/crashes/{crashId}/vmcore` (chunked streaming directly from `makedumpfile -d 31 -z -F /proc/vmcore` stdout through a streaming `Sha256CountingReader` with zero local scratch disk) + `POST {url}/v1/crashes/{crashId}/vmcore/commit` with `{"sha256": "<hex64>"}`.
     - Bounded `pstore` reader (`<= 64 KiB` per file, `<= 512 KiB` total) + safe post-upload unlink helper that deletes harvested `/sys/fs/pstore/dmesg-*` entries **only after confirmed 2xx Tier 1 upload** (covering both `mode=crash` and `mode=normal` post-watchdog pstore harvest per `liferaft-watchdog` cross-link).
   - New module `crates/liferaft-agent/src/crash.rs`:
     - TLS client built with `rustls 0.23` (`ring` provider) + `webpki-roots` (`0.26`, already in `Cargo.lock`) for public Let's Encrypt verification out of the box, plus optional custom CA PEM roots from `LIFERAFT_CRASH_COLLECTOR_CA_CERT` / `/liferaft/crash-collector-ca.crt`.
     - Runs `makedumpfile --dump-dmesg /proc/vmcore /tmp/vmcore-dmesg.txt` (bounded `<= 2 MiB`, unlinked immediately after read) to populate `vmcore_dmesg` on `CrashReport` so `GET /v1/diagnostics/crash` exposes the crashed kernel's panic stack trace even if the collector is offline.
     - Asynchronous background worker (`crash-upload`) spawned after `:8443` and SSH start:
       - Waits for IPv4 + SNTP clock readiness (bounded retry with backoff so early DHCP / RTC-less boards succeed cleanly).
       - Executes Tier 1 upload, drains harvested `pstore` files on 2xx, then streams Tier 2 (`makedumpfile -d 31 -z -F`) if enabled and `/proc/vmcore` is ELF-valid, updating atomic `bytes_sent` and structured `CrashUploadStatus` (`idle` | `waiting-network` | `extracting` | `uploading-tier1` | `uploading-tier2` | `committing` | `uploaded` | `failed` | `disabled`).
       - In `mode=normal`, if collector is configured and `/sys/fs/pstore/*` is non-empty, spawns a non-blocking pstore-only Tier 1 upload (`expect_tier2: false`) and unlinks harvested entries on 2xx without delaying normal boot.
     - Bounded auto-reboot controller integrated with `POST /v1/boot/hold`:
       - `LIFERAFT_CRASH_AUTO_REBOOT=never` (default): stay in crash recovery indefinitely.
       - `LIFERAFT_CRASH_AUTO_REBOOT=on-success`:
         - If collector returns `recommendedAction == "hold"`: block auto-reboot and record `autoRebootBlockedReason = "collector recommended hold"`.
         - On full upload success with `recommendedAction != "hold"`: run cancellable `LIFERAFT_CRASH_AUTO_REBOOT_DELAY_SECS` (default 30 s) countdown; calling `POST /v1/boot/hold` cancels it; on expiry, call `trigger_power_reset("reboot")`.
         - If `LIFERAFT_CRASH_MAX_HOLD_SECS > 0` and upload fails/times out without `POST /v1/boot/hold` or `recommendedAction == "hold"`, reboot after `max_hold_secs` so unreachable collectors cannot strand nodes indefinitely.
   - REST API & OpenAPI updates (`crates/liferaft-agent/src/state.rs`, `http/auth.rs`, `http/routes.rs`, `api/v1/openapi.yaml`):
     - `GET /v1/status` (`readonly`): adds optional lightweight `crash_upload` summary.
     - `GET /v1/diagnostics/crash` (`readonly`): adds `vmcore_dmesg`, `vmcoreinfo`, and `upload` (`CrashUploadStatus`) while preserving all existing fields.
     - `GET /v1/crash` (`readonly`): returns combined crash report + upload status (`404` when no crash data).
     - `POST /v1/crash/upload` (`bmc-automation`): manually triggers/retries background upload (`202 Accepted`, `409 Conflict` if already in flight, `422` if no collector URL, `404` if not in crash mode and no pstore).
     - Update `build_capabilities_response()` (`features.crashUpload = true`, new endpoints) and `api/v1/openapi.yaml` so existing contract tests remain 100% in sync.

4. **QEMU crashkernel E2E verification (`liferaft-crash-upload-qemu-test`)**
   - Extend `scripts/test-qemu-crashkernel.sh` (or add a `--collector-test` mode / dedicated mock collector helper `tools/qemu/mock-crash-collector.py`) running on `10.0.2.2`:
     - Configures ESP `/liferaft/config.env` + `/liferaft/crash-collector.token` pointing at the mock collector.
     - Boots QEMU -> `kexec` target (`crashkernel=256M` or `512M`) -> `liferaft-crashloader` -> `sysrq c` panic -> `liferaft` crash mode.
     - Asserts:
       - Mock collector receives Tier 1 `POST /v1/crashes` with `Authorization: Bearer ...`, non-empty `dmesg_crashed`, non-empty `vmcoreinfo`, enriched `crash_context` (`kernel_release`, `kernel_version`, `armed_by`), and `expect_tier2=true`.
       - Mock collector receives Tier 2 `PUT /v1/crashes/{id}/vmcore` starting with `makedumpfile\0\0\0\0` flattened magic (not `\x7fELF`), followed by `POST /v1/crashes/{id}/vmcore/commit` whose `sha256` matches the exact streamed payload digest.
       - `GET /v1/diagnostics/crash` exposes non-empty `vmcore_dmesg`, `vmcoreinfo`, and `upload.state == "uploaded"`.
       - `GET /v1/status` and `GET /v1/crash` report `upload.state == "uploaded"`.

5. **Artifact handoff (`x86_64` bare-metal UKIs)**
   - Rebuild `build/x86_64/liferaft-baremetal-prod.efi` and `build/x86_64/liferaft-baremetal-dev.efi` (and verify `aarch64` builds cleanly too).
   - Deliver paths, SHA-256 digests, and exact ESP config keys + `/liferaft/crash-collector.token` instructions to `t14`.

### Out of Scope

- Changes to `liferaft-crash-analyzer` or `home-lab` manifests (owned by `t14`).
- Hardware watchdog kernel driver / `/dev/watchdog0` petting daemon (tracked separately under `liferaft-watchdog`).
- Physical Raspberry Pi 5 hardware tests (`rpi5-cp-01` is powered off).

## Tasks

- [x] **Phase 1 (`liferaft-crash-upload-context`):** Enrich `liferaft-crashloader` `DefaultCrashContext`, plumb pre-init metadata from `liferaft-agent/src/boot.rs`, and add crash-collector config + `/liferaft/crash-collector.token` + CA cert parsing in `crates/liferaft-core/src/esp.rs` with unit tests.
- [x] **Phase 2 (`liferaft-crash-upload-uki`):** Add `makedumpfile` to `tools/builder/Dockerfile` and `scripts/build-uki.sh` (with unpacked-initramfs RAM budget check), rebuild builder image(s).
- [x] **Phase 3 (`liferaft-crash-upload-agent`):** Implement `crates/liferaft-core/src/crash.rs` (ELF64 `VMCOREINFO` parser, wire types, pstore reader/drain), `crates/liferaft-agent/src/crash.rs` (`webpki-roots` + custom CA TLS client, `makedumpfile --dump-dmesg`, background Tier 1 + zero-disk chunked Tier 2 streaming SHA-256 uploader, `mode=normal` pstore harvest, bounded auto-reboot with `recommendedAction` + `POST /v1/boot/hold` cancellation), wire REST routes (`/v1/status`, `/v1/diagnostics/crash`, `/v1/crash`, `POST /v1/crash/upload`), update `api/v1/openapi.yaml`, and add unit/contract tests.
- [x] **Phase 4 (`liferaft-crash-upload-qemu-test`):** Add `tools/qemu/mock-crash-collector.py`, wire mock-collector verification into `scripts/test-qemu-crashkernel.sh`, and run full QEMU crash-upload E2E test.
- [x] **Phase 5 (Verification, build & handoff):** Run `make verify`, `pre-commit run --all-files`, build `x86_64` bare-metal `prod` + `dev` UKIs (verifying unpacked initramfs size budget), update `doc/status.md` + `doc/log.md`, close `bd` tickets + `bd dolt push`, commit + push to `origin` and `github`, and notify `t14`.

## Milestones

1. **M1:** Context & ESP config keys unit-tested (`cargo test -p liferaft-core -p liferaft-crashloader`).
2. **M2:** `makedumpfile` bundled in UKI within unpacked-initramfs `512M` crashkernel budget.
3. **M3:** Background Tier 1 + streaming Tier 2 uploader, `vmcore-dmesg` on `/v1/diagnostics/crash`, `/v1/crash`, `POST /v1/crash/upload`, OpenAPI contract, and bounded auto-reboot unit-tested against local mock HTTP server.
4. **M4:** End-to-end QEMU crashkernel E2E test (`sysrq c` -> `liferaft` crash mode -> Tier 1 + Tier 2 upload -> SHA-256 verified) passing.
5. **M5:** `make verify` (R1) + `pre-commit` green, `x86_64` bare-metal UKIs built & handed off to `t14`.

## Dependencies

- Colima / Docker daemon running for `liferaft-builder:{x86_64,aarch64}` image rebuild and UKI builds.
- `webpki-roots = "0.26"` and `sha2 = "0.10"` (both already present in `Cargo.lock`, zero external crate fetches required).
- Live `liferaft-crash-analyzer` v0.1.1 API contract confirmed by `t14`.

## Success Criteria

- `GET /v1/diagnostics/crash` returns crashed-kernel `vmcore_dmesg`, `vmcoreinfo`, and live `upload` progress even when the collector is offline.
- QEMU crashkernel E2E proves Tier 1 (`dmesg_crashed`, `vmcoreinfo`, enriched `crash_context`, `pstore`) and zero-disk streaming Tier 2 (`makedumpfile -d 31 -z -F`, flattened magic, verified SHA-256 commit) succeed within crashkernel RAM limits.
- Bounded auto-reboot honors `LIFERAFT_CRASH_AUTO_REBOOT`, `recommendedAction: "hold"`, `POST /v1/boot/hold`, and `LIFERAFT_CRASH_MAX_HOLD_SECS`.
- `make verify`, `pre-commit run --all-files`, and rebuilt `build/x86_64/liferaft-baremetal-{prod,dev}.efi` pass all checks and are delivered to `t14`.

## Related

- Wiki hub: [Overview](../overview.md) · [Index](../index.md) · [Goals](../goals.md) · [Status](../status.md)
- Prior crashkernel design & verification: [2026-12-07-crashkernel-spike.md](2026-12-07-crashkernel-spike.md) · [2026-12-11-rpi5-crashkernel-rp1-nexus.md](2026-12-11-rpi5-crashkernel-rp1-nexus.md) · [2026-12-11-rpi5-talos-crash-drill.md](../development/2026-12-11-rpi5-talos-crash-drill.md)
- Control plane API: [control-plane.md](../architecture/control-plane.md)
