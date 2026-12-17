# Wiki Log

Append-only chronological record of wiki activity. **Newest entries at the top.**

Each entry starts with a consistent prefix so the log is greppable:

```
## [YYYY-MM-DD] <type> | <title>
```

Types: `ingest`, `decision`, `progress`, `lint`.
Timeline: `grep "^## \[" doc/log.md | head`.

---

## [2026-12-17] progress | Completed `liferaft-net-mac-pin` & `liferaft-boot-artifact-limit` (multi-NIC MAC pinning & runtime `max_artifact_bytes` override)

- Implemented [doc/plans/2026-12-17-net-mac-pin-and-artifact-limit.md](plans/2026-12-17-net-mac-pin-and-artifact-limit.md):
  - **`liferaft-net-mac-pin`:** Added `normalize_mac_address()` and `LIFERAFT_NET_MAC` parsing in `crates/liferaft-core/src/esp.rs`, fail-closed `select_wired_ifaces_for_mac()` in `crates/liferaft-agent/src/network.rs` (gating carrier wait, static IP, DHCP, and background retry to the pinned wired NIC without falling back to unpinned NICs, Wi-Fi, or SLIRP), `liferaft.net_mac=` cmdline fallback and pinned `${mac}` propagation in `crates/liferaft-agent/src/main.rs`, `--net-mac` / `LIFERAFT_NET_MAC` build-time validation in `scripts/build-usb.sh` and `scripts/build-usb-image.sh`, and runbook updates in [doc/runbooks/build-usb-image.md](runbooks/build-usb-image.md) and [doc/runbooks/usb-bootstrap.md](runbooks/usb-bootstrap.md).
  - **`liferaft-boot-artifact-limit`:** Preserved `DEFAULT_MAX_BOOT_ARTIFACT_BYTES = 512 MiB` globally while adding bounded (`16 MiB`..=`2 GiB`) `validate_max_boot_artifact_bytes()`, `parse_max_boot_artifact_bytes()`, and `write_staged_local_boot_to_dir_with_limit()` in `crates/liferaft-core/src/boot_target.rs`, optional `BootConfig.maxArtifactBytes` in `crates/liferaft-core/src/boot_config.rs` + `api/v1/openapi.yaml`, `LIFERAFT_MAX_BOOT_ARTIFACT_BYTES` in `crates/liferaft-core/src/esp.rs`, startup precedence (`boot-config.json` > `config.env` > cmdline > `512 MiB`) in `crates/liferaft-agent/src/boot.rs`, and live `AgentContext::effective_boot_cfg()` resolution across `routes.rs` and `orchestrator.rs`.
  - Verified with `cargo test --workspace --locked`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `make verify INTENT=liferaft-net-mac-pin` (R1 PASS), `shellcheck`, and `pre-commit run --all-files`.

## [2026-12-17] progress | Fixed `liferaft-makedumpfile-180` (`makedumpfile 1.8.0` for Linux 6.12–6.18, Tier 2 retry dedup & lightweight `/v1/status`)

- Live bare-metal ThinkPad T490s (`192.168.10.28`, `6.18.65-talos`, 16 GiB RAM) `sysrq c` drill (`home-lab` `t14`) passed zero-wipe `liferaft-uki-upgrade`, 12 s crash-mode recovery, `vmcore_dmesg`/`vmcoreinfo` capture, Let's Encrypt HTTPS Tier 1 upload (`victorialogsShipped=true`), and bounded `max_hold_secs` auto-reboot back to `Ready`, while exposing that Debian Trixie's `makedumpfile 1.7.6` does not support Linux 6.12–6.18 `page_type` filtering (`PAGE_BUDDY_MAPCOUNT_VALUE=-268435456`), streaming 2.05 GiB at 17.9% into the 2 GiB ingress limit.
- Built upstream `makedumpfile 1.8.0` (`LINKTYPE=dynamic USEZSTD=on USELZO=on`) from source in `tools/builder/Dockerfile` for both `x86_64` and `aarch64` (verified `makedumpfile -v` `1.8.0`, `zstd enabled`, `lzo enabled`).
- Added `cached_tier1` on `CrashUploadController` and `UploadError` permanent HTTP status classification (`400`/`401`/`403`/`404`/`413`/`415`/`422`) in `crates/liferaft-agent/src/crash.rs` so Tier 2 retries reuse the existing `crash_id` without re-posting `/v1/crashes` and halt immediately on permanent rejections (plus unit tests).
- Added `CrashReport::without_large_payloads()` in `crates/liferaft-agent/src/state.rs` so `GET /v1/status` omits `vmcore_dmesg` and `vmcoreinfo` while `GET /v1/diagnostics/crash` and `GET /v1/crash` retain them in full.
- Verified with `make test-qemu-crash-generic ARCH=aarch64 CRASHKERNEL=256M` (PASS; Tier 2 stream on `6.12.18-talos` dropped 2.7x from `294,536,841` B to `108,791,961` B), `make verify INTENT=liferaft-makedumpfile-180` (R1 PASS), `pre-commit run --all-files`, and rebuilt `build/x86_64/liferaft-baremetal-prod.efi` (`39,479,296` B, `sha256: 67d6a64bc2cc4cba54b6551a529bad420898eb969d7019f0b6d59bbe393715ac`) and `build/x86_64/liferaft-baremetal-dev.efi` (`40,299,008` B, `sha256: 718f4d1b49845c9185301ca0c788cbe55088e9943d99eed732b78ba925f5bdce`).

## [2026-12-17] progress | Completed `liferaft-crash-upload` (two-tier crash uploader, `makedumpfile` in UKI, `vmcore-dmesg` API & bounded auto-reboot)

- Implemented [doc/plans/2026-12-17-crash-upload-and-autonotify.md](plans/2026-12-17-crash-upload-and-autonotify.md) (`liferaft-crash-upload` + all 4 children `-context`, `-uki`, `-agent`, `-qemu-test`):
  - Enriched `crates/liferaft-crashloader/src/main.rs` `DefaultCrashContext` (`kernel_release`, `kernel_version`, `/liferaft-boot-meta.json` `host`/`target`/`mac`) and added crash-collector ESP config + `/liferaft/crash-collector.token` + `/liferaft/crash-collector-ca.crt` parsing in `crates/liferaft-core/src/esp.rs`.
  - Bundled `makedumpfile` in `tools/builder/Dockerfile` (`liferaft-builder:{x86_64,aarch64}`) and `scripts/build-uki.sh` with unpacked-initramfs size budget enforcement (`<= 160 MiB` bare-metal / `<= 128 MiB` QEMU for `crashkernel=512M`).
  - Added `crates/liferaft-core/src/crash.rs` (ELF64 `PT_NOTE` `VMCOREINFO` parser, bounded `pstore` read/drain, Tier 1/2 wire types) and `crates/liferaft-agent/src/crash.rs` (`webpki-roots` + custom CA TLS client, `makedumpfile --dump-dmesg`, background Tier 1 + zero-disk streaming `makedumpfile -d 31 -z -F` SHA-256 Tier 2 uploader, `mode=normal` pstore harvest, bounded auto-reboot respecting `recommendedAction: "hold"` and `POST /v1/boot/hold`), plus `GET /v1/crash`, `POST /v1/crash/upload`, and updated `GET /v1/diagnostics/crash`, `GET /v1/status`, `/v1/capabilities`, and `api/v1/openapi.yaml`.
  - Added `tools/qemu/mock-crash-collector.py` and extended `scripts/test-qemu-crashkernel.sh`; verified `make test-qemu-crash-generic ARCH=aarch64 CRASHKERNEL=256M` PASS (1.95 GiB `/proc/vmcore` -> `294,536,841` B flattened stream in 3 s with matching SHA-256 commit and zero token leakage).
  - Fixed `scripts/coverage.sh` to prefer `llvm@<major>` matching `rustc -vV`'s LLVM version (resolving Homebrew LLVM 23 vs `rustc` LLVM 22 raw profile version mismatch); `make verify INTENT=liferaft-crash-upload` passed R1 (`65.45%` workspace coverage) and `pre-commit run --all-files` passed.
  - Built `build/x86_64/liferaft-baremetal-prod.efi` (`39,476,224` B, `sha256: 3aa652fc4ec89b91a158e37c8c5204c1c1a233b2b323e4f0f80dd826eda16f63`) and `build/x86_64/liferaft-baremetal-dev.efi` (`40,296,960` B, `sha256: ad3e44100f92d07c29333c50a70e08e884965b4a98085700be98d4e155c3ab0f`) for handoff to `home-lab` (`t14`).

## [2026-12-15] progress | Fixed `liferaft-arm64-kexec-screen-info` (preserve EFI `screen_info` across `arm64` `kexec_file_load`)

- Diagnosed why HDMI froze across `arm64` `SYS_kexec_file_load` on DGX Spark GB10 (`spark-f65e`): upstream `drivers/firmware/efi/efi-init.c:79` executes `memset(si, 0, sizeof(*si));` during cold boot, zeroing `LINUX_EFI_SCREEN_INFO_TABLE_GUID` (`EFI_ACPI_RECLAIM_MEMORY`) so kexec'd `arm64` kernels read `orig_video_isVGA == 0` and reject both `earlycon=efifb` and `simpledrm`.
- Added an idempotent patch step to `scripts/build-arm64-kernel.sh` removing `memset(si, 0, sizeof(*si));` (safe because `liferaft` never changes UEFI GOP display modes and disables `DRM_NOUVEAU`/`DRM_AMDGPU`/`DRM_TEGRA`) and passed `LOCALVERSION=""` / disabled `CONFIG_LOCALVERSION_AUTO` to preserve clean `kver=6.18.68-liferaft-arm64`.
- Rebuilt `build/aarch64/liferaft-baremetal-dev.efi` (`37,378,560` B, `sha256: fdfd2649abac1fbc9133cfc713c226fe28e0acb33b9cda25328a828cbddc914c`) and `build/aarch64/liferaft-baremetal-prod.efi` (`36,525,056` B, `sha256: f34da6a6008d0ee0d9415eb401decd38e5129199716b05708b2f4df5a98d4f6f`).
- Verified in QEMU `aarch64` `-device ramfb` -> `kexec_file_load` -> `6.18.65-talos` (`earlycon=efifb keep_bootcon ignore_loglevel console=tty0` initialized `simpledrm` `fb0: simpledrmdrmfb` `100x37` and reached `entering maintenance service`), `make verify INTENT=liferaft-arm64-kexec-screen-info` (R1 PASS), and `pre-commit run --all-files`.
- **Live physical DGX Spark GB10 (`spark-f65e`) verification PASS (`home-lab` `t14`):** `liferaft-baremetal-prod.efi` (`f34da6a6...`) rendered live HDMI `earlycon=efifb` + `simpledrm` immediately after `kexec_file_load` into `6.18.65-talos` on first boot, revealing that `ip=::::spark-f65e::dhcp` caused Linux in-kernel `IP-Config` to retry DHCP on `bond0` for ~6.5 min while `r8169` is `=m`. `spark-f65e` successfully joined `homelab` as Talos `v1.14.7` (`6.18.65-talos arm64`, 20 CPUs, 128 GiB RAM, `nvidia.com/gpu: 1`, `nonfree-kmod-nvidia-lts=580.196.07`, Cilium up).

## [2026-12-15] progress | Fixed `liferaft-xhci-plat-hcd` (bundle & load `xhci_plat_hcd` for DGX Spark GB10 ACPI `PNP0D15` USB root hubs)

- Live Phase 7 boot on physical NVIDIA DGX Spark GB10 (`spark-f65e`, `home-lab` `t14`) verified `6.18.68-liferaft-arm64` brought up `r8169` RTL8127A, dual `mlx5_core` CX-7 200GbE, `/dev/nvme0n1` (3.7 TiB), 20 CPUs, 132.3 GB RAM, ACPI/UEFI, and `kexecSupported=true` on the first try, and uncovered that all 12 GB10 USB root hubs are ACPI platform devices (`PNP0D15`) bound by `xhci_plat_hcd` rather than `xhci_pci`.
- Pinned `CONFIG_USB_XHCI_PLATFORM=m` + `PNP0D15` `modinfo` check in `scripts/build-arm64-kernel.sh` and added `xhci_plat_hcd` to `BM_MODS` and `/sbin/init-modules.sh` in `scripts/build-uki.sh`.
- Rebuilt `build/aarch64/liferaft-baremetal-dev.efi` (`37,378,048` B, `sha256: 001dc4a6...`) and `build/aarch64/liferaft-baremetal-prod.efi` (`36,525,056` B, `sha256: 51a9bba5...`); verified embedded `xhci-plat-hcd.ko` + `sbin/init-modules.sh`, `scripts/test-qemu-usb-preflight.sh aarch64` (PASS), `make verify INTENT=liferaft-xhci-plat-hcd` (R1 PASS), and `pre-commit run --all-files`.

## [2026-12-14] progress | Completed `liferaft-spark-arm64-uki` (DGX Spark GB10 generic `aarch64` `v6.18.68` LTS kernel, `r8169` RTL8127 + `rtl8127a-1.fw` & `mlx5_core`)

- Implemented [doc/plans/2026-12-14-spark-arm64-uki.md](plans/2026-12-14-spark-arm64-uki.md) (`liferaft-spark-arm64-uki`):
  - Confirmed Debian Trixie (`6.12.121`) and `trixie-backports` (`7.3.4`) stock `arm64` kernels disable `CONFIG_KEXEC_FILE` and enable `VA_BITS=52`/`LPA2` (incompatible with [ADR-0003](decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md)).
  - Added `scripts/build-arm64-kernel.sh` and `make build-arm64-kernel` compiling upstream Linux `v6.18.68` LTS (`6.18.68-liferaft-arm64`, 4K pages, `VA_BITS=48`, `KEXEC_FILE=y`, `CRASH_DUMP=y`, `ACPI=y`, `ARM_SMMU_V3=y`, `REALTEK_PHY=m`, `R8169=m` with PCI `10ec:8127` + `rtl8127a-1.fw`, `MLX5_CORE=m`/`MLX5_CORE_EN=y`, `DRM_SIMPLEDRM=y`) into `.cache/arm64-generic/`.
  - Updated `tools/builder/Dockerfile` to install `firmware-realtek` (`20260916-1~bpo13+1`) from `trixie-backports` (verified on both `aarch64` and `x86_64`) and fixed `scripts/build-uki.sh` to use `.cache/arm64-generic/` for `ARCH=aarch64 BOARD=generic TARGET=baremetal` with `mlx5_core` + `mt7925e` in `BM_MODS` and `init-modules.sh`.
  - Built `build/aarch64/liferaft-baremetal-dev.efi` (`sha256: 6b244536...`), `build/aarch64/liferaft-baremetal-prod.efi` (`sha256: 9516eeb3...`), and `--arch aarch64 --discover` USB image (`sha256: d50e4010...`), and verified with `scripts/test-qemu-usb-preflight.sh aarch64`, `scripts/test-qemu-usb-install.sh aarch64`, live ACPI `SYS_kexec_file_load` (`QEMU_ACCEL=tcg ./scripts/test-qemu-kexec.sh generic aarch64`), `make verify INTENT=liferaft-spark-arm64-uki`, and `pre-commit run --all-files`.

## [2026-12-13] progress | Completed `liferaft-usb-preflight` (network-first pre-flight gate, hardware discovery mode & `GET /v1/diagnostics/hardware`)

- Implemented [doc/plans/2026-12-13-usb-preflight-and-discovery.md](plans/2026-12-13-usb-preflight-and-discovery.md) (`liferaft-usb-preflight`):
  - Added pure-Rust hardware/platform inventory collector, HTTP(S) reachability probe, and required/advisory pre-flight evaluator in `crates/liferaft-core/src/preflight.rs` (CPU, RAM, DMI/SMBIOS, UEFI/efivars/Secure Boot, ACPI/DT, `kexec`/`crashkernel`, IOMMU groups, multi-domain PCI devices including unbound NICs & GPUs, network interfaces, and block storage).
  - Reordered `crates/liferaft-agent/src/main.rs` so wired/Wi-Fi networking and SNTP run *before* USB pre-flight and destructive flashing; added fail-closed `USB_PREFLIGHT_BLOCKED` fallback (`LIFERAFT_USB_PREFLIGHT_NET=1` default, `--skip-preflight-net` override), non-destructive `usb-discovery` mode (`--discover` / `LIFERAFT_USB_MODE=discover`), `GET /v1/diagnostics/hardware` (`readonly`), and updated `api/v1/openapi.yaml`, `scripts/build-usb.sh`, `scripts/build-usb-image.sh`, `Makefile`, and [doc/runbooks/build-usb-image.md](runbooks/build-usb-image.md), [doc/runbooks/usb-bootstrap.md](runbooks/usb-bootstrap.md), and [doc/architecture/control-plane.md](architecture/control-plane.md).
  - Verified with `scripts/test-qemu-usb-preflight.sh x86_64` (Case A fail-closed `-nic none` preserves `OLD_OS`, Case B `usb-discovery` serves `/v1/diagnostics/hardware` and preserves `OLD_OS`, Case C `LIFERAFT_USB_PREFLIGHT_NET=0` flashes NVMe), `scripts/test-qemu-usb-install.sh x86_64` (prod mTLS Phase 1+2 regression PASS), `make verify INTENT=liferaft-usb-preflight` (R1 accepted), and `pre-commit run --all-files`.
  - Filed follow-on `liferaft-spark-arm64-uki` (`discovered-from:liferaft-usb-preflight`) for DGX Spark GB10 `aarch64` bare-metal UKI kernel (`>= 6.16/6.18` `r8169` RTL8127 `10ec:8127`) and `mlx5_core` ConnectX-7 bundling.

## [2026-12-13] lint | Wiki, README & `bd` sync pass (0 orphans, 0 broken links across 56 docs)

- Audited all 56 markdown pages under `doc/`, root [README.md](../README.md), every subdirectory `README.md`, and live `bd status` (`61` total, `13` open, `0` in progress, `4` blocked, `48` closed, `9` ready): 0 orphans, 0 unindexed pages, 0 broken relative links.
- Synced [README.md](../README.md), [doc/overview.md](overview.md), [doc/index.md](index.md), [doc/goals.md](goals.md), and [doc/considerations/boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md) to reflect verified live production mTLS bare-metal coverage across three hardware platforms (Raspberry Pi 5 `arm64`, ThinkPad T490s `x86_64`, and Minisforum MS-A2 `ms-a2-02` `x86_64`), completed `liferaft-uki-upgrade`, PID 1 `EIO`/`EPIPE` stdio immunity, and 2.5GbE `realtek`/`r8169` + `i40e` + 6.0 s carrier wait.
- Fixed stale contradiction in [doc/architecture/control-plane.md](architecture/control-plane.md) (documented actual fail-closed `prod` PKI behavior instead of ephemeral self-signed fallback, added implemented `liferaft-uki-upgrade` crate, and marked `liferaft-proto`/`liferaft-ctl` as planned).
- Fixed stale installer banner (`LIFERAFT BOOTSTRAP INSTALL COMPLETE [VERIFIED]`), updated `No physical serial port` gotcha for `console=ttyS0,115200 console=tty0` + PID 1 `EIO` hardening, and cross-linked [doc/runbooks/uki-upgrade.md](runbooks/uki-upgrade.md) from [doc/runbooks/usb-bootstrap.md](runbooks/usb-bootstrap.md) and [doc/runbooks/build-usb-image.md](runbooks/build-usb-image.md).

## [2026-12-13] progress | Fixed `liferaft-r8169-realtek-phy` (explicit `realtek` PHY before `r8169` + 6.0 s wired carrier wait for 2.5GbE MS-A2)

- After `a15b32ac` booted cleanly with zero panic on physical `ms-a2-02`, `home-lab` (`t14`) observed `liferaft-agent` picking unplugged `eth0` (`igc`) over plugged-in 2.5GbE RTL8125 (`r8169`).
- Explicitly added `realtek` (`drivers/net/phy/realtek/realtek.ko.xz`) to `BM_MODS` and `/sbin/init-modules.sh` immediately before `r8169` in `scripts/build-uki.sh`.
- Extracted `wired_carrier_wait_steps()` in `crates/liferaft-agent/src/network.rs`, raising normal wired and USB `carrier_steps` to `24` (6.0 s, early-exiting as soon as any NIC asserts carrier) to accommodate 3.5-4.5 s 2.5GbE RTL8125 auto-negotiation on multi-NIC hosts, with unit test `unit_wired_carrier_wait_steps_accommodates_2500m_autoneg`.
- Rebuilt `build/x86_64/liferaft-baremetal-prod.efi` (`37,293,568` B, `sha256: ab233634642b6ac5dce095cf1b02352cf01cd9e859a8a557e8533079d57415df`), verified via `make verify INTENT=liferaft-r8169-realtek-phy` (R1 accepted) and `pre-commit run --all-files`, delivered artifact to `t14`, and closed `liferaft-r8169-realtek-phy` in `bd` (`bd status`: 61 total, 13 open, 0 in progress, 4 blocked, 48 closed, 9 ready).
- Confirmed PASS on live bare-metal `ms-a2-02` (AMD Ryzen 9 9955HX): `ab233634...` booted cleanly with zero panic, selected `eth3` (Realtek RTL8125 2.5GbE, `mac=38:05:25:3a:54:13`, `ip=192.168.10.150`), passed full prod mTLS + port 22 refused + 3-tier OU RBAC + storage inspect, and probed mgmt Smee (`.244:7080 -> HTTP 403`).

## [2026-12-13] progress | Fixed `liferaft-pid1-stdio-eio` (PID 1 EIO/EPIPE immunity, `x86_64` console order, MS-A2 `i40e` + `rtl_nic` firmware)

- Fixed fatal PID 1 panic (`Attempted to kill init! exitcode=0x00006500`) reported by `home-lab` (`t14`) when booting `liferaft-baremetal-prod.efi` on AMD Ryzen 9 9955HX Minisforum MS-A2 (`ms-a2-02`, `uart:unknown` on `0x03F8`):
  - Added `liferaft_core::sys::{ensure_safe_pid1_stdio, write_lossy, writeln_lossy, parse_primary_active_console, probe_writable_serial_console}` to probe fd 1/2 right after `devtmpfs` mount, rebind unwritable stdio via `dup2` to `/dev/tty0` -> `/dev/kmsg` -> `/dev/null`, and make PID 1 writes immune to `EIO`/`EPIPE`.
  - Replaced panicking `println!`/`eprintln!` macros across `liferaft-agent` and `liferaft-crashloader` with non-panicking lossy wrappers plus probed healthy-serial mirroring (`console::init_console_mirror()`, and serial reader support in guarded USB installer Enter prompts).
  - Swapped `x86_64` bare-metal cmdline in `scripts/build-uki.sh` to `console=ttyS0,115200 console=tty0`, added `i40e` to `BM_MODS` and `/sbin/init-modules.sh`, added `firmware-realtek` to `tools/builder/Dockerfile`, and bundled `/lib/firmware/rtl_nic/*.fw*` (including `rtl8125*`) into bare-metal initramfs.
  - Updated stale `LIFERAFT BOOTSTRAP INSTALL COMPLETE [VERIFIED]` assertion in `scripts/test-qemu-usb-install.sh`.
- Rebuilt `build/x86_64/liferaft-baremetal-prod.efi` (`37,293,568` B, `sha256: a15b32ac6c5f39980f1eaaddfa4e6f25d56181861b44863eb0f2b02b9627b620`, 0 SSH binaries, 0 embedded PKI) and verified with `make verify INTENT=liferaft-pid1-stdio-eio` (R1 accepted), `LIFERAFT_REBUILD_UKI=0 ./scripts/test-qemu-usb-install.sh x86_64` (Phase 1 USB auto-flash + Phase 2 NVMe cold boot to `https-mtls`), and `pre-commit run --all-files`. Closed `liferaft-pid1-stdio-eio` in `bd` (`bd status`: 60 total, 13 open, 0 in progress, 4 blocked, 47 closed, 9 ready) and delivered the artifact to `t14`.

## [2026-12-11] lint | Wiki, README & `bd` sync pass + `v0.1.0` milestone tag (0 orphans, 0 broken links across 56 docs)

- Audited all 56 markdown pages under `doc/` against [doc/index.md](index.md), every subdirectory `README.md`, and live `bd status` (`59` total, `13` open, `0` in progress, `4` blocked, `46` closed, `9` ready): 0 orphans, 0 unindexed pages, 0 broken relative links.
- Refreshed root [README.md](../README.md) (`What works today`, `Quick Start`, `Repository layout` adding `crates/liferaft-uki-upgrade`, `tools/upgrader/`, and `ci/`, plus `Documentation` links), [doc/overview.md](overview.md), and resolved hardware/UEFI-SMBIOS status notes in [doc/considerations/boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md).
- Tagged `liferaft` `v0.1.0` (paired with `tinkerbell-liferaft-action` `v0.4.0` at `247a4b8` and `home-lab` `liferaft-v0.1.0` at `f4ab9d6`) marking the live bare-metal production mTLS milestone across `rpi5-cp-01` (`arm64`) and `thinkpad-t490s` (`x86_64`).

## [2026-12-11] progress | Completed `liferaft-uki-upgrade` (verified UKI upgrade CLI + mTLS API + live RPi 5 & T490s fleet cutover)

- Implemented PE machine-arch & cmdline profile validation (`crates/liferaft-core/src/uki.rs`), shared Ed25519/SHA-256-verified Partition 1 ESP upgrade, inspection, and rollback engine (`crates/liferaft-core/src/uki_upgrade.rs`), static musl CLI (`crates/liferaft-uki-upgrade`, `inspect`/`apply`/`rollback`/`sign`), `tools/upgrader/Containerfile` (`FROM scratch`), and `scripts/build-upgrader.sh`.
- Added `OU=admin` mTLS endpoints `POST /v1/uki/upgrade` and `POST /v1/uki/rollback` (`crates/liferaft-agent/src/{uki_upgrade.rs,http/auth.rs,http/routes.rs}`), `api/v1/schemas/uki-release.v1alpha1.schema.json`, OpenAPI 3.1.0 entries, contract fixtures, and `scripts/test-qemu-uki-upgrade.sh` (`make test-qemu-uki-upgrade`).
- Verified with `make verify INTENT=liferaft-uki-upgrade` (`factory-gate` R1 accepted, `64.25%` workspace coverage), `pre-commit run --all-files`, `make test-qemu-uki-upgrade ARCH=aarch64`, and live physical fleet validation across both `talos-lab` nodes with `home-lab` (`t14`, `f4ab9d6`):
  - `rpi5-cp-01` (`192.168.10.127`, `arm64`): zero-downtime privileged Talos Job (`git.gocy.org/internal/liferaft-uki-upgrade:0.1.0-20261211`) passed `inspect` -> `--dry-run` -> `apply --require-backup` -> idempotent `already-current` in 21.7 s (`trustMode=ed25519`, all 3 ESP paths upgraded to `24,143,872` B / `sha256: 6f530e88...`), followed by hands-free cold reboot into `6.18.65-talos` (`kexec_crash_loaded=1`, `512M`).
  - `thinkpad-t490s` (`192.168.10.28`, `amd64`): zero-wipe cutover from legacy `soft-bmc@3de7cd5` to `liferaft-baremetal-prod.efi` (`36,964,864` B / `sha256: b8b38f71...`, `systemd-boot` preserved, `loader/loader.conf` updated, `soft-bmc-baremetal-dev.efi` backed up & removed, `LIFERAFT-BOOT` + `cert-manager` PKI staged, live `:8443` mTLS OU RBAC + `OU=admin` `POST /v1/uki/upgrade` `200 already-current` verified, hands-free reboot back to `talos-lab` `Ready`).
- Published [doc/runbooks/uki-upgrade.md](runbooks/uki-upgrade.md), updated [doc/architecture/control-plane.md](architecture/control-plane.md), marked [doc/plans/2026-12-11-uki-upgrade.md](plans/2026-12-11-uki-upgrade.md) `Complete`, updated [doc/index.md](index.md), [doc/status.md](status.md), [doc/goals.md](goals.md), and [README.md](../README.md), and closed `liferaft-uki-upgrade` in `bd` (`bd status`: 59 total, 13 open, 0 in progress, 4 blocked, 46 closed, 9 ready).

## [2026-12-11] lint | Wiki & `bd` sync audit (0 orphans across 54 docs; refreshed `index.md`, `goals.md`, `README.md`)

- Verified zero orphan markdown files across all 54 pages under `doc/` against [doc/index.md](index.md) and cross-checked every open/closed ticket against `bd status` (`59` total, `14` open, `0` in progress, `4` blocked, `45` closed, `10` ready).
- Cleared stale open references to closed 2026-12-11 milestones (`liferaft-rpi5-talos-crash-drill`, `liferaft-arm64-kexec-uefi-smbios`, `liferaft-arm64-fdt-kaslr-seed`, `liferaft-rpi5-prod-uki`) in [doc/index.md](index.md), [doc/goals.md](goals.md), and [README.md](../README.md).

## [2026-12-11] progress | Completed `liferaft-rpi5-prod-uki` (RPi 5 production mTLS UKI, RTC-less SNTP/floor hardening & live cutover)

- Implemented two-layer RTC-less clock hardening to prevent 1970-clock mTLS lockouts on Raspberry Pi 5 cold boots and crashkernel boots:
  - `crates/liferaft-core/src/sys.rs` (`set_realtime_clock()`), `crates/liferaft-core/src/esp.rs` (`LIFERAFT_NTP_SERVERS`), and `crates/liferaft-agent/src/time.rs` (zero-dep pure-Rust RFC 4330 SNTPv4 UDP `:123` client + `/proc/net/route` default-gateway discovery + background retry), wired in `crates/liferaft-agent/src/main.rs`.
  - `crates/liferaft-agent/src/tls.rs`: X.509 `validity.notBefore` parser (`UTCTime`/`GeneralizedTime`) + `MonotonicFloorTimeProvider` wired into `ServerConfig::builder_with_details` (`floor = notBefore + 3600s` when wall clock lags behind `floor`, real `SystemTime::now()` otherwise), verified by live in-memory TLS 1.3 mTLS handshake unit tests under a simulated 1970 clock.
- Verified with `make verify` (`factory-gate` R1), `make test-qemu-prod-mtls ARCH=aarch64`, and `make test-qemu-bootloader ARCH=aarch64`.
- Built generic `build/aarch64/liferaft-rpi5-prod.efi` (`24,104,448` B, `sha256: 3664c14d7dcf6f26d30fc72783a331fae3be0c5efb732f15eceeba7bb1cf17b6`, `6.18.67-v8-4k+`, zero `dropbear`/SSH binaries, zero embedded PKI, `liferaft.profile=prod liferaft.wait=0`) and completed live Option A cutover on physical `rpi5-cp-01` (`192.168.10.127`) with `home-lab` (`t14`) GitOps `cert-manager` PKI (`728f4ac`):
  - Verified TCP `:22` closed/refused, plaintext HTTP `:8443` rejected, unauthenticated HTTPS rejected, HTTPS+mTLS OU RBAC (`readonly`: `200`/`403`; `bmc-automation`: `200`/`403`; `admin`: full R/W), and live SNTPv4 sync (`162.159.200.1:123` -> `1796991932` from `1970-01-01T01:23:57Z`).
  - Verified hands-free `OU=bmc-automation` mTLS `POST /v1/power/reset` -> Smee `403` -> `LIFERAFT-BOOT` -> `6.18.65-talos` (`EFI v2.11`, `SMBIOS 3.7.0`, `KASLR enabled`, `kexec_crash_loaded=1` armed with `liferaft-rpi5-prod.efi`, `Cluster/talos-lab` `AVAILABLE=True`, both nodes `Ready`, `9/9` `kube-system` pods Running, all 12 Talos services OK, `etcd` `0` errors).
- Documented `PEFILE: Unsigned PE binary` (`CONFIG_KEXEC_SIG=y`, `# CONFIG_KEXEC_SIG_FORCE is not set`, `LOCKDOWN_KEXEC`) in [doc/architecture/arm64-kexec-and-fdt.md](architecture/arm64-kexec-and-fdt.md), marked [doc/plans/2026-12-11-rpi5-prod-uki.md](plans/2026-12-11-rpi5-prod-uki.md) `Complete`, updated [doc/plans/README.md](plans/README.md) and [doc/status.md](status.md), and closed `liferaft-rpi5-prod-uki` in `bd` (`bd status`: 59 total, 14 open, 0 in progress, 4 blocked, 45 closed, 10 ready).

## [2026-12-11] progress | Completed `liferaft-arm64-kexec-uefi-smbios` & `liferaft-arm64-fdt-kaslr-seed` (UEFI/SMBIOS + KASLR verified on physical RPi 5)

- Implemented validated all-or-nothing `/chosen/linux,uefi-*` + `smbios3-entrypoint` preservation in `crates/liferaft-core/src/fdt.rs` (`merge_live_board_fdt()` and `patch_chosen_for_kexec()`) and page-aligned physical range exclusion (`extract_uefi_reserved_ranges()` + `subtract_reserved_ranges()` in `crates/liferaft-core/src/kexec.rs`) before `plan_arm64_kexec_layout()`.
- Injected fresh non-zero 8-byte BE `/chosen/kaslr-seed`, 128-byte `/chosen/rng-seed` (sourced from `/dev/urandom`), and empty `/chosen/linux,booted-from-kexec` in `patch_chosen_for_kexec()`, matching Linux `drivers/of/kexec.c`.
- Verified with `make verify` (`factory-gate` R1), `make test-qemu-bootloader ARCH=aarch64`, and live physical RPi 5 (`rpi5-cp-01`, `6.18.65-talos`, UKI `a036ce54...`) with `home-lab` (`t14`): `efi: EFI v2.11 by Das U-Boot`, `SMBIOS 3.7.0 present.`, `/sys/firmware/dmi/tables` populated (`DMI` `301B` + `smbios_entry_point` `24B`), `talosctl get systeminformations` populated (`manufacturer: raspberrypi`, `productName: Raspberry Pi 5 Model B Rev 1.1`, `serialnumber: 5001999971e91046`), `KASLR enabled`, `random: crng init done`, zero `hardware.SystemInfoController` `/dev/mem` errors, full 16 GiB RAM, `kexec_crash_loaded=1` (`512M`), and `talos-lab` healthy (`Cluster/talos-lab` `AVAILABLE=True`, both nodes `Ready`, `9/9` `kube-system` pods Running).
- Updated [doc/architecture/arm64-kexec-and-fdt.md](architecture/arm64-kexec-and-fdt.md), [doc/plans/2026-12-11-arm64-kexec-uefi-smbios-and-kaslr.md](plans/2026-12-11-arm64-kexec-uefi-smbios-and-kaslr.md) (`Complete`), [doc/plans/README.md](plans/README.md), [doc/index.md](index.md), and [doc/status.md](status.md); closed both tickets in `bd` (`bd status`: 59 total, 15 open, 0 in progress, 4 blocked, 44 closed, 11 ready).

## [2026-12-11] progress | Completed `liferaft-rpi5-talos-crash-drill` (`rpi-6.18.y` dual-RP1 crash kernel verified on physical RPi 5)

- Ran live physical RPi 5 (`rpi5-cp-01`, `192.168.10.127`) `sysrq c` panic drill on running Talos v1.14.7 (`6.18.65-talos`) in coordination with `home-lab` (`t14`).
- Drill #1 uncovered a real hardware bug: Talos only enables `CONFIG_KEXEC_FILE=y`, so `KEXEC_FILE_ON_CRASH` passes Talos's upstream `6.18` `rp1_nexus` DTB into the crash kernel, causing `rpi-6.12.y` `drivers/mfd/rp1.c` to dereference `NULL` (`of_find_device_by_node(rp1_nexus)`) before `ttyAMA0` or `eth0` probes; `liferaft-crashloader` also omitted `clk_ignore_unused` for `arm,sbsa-uart`.
- Upgraded `scripts/build-rpi5-artifacts.sh` to `rpi-6.18.y` (`6.18.67-v8-4k+`, enforcing `CONFIG_MFD_RP1=y` + `CONFIG_MISC_RP1=y` while preserving all CaptainOS containerd built-ins), patched `tools/builder/patch-kernel-rpi5.py` for runtime `rp1_nexus` handoff + kdump NULL `pcie_irqd` guards across both drivers, and updated `crates/liferaft-crashloader/src/main.rs` to apply `adjust_cmdline_for_dtb()` against `/sys/firmware/fdt`.
- Drill #2 passed end-to-end on physical RPi 5: `6.18.65-talos` panic -> `6.18.67-v8-4k+` crash-mode `liferaft` in 13.5 s (`rp1_pci`, `ttyAMA0` `SBSA`, `eth0` `1Gbps/Full`, `16,713,920,512`-byte valid ELF64 `/proc/vmcore`, `:8443/v1/status`, `:8443/v1/diagnostics/crash`, SSH `:22`, `343 MiB` free inside `crashkernel=512M`, zero ESP writes) -> hands-free `POST :8443/v1/power/reset` recovery back to healthy `talos-lab`. Published [doc/development/2026-12-11-rpi5-talos-crash-drill.md](development/2026-12-11-rpi5-talos-crash-drill.md) and marked [doc/plans/2026-12-11-rpi5-crashkernel-rp1-nexus.md](plans/2026-12-11-rpi5-crashkernel-rp1-nexus.md) `Complete`.

## [2026-12-11] progress | Completed `liferaft-eng-baseline` & `liferaft-refine` (factory-gate R2, module decomposition, PID 1 safety & coverage baseline)

- Completed **Epic 1 (`liferaft-eng-baseline`, `961195b`)**: integrated `factory-gate` `v0.2.0` (`AGENTS.engineering.md`, `THREAT_MODEL.md`, `mise.toml`, `gate.toml`, `policy.toml` with `55.0%` coverage floor, `scripts/coverage.sh`, `scripts/run-factory-gate.sh`, `factory_gate_suite.rs` in `liferaft-core` and `liferaft-agent`, `ci/{Containerfile,container-prepare.sh,verify-isolated.sh}`, `.forgejo/workflows/ci.yml`, `Makefile` targets) and marked [doc/plans/2026-12-11-ai-assisted-engineering-integration.md](plans/2026-12-11-ai-assisted-engineering-integration.md) `Complete`.
- Completed **Epic 2 (`liferaft-refine`, all 6 subtasks)** and marked [doc/plans/2026-12-11-codebase-audit-and-refinement.md](plans/2026-12-11-codebase-audit-and-refinement.md) `Complete`:
  - `liferaft-refine-api-deps` (`df5b1d4`): synced `dtb`/`dtbUrl`/`dtbSha256` across `api/v1/openapi.yaml`, `boot-target.v1alpha1.schema.json`, and fixtures; replaced deprecated `serde_yaml` with `serde_yaml_ng`; trimmed redundant `/sbin/kexec` on `aarch64`.
  - `liferaft-refine-build-scripts` (`7cae0fb`): extracted `scripts/lib/qemu-common.sh`, pinned Rust toolchain in `tools/builder/Dockerfile`, passed `shellcheck`, synced `Makefile` `help`.
  - `liferaft-refine-agent-split` (`13b1285`): decomposed 5,524-line `crates/liferaft-agent/src/main.rs` into `state.rs`, `console.rs`, `installer.rs`, `orchestrator.rs`, `network.rs`, `http/{mod,parser,auth,routes}.rs`, and `tests.rs` (`main.rs` now 387 LOC); removed all 8 `clippy::too_many_arguments` allows in `liferaft-agent`.
  - `liferaft-refine-core-decomplex` (`08c745e`): decomposed oversized functions in `storage/plan.rs`, `storage/apply.rs`, `bootstrap.rs`, and `ipxe.rs`; removed remaining `clippy::too_many_arguments` allows across the workspace.
  - `liferaft-refine-panic-unsafe` (`8142d1e`): consolidated Linux syscalls into `crates/liferaft-core/src/sys.rs` (27 -> 14 `unsafe` blocks, 0 in `liferaft-agent`), added `// SAFETY:` invariants and workspace-wide `undocumented_unsafe_blocks = "deny"`, replaced all 38 PID 1 `Mutex::lock().unwrap()` calls with poison-safe `state::lock_or_recover`, and removed checked-input `.unwrap()` calls in `http/parser.rs`, `boot.rs`, and `gpt.rs`.
  - `liferaft-refine-test-gaps`: added 15 new unit/edge tests across `liferaft-crashloader` (`0 -> 6` tests, `60.53%` lines), `liferaft-agent` (`http/auth.rs` `98.43%` lines / `100%` fns, `tls.rs` `94.74%`, `http/parser.rs` `79.62%`), and `liferaft-core` (`storage/schema.rs` `92.52%`, `storage/plan.rs` `86.67%`, `kexec.rs` `84.79%`, `fdt.rs` `91.15%`), raising workspace coverage from `58.72%` to `62.50%` lines (`62.21%` regions macOS / `61.7%` Linux container `R2`); published [doc/benchmarks/2026-12-11-coverage-baseline.md](benchmarks/2026-12-11-coverage-baseline.md).
- Verified with `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` (118/118 passing), `make verify` (`factory-gate R1`), isolated Linux container `factory-gate R2` (including seeded-defect falsification probe), and all 4 `aarch64` QEMU UEFI E2E suites (`test-qemu-bootloader`, `test-qemu-prod-mtls`, `test-qemu-lvm`, `test-qemu-crash-generic`).
- Synced `bd` (`bd dolt push`; `bd status`: 59 total, 18 open, 0 in progress, 4 blocked, 41 closed, 14 ready), [doc/benchmarks/README.md](benchmarks/README.md), [doc/plans/README.md](plans/README.md), [doc/index.md](index.md), and [doc/status.md](status.md).

## [2026-12-11] progress | Planned `ai-assisted-engineering` (`factory-gate`) integration & CodeGraph-driven codebase refinement

- Audited `liferaft` against `/Users/krystian/Development/ai-assisted-engineering` (`factory-gate` v0.2.0 Rust profile) and ran a `codegraph` + static audit across all 20 Rust files (27,973 LOC), `api/v1/`, and 20 shell scripts.
- Published two implementation plans (status: `Planning`, awaiting approval before implementation):
  - [doc/plans/2026-12-11-ai-assisted-engineering-integration.md](plans/2026-12-11-ai-assisted-engineering-integration.md) — `liferaft-eng-baseline` (P1 epic + 4 child tasks: `-policy`, `-gate`, `-taxonomy`, `-ci`), including clean handling of `external/` (13 GiB), `build/` (7.6 GiB), `.cache/`, and `.secret/` during `factory-gate` secret scanning and falsification probing.
  - [doc/plans/2026-12-11-codebase-audit-and-refinement.md](plans/2026-12-11-codebase-audit-and-refinement.md) — `liferaft-refine` (P2 epic + 6 child tasks: `-api-deps`, `-agent-split`, `-core-decomplex`, `-panic-unsafe`, `-test-gaps`, `-build-scripts`) targeting the 5,524-line `liferaft-agent/src/main.rs`, 662-line `plan_storage_with_policy`, 83 non-test `.unwrap()`/`.expect()` calls (~45 PID 1 mutex locks), 27 `unsafe` blocks, 0 tests in `liferaft-crashloader`, `api/v1` `dtb` schema drift, deprecated `serde_yaml`, and duplicated QEMU script boilerplate.
- Created both `bd` epics and 10 child tasks with dependency graph and pushed via `bd dolt push` (`bd status`: 59 total, 30 open, 0 in progress, 11 blocked, 29 closed, 19 ready); registered plans in [doc/plans/README.md](plans/README.md), [doc/index.md](index.md), and [doc/status.md](status.md).

## [2026-12-11] progress | Synced `bd` backlog & docs with `home-lab` Phase 2 CAPI/Talos RPi 5 control-plane milestone

- Synced `liferaft` `bd` backlog against `home-lab` Phase 2 (`rpi5-cp-01` live as mixed-arch CAPI/Talos v1.14.7 control plane with `thinkpad-t490s` worker):
  - Created P1 `liferaft-rpi5-talos-crash-drill` (live `6.18.65-talos` panic recovery drill on physical RPi 5).
  - Created P1 `liferaft-rpi5-prod-uki` (RPi 5 production mTLS UKI build/rollout without dev SSH/API + crash UKI PE signing check).
  - Created P2 `liferaft-arm64-fdt-kaslr-seed` (inject fresh `/chosen/kaslr-seed` and `rng-seed` during `fdt.rs` kexec merge).
  - Annotated `liferaft-uki-upgrade` (RPi 5 prod + T490s `soft-bmc@3de7cd5` migration + 3-path RPi 5 ESP update), `liferaft-native-tink-agent` (preserve CaptainOS containerd built-ins in `scripts/build-rpi5-artifacts.sh` until native `tink-agent` lands), and `liferaft-arch-capi` / `liferaft-controller` (automated CAPT/Rufio reboot & power-cycle of running Talos nodes).
- Updated [doc/architecture/arm64-kexec-and-fdt.md](architecture/arm64-kexec-and-fdt.md), [doc/status.md](status.md) (`bd status`: 47 total, 18 open, 0 in progress, 4 blocked, 29 closed, 14 ready), [doc/goals.md](goals.md), and [README.md](../README.md).

## [2026-12-11] lint | Wiki & `bd` sync + `arm64` `kexec`/FDT architecture docs

Overall: 🟢 Green
- **New `bd` ticket & sync:** Filed `liferaft-arm64-kexec-uefi-smbios` (P2 bug, `discovered-from:liferaft-rpi5-talos-kexec`) tracking UEFI/SMBIOS preservation across `arm64` `SYS_kexec_load` to resolve Talos `hardware.SystemInfoController` `open /dev/mem: no such file or directory`; closed completed stale `in_progress` task `liferaft-per-target-dtb`; pushed via `bd dolt push` (44 total, 15 open, 0 in progress, 4 blocked, 29 closed, 11 ready).
- **New architecture documentation:** Published [doc/architecture/arm64-kexec-and-fdt.md](architecture/arm64-kexec-and-fdt.md) documenting the complete working `arm64` / Raspberry Pi 5 end-to-end boot path (how and why each stage works, plus the verified UEFI/SMBIOS caveat).
- **Freshness:** Updated [doc/status.md](status.md) (`2026-12-11` + live `bd status` counts), [doc/goals.md](goals.md), [doc/overview.md](overview.md), [README.md](../README.md), [doc/architecture/system-overview.md](architecture/system-overview.md), [doc/considerations/boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md), [doc/decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md](decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md), and [doc/development/2026-12-10-rpi5-talos-kexec-investigation.md](development/2026-12-10-rpi5-talos-kexec-investigation.md) (added Finding F13 + Gate 5 hands-free verification).
- **Contradictions fixed:** Removed stale claims in `README.md` ("Raspberry Pi 5 ... not a board that has been brought up yet", `liferaft-arch-arm64` under "Not done yet"), `doc/overview.md` ("Phase 0 spike evaluates active UEFI firmware options"), `doc/goals.md` ("two remaining Phase 0 tasks"), `doc/architecture/system-overview.md` (`liferaft-arch-arm64` missing "done"), and `doc/development/README.md` (`Runs #1–#8B` -> `Runs #1–#8C-2 + Gate 5`).
- **Orphans & index/log integrity:** Registered `architecture/arm64-kexec-and-fdt.md` and the previously unregistered `plans/2026-12-10-per-target-dtb-kexec.md` in [doc/index.md](index.md); marked `2026-12-10-per-target-dtb-kexec.md` `Complete` in both the plan file and [doc/plans/README.md](plans/README.md). Zero orphan pages across `doc/**/*.md`.
- **Ticket/wiki consistency:** Every open/closed `bd` ticket now matches `doc/status.md`, `doc/goals.md`, `doc/plans/README.md`, and `README.md`.
- **Coverage gap noted (no action taken):** `api/v1/openapi.yaml` and `api/v1/schemas/` do not yet document the optional `dtb` / `dtb_url` / `dtb_sha256` fields added in `28822ff` (code-facing API contract update, left for a dedicated contract update if desired).

## [2026-12-11] progress | Verified combined live `ttyAMA0` console + Talos `rpi5-worker-01` boot in Run #8C-2 (`liferaft-rpi5-talos-kexec-console`)

- Closed `liferaft-rpi5-talos-kexec-console` after Run #8C-2 verified both a live GPIO 14/15 `ttyAMA0` console (+786 lines streaming in `minicom` through `machine is running and ready`) and Talos v1.14.7 `rpi5-worker-01` (`192.168.10.127:50000`, `kubelet` healthy) in the same boot with unpatched 85,275-byte Talos `board.dtb` and conflicting `console=ttyAMA10,115200 console=ttyAMA0,115200` cmdline; updated [doc/development/2026-12-10-rpi5-talos-kexec-investigation.md](development/2026-12-10-rpi5-talos-kexec-investigation.md):
  - Extended `patch_rp1_uart_for_upstream_sbsa` (`crates/liferaft-core/src/fdt.rs`, scoped to `rp1_nexus`) to rewrite `arm,pl011-axi` and `arm,pl011` in addition to `arm,primecell` to `arm,sbsa-uart` (`current-speed = <115200>`), fixing unpatched Talos `bcm2712-rpi-5-b.dtb`.
  - Updated `adjust_cmdline_for_dtb` (`crates/liferaft-core/src/kexec.rs`) to automatically drop earlier conflicting `console=ttyAMA*` tokens (e.g. `console=ttyAMA10,115200`) and append `clk_ignore_unused` whenever `has_enabled_rp1_sbsa_uart()` is true and `console=ttyAMA0*` is the last `ttyAMA*` console.
  - Built & deployed `build/aarch64/liferaft-rpi5-dev.efi` (`3f85fa9f...`) to all 3 NVMe ESP paths; `make lint` and `make test-unit` (91/91 tests) pass.

## [2026-12-11] progress | Resolved RPi 5 `arm64` `kexec` -> Talos v1.14.7 (`6.18.65-talos`) end-to-end (`liferaft-rpi5-talos-kexec`)

- Completed `liferaft-rpi5-talos-kexec` (`-pcie-rp1`, `-console`, `-cleanup`) on physical 16 GiB Raspberry Pi 5 hardware; updated [doc/development/2026-12-10-rpi5-talos-kexec-investigation.md](development/2026-12-10-rpi5-talos-kexec-investigation.md) with Runs #6–#8B:
  - Landed native `aarch64` `SYS_kexec_load` with 48-byte bare-metal trampoline (`crates/liferaft-core/src/kexec.rs`) and live FDT board-property merge (`crates/liferaft-core/src/fdt.rs`) with `#address-cells`/`#size-cells` `reg`/`size` translation and stale `linux,uefi-*` stripping.
  - Solved upstream `6.18.x` RP1 GPIO 14/15 UART (`ttyAMA0`) console via `patch_rp1_uart_for_upstream_sbsa` (`compatible = "arm,sbsa-uart"`, `current-speed = <115200>`) + automatic `adjust_cmdline_for_dtb` appending `clk_ignore_unused` when `console=ttyAMA0` is requested (verified live in Runs #7D and #8A).
  - Falsified suspected `pcie@1000120000` / RP1 `kexec` hang and identified the true Talos boot blocker: Tinkerbell's RPi 5 iPXE cmdline omitted `pti=on`, causing Talos v1.14.7 `enforceKSPPRequirements` to fail `SequenceInitialize` at `t = 2.07s` even on `arm64`.
  - Verified Run #8B end-to-end on the physical Pi 5 with the clean deployed `liferaft-rpi5-dev.efi` UKI (`ce98e8af...`), unpatched upstream `board.dtb`, and `pti=on`: `kexec` booted `6.18.65-talos` in `10s`, fetched Tootles config, and came up live as `CN=rpi5-worker-01` (`issuer=O=talos`, `192.168.10.127:50000`, TLS 1.3).

## [2026-12-10] progress | Started RPi 5 `kexec` -> Talos `6.18.65-talos` investigation log (`liferaft-rpi5-talos-kexec`)

- Created living lab notebook [doc/development/2026-12-10-rpi5-talos-kexec-investigation.md](development/2026-12-10-rpi5-talos-kexec-investigation.md) capturing Runs #1–#4, verified kernel findings (F1–F5, including `serial_core.c:2608` single-`amba_console` lockout when both `console=ttyAMA10` and `console=ttyAMA0` are passed), and active hypotheses (H1–H3).

## [2026-12-10] decision | Completed Raspberry Pi 5 EFI-only UEFI hardware bring-up & accepted `ADR-0003` (`liferaft-arch-arm64`)

- Verified all hardware gates (Gates 1, 1b, 2, and 3) on a physical 16 GiB Raspberry Pi 5 (BCM2712 D0, 52Pi P33 M.2 NVMe HAT, Lexar NM620 1TB, wired RP1 Gigabit Ethernet, GPIO 6/8/10 `ttyAMA0`):
  - Patched upstream U-Boot `v2026.10` (`tools/builder/patch-uboot-rpi5.py`) to skip internal RP1 PCIe (`pcie@1000120000`), inherit BCM2712 inbound `dma-ranges` onto NVMe PCI endpoints and `UCLASS_BLK` I/O queues (fixing `err=-110`), and mirror console output to RP1 `UART0`.
  - Extended `liferaft-core` (`esp.rs`, `bootstrap.rs`) and `liferaft-agent` for microSD (`Mmc`) -> NVMe (`Nvme`) auto-install with SHA-256 verification of all 380 ESP + RPi 5 board firmware files; proved **SD-less NVMe cold boot** with microSD removed.
  - Dropped RPi 5 Wi-Fi bundling (UKI `31.4 MiB` -> `22.4 MiB`), fixed `ttyAMA0` console + `-v8-4k` localversion, and added `nr_cpus=1` for RPi 5 UKIs to bypass stock EEPROM BL31 PSCI `CPU_OFF` so `SYS_kexec_file_load` boots target kernels with **4/4 CPUs (`ONLINE_CPUS=0-3`)**.
  - Patched `drivers/mfd/rp1.c` (`tools/builder/patch-kernel-rpi5.py`) to NULL-guard `rp1->pcie_irqds[hwirq]` during `machine_crash_shutdown()`, and verified zero-touch `liferaft-preinit` + `KEXEC_FILE_ON_CRASH` inside `crashkernel=512M` recovering in 12 s into `boot_mode=crash` with a valid 15.5 GiB ELF `/proc/vmcore`, live `:8443` + SSH, and 10 s clean `POST /v1/power/reset`.
- Published [doc/development/2026-12-10-rpi5-uefi-spike.md](development/2026-12-10-rpi5-uefi-spike.md) and accepted [ADR-0003](decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md); synced [doc/considerations/arm64-rpi5-uefi-feasibility.md](considerations/arm64-rpi5-uefi-feasibility.md), [doc/considerations/boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md), [doc/plans/2026-12-10-rpi5-uefi-bringup.md](plans/2026-12-10-rpi5-uefi-bringup.md), [doc/status.md](status.md), [doc/goals.md](goals.md), and [doc/index.md](index.md).

## [2026-12-10] ingest | Primary-source `arm64` / Raspberry Pi 5 UEFI research & bring-up plan (`liferaft-arch-arm64`)

- Claimed `liferaft-arch-arm64` in `bd` and published primary-source research in [doc/considerations/arm64-rpi5-uefi-feasibility.md](considerations/arm64-rpi5-uefi-feasibility.md):
  - Recommended upstream **U-Boot `v2026.10` UEFI** (`rpi_arm64_defconfig` + NVMe/EFI fragment) over EDK2 `rpi5-uefi` forks (`worproject` archived, `farjanatech` 404, `eotics-com` active but hard-coded to JST-SH `UART10` and missing EEPROM NVRAM). Confirmed `drivers/pci/pcie_brcmstb.c` in upstream U-Boot already supports BCM2712 inbound PCIe DMA translation.
  - Identified that stock Debian Trixie 6.12 lacks RPi 5 BCM2712/RP1 support and upstream mainline Linux (through `7.3`) omits RP1 `UART0` DT nodes for GPIO pins 8/10 (`ttyAMA0`), recommending custom `raspberrypi/linux` (`rpi-6.12.y`, `4K` + `VA_BITS=48` + `EFI_STUB` + `KEXEC_FILE` + `CRASH_DUMP`) for initial GPIO 6/8/10 bring-up.
  - Documented NVIDIA DGX Spark (GB10) native UEFI/ACPI, Secure Boot, and 4K/64K `kexec` compatibility.
- Drafted implementation plan [doc/plans/2026-12-10-rpi5-uefi-bringup.md](plans/2026-12-10-rpi5-uefi-bringup.md) awaiting user approval before writing build scripts.
- Updated [doc/considerations/boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md), [doc/considerations/README.md](considerations/README.md), [doc/plans/README.md](plans/README.md), [doc/index.md](index.md), and [doc/status.md](status.md).

## [2026-12-10] lint | Wiki sync with `bd`

Overall: 🟢 Green
- Freshness: `status.md` and `goals.md` still described Phase 0 as the active cycle after the USB installer, bootloader, mTLS API, and crash-net fix had already landed. Brought both, plus `README.md` and `overview.md`, in line with `bd` (14 open, 0 in progress, 17 closed).
- Contradictions: README implied a production CLI client and an optimized Raspberry Pi 5 path. CLI (`liferaft-ctl`) is design-only; RPi 5 is `liferaft-arch-arm64` and not started. `doc/architecture/control-plane.md` still draws `liferaft-proto` and `liferaft-ctl`; the workspace has `liferaft-core`, `liferaft-agent`, and `liferaft-crashloader` only. Left that page as the target design and noted it in README.
- Orphans: none found (every `doc/**/*.md` page has an inbound link).
- Index/log integrity: `doc/plans/` index matches closed tickets (all Complete).
- Ticket/wiki consistency: `status.md` "Blocked / Waiting: none" was wrong; four tasks are blocked inside `liferaft-controller` and `liferaft-crash-upload`. Fixed.

## [2026-12-10] progress | Fixed crash-mode network discovery & read-only ESP config reload (`liferaft-crash-net-esp`)

- Completed `liferaft-crash-net-esp` (`crates/liferaft-agent/src/main.rs`):
  - Loaded read-only ESP bootstrap config (`/liferaft/config.env`, `wifi.env`, `authorized_keys`, `pki/*`) in `liferaft.mode=crash` while keeping `boot_media=CrashRecovery` so all storage/ESP write endpoints remain hard-blocked.
  - Re-scanned wired interfaces on every carrier-wait tick (`discover_wired_ifaces_with_carrier`) to catch late-arriving USB-C NICs (RTL8153) after `reset_devices`, disabled QEMU SLIRP `10.0.2.15/24` fallback in crash mode when no wired carrier exists, and enabled `5s` background network retry.
  - Verified with `make lint`, `make test-unit` (`78/78` passing), `make test-qemu-crash-generic ARCH=x86_64 CRASHKERNEL=192M` (`PASS` in `26s` with `ESP_CONFIG_LOADED` + `mode=crash booted_disk=unknown`), and live bare-metal ThinkPad T490s Gate 3 panic drill with `crashkernel=384M` (`12s` API/SSH recovery, `16.6 GB` valid ELF `/proc/vmcore`, `45s` hold, clean `POST /v1/power/reset` recovery).
  - Updated [doc/development/2026-12-07-crashkernel-spike.md](development/2026-12-07-crashkernel-spike.md) and [doc/status.md](status.md) with bare-metal `TARGET=baremetal` `crashkernel=384M` sizing guidance (`74.54 MiB` unpacked `.initrd` exceeds `192M` ~`70 MiB` 50% tmpfs rootfs cap).

## [2026-12-09] progress | Added dedicated USB image build script (`scripts/build-usb.sh`) and runbook

- Added operator-friendly wrapper [`scripts/build-usb.sh`](../scripts/build-usb.sh) (plus `make build-usb-img`) with sensible defaults for `ARCH=x86_64`, `PROFILE=dev`, `LIFERAFT_USB_INSTALL_GUARD=1`, `LIFERAFT_ALLOW_INSECURE_DEV_API=1` (dev), and automatic detection of `.secret/wifi`, SSH public keys, and `.secret/pki` (prod), plus `--dry-run` and `--rebuild-uki`.
- Authored dedicated runbook [doc/runbooks/build-usb-image.md](runbooks/build-usb-image.md) and linked it from [doc/runbooks/README.md](runbooks/README.md), [doc/runbooks/usb-bootstrap.md](runbooks/usb-bootstrap.md), and [doc/index.md](index.md).
- Rebuilt `build/x86_64/liferaft-usb-dev.img` with the latest Phase 1.1 bootloader UKI.

## [2026-12-09] progress | Completed Phase 1.1 bootloader (Smee-direct `allowPXE` pull, persistent boot-config & 30s countdown)

- Completed `liferaft-bootloader` ([doc/plans/2026-12-09-bootloader-smee-pull-and-countdown.md](plans/2026-12-09-bootloader-smee-pull-and-countdown.md)):
  - Added `liferaft-core::boot_config` (atomic `/liferaft/boot-config.json` ESP persistence, strict validation, `${mac}`/`${arch}` URL template expansion) and passive staged target inspection (`inspect_boot_target_from_dir`).
  - Added fast bounded Smee probe (`4s` connect, `5s` read, max 2 attempts, instant 0-retry on HTTP `403`/`404` and `#!ipxe exit`), non-blocking countdown state machine with live `GET /v1/boot/status` + `/dev/tty0` updates, one-shot `nextBoot` consumption, and crash-mode hold guard.
  - Added REST endpoints `GET/PUT /v1/boot/config`, `GET /v1/boot/targets`, `POST /v1/boot/hold`, `POST /v1/power/reset`, and `updateBootConfig: true` on `POST /v1/boot/target/stage`, updating `/v1/capabilities` and `api/v1/openapi.yaml`.
  - Verified with `cargo fmt`, `cargo clippy -D warnings`, 76/76 workspace unit tests, live QEMU UEFI E2E (`scripts/test-qemu-bootloader.sh`) on both `aarch64` and `x86_64`, and rebuilt `build/x86_64/liferaft-baremetal-dev.efi`.
  - Updated [doc/plans/README.md](plans/README.md), [doc/index.md](index.md), [doc/architecture/control-plane.md](architecture/control-plane.md), [doc/runbooks/usb-bootstrap.md](runbooks/usb-bootstrap.md), and [doc/status.md](status.md).

## [2026-12-09] progress | Completed destructive USB auto-installer, distinct consoles & bare-metal Wi-Fi verification

- Completed `liferaft-usb-autoflash` ([doc/plans/2026-12-09-usb-auto-installer-and-distinct-consoles.md](plans/2026-12-09-usb-auto-installer-and-distinct-consoles.md)):
  - Booting from a `liferaft` USB stick now acts as a destructive internal-drive installer: selects the internal target disk (`select_install_target_disk`, auto-selecting a single internal disk or honoring `LIFERAFT_INSTALL_DISK`, failing closed on 0 or >1 ambiguous disks), wipes existing partition headers + GPT, installs `liferaft` + runtime config/keys/Wi-Fi/PKI onto Partition 1 FAT32 ESP with SHA-256 verification, and auto-reboots into the internal NVMe ESP.
  - Added build-time `LIFERAFT_USB_INSTALL_GUARD` knob (`1` default = Enter confirmation prompt on `tty0` + serial; `0` = unattended auto-flash after countdown).
  - Separated console screens (`LIFERAFT USB INSTALLER [DESTRUCTIVE]` vs `LIFERAFT READY [INTERNAL ESP — PROTECTED]` vs `LIFERAFT CRASH RECOVERY`) and removed redundant `POST /v1/bootstrap/install` from agent, OpenAPI spec, and fixtures.
  - Verified with 68/68 workspace tests, `clippy -D warnings`, and live `x86_64` OVMF QEMU UEFI E2E for both `guard=0` prod mTLS (`test-qemu-usb-install.sh`) and `guard=1` dev guarded Enter prompt + NVMe cold boot (`test-qemu-usb.sh`).
- Also verified bare-metal `x86_64` UEFI Wi-Fi association, DHCP, SSH, and REST API after bundling Debian `6.12` mac80211 crypto modules (`e588b7a`) and adding `scripts/flash-usb.sh` (`d618332`).
- Updated [doc/runbooks/usb-bootstrap.md](runbooks/usb-bootstrap.md), [doc/architecture/control-plane.md](architecture/control-plane.md), [doc/status.md](status.md), [doc/index.md](index.md), and [doc/plans/README.md](plans/README.md).

## [2026-12-08] progress | Completed verified boot target, USB-to-NVMe self-install & API contract

- Completed all three stages of [doc/plans/2026-12-08-boot-target-usb-install-and-api-contract.md](plans/2026-12-08-boot-target-usb-install-and-api-contract.md):
  - `liferaft-boot-target` (`e43818b`): strict `POST /v1/boot/kexec` schema (`deny_unknown_fields`, `409` concurrency guard), streaming HTTP downloads with live byte progress on `GET /v1/boot/status`, ESP-immutable verified local boot target (`boot_target.rs`), `POST /v1/boot/target/stage`, and offline local-boot fallback. Verified via `make test-qemu-boot-target ARCH=aarch64`.
  - `liferaft-usb-install` (`033a810`): `/sbin/mkfs.vfat` in UKI, `LIFERAFT_PKI_DIR` staging and prod missing-PKI fail-fast in `scripts/build-usb-image.sh`, and `POST /v1/bootstrap/install` preview/confirm USB-to-NVMe Partition 1 ESP self-installer with raw ESP SHA-256 attestation. Verified via `make test-qemu-usb-install ARCH=x86_64` (including USB-detached cold boot from NVMe with `https-mtls`) and `make test-qemu-usb ARCH=x86_64`.
  - `liferaft-api-contract` (`6c15a44`): bounded concurrent worker threads (`MAX_CONCURRENT_API_CONNS=16`, HTTP `503 overloaded`), strict HTTP framing limits (`431 headers_too_large`, `413 payload_too_large`, `400 invalid_request`), standardized `{code, error, details}` envelopes across all routes, `GET /v1/healthz`, `GET /v1/capabilities`, and versioned contract files under `api/v1/` (`openapi.yaml`, JSON Schemas, cross-language fixtures validated by unit tests). Verified with 66/66 workspace tests and live `make test-qemu-prod-mtls ARCH=aarch64`.
- Updated [doc/plans/README.md](plans/README.md), [doc/status.md](status.md), [doc/runbooks/usb-bootstrap.md](runbooks/usb-bootstrap.md), and [doc/architecture/control-plane.md](architecture/control-plane.md), and closed all three tickets in `bd`.

## [2026-12-08] progress | Drafted verified boot target, USB-to-NVMe self-install & API contract plan

- Saved implementation plan to [doc/plans/2026-12-08-boot-target-usb-install-and-api-contract.md](plans/2026-12-08-boot-target-usb-install-and-api-contract.md) covering `liferaft-boot-target` (P1), `liferaft-usb-install` (P1), and `liferaft-api-contract` (P2) in dependency order, plus `x86_64` OVMF QEMU UEFI E2E verification.

## [2026-12-08] progress | Completed P1 storage safety & API mTLS hardening

- Completed all five P1 audit tickets in dependency order:
  - `liferaft-storage-passive` (`4fa06f6`): pure-Rust `512e`/`4Kn` GPT + CRC32 parser (`gpt.rs`), strictly passive `lvm --readonly` inspection, `StorageProbes`/`FsProbeStatus`, and fail-closed `BootMediaStatus` HTTP `422` protection.
  - `liferaft-storage-attest` (`37b891d`): Partition 1 ESP raw SHA-256 + `PARTUUID` + LBA/byte attestation (`EspAttestation`), primary/backup GPT validation, `ExpandGptPartition` `PARTUUID` preservation, strict `BLKRRPART` + kernel geometry verification, and scoped VG activation/deactivation.
  - `liferaft-storage-ownership` (`692f833`): `#[serde(deny_unknown_fields)]` schema hardening, server-side `protectedVgs`/`protectedPartLabels`, 68 KiB block signature detection, strict single-disk `disk -> PV -> VG -> LV` ownership, `ShrinkLv`/`ShrinkFs` pairing, and symlink-safe confined marker writes.
  - `liferaft-storage-write-intent` (`c4dadac`): deterministic `stateDigest`/`planDigest`, default dry-run preview on `POST /v1/storage/apply`, opt-in `confirm=true` + digest binding (query or `X-Liferaft-*-Digest` header), HTTP `400`/`409 Conflict` drift & mutation-lock enforcement, and `ApplyOutcome` (`preview`/`committed`/`partial-failure`).
  - `liferaft-api-mtls` (`b90dec4`): `rustls` HTTPS + mTLS server with ASN.1 DER `OU` RBAC (`readonly`, `bmc-automation`, `admin`), ESP `/liferaft/pki/` + initramfs `/etc/liferaft/pki/` (`LIFERAFT_PKI_DIR`) bundle discovery, fail-closed `prod` without PKI, read-only default `dev` HTTP (`LIFERAFT_ALLOW_INSECURE_DEV_API=1` opt-in), and strict `404`/`405` routing.
- Verified with `make lint` (`cargo fmt`, `cargo clippy -D warnings`), `shellcheck`, 49/49 passing unit tests (`make test-unit`), and live QEMU UEFI E2E (`make test-qemu-prod-mtls`, `make test-qemu-lvm`, `make test-qemu-usb` on `aarch64`).
- Marked [doc/plans/2026-12-08-p1-storage-and-api-mtls-hardening.md](plans/2026-12-08-p1-storage-and-api-mtls-hardening.md) `Complete` and closed all 5 P1 tickets in `bd`.

## [2026-12-08] progress | Drafted P1 storage safety & API mTLS hardening plan

- Saved implementation plan to [doc/plans/2026-12-08-p1-storage-and-api-mtls-hardening.md](plans/2026-12-08-p1-storage-and-api-mtls-hardening.md) covering all 5 P1 audit tickets in dependency order: `liferaft-storage-passive`, `liferaft-storage-attest`, `liferaft-storage-ownership`, `liferaft-storage-write-intent`, and `liferaft-api-mtls`.

## [2026-12-08] progress | Completed bare-metal USB Wi-Fi bootstrap stack (`liferaft-usb-wifi`)

- Added `.secret/` to `.gitignore`, enabled Debian `non-free-firmware` in `tools/builder/Dockerfile`, and bundled `wpa_supplicant`, `rfkill`, `regulatory.db*`, Wi-Fi kernel modules (`iwlwifi`/`iwlmvm`/etc.), and latest modern Intel/Broadcom Wi-Fi firmware into `TARGET=baremetal` UKIs (`37.4 MiB` `x86_64`).
- Implemented `WifiConfig` parsing (`/liferaft/wifi.env` + `/liferaft/wpa_supplicant.conf`), redacted `Debug`, and `wpa_supplicant.conf` rendering in `liferaft-core::esp` (28 passing unit tests), wired-first Wi-Fi fallback + background retry in `liferaft-agent`, and `LIFERAFT_WIFI_FILE` injection in `scripts/build-usb-image.sh`.
- Verified live inside QEMU/OVMF via `make test-qemu-usb ARCH=x86_64` (`wpa_supplicant v2.10`, `rfkill`, `regulatory.db`, `iwlwifi`/`iwlmvm`, `iwlwifi-cc-a0-77.ucode`, rendered `/run/wpa_supplicant.conf`, zero PSK leakage), updated [doc/runbooks/usb-bootstrap.md](runbooks/usb-bootstrap.md), and closed `liferaft-usb-wifi` in `bd`.

## [2026-12-08] progress | Drafted bare-metal USB Wi-Fi bootstrap plan (`liferaft-usb-wifi`)

- Created `bd` ticket `liferaft-usb-wifi` (P1) and saved implementation plan to [doc/plans/2026-12-08-bare-metal-usb-wifi-bootstrap.md](plans/2026-12-08-bare-metal-usb-wifi-bootstrap.md) covering `wpa_supplicant`, `rfkill`, `wireless-regdb`, Wi-Fi kernel modules and Intel/Broadcom firmware in `TARGET=baremetal`, gitignored `LIFERAFT_WIFI_FILE` injection into `/liferaft/wifi.env`, and wired-first Wi-Fi fallback in `liferaft-agent`.

## [2026-12-08] progress | Completed bare-metal USB bootstrap image & QEMU USB+NVMe E2E (`liferaft-usb-bootstrap`)

- Implemented `LIFERAFT_TARGET=baremetal` in `tools/builder/Dockerfile` and `scripts/build-uki.sh` (full `linux-image-amd64`/`linux-image-arm64` kernels, NVMe/SATA/USB storage, wired & USB-C Ethernet drivers, `simpledrm`/`fbcon`/keyboard, `console=tty0`, GPU blacklist, and automatic Dockerfile SHA-256 rebuild check), producing a `26.8 MiB` `x86_64` bare-metal UKI.
- Implemented `LoaderDevicePartUUID`-aware ESP detection (with retry before fallback so fast internal NVMe ESPs cannot shadow slower USB sticks), `/liferaft/config.env` + key-only Dropbear (`-s -g`) `/liferaft/authorized_keys`, multi-NIC carrier-aware DHCP with background retry, `tty0` + serial status banner, and HTTP `422` booted-USB wipe protection across `liferaft-core` and `liferaft-agent` (26 passing unit tests).
- Built `scripts/build-usb-image.sh` (`make build-usb`) generating `build/<arch>/liferaft-usb-<profile>.img` (520 MiB raw GPT with a 512 MiB 4 KiB-cluster FAT32 ESP `LIFERAFT-USB`) and `scripts/test-qemu-usb.sh` (`make test-qemu-usb`), passing E2E in QEMU/OVMF with virtual USB storage + blank 2 GiB NVMe + Intel `e1000e` NIC plus zero regressions across `aarch64` QEMU `kexec`, `crashkernel`, and `lvm` suites.
- Added [doc/runbooks/usb-bootstrap.md](runbooks/usb-bootstrap.md), marked [doc/plans/2026-12-08-bare-metal-usb-bootstrap-image.md](plans/2026-12-08-bare-metal-usb-bootstrap-image.md) complete, updated [doc/status.md](status.md) and [README.md](../README.md), and closed `liferaft-usb-bootstrap` in `bd`.

## [2026-12-08] progress | Drafted bare-metal USB bootstrap image plan (`liferaft-usb-bootstrap`)

- Saved implementation plan to [doc/plans/2026-12-08-bare-metal-usb-bootstrap-image.md](plans/2026-12-08-bare-metal-usb-bootstrap-image.md) covering bare-metal kernel/NIC/NVMe/USB/framebuffer drivers, multi-NIC carrier-aware DHCP, editable FAT32 `/liferaft/config.env` + key-only `authorized_keys`, 512 MiB 4 KiB-cluster ESP GPT USB image for `dd`, booted-USB wipe protection, and QEMU USB+NVMe E2E verification.

## [2026-12-07] lint | Audited technical claims against upstream primary sources

- Verified technical claims across wiki docs against current upstream sources (`siderolabs/pkgs`, Talos `v1.12`–`v1.14`, `worproject/rpi5-uefi` / `farjanatech/rpi5-uefi`, U-Boot `v2026.07`, `tinkerbell/hook` / `tinkerbell/captain`, LKML, and `systemd.io`).
- Updated existing statements in place across [AGENTS.md](../AGENTS.md), [doc/overview.md](overview.md), [doc/goals.md](goals.md), [doc/status.md](status.md), [ADR-0002](decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md), [control-plane.md](architecture/control-plane.md), [boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md), and [2026-12-06-ecosystem-analysis.md](development/2026-12-06-ecosystem-analysis.md) covering Talos `v1.12+` 5-level paging, Talos `v1.14+` additive LVM configs, archived `worproject/rpi5-uefi` and U-Boot NVMe DMA limits, `tinkerbell/captain` + `hook#334` root cause, and UEFI Secure Boot + `kexec` / TPM PCR behavior.

## [2026-12-07] lint | Anonymized and generalized documentation for public GitHub publication

- Anonymized all documentation and source briefs (removing private hostnames, local paths, and internal server URLs) across `README.md`, `AGENTS.md`, `doc/sources/`, and all wiki pages.
- Sharpened positioning around consumer-grade `amd64` and `arm64` bare-metal hardware shipped without a BMC (without built-in BMC or BIOS/UEFI iPXE support), delivering a modern EFI + iPXE only boot solution, with Raspberry Pi 5 as an initial `arm64` test target, Talos Linux as a first-class example Kubernetes node OS, and default SSH (dev) / REST API + CLI (prod) access modes.

## [2026-12-07] progress | Completed generic LVM storage, OS positioning & Talos hybrid spike (`liferaft-arch-lvm`)

- Implemented `liferaft-core::storage` (`schema.rs`, `inspect.rs`, `plan.rs`, `apply.rs`) with 22 passing workspace unit tests and exposed `GET /v1/storage/inspect`, `POST /v1/storage/{plan,apply}`, and `POST /v1/boot/kexec` in `liferaft-agent`.
- Bundled `lvm2`, `sgdisk`, `e2fsprogs`, `xfsprogs`, minimal non-udev `/etc/lvm/lvm.conf`, and modular `dm_mod`/`xfs`/`ext4` drivers into the `liferaft` UKI (`31.6 MiB` `aarch64`, `22.1 MiB` `x86_64`).
- Passed automated QEMU UEFI E2E (`scripts/test-qemu-lvm.sh`) on both `aarch64` and `x86_64` across full-LVM generic Linux + OS positioning + safe `ext4` shrink + XFS shrink refusal + `2 GiB -> 3 GiB` disk expansion, Talos v1.9.5 hybrid GPT+LVM coexistence, bit-for-bit ESP SHA-256 preservation, and all 5 `crashkernel=` regression runs (`128M`/`192M` `x86_64`, `256M` `aarch64`).
- Published empirical findings in [doc/development/2026-12-07-lvm-storage-spike.md](development/2026-12-07-lvm-storage-spike.md) and closed `liferaft-arch-lvm` in `bd`.

## [2026-12-07] progress | Drafted generic LVM partitioning & OS positioning spike plan (`liferaft-arch-lvm`)

- Verified `BLK_DEV_DM`, `DM_SNAPSHOT`, `EXT4`, and `XFS` kernel support across both `aarch64` (`6.12.18-talos`, built-in) and `x86_64` (`6.12.118-deb13-cloud`, modules) plus Debian Trixie `lvm2`/`e2fsprogs`/`xfsprogs`/`gdisk` footprint (~3-4 MiB compressed).
- Claimed `liferaft-arch-lvm` and saved implementation plan to [doc/plans/2026-12-07-lvm-storage-spike.md](plans/2026-12-07-lvm-storage-spike.md) covering ESP preservation, declarative full-LVM and Talos hybrid GPT+LVM profiles, safe grow/shrink resizing, and QEMU UEFI E2E verification.

## [2026-12-07] lint | Wiki sync audit after crash-kernel spike

- Audited all 32 markdown docs under `doc/`, `README.md`, and `AGENTS.md`: 0 broken links, 0 orphan pages.
- Synchronized [doc/architecture/system-overview.md](architecture/system-overview.md), [doc/architecture/control-plane.md](architecture/control-plane.md), [doc/considerations/boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md), and [README.md](../README.md) with empirical `kexec` and `rdinit=/liferaft-preinit` crash-kernel results.

## [2026-12-07] progress | Completed UKI crash-kernel recovery spike (`liferaft-arch-crashkernel`)

- Implemented pure-Rust PE/COFF Type #2 UKI extractor (`uki.rs`), `newc` `cpio` overlay writer (`cpio.rs`), GPT ESP discovery (`esp.rs`), `KEXEC_FILE_ON_CRASH` (`kexec.rs`), `liferaft-crashloader` (`580-597 KiB` static `musl`), and crash-mode diagnostics (`GET /v1/diagnostics/crash`) in `liferaft-agent`.
- Discovered that Talos `machined` drops `CAP_SYS_BOOT` for all `ExtensionService` containers and `amd64` Talos builds `virtio_blk` as a module; solved both cleanly and OS-agnostically by having `liferaft-agent` inject `rdinit=/liferaft-preinit` + embedded ESP UKI at `kexec` time, arming `KEXEC_FILE_ON_CRASH` before `/init` and reclaiming initramfs RAM immediately before `execv("/init")`.
- Passed automated E2E panic-to-`liferaft` recovery on generic Linux and Talos Linux v1.9.5 across `aarch64` (`256M`/`192M`, 15-17s) and `x86_64` OVMF (`256M`/`128M`, 20-43s) with valid ELF `/proc/vmcore`, `crash-context.json`, `:8443` diagnostics API, and dev SSH.
- Published empirical findings and RAM sweep in [doc/development/2026-12-07-crashkernel-spike.md](development/2026-12-07-crashkernel-spike.md) and closed `liferaft-arch-crashkernel` in `bd`.

## [2026-12-07] progress | Drafted crash-kernel recovery spike plan (`liferaft-arch-crashkernel`)

- Verified Talos v1.9.5 (`arm64` + `amd64`) and Debian `amd64` kernel configs directly (`CONFIG_CRASH_RESERVE=y`, `CONFIG_CRASH_DUMP=y`, `CONFIG_PROC_VMCORE=y`, `CONFIG_KEXEC_FILE=y`; legacy `CONFIG_KEXEC` disabled on Talos).
- Claimed `liferaft-arch-crashkernel` and saved implementation plan to [doc/plans/2026-12-07-crashkernel-spike.md](plans/2026-12-07-crashkernel-spike.md) awaiting user approval.

## [2026-12-06] progress | Completed QEMU UEFI virtual target & EFI-only iPXE/`kexec` spike (`liferaft-arch-kexec`)

- Implemented initial Rust workspace (`crates/liferaft-core`, `crates/liferaft-agent`), containerized `ukify` + GPT ESP builder, and reusable QEMU UEFI virtual target harness (`scripts/qemu-run.sh`, `tools/qemu/mock-smee.py`, `scripts/test-qemu-kexec.sh`, `Makefile`).
- Validated E2E EFI-only GRUB-less boot -> iPXE -> `kexec_file_load` into both generic Linux and Talos Linux v1.9.5 on `aarch64` (HVF: 13s generic / 20s Talos) and `x86_64` OVMF (`no5lvl`, TCG `-cpu max`: 14s generic / 36s Talos), plus live dev SSH (`dropbear`) and `:8443` status.
- Documented artifact sizes, timings, and 6 kernel/platform findings in [doc/development/2026-12-06-qemu-kexec-spike.md](development/2026-12-06-qemu-kexec-spike.md) and closed `liferaft-arch-kexec` in `bd`.

## [2026-12-06] progress | Drafted QEMU virtual target & `kexec` spike plan (`liferaft-arch-kexec`)

- Recorded **QEMU UEFI virtual target** (`aarch64` AAVMF + `x86_64` OVMF) as the project's first test target and dev/test pipeline foundation in [doc/overview.md](overview.md) and [doc/goals.md](goals.md).
- Claimed `liferaft-arch-kexec` and saved implementation plan to [doc/plans/2026-12-06-qemu-kexec-spike.md](plans/2026-12-06-qemu-kexec-spike.md) awaiting user approval before writing code.

## [2026-12-06] progress | Completed `liferaft-arch-control` & system architecture diagrams

- Authored [doc/architecture/system-overview.md](architecture/system-overview.md) (fleet topology, node boot/crash state machine, provisioning & panic recovery sequence diagrams, and EFI-only ESP/LVM disk layout).
- Authored [doc/architecture/control-plane.md](architecture/control-plane.md) (`liferaft-arch-control`: Rust workspace crates, dev SSH vs prod REST API + `liferaft-ctl` profiles, containerized `ukify` pipeline, zero-dependency mTLS PKI flow, REST API contract, and `crashkernel=` RAM budget).
- Closed `liferaft-arch-control` in `bd` and updated [doc/architecture/README.md](architecture/README.md), [doc/index.md](index.md), [doc/goals.md](goals.md), and [doc/status.md](status.md).

## [2026-12-06] decision | Clarification: production REST API + dedicated CLI client (no web app)

- Captured clarification in [doc/sources/2026-12-06-rest-api-cli-clarification.md](sources/2026-12-06-rest-api-cli-clarification.md).
- Updated [ADR-0001](decisions/ADR-0001-rust-implementation-and-access-profiles.md), [overview.md](overview.md), [goals.md](goals.md), [status.md](status.md), [boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md), [ecosystem analysis](development/2026-12-06-ecosystem-analysis.md), `README.md`, `AGENTS.md`, and `bd` (`liferaft-arch`, `liferaft-arch-control`, `liferaft-arch-crashkernel`) to drop the web app in favor of a REST API + dedicated CLI client.

## [2026-12-06] decision | Architectural direction: Rust, EFI-only GRUB-less, OS-agnostic iPXE, LVM, dev-SSH/prod-Web-App

- Captured architectural direction in [doc/sources/2026-12-06-architecture-direction.md](sources/2026-12-06-architecture-direction.md).
- Drafted Proposed ADRs [ADR-0001](decisions/ADR-0001-rust-implementation-and-access-profiles.md) and [ADR-0002](decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md).
- Synchronized [overview.md](overview.md), [goals.md](goals.md), [status.md](status.md), [boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md), [ecosystem analysis](development/2026-12-06-ecosystem-analysis.md), `README.md`, `AGENTS.md`, and Phase 0 `bd` tasks (`liferaft-arch-*`).

## [2026-12-06] ingest | Ecosystem analysis of 10 similar open-source projects

- Cloned 10 reference repositories into gitignored `external/` and indexed each with `codegraph`.
- Synthesized code-verified findings (LA57/5-level paging Talos `kexec` landmine, pure-Go UKI/ZBOOT extraction, Smee iPXE syntax vs `u-root`, Rufio `rpc` vs Redfish shims, CAPT `TemplateOverride`, and `qemu-bmc` test harness) into [doc/development/2026-12-06-ecosystem-analysis.md](development/2026-12-06-ecosystem-analysis.md).
- Added `external/` to `.gitignore` and registered the new page in [doc/index.md](index.md) and [doc/development/README.md](development/README.md).

## [2026-12-06] ingest | Initial vision and Phase 0 architectural considerations

- Recorded founding brief in
  [doc/sources/2026-12-06-initial-vision.md](sources/2026-12-06-initial-vision.md).
- Synthesized the UKI initial-boot / iPXE / `kexec` / crash-kernel / self-managed
  CAPI + Tinkerbell + Talos vision into [doc/overview.md](overview.md),
  [doc/goals.md](goals.md), and [doc/status.md](status.md).
- Captured core technical risks and unknowns in
  [doc/considerations/boot-crash-and-capi-risks.md](considerations/boot-crash-and-capi-risks.md).
- Created Phase 0 `bd` epic `liferaft-arch` with four initial spike/design tasks.

## [2026-12-06] progress | Project bootstrapped from ai-assisted-development template

- Created initial `liferaft` repository.
- Adopted `ai-assisted-development` template (`pre-commit`, `bd` + Dolt remote,
  LLM Wiki skeleton) and completed `AGENTS.md` initialization.
