# Plan: Verified Boot Target, USB-to-NVMe Self-Install & API Contract

## Objective

Deliver the next three bare-metal provisioning milestones in dependency order so
an `x86_64` (and `aarch64`) UEFI node can be initialized cleanly from a
`LIFERAFT-USB` stick onto internal NVMe, cold-boot reliably into a verified
provisioned workload even when PXE is disabled or the management cluster is
offline, and expose a versioned, non-blocking, typed REST contract for external
clients:

1. **`liferaft-boot-target` (P1)** — Harden `POST /v1/boot/kexec` request
   validation, fix the fixed 60s HTTP download timeout for large artifacts over
   Wi-Fi/slower links, expose structured observed boot state, and add a
   verified local/persistent workload boot target without modifying Partition 1
   ESP.
2. **`liferaft-usb-install` (P1)** — Stage production mTLS PKI onto
   `LIFERAFT-USB` images (`LIFERAFT_PKI_DIR` in `scripts/build-usb-image.sh`),
   add an authenticated, opt-in USB-to-internal-disk `liferaft` self-install
   flow (`POST /v1/bootstrap/install`), and validate `x86_64` OVMF QEMU UEFI
   E2E end-to-end (including USB -> NVMe install -> detach USB -> cold-boot
   from NVMe).
3. **`liferaft-api-contract` (P2)** — Make `/v1/status`, `/v1/healthz`, and
   `/v1/capabilities` non-blocking under concurrent connections, return HTTP
   `413 Payload Too Large` instead of silently truncating bodies past 256 KiB,
   standardize typed machine-readable error codes, and publish a versioned
   OpenAPI 3.1 specification, `StorageTemplate`/`BootTarget` JSON Schemas, and
   cross-language test fixtures.

> Note: `liferaft-arch-capi` (Rufio BMC surface & self-managed CAPI/CAPT
> design) follows as a design stage after these three implementation stages;
> `liferaft-arch-arm64` remains deferred behind the `x86_64` onboarding line.

## Architecture & Design

### Stage 1: `liferaft-boot-target` (P1)

#### 1.1 Strict `POST /v1/boot/kexec` Validation & Observed Boot State

- Replace permissive `serde_json::from_str(...).ok()` in
  `crates/liferaft-agent/src/main.rs` with strict `#[serde(deny_unknown_fields)]`
  deserialization:
  ```rust
  #[derive(Debug, Deserialize)]
  #[serde(rename_all = "camelCase", deny_unknown_fields)]
  struct KexecRequest {
      #[serde(default)]
      mode: Option<BootRequestMode>, // "ipxe" (default when ipxeUrl/useDefaultIpxeUrl) | "local"
      #[serde(default)]
      ipxe_url: Option<String>,
      #[serde(default)]
      use_default_ipxe_url: Option<bool>,
      #[serde(default)]
      local: Option<LocalBootRequest>,
      #[serde(default)]
      fallback_to_local: Option<bool>,
  }
  ```
- Malformed JSON, unknown fields, empty body without an explicit request, or
  ambiguous combinations (e.g. `mode: "local"` with `ipxeUrl`) return HTTP
  `400 Bad Request` (never silently falling back to the configured default
  `ipxeUrl`). To invoke the node's configured default `ipxeUrl`, callers pass
  `{"useDefaultIpxeUrl": true}`.
- Guard boot execution with an `Arc<Mutex<()>>` (`boot_lock`); concurrent
  `POST /v1/boot/kexec` requests while a boot attempt is in flight return
  HTTP `409 Conflict`.
- Add structured `BootStatus` (embedded in `GET /v1/status` and returned by
  `GET /v1/boot/status`):
  - `phase`: `idle` | `scheduled` | `fetching` | `verifying` | `loading` |
    `booting` | `held` | `failed`
  - `mode`: `ipxe` | `local` | `none`
  - `target`: URL or local source descriptor
  - `startedAtUnix`, `updatedAtUnix`, `bytesDownloaded`
  - `error`: `Option<String>` (preserved on failure so operators observe why
    a scheduled boot failed)

#### 1.2 Streaming / Per-Read Timeout Artifact Downloads (`http_get_bytes`)

- Replace `ureq::get(url).timeout(Duration::from_secs(60))` in
  `crates/liferaft-agent/src/main.rs` with a configured `ureq::Agent`:
  - `timeout_connect`: `15s`
  - `timeout_read`: `60s` (idle stall timeout per socket read, not total transfer time)
  - Overall download deadline: default `600s` (configurable via
    `LIFERAFT_DOWNLOAD_TIMEOUT_SECS` in `/liferaft/config.env` or
    `liferaft.download_timeout_secs` kernel cmdline)
  - Hard byte cap (`MAX_BOOT_ARTIFACT_BYTES`, default `512 MiB`) to prevent OOM
    in initramfs RAM
  - Streaming chunked read loop updating `BootStatus.bytes_downloaded` live so
    large kernel/initrd downloads over Wi-Fi never hit a 60s total-transfer
    timeout while genuinely stalled connections still fail cleanly.

#### 1.3 Verified Local / Persistent Workload Boot Target (ESP-Immutable)

- Add `crates/liferaft-core/src/boot_target.rs` implementing a declarative,
  ESP-immutable local boot manifest (`apiVersion: "liferaft.io/v1alpha1"`,
  `kind: "BootTarget"`):
  - Stored on a dedicated **owned non-ESP source** on an internal disk — either
    a GPT partition labeled `LIFERAFT-BOOT` (or explicit `partLabel`/`partUuid`)
    or an LVM logical volume (e.g. `vg-system/boot`) — formatted `ext4` or
    `vfat` and mounted strictly read-only (`MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC`)
    at boot time. Partition 1 ESP is **never** altered.
  - Manifest file `/liferaft-boot/manifest.json` (`#[serde(deny_unknown_fields)]`):
    - `apiVersion`, `kind`, `name`, `arch`
    - Either `uki: { path, sha256 }` (extracts `.linux`, `.initrd`, `.cmdline`
      via `liferaft_core::uki::extract_uki_sections`) OR
      `kernel: { path, sha256 }` + `initrds: [{ path, sha256 }]` + `cmdline`
    - Optional `signature` (base64 Ed25519 signature over canonical manifest
      bytes when a trusted public key is provisioned at
      `/liferaft/pki/boot-signing.pub` or `/etc/liferaft/pki/boot-signing.pub`).
  - Verification rules (fail closed):
    1. Reject booted USB disks, Partition 1 ESP, and unowned/ambiguous disks
       using `BootMediaStatus` and GPT/LVM ownership checks.
    2. Reject relative escapes (`..`), absolute paths, and symlinks (`O_NOFOLLOW`)
       when reading manifest and artifact files from the read-only mount.
    3. Verify manifest trust anchor: require either matching
       `expectedManifestSha256` (from API request or static
       `LIFERAFT_LOCAL_BOOT_MANIFEST_SHA256`), OR valid Ed25519 signature against
       `/liferaft/pki/boot-signing.pub` / `/etc/liferaft/pki/boot-signing.pub`
       (using `ring::signature`, already compiled into `liferaft-agent` via
       `rustls`), OR explicit `LIFERAFT_LOCAL_BOOT_ALLOW_UNSIGNED=1` in dev mode.
    4. Verify SHA-256 of every referenced kernel, initrd, or UKI blob before
       calling `kexec_file_load_and_boot` (reusing the same `rdinit=/liferaft-preinit`
       crashkernel overlay arming when `crashkernel=` is present in cmdline).
  - Add `POST /v1/boot/target/stage` (`ApiRole::Admin`, serialized under
    `storage_lock`, preview default + `confirm=true` + digest binding) to stage
    kernel+initrd+cmdline or UKI from HTTP URLs (or an iPXE script) onto a
    verified owned `LIFERAFT-BOOT` partition/LV, write `/liferaft-boot/manifest.json`,
    and return the computed `manifestSha256` and artifact digests — keeping
    Partition 1 ESP bit-for-bit untouched.
  - Cold-boot offline fallback: when `LIFERAFT_WAIT=0`, `LIFERAFT_LOCAL_BOOT_FALLBACK=1`
    (and `LIFERAFT_LOCAL_BOOT_SOURCE` + trust anchor are configured), if the iPXE
    server returns `exit` (`allowPXE=false`) or is unreachable, `liferaft-agent`
    automatically verifies and kexecs the local persistent workload target.

### Stage 2: `liferaft-usb-install` (P1)

#### 2.1 Prod PKI Staging in `scripts/build-usb-image.sh` & UKI `mkfs.vfat`

- Add `LIFERAFT_PKI_DIR` support to `scripts/build-usb-image.sh`:
  - Validates all three files (`ca.crt` or `ca.pem`, `node.crt`, `node.key`) are
    present and readable; fails fast on partial bundles.
  - Copies them onto the FAT32 `LIFERAFT-USB` ESP at
    `::/liferaft/pki/{ca.crt,node.crt,node.key}`.
  - When `LIFERAFT_PROFILE=prod`, fails fast unless `LIFERAFT_PKI_DIR` is set
    (or `LIFERAFT_EMBED_PKI=1` / `LIFERAFT_ALLOW_NO_PKI_IMAGE=1` is explicitly
    set) so operators cannot accidentally build an unreachable prod USB stick.
- Bundle `/sbin/mkfs.vfat` (from `dosfstools`, already installed in
  `tools/builder/Dockerfile`) into the UKI initramfs in `scripts/build-uki.sh`
  so `liferaft-agent` can format Partition 1 FAT32 ESP on internal disks.

#### 2.2 Safe USB-to-NVMe Self-Install (`POST /v1/bootstrap/install`)

- Add `crates/liferaft-core/src/bootstrap.rs` implementing pure planning +
  verified execution of internal-disk Partition 1 ESP initialization:
  - Route: `POST /v1/bootstrap/install` (`ApiRole::Admin` for `confirm=true`,
    `ApiRole::ReadOnly` for default dry-run preview).
  - Preconditions (fail closed):
    - `boot_media` must be `BootMediaStatus::Proven { esp }` with
      `esp.is_usb_bootstrap == true`.
    - Target disk must be a verified non-USB internal disk (`nvme`, `sata`,
      `virtio`, `scsi`, `mmc`); targeting the booted USB disk returns HTTP `422`
      (`booted_usb_protected`).
    - Refuses non-empty disks (existing GPT/MBR partitions, PVs/VGs, or block
      signatures) unless `wipeExisting: true` is explicitly set AND no
      `protectedVgs` or `protectedPartLabels` exist on the target disk (`422`
      `policy_violation`).
    - Default behavior is dry-run preview returning `stateDigest`,
      `planDigest`, planned actions, and source asset SHA-256 inventory; actual
      disk writes require `confirm=true` + `plan_digest` or `state_digest` and
      hold `storage_lock` (`409 Conflict` on drift or lock contention).
  - Commit execution:
    1. Mount proven USB ESP read-only (if not already mounted) and read + SHA-256
       hash `systemd-boot` (`BOOTX64.EFI`/`BOOTAA64.EFI` and `systemd-boot.efi`),
       the running UKI (`/EFI/Linux/liferaft-*.efi`), `/liferaft/pki/*` (when
       `copyPki: true`, default `true`), and optional `wifi.env` /
       `authorized_keys` (opt-in flags).
    2. Synthesize target `/liferaft/config.env` from explicit request overrides
       (defaulting `LIFERAFT_WAIT=1`, preserving `LIFERAFT_IPXE_URL` / static net /
       local-boot settings as requested, and never propagating
       `LIFERAFT_ALLOW_INSECURE_DEV_API=1` unless explicitly requested).
    3. Partition target disk via `sgdisk --clear --new=1:2048:+<espSizeMib>M --typecode=1:EF00 --change-name=1:"EFI System Partition"` (default `512 MiB`;
       `PARTLABEL` is `"EFI System Partition"`, NOT `LIFERAFT-USB`, so NVMe boots
       in `boot_mode="normal"`).
    4. Run strict `BLKRRPART` + verify primary/backup GPT CRC32 and kernel sysfs
       geometry.
    5. Format Partition 1 as 4 KiB-cluster FAT32 (`mkfs.vfat -F 32 -s 8 -n LIFERAFTESP`).
    6. Mount target Partition 1 privately, write EFI binaries, `/loader/loader.conf`,
       and `/liferaft/*`, verify every file's SHA-256 against the source bytes,
       `sync`, and `umount`.
    7. Attest the newly created Partition 1 ESP via `attest_disk_esp()` and
       return `espAttestation` (`rawSha256`, `partUuid`, geometry) alongside
       refreshed `StorageState` and `stateDigest`.

#### 2.3 `x86_64` OVMF QEMU UEFI E2E Verification

- Run `make test-qemu-usb ARCH=x86_64` to verify the bare-metal `x86_64` USB
  image on OVMF.
- Add `scripts/test-qemu-usb-install.sh` (`make test-qemu-usb-install ARCH=x86_64`):
  - Generates ephemeral mTLS PKI, builds a `prod` bare-metal `x86_64` USB image
    with `LIFERAFT_PKI_DIR` staged onto `/liferaft/pki/`.
  - Boots QEMU OVMF with virtual xHCI USB + blank 2 GiB NVMe + `e1000e` NIC.
  - Verifies HTTPS mTLS + `OU` RBAC, USB `422` refusal, preview + confirmed
    `POST /v1/bootstrap/install` onto `/dev/nvme0n1`, and returned
    `espAttestation.rawSha256`.
  - Shuts down QEMU, **detaches the USB image**, cold-boots QEMU OVMF from the
    NVMe disk alone, and asserts `boot_mode == "normal"`, HTTPS mTLS active from
    internal NVMe ESP, and Partition 1 raw SHA-256 matches the install
    attestation.

### Stage 3: `liferaft-api-contract` (P2)

#### 3.1 Concurrent Non-Blocking Listener & HTTP `413` Enforcement

- Update `serve_api_listener` in `crates/liferaft-agent/src/main.rs` to handle
  each accepted connection on a bounded worker thread pool (atomic active-count
  guard, e.g. max 16 concurrent connections; returns `503 Service Unavailable`
  with typed code `overloaded` if saturated).
- `GET /v1/healthz`, `GET /v1/status`, `GET /v1/boot/status`, and
  `GET /v1/capabilities` read lock-free / short-locked in-memory state and never
  block behind slow storage inspection, LVM apply, or USB-to-NVMe install calls.
- Refactor `read_http_request` to return `Result<HttpRequest, ReadRequestError>`:
  - `Content-Length > 256 KiB` -> HTTP `413 Payload Too Large` (`payload_too_large`)
    instead of silent truncation.
  - Invalid `Content-Length` or unsupported `Transfer-Encoding: chunked` ->
    HTTP `400 Bad Request` (`invalid_request`).
  - Oversized headers (> 64 KiB) -> HTTP `431 Request Header Fields Too Large`
    (`headers_too_large`).

#### 3.2 Typed Machine-Readable Error Envelope & Discovery Routes

- Standardize all error responses with a backward-compatible JSON envelope:
  ```json
  {
    "code": "booted_usb_protected",
    "error": "refusing to modify booted USB bootstrap disk /dev/sda",
    "details": {}
  }
  ```
- Define explicit, stable error codes:
  `invalid_request`, `schema_error`, `payload_too_large`, `headers_too_large`,
  `method_not_allowed`, `not_found`, `unauthorized`, `forbidden`,
  `booted_usb_protected`, `boot_media_unproven`, `policy_violation`,
  `planner_error`, `verification_failed`, `conflict`, `mutation_in_progress`,
  `state_drift`, `boot_in_progress`, `overloaded`, `internal_error`.
- Add `GET /v1/healthz` and `GET /v1/capabilities` (`ApiRole::ReadOnly`).

#### 3.3 Versioned OpenAPI, JSON Schemas & Cross-Language Fixtures

- Add `api/v1/openapi.yaml` (OpenAPI 3.1 covering every `v1` endpoint, query
  parameter, header, role requirement, response schema, and typed error code).
- Add `api/v1/schemas/storage-template.v1alpha1.schema.json` and
  `api/v1/schemas/boot-target.v1alpha1.schema.json` (`additionalProperties: false`
  matching Rust `#[serde(deny_unknown_fields)]`).
- Add `api/v1/fixtures/` containing positive and negative JSON/YAML fixtures
  for `StorageTemplate`, `BootTargetManifest`, `KexecRequest`,
  `BootstrapInstallRequest`, and `ApiErrorResponse`, validated by Rust unit
  tests in `make test-unit` so the contract and implementation stay in lockstep.

## Tasks

- [ ] **Stage 1 (`liferaft-boot-target`):** Implement `boot_target.rs`, strict
      `POST /v1/boot/kexec`, observed `BootStatus` + `GET /v1/boot/status`,
      streaming `http_get_bytes` timeout fix, `POST /v1/boot/target/stage`,
      offline cold-boot fallback, unit tests, and QEMU UEFI offline cold-boot
      verification (asserting Partition 1 ESP SHA-256 is unchanged).
- [ ] **Stage 2 (`liferaft-usb-install`):** Add `LIFERAFT_PKI_DIR` to
      `scripts/build-usb-image.sh`, bundle `mkfs.vfat` in `scripts/build-uki.sh`,
      implement `bootstrap.rs` + `POST /v1/bootstrap/install`, unit tests, and
      run `make test-qemu-usb ARCH=x86_64` + `make test-qemu-usb-install ARCH=x86_64`.
- [ ] **Stage 3 (`liferaft-api-contract`):** Implement bounded concurrent
      listener, `GET /v1/healthz`, `GET /v1/capabilities`, HTTP `413` body-size
      rejection, typed error codes across all routes, `api/v1/openapi.yaml`,
      JSON Schemas, cross-language fixtures + validation tests, and QEMU E2E
      verification.
- [ ] Update wiki docs (`doc/plans/README.md`, `doc/status.md`, `doc/log.md`,
      `doc/runbooks/usb-bootstrap.md`, `doc/architecture/control-plane.md`),
      close tickets in `bd`, `bd dolt push`, and `git push`.

## Dependencies

- Builds on the completed P1 hardening commits (`4fa06f6..b241d25`): pure-Rust
  GPT + CRC32 parser, passive LVM inspection, ESP raw SHA-256 attestation,
  ownership/protection policy, preview + digest-bound write intent, and `rustls`
  mTLS + `OU` RBAC.
- Uses tools already present in `tools/builder/Dockerfile` (`dosfstools`,
  `gdisk`, `lvm2`, `e2fsprogs`, `xfsprogs`) and crates already in `Cargo.lock`
  (`rustls`/`ring`, `ureq`, `sha2`, `serde`, `serde_json`, `serde_yaml_ng`).

## Success Criteria

- `POST /v1/boot/kexec` rejects malformed/unknown JSON with `400`, tracks
  observed boot state, streams large artifacts without hitting a 60s total
  timeout, and cold-boots a verified local workload when PXE is disabled or
  unreachable without modifying Partition 1 ESP.
- `scripts/build-usb-image.sh` builds a `prod` bare-metal `x86_64` USB image
  with staged `/liferaft/pki/`, `POST /v1/bootstrap/install` initializes an
  internal NVMe Partition 1 ESP, and QEMU OVMF cold-boots `liferaft` from NVMe
  alone after detaching USB with mTLS active and matching ESP raw SHA-256.
- `GET /v1/healthz` and `GET /v1/status` respond non-blockingly during storage
  operations, oversized bodies return HTTP `413`, every error returns a typed
  `code`, and `api/v1/` OpenAPI + JSON Schemas + fixtures pass automated tests.
- `make lint`, `make test-unit`, `shellcheck`, `markdownlint`, and QEMU UEFI E2E
  suites pass with zero regressions.

## Related

- [Control Plane Architecture](../architecture/control-plane.md)
- [USB Bootstrap Runbook](../runbooks/usb-bootstrap.md)
- [P1 Storage Safety & API mTLS Hardening Plan](2026-12-08-p1-storage-and-api-mtls-hardening.md)
- [Plans Index](README.md) · [Status](../status.md) · [Index](../index.md) · [Log](../log.md)
