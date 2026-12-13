# Plan: USB Pre-Flight Network Check, Hardware Self-Check & Non-Destructive Discovery Mode (`liferaft-usb-preflight`)

**Status:** Complete
**Ticket:** `liferaft-usb-preflight` (P2 feature, coordinated with `home-lab-talos-migration-sparks`)
**Related:** [Bare-Metal USB Bootstrap Plan](2026-12-08-bare-metal-usb-bootstrap-image.md) · [USB Auto-Installer & Distinct Consoles Plan](2026-12-09-usb-auto-installer-and-distinct-consoles.md) · [Bare-Metal USB Bootstrap Runbook](../runbooks/usb-bootstrap.md) · [Control Plane Architecture](../architecture/control-plane.md) · [ADR-0003: `arm64` UEFI & DGX Spark Posture](../decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md)

## Objective

Prevent the `liferaft` USB installer from destructively wiping an internal drive before verifying that the host's network and platform are ready, and add a first-class **non-destructive hardware/platform discovery mode** on USB boot:

1. **Establish & verify network connectivity before flashing:** Bring up wired/Wi-Fi networking (DHCP or static IPv4) and optionally probe a configured HTTP(S) endpoint *before* entering the destructive installer. Enforce a **fail-closed gate** by default (`LIFERAFT_USB_PREFLIGHT_NET=1`) with an explicit operator override (`LIFERAFT_USB_PREFLIGHT_NET=0` / `--skip-preflight-net`).
2. **Hardware & platform self-check:** Passively collect structured hardware inventory from `/proc` and `/sys` (CPU, RAM, DMI/SMBIOS, UEFI/efivars/Secure Boot, ACPI vs DeviceTree, `kexec`/`crashkernel` capability, IOMMU groups, PCI devices including unbound NICs & GPUs across multi-domain PCIe topologies, network interfaces, and block storage) and evaluate required + advisory readiness checks before flashing.
3. **Non-destructive discovery/inventory mode (`LIFERAFT_USB_MODE=discover`):** Boot the USB image purely as a read-only hardware & capability discovery OS that prints a rich inventory banner to `tty0`/serial and exposes the structured JSON report over `GET /v1/diagnostics/hardware` (and SSH in `dev`) without ever touching internal storage.

This directly de-risks upcoming bare-metal bring-up on unfamiliar platforms — starting with **NVIDIA DGX Spark GB10** (`aarch64` UEFI+ACPI, Realtek RTL8127 10GbE, dual-domain ConnectX-7 `mlx5_core`, 3.7 TB NVMe, Secure Boot).

## Scope

### In Scope

- Pure-Rust hardware discovery & pre-flight evaluation engine in `crates/liferaft-core/src/preflight.rs` (unit-tested against synthetic sysfs/procfs fixtures).
- USB runtime config & cmdline parsing in `crates/liferaft-core/src/esp.rs` (`LIFERAFT_USB_MODE`, `LIFERAFT_USB_PREFLIGHT_NET`, `LIFERAFT_PREFLIGHT_PROBE_URL`).
- Reordering `crates/liferaft-agent/src/main.rs` so network configuration runs *before* pre-flight & destructive USB installation, supporting `boot_mode = "usb-discovery"` and fail-closed `usb-installer-fallback` when pre-flight blocks flashing.
- Passive `GET /v1/diagnostics/hardware` (`role: readonly`) REST endpoint in `crates/liferaft-agent/src/http/routes.rs`, `auth.rs`, `build_capabilities_response()`, and `api/v1/openapi.yaml` (plus compact optional `preflight` summary on `GET /v1/status`).
- Distinct `LIFERAFT HARDWARE DISCOVERY [NON-DESTRUCTIVE — READ-ONLY]` console screen and pre-flight status block inside `LIFERAFT USB INSTALLER [DESTRUCTIVE]` / `[FAILED / BLOCKED]` screens in `crates/liferaft-agent/src/console.rs` and `installer.rs`.
- Builder flags in `scripts/build-usb.sh` and `scripts/build-usb-image.sh` (`--mode <install|discover>`, `--discover`, `--preflight-net <0|1>`, `--skip-preflight-net`, `--preflight-probe-url <url>`).
- QEMU UEFI E2E verification script `scripts/test-qemu-usb-preflight.sh` + `Makefile` target `test-qemu-usb-preflight` covering:
  1. Fail-closed network gate (`-nic none`): pre-flight blocks flash, internal NVMe `OLD_OS` partition stays bit-for-bit untouched.
  2. Non-destructive discovery mode (`LIFERAFT_USB_MODE=discover`): prints hardware discovery banner, serves `GET /v1/diagnostics/hardware` with complete inventory, internal NVMe `OLD_OS` stays untouched.
  3. Explicit network gate override (`LIFERAFT_USB_PREFLIGHT_NET=0` with `-nic none`): bypasses network gate and completes install.
  4. Existing `scripts/test-qemu-usb-install.sh` continues passing with default `LIFERAFT_USB_PREFLIGHT_NET=1` (proving zero regression).
- Runbook & wiki updates (`doc/runbooks/build-usb-image.md`, `doc/runbooks/usb-bootstrap.md`, `doc/architecture/control-plane.md`, `doc/status.md`, `doc/log.md`).

### Out of Scope (Tracked Separately)

- **DGX Spark GB10 `aarch64` UKI kernel & NIC driver enablement:** Inspection of `liferaft-builder:aarch64` (`6.12.121+deb13-arm64`) shows:
  - `mlx5_core` (ConnectX-7) is already present in Debian 6.12 but not yet listed in `BM_MODS` in `scripts/build-uki.sh`.
  - Realtek RTL8127 10GbE (`10ec:8127`) is **absent** from Debian 6.12's `r8169` (requires Linux 6.16+ `r8169` + `rtl_nic/rtl8127a-1.fw`).
  - `scripts/build-uki.sh` currently prefers `.cache/talos/v1.9.5/vmlinuz-arm64` on generic `aarch64` bare-metal when that cache file exists, bypassing Debian modules.
  - Because `liferaft-usb-preflight` explicitly detects and reports unbound PCI NICs (`10ec:8127`) and refuses to flash without network, Spark-specific kernel/NIC packaging is cleanly decoupled into a dedicated follow-on ticket (`liferaft-spark-arm64-uki`) once discovery runs or if approved separately.

## Architecture & Design

### 1. Configuration Surface (`config.env` + `/proc/cmdline`)

| `config.env` key | Kernel cmdline override | `scripts/build-usb.sh` flag | Default | Behavior |
|---|---|---|---|---|
| `LIFERAFT_USB_MODE` | `liferaft.usb_mode` | `--mode install\|discover` / `--discover` | `install` | `discover` boots non-destructively (`boot_mode="usb-discovery"`), never writes internal disks |
| `LIFERAFT_USB_PREFLIGHT_NET` | `liferaft.usb_preflight_net` | `--preflight-net 1\|0` / `--skip-preflight-net` | `1` | `1` enforces fail-closed network check before destructive flash; `0` skips network gate |
| `LIFERAFT_PREFLIGHT_PROBE_URL` | `liferaft.preflight_probe_url` | `--preflight-probe-url <url>` | unset | Optional HTTP(S) reachability check (any HTTP response passes; DNS/connect/timeout fails) |

Note: `LIFERAFT_USB_MODE`, `LIFERAFT_USB_PREFLIGHT_NET`, and `LIFERAFT_PREFLIGHT_PROBE_URL` are USB-bootstrap-only settings and are **not** copied into the installed internal ESP's runtime `config.env` (matching `LIFERAFT_USB_INSTALL_GUARD`).

### 2. Hardware Inventory & Pre-Flight Engine (`crates/liferaft-core/src/preflight.rs`)

Pure, mockable collector `collect_hardware_inventory_from(sys_root, proc_root, storage_state, boot_media, live_net)` with a thin live wrapper `collect_hardware_inventory(...)`:

- **CPU & Memory:** `/proc/cpuinfo` (model/implementer/logical core count), `/sys/devices/system/cpu/online`, `/proc/meminfo` (`MemTotal`, `MemAvailable`).
- **Firmware & Platform:** `/sys/firmware/efi`, `/sys/firmware/efi/efivars` mount check, `SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c` & `SetupMode-...` parsing, `/sys/firmware/acpi` (`acpiPresent`), `/sys/firmware/devicetree/base` (`devicetreePresent`), `/sys/class/dmi/id/{sys_vendor,product_name,product_version,bios_version}`.
- **`kexec` & `crashkernel`:** `/sys/kernel/kexec_loaded`, `/sys/kernel/kexec_crash_loaded`, `/sys/kernel/kexec_crash_size`, `/proc/cmdline` (`crashkernel=`, `no5lvl`).
- **IOMMU & Multi-Domain PCI:** `/sys/kernel/iommu_groups` count; `/sys/bus/pci/devices/*` parsed with full `DDDD:BB:DD.F` address + numeric PCI domain (`0000`, `0002`, etc.), `vendor`, `device`, `class` (classified into `network`, `storage`, `display`, `usb`, `bridge`, `other`), bound `driver` symlink basename (or `null` when unbound), and `iommu_group` symlink basename.
- **Network Interfaces:** `/sys/class/net/*` (excluding `lo`), classified as `wired` / `wireless` / `virtual`, MAC, bound driver, PCI address (if PCI-backed), `operstate`, `carrier`, `speed` (`speedMbps`), and current IPv4 address.
- **Block Storage:** Derived passively from `StorageState` (`inspect_storage()`), annotating `isBootMedia`, transport, size, model, partition count, and GPT labels.

### 3. Pre-Flight Checks & Fail-Closed Gate (`evaluate_preflight`)

| Check ID | Severity | Pass Condition | Fail / Warn Behavior |
|---|---|---|---|
| `boot_media` | Required | `BootMediaStatus::Proven` with `is_usb_bootstrap == true` | Fail blocks install |
| `target_disk` | Required | `select_install_target_disk` returns one internal disk with `size >= (esp_size_mib + 4) MiB` | Fail blocks install (0 disks, ambiguous multi-disk, or undersized) |
| `uefi_firmware` | Required | `/sys/firmware/efi` present | Fail blocks install |
| `kexec_readiness` | Required | `/sys/kernel/kexec_loaded` present | Fail blocks install |
| `network_link` | Required (when `require_network=true`) | At least one non-loopback interface up / carrier or static/DHCP configured | Fail blocks install; `Skipped` if overridden |
| `network_ipv4` | Required (when `require_network=true`) | Active IPv4 address obtained (DHCP or static) | Fail blocks install; `Skipped` if overridden |
| `network_reachability` | Required (when `probe_url` set & `require_network=true`) | TCP/HTTP(S) request to `probe_url` receives an HTTP response within timeout | Fail blocks install; `Skipped` if unset or overridden |
| `pci_unbound_nics` | Advisory | All PCI network controllers (`0x02xxxx`) have a bound driver | `Warn` naming every unbound PCI NIC (`0000:07:00.0 10ec:8127`) |
| `secure_boot` | Advisory | Secure Boot `disabled` | `Warn` if `enabled` (unsigned `kexec` targets rejected) or `unknown` |
| `crashkernel_capability` | Advisory | `/sys/kernel/kexec_crash_loaded` present | `Warn` if absent |
| `iommu_and_gpu` | Advisory | Informational summary of IOMMU groups and PCI display/GPU driver binding | `Pass` (or `Warn` if GPU bound to `nvidia`/`nouveau`/`amdgpu` despite blacklist) |

### 4. Reordered USB Boot Flow (`crates/liferaft-agent/src/main.rs`)

```text
init_early_linux()
  -> detect_boot_media_status_with_retry()
  -> load_esp_bootstrap_config()
  -> prepare_wifi_config() + configure_network()  [MOVED BEFORE USB INSTALLER]
  -> if ipv4 present: sync_clock_with_background_retry()
  -> collect_hardware_inventory()
  -> if is_usb_bootstrap && !crash_mode:
       evaluate_preflight(config, inventory, storage_state, boot_media, net_status)
       case usb_mode:
         Discover -> boot_mode = "usb-discovery" (NEVER wipe; render discovery banner + API + SSH)
         Install  -> if preflight.passed:
                       run_usb_installer(..., &preflight) -> confirm -> wipe -> verify -> reboot
                     else:
                       log_preflight_blocked(&preflight) -> boot_mode = "usb-installer-fallback"
                       (stay online with API + SSH + background DHCP retry; disk untouched)
```

### 5. REST API (`GET /v1/diagnostics/hardware`)

- Role: `readonly` (`GET /v1/diagnostics/hardware`), strictly passive (never mounts ESP RW, never touches disks).
- Response JSON (`camelCase`):
  ```json
  {
    "bootMode": "usb-discovery",
    "inventory": { "...HardwareInventory..." },
    "preflight": { "...PreflightReport (present on USB bootstrap or evaluated on demand)..." }
  }
  ```
- Also updates `GET /v1/capabilities` (`features.hardwareDiscovery: true`, `features.usbPreflight: true`, endpoint entry) and `api/v1/openapi.yaml`.

## Tasks

- [ ] Add `crates/liferaft-core/src/preflight.rs` with `HardwareInventory`, `PreflightConfig`, `PreflightReport`, sysfs/procfs parsers, HTTP reachability probe helper, `evaluate_preflight()`, and comprehensive unit tests using temp mock sysfs/procfs trees.
- [ ] Extend `EspBootstrapConfig` and `parse_config_env` in `crates/liferaft-core/src/esp.rs` for `LIFERAFT_USB_MODE`, `LIFERAFT_USB_PREFLIGHT_NET`, and `LIFERAFT_PREFLIGHT_PROBE_URL` with unit tests.
- [ ] Reorder `crates/liferaft-agent/src/main.rs` so network initializes before USB pre-flight/installer; wire `usb-discovery` mode and fail-closed pre-flight gate into `installer.rs`, `console.rs`, and `state.rs`.
- [ ] Add `GET /v1/diagnostics/hardware` in `crates/liferaft-agent/src/http/{auth,routes}.rs`, update `build_capabilities_response()`, `api/v1/openapi.yaml`, and agent unit tests.
- [ ] Add `--mode`, `--discover`, `--preflight-net`, `--skip-preflight-net`, and `--preflight-probe-url` flags/env vars to `scripts/build-usb.sh` and `scripts/build-usb-image.sh`, plus `test-qemu-usb-preflight` to `Makefile`.
- [ ] Write and run `scripts/test-qemu-usb-preflight.sh` (fail-closed `-nic none`, non-destructive `discover` mode + API check, and `LIFERAFT_USB_PREFLIGHT_NET=0` override) and re-run `scripts/test-qemu-usb-install.sh` + `make verify INTENT=liferaft-usb-preflight` + `pre-commit run --all-files`.
- [ ] Update runbooks (`doc/runbooks/build-usb-image.md`, `doc/runbooks/usb-bootstrap.md`), `doc/architecture/control-plane.md`, `doc/status.md`, `doc/log.md`, close `liferaft-usb-preflight` in `bd`, commit, push to all remotes, and notify `t14`.

## Milestones

1. **Core pre-flight & discovery engine:** Pure-Rust collector + evaluator passing unit tests (`cargo test --workspace`).
2. **Agent boot-flow, console & REST API integration:** Reordered USB boot path, `usb-discovery` banner, fail-closed installer gate, and `GET /v1/diagnostics/hardware` passing OpenAPI parity & unit tests.
3. **Builder CLI & QEMU UEFI E2E verification:** `scripts/test-qemu-usb-preflight.sh`, `scripts/test-qemu-usb-install.sh`, `make verify`, and `pre-commit run --all-files` all green.
4. **Docs, `bd` closure & `t14` handoff:** Runbooks and wiki updated, pushed to `origin` and `github`, `t14` notified with Spark driver findings.

## Dependencies

- Local Docker builder (`liferaft-builder:x86_64` and `liferaft-builder:aarch64`) and QEMU UEFI (`qemu-system-x86_64` / `qemu-system-aarch64`) for E2E verification.
- No external cluster or physical hardware required for Phase 1–3 verification; physical DGX Spark GB10 testing happens in `home-lab` Phase 7 after this lands.

## Success Criteria

- Booting USB with no network (`-nic none`) and default `LIFERAFT_USB_PREFLIGHT_NET=1` logs `USB_PREFLIGHT_BLOCKED`, leaves internal NVMe partition table intact, and enters diagnostics mode.
- Booting USB with `LIFERAFT_USB_MODE=discover` logs the full hardware & capability summary to `tty0`/serial, serves structured inventory via `GET /v1/diagnostics/hardware`, and leaves internal NVMe untouched.
- Booting USB with `LIFERAFT_USB_PREFLIGHT_NET=0` (override) and `-nic none` bypasses the network gate and completes installation cleanly.
- Existing `scripts/test-qemu-usb-install.sh` passes unchanged with default fail-closed network pre-flight enabled.
- `make verify INTENT=liferaft-usb-preflight` (R1) and `pre-commit run --all-files` pass with zero warnings.
