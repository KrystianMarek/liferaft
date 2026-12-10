# Plan: P1 Storage Safety & API mTLS Hardening

## Objective

Close all five P1 security and storage-integrity findings filed from the
`tinkerbell-liferaft-action` cross-check audit, executed sequentially in
dependency order:

1. `liferaft-storage-passive` — Make storage inspection strictly passive and
   fail closed on ambiguous boot-media identity.
2. `liferaft-storage-attest` — Attest Partition 1 ESP identity (raw SHA-256 +
   `PARTUUID` + geometry) and verify primary/backup GPT and kernel geometry
   after reread.
3. `liferaft-storage-ownership` — Guard every storage mutation by strict
   `disk -> PV -> VG -> LV` ownership, server-side protected VG/partition
   policy, strict schema deserialization, and confined OS marker writes.
4. `liferaft-storage-write-intent` — Make `POST /v1/storage/apply` opt-in
   (dry-run preview by default) and bind committed applies to an inspected
   state/plan digest with HTTP `409 Conflict` drift protection.
5. `liferaft-api-mtls` — Enforce HTTPS + mTLS with client certificate `OU`
   role-based authorization on `:8443` in production builds, failing closed
   whenever TLS or CA credentials are missing or invalid.

## Scope

### In Scope

- `crates/liferaft-core`:
  - `esp.rs`: logical sector size (`512e` and `4Kn`) GPT parsing, CRC32 header
    and entry-array validation, sysfs transport-path proof (`usb`, `nvme`,
    `virtio`, `sata`, `mmc`, `scsi`), explicit `BootMediaIdentity` status
    (`Proven`, `Ambiguous`, `Unknown`, `CrashRecovery`), and ESP TLS material
    loading (`/liferaft/ca.pem`, `/liferaft/node.crt`, `/liferaft/node.key`)
    with redacted `Debug`.
  - `storage/inspect.rs`: strictly passive inspection (zero `vgchange`/`vgmknodes`
    side effects), explicit probe completeness status (`StorageProbes` +
    `probeComplete`), `LvInfo` active state and `FsProbeStatus`, expanded
    filesystem/signature detection (`ext4`, `xfs`, `vfat`, `lvm2_pv`,
    `crypto_LUKS`, `btrfs`, `swap`, `ntfs`, `exfat`, `iso9660`), GPT `diskGuid`,
    `partUuid`, primary/backup GPT verification, streaming Partition 1 ESP
    `rawSha256` attestation (`EspAttestation`), and canonical `stateDigest`.
  - `storage/schema.rs`: `#[serde(deny_unknown_fields)]` across all template
    structs, additive `protectedVgs` / `protectedPartLabels`, and path hygiene
    validation for `osPositioning.markerFiles`.
  - `storage/plan.rs`: `StoragePolicy` (protected disks/VGs/partition labels,
    boot-media status, crash-recovery flag), fail-closed on incomplete probes,
    strict `disk -> PV -> VG -> LV` ownership verification, refusal of foreign
    or ambiguous PVs/VGs, refusal of implicit reformat on existing non-empty
    partitions/LVs, refusal of `ShrinkLv` without verified `ShrinkFs`, strict
    `osPositioning.rootLv` ownership validation, verified `espBefore`
    attestation, and canonical `planDigest`.
  - `storage/apply.rs`: scoped VG activation/deactivation only for the owned
    target VG (never global `vgchange -an`/`-ay`), `PARTUUID` preservation on
    `ExpandGptPartition` (`--partition-guid`), immediate failure on `BLKRRPART`
    busy/error, kernel sysfs + `BLKGETSIZE64` geometry verification against
    written GPT before `mkfs`/`pvcreate`/`pvresize`, post-apply ESP raw hash +
    `PARTUUID` + GPT re-verification, symlink-safe confined marker writes, and
    structured `ApplyOutcome` (`preview`, `committed`, `partial-failure`).
- `crates/liferaft-agent`:
  - Remove `activate_all_vgs()` from startup, `GET /v1/storage/inspect`,
    `POST /v1/storage/plan`, and dry-run `POST /v1/storage/apply`.
  - Fail closed on storage mutations when boot-media identity is
    unknown/ambiguous or node is in crash-recovery mode.
  - Strict query/header parsing on `POST /v1/storage/apply` (preview by default,
    explicit `confirm=true` + `plan_digest`/`state_digest` for committed write,
    HTTP `400` on malformed input, HTTP `409` on drift, serialized under a
    storage-mutation mutex).
  - Synchronous `rustls` (TLS 1.2/1.3) + mTLS server with client cert `OU`
    extraction (`readonly`, `bmc-automation`, `admin`) and per-endpoint RBAC.
  - Fail-closed TLS startup for non-`dev` profiles (and whenever partial/invalid
    TLS config is supplied in `dev`); explicit `404`/`405` routing instead of
    catch-all `200 OK`; zero key/secret leakage in logs or status responses.
- Build & verification harness:
  - `scripts/build-uki.sh`: optional build-time CA/node TLS injection for `prod`
    UKIs (`LIFERAFT_CA_CERT`, `LIFERAFT_NODE_CERT`, `LIFERAFT_NODE_KEY`).
  - `scripts/test-qemu-lvm.sh`: update for opt-in `confirm=true&plan_digest=...`,
    add negative preview/400/409 tests, assert ESP `rawSha256` + `partUuid` +
    `diskGuid` + `backupGptValid` across apply, disk expansion, and **cold UEFI
    reboot**.
  - `scripts/test-qemu-usb.sh`: update for opt-in apply & passive inspect
    assertions (transport proof, `probeComplete`, ESP attestation).
  - `scripts/test-qemu-prod-mtls.sh` + `Makefile` target `test-qemu-prod-mtls`:
    live QEMU UEFI `prod` profile verification of HTTPS+mTLS, RBAC (`readonly`
    vs `admin`), plaintext rejection, and missing-key fail-closed behavior.
- Documentation updates in place:
  - Update [doc/architecture/control-plane.md](../architecture/control-plane.md),
    [doc/status.md](../status.md), [doc/log.md](../log.md), and
    [doc/index.md](../index.md) as each milestone completes.

### Out of Scope

- P2 tickets (`liferaft-api-contract`, `liferaft-boot-target`,
  `liferaft-arch-arm64`, `liferaft-arch-capi`).
- Full `liferaft-ctl` CLI binary or Axum/Tokio migration (keep `liferaft-agent`
  small and synchronous using `rustls` already present in `Cargo.lock`).

## Tasks

### Stage 1: `liferaft-storage-passive`

- [ ] Claim `liferaft-storage-passive` in `bd`.
- [ ] Add logical sector size (`512e` / `4Kn`) detection and GPT CRC32 header
      validation to `crates/liferaft-core/src/esp.rs`.
- [ ] Prove disk transport path via `/sys/block/<disk>` sysfs symlink canonical
      path and introduce `BootMediaIdentity` (`Proven`, `Ambiguous`, `Unknown`,
      `CrashRecovery`).
- [ ] Remove unscoped `activate_all_vgs()` from `liferaft-agent` startup,
      `GET /v1/storage/inspect`, `POST /v1/storage/plan`, and dry-run apply.
- [ ] Add `StorageProbes` / `probeComplete` and `LvInfo.active` +
      `FsProbeStatus` to `storage/inspect.rs` so failed probes are reported
      distinctly rather than as empty inventories.
- [ ] Fail closed (refuse storage mutations with HTTP `422`) when boot-media
      identity is unknown/ambiguous or node is in crash-recovery mode.
- [ ] Add unit tests for `512e`, `4Kn`, and multi-ESP fixtures; run `make lint`
      and `make test-unit`; close `liferaft-storage-passive`.

### Stage 2: `liferaft-storage-attest`

- [ ] Claim `liferaft-storage-attest` in `bd`.
- [ ] Add pure-Rust `sha2` and `crc32fast` dependencies to `liferaft-core`.
- [ ] Expose `diskGuid`, `gptHeaderValid`, `backupGptValid`, `backupAtDiskEnd`,
      `partUuid`, `startByte`/`endByte`, and Partition 1 `EspAttestation`
      (`rawSha256`, `partUuid`, geometry, `observationStatus`) in
      `storage/inspect.rs`.
- [ ] Compute verified `espBefore` in `storage/plan.rs` (removing hardcoded
      `esp_preserved = true`) and post-apply `espAfter` +
      `espVerifiedUnchanged` in `storage/apply.rs`.
- [ ] Preserve `PARTUUID` on `ExpandGptPartition` (`--partition-guid`) and
      verify untouched partitions keep identical GUIDs and LBA spans.
- [ ] Verify kernel sysfs `start`/`size` and `BLKGETSIZE64` match written GPT
      after `BLKRRPART`, failing immediately on busy/stale nodes before any
      `mkfs`/`pvcreate`/`pvresize`.
- [ ] Add unit tests for GPT primary/backup CRC32 verification and ESP raw
      hashing; extend `scripts/test-qemu-lvm.sh` to verify ESP `rawSha256` +
      `PARTUUID` + `diskGuid` preservation through cold UEFI reboot; close
      `liferaft-storage-attest`.

### Stage 3: `liferaft-storage-ownership`

- [ ] Claim `liferaft-storage-ownership` in `bd`.
- [ ] Add `#[serde(deny_unknown_fields)]` to all `StorageTemplate` structs and
      add `protectedVgs` / `protectedPartLabels` support (both server-side
      `StoragePolicy` via config/cmdline and additive template fields).
- [ ] Enforce strict `disk -> PV -> VG -> LV` ownership in `storage/plan.rs`
      and `storage/apply.rs` (scoped VG activate/deactivate only for owned VG).
- [ ] Refuse incomplete probes, foreign/ambiguous PVs/VGs, implicit reformat of
      existing non-empty partitions/LVs (expanding signature detection for
      LUKS/btrfs/swap/ntfs/exfat/iso9660), and `ShrinkLv` without verified
      `ShrinkFs`.
- [ ] Enforce `osPositioning.rootLv` ownership inside the target VG and confine
      marker file writes inside the mounted root (rejecting `..` and symlinks).
- [ ] Add negative multi-disk / multi-PV unit test fixtures proving zero writes
      touch protected VGs or partitions; close `liferaft-storage-ownership`.

### Stage 4: `liferaft-storage-write-intent`

- [ ] Claim `liferaft-storage-write-intent` in `bd`.
- [ ] Compute canonical `stateDigest` on `StorageState` and `planDigest` on
      `StoragePlan`.
- [ ] Make `POST /v1/storage/apply` default to dry-run preview; require
      explicit `confirm=true` plus `plan_digest` or `state_digest` (query param
      or `X-Liferaft-Plan-Digest` / `X-Liferaft-State-Digest` header) to commit
      writes, rejecting malformed/ambiguous params with HTTP `400`.
- [ ] Serialize committed applies under a mutex, re-inspect live state, and
      fail with HTTP `409 Conflict` if disk identity or partition/VG/LV
      topology drifted.
- [ ] Return structured `outcome` (`preview`, `committed`, `partial-failure`)
      with partial-failure execution log and post-failure state snapshot.
- [ ] Add unit/handler tests and update `scripts/test-qemu-lvm.sh` and
      `scripts/test-qemu-usb.sh` to verify preview default, `400`, `409`, and
      committed apply; close `liferaft-storage-write-intent`.

### Stage 5: `liferaft-api-mtls`

- [ ] Claim `liferaft-api-mtls` in `bd`.
- [ ] Add direct `rustls` (with `ring`), `rustls-pki-types`, and `x509-parser`
      dependencies to `liferaft-agent` (reusing `rustls`/`ring` already in
      `Cargo.lock`).
- [ ] Load `ca.pem`, `node.crt`, `node.key` from ESP `/liferaft/` or
      `/etc/liferaft/` with redacted `Debug` (never logging private keys or
      credentials).
- [ ] Enforce TLS + mTLS client verification and `OU` RBAC (`readonly`,
      `bmc-automation`, `admin`) per endpoint; remove catch-all `200 OK` route;
      fail closed in non-`dev` profiles (and on partial/invalid TLS config in
      `dev`) without ever downgrading to plaintext HTTP.
- [ ] Add Rust loopback TLS+mTLS integration tests covering plaintext refusal,
      missing/untrusted client cert refusal, `readonly` vs `bmc-automation` vs
      `admin` authorization, fail-closed startup, and zero key leakage.
- [ ] Update `scripts/build-uki.sh` for optional `prod` PKI embedding, add
      `scripts/test-qemu-prod-mtls.sh` + `make test-qemu-prod-mtls`, verify
      live in QEMU UEFI (`aarch64` / `x86_64`) alongside full regression runs
      (`test-qemu-lvm`, `test-qemu-usb`), update docs, and close
      `liferaft-api-mtls`.

## Milestones

1. **Passive & Fail-Closed Storage Inspection (`liferaft-storage-passive`)** —
   Zero host LVM side effects on inspect/plan/dry-run; `512e`/`4Kn`/multi-ESP
   tested; ambiguous/crash boot media refuses mutations.
2. **ESP Attestation & Geometry Verification (`liferaft-storage-attest`)** —
   Raw SHA-256 + `PARTUUID` attested before/after apply and across cold UEFI
   reboot; kernel geometry verified against primary/backup GPT before writes.
3. **Ownership & Protection Guards (`liferaft-storage-ownership`)** — Strict
   schema, protected VG/partition policy, `disk -> PV -> VG -> LV` ownership,
   confined marker writes, and negative multi-disk fixtures green.
4. **Opt-In Drift-Protected Apply (`liferaft-storage-write-intent`)** —
   Dry-run default, strict `400` validation, `409 Conflict` state/plan digest
   binding, and explicit `preview` / `committed` / `partial-failure` responses.
5. **Production HTTPS + mTLS RBAC (`liferaft-api-mtls`)** — Fail-closed mTLS
   listener on `:8443` with role-based endpoint enforcement verified in Rust
   integration tests and live QEMU UEFI `prod` profile E2E.

## Dependencies

- Clean `main` baseline at `1659e6c` with working Docker UKI builder and QEMU
  UEFI harnesses (`aarch64` and `x86_64`).
- Existing `rustls` / `ring` / `rustls-pki-types` dependencies already vendored
  in `Cargo.lock`.
- User approval of this plan before writing implementation code (per
  [AGENTS.md](../../AGENTS.md)).

## Success Criteria

- `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
  and `cargo test --workspace` pass with comprehensive unit and loopback mTLS
  integration tests covering all five tickets.
- QEMU UEFI E2E suites pass: `make test-qemu-lvm`, `make test-qemu-usb`, and
  `make test-qemu-prod-mtls` (including cold-reboot ESP attestation and
  fail-closed `prod` TLS tests).
- `pre-commit` hooks pass on all commits, all five P1 `bd` tickets are closed
  and synced (`bd dolt push`), and `main` is pushed to `origin`.

## Related

- [Control Plane Architecture](../architecture/control-plane.md)
- [LVM Storage Spike Report](../development/2026-12-07-lvm-storage-spike.md)
- [USB Bootstrap Runbook](../runbooks/usb-bootstrap.md)
- [Status](../status.md) · [Index](../index.md) · [Log](../log.md)
