# Status

Current progress snapshot — the narrative complement to `bd status`. Refresh on
any status change and during each [wiki-lint](runbooks/wiki-lint.md) pass. For
the live work queue, run `bd ready` and `bd status`.

_Last updated: 2026-12-17_

Phase 0 QEMU spikes, physical Raspberry Pi 5 `arm64` UEFI bring-up (`liferaft-arch-arm64`), per-target DTB native `arm64` `SYS_kexec_load` into Talos Linux v1.14.7 (`liferaft-per-target-dtb`, `liferaft-rpi5-talos-kexec`), live `6.18.65-talos` crash recovery (`liferaft-rpi5-talos-crash-drill`), UEFI/SMBIOS + KASLR preservation (`liferaft-arm64-kexec-uefi-smbios`, `liferaft-arm64-fdt-kaslr-seed`), production mTLS UKI rollout (`liferaft-rpi5-prod-uki`), and dedicated verified UKI upgrade & fleet cutover (`liferaft-uki-upgrade`) are complete and verified on physical `arm64` and `amd64` hardware. One Phase 0 design item (`liferaft-arch-capi`) remains open alongside the queued Phase 1+ feature epics.

## In Progress

None.

## Open work (`bd ready` / blocked)

Phase 0 leftover (parent epic `liferaft-arch`, still open, 5/6 children closed):

1. `liferaft-arch-capi` (P2, assignee Krystian Marek) — CAPI + Tinkerbell (`CAPT`) + Talos self-management and Rufio BMC surface. Not started. `started_at` is set from an earlier claim; `bd ready` still lists it, and there is no design page yet.

Ready, not part of Phase 0:

- `liferaft-native-tink-agent` (P2 epic) — investigate native CaptainOS / `tink-agent` compatibility inside `liferaft` to eliminate the CaptainOS `kexec` hop on `arm64` boards (preserve CaptainOS containerd built-ins in `scripts/build-rpi5-artifacts.sh` until landed).
- `liferaft-controller` (P2 epic) — controller check-in boot mode. Ready child: `liferaft-controller-research`. `liferaft-controller-client` is blocked on that research; `liferaft-controller-integrate` is blocked on the client.
- `liferaft-watchdog` (P2 epic, cross-linked to `home-lab:home-lab-watchdog`) — hardware watchdog freeze recovery, UEFI `pstore` harvest/drain, and HA `liferaft-controller` self-healing.

`bd status` on 2026-12-17: 68 issues, 8 open, 0 in progress, 2 blocked, 60 closed, 6 ready.

## Done Recently

- Completed `liferaft-net-mac-pin` and `liferaft-boot-artifact-limit` (plan: [2026-12-17-net-mac-pin-and-artifact-limit.md](plans/2026-12-17-net-mac-pin-and-artifact-limit.md)):
  - Added canonical MAC normalization (`normalize_mac_address()` in `crates/liferaft-core/src/esp.rs`), `LIFERAFT_NET_MAC` parsing in `config.env` + `liferaft.net_mac=` cmdline fallback, fail-closed `select_wired_ifaces_for_mac()` in `crates/liferaft-agent/src/network.rs` (gating carrier wait, static IP, DHCP, and background retry exclusively to the pinned NIC with zero unpinned/Wi-Fi/SLIRP fallback and matching `${mac}` propagation), `--net-mac` / `LIFERAFT_NET_MAC` validation in `scripts/build-usb.sh` and `scripts/build-usb-image.sh`, and runbook updates ([doc/runbooks/build-usb-image.md](runbooks/build-usb-image.md), [doc/runbooks/usb-bootstrap.md](runbooks/usb-bootstrap.md)).
  - Added bounded per-node `max_artifact_bytes` override (`16 MiB`..=`2 GiB`, preserving `DEFAULT_MAX_BOOT_ARTIFACT_BYTES = 512 MiB` globally) via `BootConfig.maxArtifactBytes` (`/liferaft/boot-config.json` + `api/v1/openapi.yaml`), `LIFERAFT_MAX_BOOT_ARTIFACT_BYTES` (`config.env`), and `liferaft.max_boot_artifact_bytes` (cmdline) with `write_staged_local_boot_to_dir_with_limit()` and live `AgentContext::effective_boot_cfg()` resolution across download, stage, read-back verification, and local boot paths.
  - Verified with `cargo test --workspace --locked`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `make verify INTENT=liferaft-net-mac-pin` (R1 PASS), `shellcheck`, and `pre-commit run --all-files`.

- Fixed `liferaft-makedumpfile-180` (P1 bug discovered during live bare-metal ThinkPad T490s `6.18.65-talos` `sysrq c` crash drill with `home-lab` `t14`):
  - Replaced Debian Trixie's `makedumpfile 1.7.6` (which predates Linux 6.12–6.18 upper-byte `page_type` / `PAGE_BUDDY_MAPCOUNT_VALUE=-268435456` filtering) with upstream `makedumpfile 1.8.0` built dynamically with `LINKTYPE=dynamic USEZSTD=on USELZO=on` in `tools/builder/Dockerfile` (`x86_64` and `aarch64`); QEMU `6.12.18-talos` Tier 2 dump size immediately dropped 2.7x (`294.5 MB` -> `108.8 MB`).
  - Cached the Tier 1 `Tier1CrashResponse` (`crash_id`) on `CrashUploadController` so Tier 2 retries never duplicate `POST /v1/crashes` or VictoriaLogs batches, and added `UploadError` permanent-status classification (`400`/`401`/`403`/`404`/`413`/`415`/`422`) so retries stop immediately on permanent rejections (while killing/reaping `makedumpfile` cleanly).
  - Kept `GET /v1/status` lightweight by omitting `vmcore_dmesg` and `vmcoreinfo` from `status.crash_report` while preserving them in full on `GET /v1/diagnostics/crash` and `GET /v1/crash`.
  - Verified with `make verify INTENT=liferaft-makedumpfile-180` (R1 PASS), `make test-qemu-crash-generic ARCH=aarch64 CRASHKERNEL=256M` (PASS), `pre-commit run --all-files`, and rebuilt `build/x86_64/liferaft-baremetal-prod.efi` (`39,479,296` B, `sha256: 67d6a64b...`, embedded `makedumpfile 1.8.0` verified directly from `.initrd`) and `build/x86_64/liferaft-baremetal-dev.efi` (`40,299,008` B, `sha256: 718f4d1b...`).

- Completed `liferaft-crash-upload` (all 4 children: `-context`, `-uki`, `-agent`, `-qemu-test`; plan: [2026-12-17-crash-upload-and-autonotify.md](plans/2026-12-17-crash-upload-and-autonotify.md)): implemented end-to-end two-tier crash capture and streaming upload to `liferaft-crash-analyzer` v0.1.1 within the `512M` `crashkernel` RAM budget:
  - Enriched `DefaultCrashContext` (`kernel_release`, `kernel_version`, and `/liferaft-boot-meta.json` `host`/`target`/`mac`) and added ESP crash-collector config keys (`LIFERAFT_NODE_NAME`, `LIFERAFT_CRASH_COLLECTOR_URL`, `/liferaft/crash-collector.token` secret file, `/liferaft/crash-collector-ca.crt`, `LIFERAFT_CRASH_UPLOAD_TIER2`, `LIFERAFT_CRASH_AUTO_REBOOT`, `LIFERAFT_CRASH_AUTO_REBOOT_DELAY_SECS`, `LIFERAFT_CRASH_MAX_HOLD_SECS`).
  - Bundled `makedumpfile` + libs in `liferaft-builder:{x86_64,aarch64}` and `scripts/build-uki.sh` with an automated unpacked-initramfs size budget check (`31 MiB <= 128 MiB` qemu, `82 MiB <= 160 MiB` `x86_64` baremetal).
  - Implemented pure-Rust ELF64 `PT_NOTE` `VMCOREINFO` extraction and bounded `pstore` read/drain (`crates/liferaft-core/src/crash.rs`), `webpki-roots` + custom CA TLS client, `makedumpfile --dump-dmesg`, background Tier 1 + zero-disk streaming `makedumpfile -d 31 -z -F` SHA-256 Tier 2 uploader, `mode=normal` pstore harvest, bounded auto-reboot with `recommendedAction: "hold"` + `POST /v1/boot/hold` cancellation (`crates/liferaft-agent/src/crash.rs`), `GET /v1/crash`, `POST /v1/crash/upload`, and updated `GET /v1/diagnostics/crash`, `GET /v1/status`, `/v1/capabilities`, and `api/v1/openapi.yaml`.
  - Added `tools/qemu/mock-crash-collector.py` and extended `scripts/test-qemu-crashkernel.sh`; verified `make test-qemu-crash-generic ARCH=aarch64 CRASHKERNEL=256M` PASS (18 s; 1.95 GiB `/proc/vmcore` streamed into `294,536,841` B flattened dump in 3 s with verified SHA-256 commit and zero token leakage), `make verify INTENT=liferaft-crash-upload` (R1 PASS, `65.45%` coverage, also updating `scripts/coverage.sh` to match `rustc`'s LLVM major version), and `pre-commit run --all-files`.
  - Built `build/x86_64/liferaft-baremetal-prod.efi` (`39,476,224` B, `sha256: 3aa652fc...`) and `build/x86_64/liferaft-baremetal-dev.efi` (`40,296,960` B, `sha256: ad3e4410...`) for the live ThinkPad T490s `sysrq` crash drill with `home-lab` (`t14`).

- Fixed `liferaft-arm64-kexec-screen-info` (P1 bug from Phase 7 live DGX Spark GB10 `spark-f65e` Talos v1.14.7 `kexec_file_load` bring-up with `home-lab` `t14`): patched `drivers/firmware/efi/efi-init.c:init_screen_info()` in `scripts/build-arm64-kernel.sh` to remove `memset(si, 0, sizeof(*si));` so `LINUX_EFI_SCREEN_INFO_TABLE_GUID` (allocated in `EFI_ACPI_RECLAIM_MEMORY` by `libstub/screen_info.c`) survives `arm64` `SYS_kexec_file_load`, and disabled `CONFIG_LOCALVERSION_AUTO` + passed `LOCALVERSION=""` so `kver` remains cleanly `6.18.68-liferaft-arm64`. Rebuilt `build/aarch64/liferaft-baremetal-dev.efi` (`37,378,560` B, `sha256: fdfd2649...`) and `build/aarch64/liferaft-baremetal-prod.efi` (`36,525,056` B, `sha256: f34da6a6...`); verified in QEMU `aarch64` `-device ramfb` (`earlycon=efifb` + `simpledrm` `fb0: simpledrmdrmfb`) AND **live on physical DGX Spark GB10 (`spark-f65e`)**: rendered live HDMI `earlycon=efifb` + `simpledrm` on first boot, immediately exposing the 6.5 min in-kernel `IP-Config` `ip=::::spark-f65e::dhcp` retry on `bond0` (`CONFIG_R8169=m`), and completed end-to-end bare-metal provisioning of `spark-f65e` into `homelab` running Talos `v1.14.7` (`6.18.65-talos arm64`, 20 CPUs, 128 GiB RAM, `nvidia.com/gpu: 1`, `nonfree-kmod-nvidia-lts=580.196.07`, Cilium up).

- Fixed `liferaft-xhci-plat-hcd` (P1 bug from live DGX Spark GB10 `spark-f65e` Phase 7 bring-up with `home-lab` `t14`): confirmed `6.18.68-liferaft-arm64` booted first try on physical GB10 (`r8169` RTL8127A 2.5GbE, dual `mlx5_core` CX-7 200GbE, `/dev/nvme0n1` 3.7 TiB, 20 CPUs, 132.3 GB RAM, ACPI/UEFI, `kexecSupported=true`), and fixed missing ACPI USB root-hub driver (`acpi:NVDA8000:PNP0D15:` / `acpi:NVDA8001:PNP0D15:`) by pinning `CONFIG_USB_XHCI_PLATFORM=m` + `PNP0D15` `modinfo` check in `scripts/build-arm64-kernel.sh` and bundling/loading `xhci_plat_hcd` in `BM_MODS` and `/sbin/init-modules.sh` (`scripts/build-uki.sh`). Rebuilt `build/aarch64/liferaft-baremetal-dev.efi` (`37,378,048` B, `sha256: 001dc4a6...`) and `build/aarch64/liferaft-baremetal-prod.efi` (`36,525,056` B, `sha256: 51a9bba5...`); verified embedded `xhci-plat-hcd.ko` + `sbin/init-modules.sh`, `scripts/test-qemu-usb-preflight.sh aarch64` (PASS), `make verify INTENT=liferaft-xhci-plat-hcd` (R1 PASS), and `pre-commit run --all-files`.

- Completed `liferaft-spark-arm64-uki` (plan: [2026-12-14-spark-arm64-uki.md](plans/2026-12-14-spark-arm64-uki.md)): built custom upstream Linux `v6.18.68` LTS generic `arm64` UEFI+ACPI bare-metal kernel (`scripts/build-arm64-kernel.sh` -> `.cache/arm64-generic/`, `make build-arm64-kernel`) enforcing `CONFIG_ARM64_4K_PAGES=y`, `CONFIG_ARM64_VA_BITS=48` (no `LPA2`), `CONFIG_KEXEC_FILE=y`, `CONFIG_CRASH_DUMP=y`, `CONFIG_PROC_VMCORE=y`, `CONFIG_ACPI=y`, `CONFIG_ARM_SMMU_V3=y`, `CONFIG_REALTEK_PHY=m`, `CONFIG_R8169=m` (PCI `10ec:8127` RTL8127 + `rtl_nic/rtl8127a-1.fw`), and `CONFIG_MLX5_CORE=m` (`CONFIG_MLX5_CORE_EN=y` ConnectX-7). Upgraded `tools/builder/Dockerfile` to install `firmware-realtek` (`20260916-1~bpo13+1`) from `trixie-backports` with build-time `rtl8127a-1.fw` verification on both `aarch64` and `x86_64`. Fixed `scripts/build-uki.sh` so `ARCH=aarch64 BOARD=generic TARGET=baremetal` uses `.cache/arm64-generic/` instead of Talos v1.9.5's monolithic 6.12 kernel and added `mlx5_core` + `mt7925e` to `BM_MODS` and `init-modules.sh`. Built `build/aarch64/liferaft-baremetal-dev.efi` (`37,375,488` B, `sha256: 6b244536...`), `build/aarch64/liferaft-baremetal-prod.efi` (`36,520,448` B, `sha256: 9516eeb3...`), and `--discover` USB image (`build/aarch64/liferaft-usb-dev.img`, `sha256: d50e4010...`). Verified via `scripts/test-qemu-usb-preflight.sh aarch64` (Cases A/B/C PASS), `scripts/test-qemu-usb-install.sh aarch64` (Phase 1+2 prod mTLS NVMe cold-boot PASS), live ACPI `SYS_kexec_file_load` (`QEMU_ACCEL=tcg ./scripts/test-qemu-kexec.sh generic aarch64` PASS in 17s), `make verify INTENT=liferaft-spark-arm64-uki` (R1 pass), and `pre-commit run --all-files`.

- Completed `liferaft-usb-preflight` (plan: [2026-12-13-usb-preflight-and-discovery.md](plans/2026-12-13-usb-preflight-and-discovery.md)): implemented pure-Rust passive hardware/platform discovery & pre-flight evaluation engine (`crates/liferaft-core/src/preflight.rs`), USB runtime config keys (`LIFERAFT_USB_MODE`, `LIFERAFT_USB_PREFLIGHT_NET`, `LIFERAFT_PREFLIGHT_PROBE_URL` in `crates/liferaft-core/src/esp.rs`), reordered `liferaft-agent` USB boot so network + SNTP + pre-flight run before destructive flashing (fail-closed `USB_PREFLIGHT_BLOCKED` on missing network/probe/target), non-destructive `usb-discovery` mode with distinct `LIFERAFT HARDWARE DISCOVERY [NON-DESTRUCTIVE — READ-ONLY]` console banner + inventory summary, `GET /v1/diagnostics/hardware` (`role: readonly`, OpenAPI 3.1 + `/v1/capabilities` updated), USB builder flags (`--mode`, `--discover`, `--preflight-net`, `--skip-preflight-net`, `--preflight-probe-url`), and QEMU UEFI E2E suite `scripts/test-qemu-usb-preflight.sh` (`make test-qemu-usb-preflight`). Verified via `make verify INTENT=liferaft-usb-preflight` (R1 accepted), `pre-commit run --all-files`, `scripts/test-qemu-usb-preflight.sh x86_64` (Cases A/B/C PASS), and `scripts/test-qemu-usb-install.sh x86_64` (Phase 1+2 prod mTLS regression PASS). Filed follow-on `liferaft-spark-arm64-uki` for DGX Spark GB10 `aarch64` kernel (`r8169` RTL8127 `10ec:8127`) & `mlx5_core` support.

- Fixed `liferaft-r8169-realtek-phy` (follow-up from live `ms-a2-02` boot with `home-lab` `t14`): explicitly bundled and loaded `realtek` MDIO PHY driver before `r8169` in `scripts/build-uki.sh`, bumped normal wired & USB `carrier_steps` to `24` (6.0 s, breaking early once any port asserts carrier) in `crates/liferaft-agent/src/network.rs` (`wired_carrier_wait_steps()` + unit test) so 2.5GbE RTL8125 autonegotiation finishes before selecting `wired[0]` on multi-NIC hosts, and rebuilt `build/x86_64/liferaft-baremetal-prod.efi` (`37,293,568` B, `sha256: ab233634...`). Verified via `make verify INTENT=liferaft-r8169-realtek-phy` (R1 accepted), `pre-commit run --all-files`, and live physical boot on `ms-a2-02` (AMD Ryzen 9 9955HX Minisforum MS-A2): zero panic, selected `eth3` (Realtek RTL8125 2.5GbE, `38:05:25:3a:54:13`, `192.168.10.150`), passed prod mTLS + port 22 refused + 3-tier OU RBAC + storage inspect, and probed mgmt Smee (`.244:7080 -> HTTP 403`).

- Fixed `liferaft-pid1-stdio-eio` (P1 bug reported by `home-lab` `t14` on Minisforum MS-A2 `ms-a2-02`): added `ensure_safe_pid1_stdio()` + non-panicking `write_lossy()` `println!`/`eprintln!` wrappers in `liferaft-core`, `liferaft-agent`, and `liferaft-crashloader` with probed healthy-serial mirroring, swapped `x86_64` bare-metal cmdline to `console=ttyS0,115200 console=tty0`, and bundled `i40e` + `firmware-realtek` `rtl_nic/*.fw*` (`rtl8125*`) in `build/x86_64/liferaft-baremetal-prod.efi` (`37,293,568` B, `sha256: a15b32ac...`). Verified via `make verify INTENT=liferaft-pid1-stdio-eio` (R1 accepted) and live `x86_64` QEMU OVMF USB+NVMe mTLS E2E (`scripts/test-qemu-usb-install.sh x86_64`).

- Completed `liferaft-uki-upgrade` (plan: [2026-12-11-uki-upgrade.md](plans/2026-12-11-uki-upgrade.md), runbook: [uki-upgrade.md](runbooks/uki-upgrade.md)): implemented PE machine-arch & profile validation (`crates/liferaft-core/src/uki.rs`), shared Ed25519/SHA-256-verified ESP upgrade/rollback engine (`crates/liferaft-core/src/uki_upgrade.rs`, strictly confined to Partition 1 ESP with backups under `/liferaft/backups/uki/` outside `EFI/Linux/`, RPi 5 3-path vs `systemd-boot` auto-detection, atomic `.new`+`fsync`+readback+`rename`, auto-rollback, and idempotent `already-current`), static musl CLI (`crates/liferaft-uki-upgrade` + `tools/upgrader/Containerfile` + `scripts/build-upgrader.sh`), and `OU=admin` mTLS endpoints (`POST /v1/uki/upgrade`, `POST /v1/uki/rollback`, `api/v1/schemas/uki-release.v1alpha1.schema.json`, OpenAPI 3.1.0, and contract tests). Verified via `make verify INTENT=liferaft-uki-upgrade` (R1 accepted, `64.25%` workspace coverage), `pre-commit run --all-files`, `make test-qemu-uki-upgrade ARCH=aarch64`, and live physical fleet rollout across both `talos-lab` bare-metal nodes with `home-lab` (`t14`, `f4ab9d6`):
  - `rpi5-cp-01` (`192.168.10.127`, `arm64`): zero-downtime `FROM scratch` Talos Kubernetes Job (`git.gocy.org/internal/liferaft-uki-upgrade:0.1.0-20261211`) verified Ed25519 signature against `/liferaft/pki/boot-signing.pub`, backed up all 3 previous UKIs, atomically swapped all 3 paths to `liferaft-rpi5-prod.efi` (`24,143,872` B, `sha256: 6f530e88...`), returned `already-current` on second pass (21.7 s total), and cold-rebooted hands-free into `6.18.65-talos` (`kexec_crash_loaded=1`, `512M`).
  - `thinkpad-t490s` (`192.168.10.28`, `amd64`): zero-wipe cutover from legacy `soft-bmc@3de7cd5` to `liferaft-baremetal-prod.efi` (`36,964,864` B, `6.12.121+deb13-amd64`, `sha256: b8b38f71...`) preserving `systemd-boot`, updating `loader/loader.conf` (`default liferaft-*.efi`), removing `EFI/Linux/soft-bmc-baremetal-dev.efi` with backup, staging `cert-manager` PKI + `LIFERAFT-BOOT` (`liferaft.io/v1alpha1`, `crashkernel=512M`), and verifying live HTTPS+mTLS OU RBAC + live `OU=admin` `POST /v1/uki/upgrade` (`200 already-current`) and hands-free cold boot back to `talos-lab` `Ready`.

- Completed `liferaft-rpi5-prod-uki` (plan: [2026-12-11-rpi5-prod-uki.md](plans/2026-12-11-rpi5-prod-uki.md)): implemented two-layer RTC-less clock hardening (`set_realtime_clock()` in `crates/liferaft-core/src/sys.rs`, optional `LIFERAFT_NTP_SERVERS` in `crates/liferaft-core/src/esp.rs`, pure-Rust RFC 4330 SNTPv4 client in `crates/liferaft-agent/src/time.rs`, and `MonotonicFloorTimeProvider` parsing `node.crt` `notBefore` in `crates/liferaft-agent/src/tls.rs`). Verified via `make verify` (`factory-gate` R1), `make test-qemu-prod-mtls ARCH=aarch64`, and `make test-qemu-bootloader ARCH=aarch64`. Built generic `build/aarch64/liferaft-rpi5-prod.efi` (`24,104,448` B, `sha256: 3664c14d...`, `6.18.67-v8-4k+`, zero `dropbear`/SSH, zero embedded PKI, `LIFERAFT_WAIT=0`) and completed live Option A cutover on physical `rpi5-cp-01` with `home-lab` (`t14`) GitOps `cert-manager` PKI (`728f4ac`): verified `:22` refused, plaintext HTTP and unauthenticated HTTPS rejected, HTTPS+mTLS OU RBAC (`readonly`/`bmc-automation`/`admin`), live SNTPv4 sync (`162.159.200.1:123` -> real 2026 time from 1970 RTC boot), hands-free `OU=bmc-automation` mTLS reboot -> Smee `403` -> `LIFERAFT-BOOT` -> `6.18.65-talos` (`EFI v2.11`, `SMBIOS 3.7.0`, `KASLR enabled`, `kexec_crash_loaded=1` armed with `liferaft-rpi5-prod.efi`), and 100% healthy `talos-lab`. Documented `CONFIG_KEXEC_SIG` / `LOCKDOWN_KEXEC` PE signing behavior in [doc/architecture/arm64-kexec-and-fdt.md](architecture/arm64-kexec-and-fdt.md).

- Completed `liferaft-arm64-kexec-uefi-smbios` and `liferaft-arm64-fdt-kaslr-seed` (plan: [2026-12-11-arm64-kexec-uefi-smbios-and-kaslr.md](plans/2026-12-11-arm64-kexec-uefi-smbios-and-kaslr.md)): implemented validated all-or-nothing `/chosen/linux,uefi-*` + `smbios3-entrypoint` preservation in `crates/liferaft-core/src/fdt.rs`, page-aligned UEFI/SMBIOS range subtraction from `free_ram` in `crates/liferaft-core/src/kexec.rs`, and fresh `/dev/urandom` `kaslr-seed` (8 B), `rng-seed` (128 B), and `linux,booted-from-kexec` injection on every `arm64` `SYS_kexec_load`. Verified via `make verify`, `make test-qemu-bootloader ARCH=aarch64`, and live physical RPi 5 `6.18.65-talos` with `home-lab` (`t14`): `EFI v2.11 by Das U-Boot`, `SMBIOS 3.7.0`, `/sys/firmware/dmi/tables` populated (`301B` + `24B`), `talosctl get systeminformations` populated (`raspberrypi` / `Raspberry Pi 5 Model B Rev 1.1` / serial `5001999971e91046`), `KASLR enabled`, `random: crng init done`, zero `hardware.SystemInfoController` `/dev/mem` errors, full 16 GiB RAM, and `kexec_crash_loaded=1` (`512M`).

- Completed `liferaft-rpi5-talos-crash-drill` (report: [2026-12-11-rpi5-talos-crash-drill.md](development/2026-12-11-rpi5-talos-crash-drill.md), plan: [2026-12-11-rpi5-crashkernel-rp1-nexus.md](plans/2026-12-11-rpi5-crashkernel-rp1-nexus.md)): upgraded the RPi 5 UKI kernel to `rpi-6.18.y` (`6.18.67-v8-4k+`) with dual `CONFIG_MFD_RP1=y` + `CONFIG_MISC_RP1=y` runtime `rp1_nexus` DT handoff + kdump NULL guards and `liferaft-crashloader` `adjust_cmdline_for_dtb()` (`clk_ignore_unused`), passing the live physical RPi 5 `6.18.65-talos` `sysrq c` crash drill end-to-end (13.5 s boot into crash mode, `16,713,920,512`-byte valid ELF64 `/proc/vmcore`, `:8443` API + SSH, zero ESP writes, and hands-free `POST :8443/v1/power/reset` recovery to healthy `talos-lab`).

- Completed `liferaft-eng-baseline` (`961195b`, plan: [2026-12-11-ai-assisted-engineering-integration.md](plans/2026-12-11-ai-assisted-engineering-integration.md)) and `liferaft-refine` (all 6 subtasks, plan: [2026-12-11-codebase-audit-and-refinement.md](plans/2026-12-11-codebase-audit-and-refinement.md)):
  - Integrated `factory-gate` `v0.2.0` (`AGENTS.engineering.md`, `THREAT_MODEL.md`, `mise.toml`, `gate.toml`, `policy.toml` with `55.0%` floor, `scripts/coverage.sh`, `scripts/run-factory-gate.sh`, `factory_gate_suite.rs`, `ci/{Containerfile,container-prepare.sh,verify-isolated.sh}`, `.forgejo/workflows/ci.yml`).
  - Synced `dtb` OpenAPI/JSON schemas and swapped deprecated `serde_yaml` to `serde_yaml_ng` (`df5b1d4`), extracted `scripts/lib/qemu-common.sh` + pinned builder Rust (`7cae0fb`), split 5,524-line `liferaft-agent/src/main.rs` into focused modules (`13b1285`), decomposed oversized `liferaft-core` storage/bootstrap/iPXE functions (`08c745e`, zero `too_many_arguments` allows remaining), consolidated Linux syscalls in `crates/liferaft-core/src/sys.rs` with workspace `undocumented_unsafe_blocks = "deny"` and poison-safe `lock_or_recover` across all 38 PID 1 mutex locks (`8142d1e`), and closed CodeGraph test gaps (118/118 passing tests, workspace coverage `58.72%` -> `62.50%` lines / `61.7%` Linux container `R2`, baseline recorded in [doc/benchmarks/2026-12-11-coverage-baseline.md](benchmarks/2026-12-11-coverage-baseline.md)).
  - Verified with `make verify` (`R1`), isolated Linux container `R2` (including seeded-defect falsification probe), and all 4 `aarch64` QEMU UEFI E2E suites (`test-qemu-bootloader`, `test-qemu-prod-mtls`, `test-qemu-lvm`, `test-qemu-crash-generic`).

- Completed `liferaft-per-target-dtb` and `liferaft-rpi5-talos-kexec` (all children: `-sources`, `-pcie-rp1`, `-console`, `-cleanup`) on physical 16 GiB Raspberry Pi 5 (BCM2712 D0), booting upstream **Talos v1.14.7 (`6.18.65-talos`)** end-to-end with live GPIO 14/15 `ttyAMA0` console and hands-free Gate 5 production reboot (~33 s cold U-Boot -> Smee `403` -> verified `LIFERAFT-BOOT` local fallback -> `machine is running and ready`):
  - Added optional `dtb` to `liferaft.io/v1alpha1` `BootTargetManifest` and `POST /v1/boot/kexec`, pure-Rust live FDT board-property merge (`crates/liferaft-core/src/fdt.rs`) with `#address-cells`/`#size-cells` translation for `/memory*` + `/reserved-memory`, enabled PCIe/RP1 UART propagation, and factory Ethernet MAC preservation.
  - Replaced `kexec-tools` on `aarch64` with native Rust `SYS_kexec_load` + 48-byte bare-metal trampoline and `/proc/iomem` hole planning (`crates/liferaft-core/src/kexec.rs`, `9c5277d`).
  - Solved upstream `6.18.x` RP1 `ttyAMA0` serial console automatically: `patch_rp1_uart_for_upstream_sbsa()` rewrites `arm,primecell` / `arm,pl011-axi` / `arm,pl011` under `rp1_nexus` to `arm,sbsa-uart` (`current-speed = <115200>`), and `adjust_cmdline_for_dtb()` drops earlier conflicting `console=ttyAMA*` tokens (avoiding `serial_core.c:2608` `amba_console` lockout) and appends `clk_ignore_unused` (`4ff4c81`, 91/91 unit tests passing).
  - Verified Run #8C-2 (combined live `ttyAMA0` console + Talos `rpi5-worker-01` `:50000` + `kubelet` healthy + `liferaft-preinit` crashloader armed in the same boot) and documented the full working architecture in [doc/architecture/arm64-kexec-and-fdt.md](architecture/arm64-kexec-and-fdt.md) and [doc/development/2026-12-10-rpi5-talos-kexec-investigation.md](development/2026-12-10-rpi5-talos-kexec-investigation.md).
  - Investigated the benign periodic Talos `hardware.SystemInfoController` (`open /dev/mem: no such file or directory`) log against `external/talos`, `external/linux-6.18.65`, and `go-smbios`, and filed `liferaft-arm64-kexec-uefi-smbios` to track preserving `/chosen/linux,uefi-*` across `arm64` `SYS_kexec_load`.

- Completed `liferaft-arch-arm64` (and child tickets `liferaft-rpi5-console-wifi`, `liferaft-rpi5-nvme-bootstrap`, `liferaft-rpi5-uboot-nvme`, `liferaft-rpi5-hw-gates`, `liferaft-rpi5-docs-adr`) verified live on a physical 16 GiB Raspberry Pi 5 (BCM2712 D0) + 52Pi P33 M.2 NVMe HAT (Lexar NM620 1TB):
  - Patched upstream U-Boot `v2026.10` (`tools/builder/patch-uboot-rpi5.py`) to skip internal RP1 PCIe (`pcie@1000120000`), inherit BCM2712 inbound `dma-ranges` onto NVMe PCI endpoints and `UCLASS_BLK` I/O queues (fixing `err=-110`), and mirror console output to RP1 `UART0` (`0x1c00030000`).
  - Extended `liferaft-core` (`esp.rs`, `bootstrap.rs`) and `liferaft-agent` for microSD (`Mmc`) -> NVMe (`Nvme`) auto-install with SHA-256 verification of all 380 ESP + RPi 5 firmware files, proving **SD-less NVMe cold boot** with microSD removed.
  - Dropped RPi 5 Wi-Fi bundling (UKI `31.4 MiB` -> `22.4 MiB`), fixed `ttyAMA0` console + `-v8-4k` localversion, and booted RPi 5 UKIs with `nr_cpus=1` to bypass stock EEPROM BL31 PSCI `CPU_OFF` so `SYS_kexec_file_load` boots targets with **4/4 CPUs (`ONLINE_CPUS=0-3`)**.
  - Patched `drivers/mfd/rp1.c` (`tools/builder/patch-kernel-rpi5.py`) to NULL-guard `rp1->pcie_irqds[hwirq]` in `machine_crash_shutdown()`, and verified zero-touch `liferaft-preinit` + `KEXEC_FILE_ON_CRASH` inside `crashkernel=512M` recovering in 12 s into `boot_mode=crash` with a valid 15.5 GiB ELF `/proc/vmcore`, live `:8443` + dev SSH, and clean 10 s `POST /v1/power/reset`.
  - Published [doc/development/2026-12-10-rpi5-uefi-spike.md](development/2026-12-10-rpi5-uefi-spike.md) and accepted [ADR-0003](decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md).

- Completed `liferaft-crash-net-esp` (verified live on bare-metal ThinkPad T490s `x86_64`):
  - In `liferaft.mode=crash`, kept `boot_media = BootMediaStatus::CrashRecovery` (hard-blocking all storage and ESP writes) while resolving the ESP read-only via `resolve_readonly_config_esp()` / `detect_booted_esp_with_retry(20, 250)` so Wi-Fi credentials, SSH `authorized_keys`, mTLS PKI, and `config.env` still load in crash recovery.
  - Added `discover_wired_ifaces_with_carrier()` so `configure_network()` re-scans `list_wired_ifaces()` on every carrier-wait tick and brings up late-arriving USB Ethernet NICs (e.g. RTL8153 after `reset_devices`), enabled `5s` background network retry in crash mode, and stopped falling back to QEMU SLIRP `10.0.2.15/24` when no wired NIC has carrier.
  - Added unit tests (`78/78` passing), verified `make test-qemu-crash-generic ARCH=x86_64 CRASHKERNEL=192M` (`ESP_CONFIG_LOADED` + `mode=crash booted_disk=unknown`), and proved full bare-metal Gate 3 panic recovery on ThinkPad T490s with `crashkernel=384M` (`12s` panic -> `GET :8443/v1/status` `boot_mode=crash`, `ssh_mode=key-only`, USB-C RTL8153 `192.168.10.28`, Intel AX200 initialized, `16.6 GB` valid ELF `/proc/vmcore`, `45s` hold without auto-boot, clean `POST /v1/power/reset` recovery).
  - Documented the empirical bare-metal `crashkernel=384M` sizing requirement for `TARGET=baremetal` UKIs (`37.8 MiB`, `74.54 MiB` unpacked initrd vs Linux 50% tmpfs rootfs cap) in [doc/development/2026-12-07-crashkernel-spike.md](development/2026-12-07-crashkernel-spike.md).

- Completed `liferaft-bootloader` (see
  [doc/plans/2026-12-09-bootloader-smee-pull-and-countdown.md](plans/2026-12-09-bootloader-smee-pull-and-countdown.md)):
  - Added atomic persistent ESP boot config (`/liferaft/boot-config.json`,
    `liferaft-core::boot_config`) storing `defaultTarget`, optional one-shot
    `nextBoot`, and `autoBootTimeoutSecs` (default `30`, `0` = immediate,
    `null` = hold indefinitely, max `3600`), plus `${mac}` and `${arch}`
    URL template expansion.
  - Added fast bounded Smee probe (`4s` connect, `5s` read, max 2 attempts,
    instant 0-retry on HTTP `403`/`404` and `#!ipxe exit`) separate from
    the `600s` kernel/initrd downloader, implementing the Phase 1.1 decision
    matrix: HTTP `200` -> immediate `0s` iPXE `kexec`; HTTP `403`/`404`
    or `#!ipxe exit` -> immediate `0s` verified local `LIFERAFT-BOOT`
    `kexec`; Smee unreachable or standalone local -> non-blocking countdown
    (interruptible via `POST /v1/boot/hold`) with live `GET /v1/boot/status`
    and `/dev/tty0` updates; crash recovery -> always hold.
  - Added REST endpoints & RBAC: `GET /v1/boot/config` (`readonly`),
    `PUT /v1/boot/config` (`admin`), `GET /v1/boot/targets` (`readonly`),
    `POST /v1/boot/hold` (`bmc-automation`), `POST /v1/power/reset`
    (`bmc-automation`), optional `updateBootConfig: true` on
    `POST /v1/boot/target/stage`, and updated `/v1/capabilities` and
    `api/v1/openapi.yaml`.
  - Verified with `cargo fmt`, `cargo clippy -D warnings`, 76/76 workspace
    unit tests, live QEMU UEFI E2E (`scripts/test-qemu-bootloader.sh`) on
    both `aarch64` and `x86_64`, and rebuilt `x86_64` bare-metal dev UKI.

- Completed `liferaft-usb-autoflash` (see
  [doc/plans/2026-12-09-usb-auto-installer-and-distinct-consoles.md](plans/2026-12-09-usb-auto-installer-and-distinct-consoles.md)):
  - Made USB boot a destructive self-installer by design: immediately detects
    the internal target drive (auto-selecting a single internal non-USB disk or
    honoring `LIFERAFT_INSTALL_DISK`, failing closed on 0 or >1 ambiguous
    disks), zaps existing partition headers/GPT, creates Partition 1 FAT32 ESP,
    copies & SHA-256-verifies `systemd-boot`, UKI, runtime `config.env`,
    `authorized_keys`, `wifi.env`, and `pki/*`, and auto-reboots into the
    installed internal NVMe ESP.
  - Added build-time feature gate `LIFERAFT_USB_INSTALL_GUARD` (`1` default =
    destructive warning screen waiting for Enter on `tty0` or serial; `0` =
    unattended auto-flash after countdown).
  - Separated console screens across `/dev/tty0` + serial:
    `LIFERAFT USB INSTALLER [DESTRUCTIVE]` vs
    `LIFERAFT READY [INTERNAL ESP — PROTECTED]` vs
    `LIFERAFT CRASH RECOVERY`, and switched banner disk enumeration to fast
    `/sys/block` reads before serving HTTP.
  - Removed redundant `POST /v1/bootstrap/install` endpoint, capability flag,
    and OpenAPI/fixture entries.
  - Verified with 68/68 workspace unit tests, `clippy -D warnings`, and live
    `x86_64` OVMF QEMU UEFI E2E for both `guard=0` prod mTLS
    (`test-qemu-usb-install.sh`) and `guard=1` guarded dev Enter prompt +
    NVMe cold boot + SSH + Wi-Fi + iPXE `kexec` (`test-qemu-usb.sh`).
- Completed bare-metal Wi-Fi crypto module fix (`e588b7a`) and cross-platform
  USB flash/verify helper (`scripts/flash-usb.sh`, `d618332`): bundled
  Debian `6.12` mac80211 crypto modules (`ccm`, `cmac`, `gcm`, `seqiv`,
  `aesni_intel`, etc.), added `sae_pwe=2` + `WPA-PSK-SHA256`, and verified
  real bare-metal UEFI Wi-Fi association, DHCP, key-only SSH, and REST API on
  physical `x86_64` hardware.

- Completed all three stages of
  [doc/plans/2026-12-08-boot-target-usb-install-and-api-contract.md](plans/2026-12-08-boot-target-usb-install-and-api-contract.md)
  (`liferaft-boot-target`, `liferaft-usb-install`, and `liferaft-api-contract`):
  - **Verified local boot target & strict `kexec` (`liferaft-boot-target`, `e43818b`):**
    strict `POST /v1/boot/kexec` JSON validation (`deny_unknown_fields`,
    explicit `{"useDefaultIpxeUrl": true}`, HTTP `409 Conflict` guard for
    concurrent boots), streaming HTTP downloads (15s connect, 60s stall,
    configurable overall deadline, 512 MiB cap) with live byte progress on
    `GET /v1/boot/status` and `GET /v1/status`, ESP-immutable verified local
    boot target (`liferaft-core::boot_target`), `POST /v1/boot/target/stage`
    (preview -> `confirm=true` + `state_digest`), and offline local-boot
    fallback. Verified E2E via `make test-qemu-boot-target ARCH=aarch64`.
  - **Prod USB PKI staging & USB-to-NVMe self-install (`liferaft-usb-install`, `033a810`):**
    bundled `/sbin/mkfs.vfat`, added `LIFERAFT_PKI_DIR` staging
    (`::/liferaft/pki/{ca.crt,node.crt,node.key}`) and prod missing-PKI
    fail-fast to `scripts/build-usb-image.sh`, and implemented
    `POST /v1/bootstrap/install` (preview `readonly`, confirm `admin` +
    digest binding + booted-USB/non-empty-disk/protected-VG guards + raw
    Partition 1 ESP SHA-256 attestation). Verified end-to-end on real `x86_64`
    OVMF QEMU UEFI via `make test-qemu-usb-install ARCH=x86_64` (including
    USB-detached cold boot from NVMe alone into `api_mode=https-mtls`) and
    `make test-qemu-usb ARCH=x86_64`.
  - **API concurrency, strict limits, typed errors & `v1` contract (`liferaft-api-contract`, `6c15a44`):**
    bounded concurrent worker threads (`MAX_CONCURRENT_API_CONNS=16`, HTTP
    `503 overloaded`), strict HTTP framing limits (64 KiB headers `431
    headers_too_large`, 256 KiB body `413 payload_too_large`, `400
    invalid_request` for chunked/malformed framing), standardized typed JSON
    error envelopes (`{code, error, details}`) across all routes, `GET
    /v1/healthz` and `GET /v1/capabilities`, and versioned contract artifacts
    in `api/v1/openapi.yaml`, `api/v1/schemas/*.schema.json`, and
    `api/v1/fixtures/` validated against Rust parsers (66/66 workspace tests
    passing plus live `make test-qemu-prod-mtls ARCH=aarch64`).

- Completed all five P1 storage safety & API mTLS hardening tickets
  (`liferaft-storage-passive`, `liferaft-storage-attest`,
  `liferaft-storage-ownership`, `liferaft-storage-write-intent`, and
  `liferaft-api-mtls`; see
  [doc/plans/2026-12-08-p1-storage-and-api-mtls-hardening.md](plans/2026-12-08-p1-storage-and-api-mtls-hardening.md)):
  pure-Rust `512e`/`4Kn` GPT + CRC32 validation, strictly passive `lvm --readonly`
  storage inspection, fail-closed `BootMediaIdentity` (`Proven`/`Ambiguous`/
  `Unknown`/`CrashRecovery`), Partition 1 ESP raw SHA-256 + `PARTUUID` +
  geometry attestation and kernel geometry verification after reread, strict
  `disk -> PV -> VG -> LV` ownership + server-side protected VG/partition
  policy + `#[serde(deny_unknown_fields)]` + symlink-safe OS marker writes,
  opt-in `POST /v1/storage/apply` (dry-run preview by default, `confirm=true`
  and `plan_digest`/`state_digest` binding with HTTP `409 Conflict` drift/lock
  protection), and `rustls` HTTPS + mTLS with RFC 5280 client certificate `OU`
  RBAC (`readonly`, `bmc-automation`, `admin`), fail-closed `prod` listener
  when PKI is absent, read-only default `dev` plaintext HTTP, and strict
  `404`/`405` routing. Verified with 49 unit tests and live QEMU UEFI E2E
  across `make test-qemu-prod-mtls`, `make test-qemu-lvm`, and
  `make test-qemu-usb` (`aarch64`).

- Completed `liferaft-usb-wifi`: added optional bare-metal Wi-Fi bootstrap
  stack (`wpa_supplicant v2.10`, `rfkill`, `wireless-regdb`, Wi-Fi kernel
  modules including `iwlwifi`/`iwlmvm`, and latest modern Intel/Broadcom
  Wi-Fi firmware) to `TARGET=baremetal` UKIs (`37.4 MiB` `x86_64`, leaving
  `TARGET=qemu` lean), gitignored `.secret/` + `LIFERAFT_WIFI_FILE`
  injection into `/liferaft/wifi.env`, wired-first Wi-Fi fallback with 15s
  background retry, and live QEMU UKI Wi-Fi payload + zero-PSK-leakage
  verification in `make test-qemu-usb ARCH=x86_64`.

- Completed `liferaft-usb-bootstrap`: built the `dd`-able bare-metal USB
  bootstrap image pipeline (`make build-usb ARCH=x86_64`, 520 MiB raw GPT with a
  512 MiB 4 KiB-cluster FAT32 ESP `LIFERAFT-USB`), bare-metal `TARGET=baremetal`
  UKI (`26.8 MiB` `x86_64` with `linux-image-amd64`, NVMe/SATA/USB storage,
  wired/USB-C NICs, `simpledrm`/`fbcon`, keyboard, GPU blacklist),
  `LoaderDevicePartUUID`-aware runtime `/liferaft/config.env` and key-only SSH
  `/liferaft/authorized_keys`, multi-NIC carrier-aware DHCP with background
  retry, `tty0` status banner, and HTTP `422` booted-USB wipe protection.
  Passed full automated QEMU UEFI E2E (`make test-qemu-usb ARCH=x86_64`) with
  virtual xHCI USB storage, blank 2 GiB NVMe, and Intel `e1000e` NIC (see
  [doc/runbooks/usb-bootstrap.md](runbooks/usb-bootstrap.md)).

- Completed `liferaft-arch-lvm`: implemented declarative YAML/JSON
  `StorageTemplate` engine (`liferaft-core::storage`), live GPT/LVM/FS
  inspector, pure reconciliation planner (ESP preservation, idempotency,
  shrink-before-extend ordering, XFS shrink rejection), and REST endpoints
  (`GET /v1/storage/inspect`, `POST /v1/storage/{plan,apply}`,
  `POST /v1/boot/kexec`) with LVM2/e2fsprogs/xfsprogs bundled into the UKI
  (`+3.6 MiB` `aarch64`, `+5.1 MiB` `x86_64`). Passed full QEMU UEFI E2E on
  both `aarch64` and `x86_64` for full-LVM generic Linux + OS positioning +
  resize/disk expansion, Talos v1.9.5 hybrid GPT+LVM compatibility, and
  crash-kernel RAM regression (see
  [doc/development/2026-12-07-lvm-storage-spike.md](development/2026-12-07-lvm-storage-spike.md)).

- Completed `liferaft-arch-crashkernel`: built pure-Rust UKI PE/COFF extractor,
  `newc` `cpio` overlay builder, GPT ESP discovery, `liferaft-crashloader`
  (including OS-agnostic PID 1 `rdinit=/liferaft-preinit` arming that works
  with unmodified upstream Talos despite `machined` dropping `CAP_SYS_BOOT`),
  and crash-aware `liferaft-agent` (`/v1/diagnostics/crash`). Passed full E2E
  panic-to-`liferaft` recovery on both generic Linux and Talos Linux v1.9.5
  across `aarch64` (`256M`/`192M`, 15-17s) and `x86_64` OVMF (`256M`/`128M`,
  20-43s) with valid ELF `/proc/vmcore`, live API, and dev SSH (see
  [doc/development/2026-12-07-crashkernel-spike.md](development/2026-12-07-crashkernel-spike.md)).

- Completed `liferaft-arch-kexec`: built Rust workspace (`liferaft-core` +
  `liferaft-agent`), containerized `ukify` + GPT ESP builder, and reusable
  **QEMU UEFI virtual target** (`aarch64` AAVMF + `x86_64` OVMF), passing E2E
  iPXE + `kexec_file_load` into both generic Linux and Talos Linux v1.9.5 on
  both architectures (see
  [doc/development/2026-12-06-qemu-kexec-spike.md](development/2026-12-06-qemu-kexec-spike.md)).

- Completed `liferaft-arch-control`: authored detailed architecture docs and
  Mermaid diagrams in [doc/architecture/system-overview.md](architecture/system-overview.md)
  and [doc/architecture/control-plane.md](architecture/control-plane.md) covering
  fleet topology, node lifecycle, provisioning/crash-recovery flows, Rust crate
  workspace, dev SSH vs prod REST API + `liferaft-ctl`, zero-dependency mTLS,
  UKI build pipeline, and crash-kernel RAM budget.

- Bootstrapped the `liferaft` repository (pre-commit hooks, `bd` issue
  tracking, LLM Wiki).
- Captured the founding vision in
  [doc/sources/2026-12-06-initial-vision.md](sources/2026-12-06-initial-vision.md)
  and architectural direction in
  [doc/sources/2026-12-06-architecture-direction.md](sources/2026-12-06-architecture-direction.md).
- Cloned and `codegraph`-indexed 10 similar open-source projects in gitignored
  `external/` and published code-verified findings in
  [doc/development/2026-12-06-ecosystem-analysis.md](development/2026-12-06-ecosystem-analysis.md).
- Drafted Proposed ADRs:
  [ADR-0001](decisions/ADR-0001-rust-implementation-and-access-profiles.md)
  (Rust + dev SSH / prod REST API & CLI client) and
  [ADR-0002](decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md)
  (EFI-only GRUB-less, OS-agnostic iPXE fronting, generic LVM partitioning).
- Updated Phase 0 epic `liferaft-arch` with six unblocked spike/design tasks.

## Blocked

Four open tasks are blocked inside their epics (see Open work above): 2 in `liferaft-controller` and 2 in `liferaft-crash-upload`. No external wait.

## Also landed, easy to miss

- Operator USB wrapper `scripts/build-usb.sh` (`make build-usb-img`) and
  [doc/runbooks/build-usb-image.md](runbooks/build-usb-image.md).

## Next Up

1. `liferaft-arch-capi` — CAPI + Tinkerbell + Talos BMC surface (the last Phase 0 design gap).
2. Promote proposed [ADR-0001](decisions/ADR-0001-rust-implementation-and-access-profiles.md) and [ADR-0002](decisions/ADR-0002-efi-only-grubless-os-agnostic-boot-and-lvm.md), then draft the Phase 1 plan. `liferaft-ctl` is still only a design crate in [control-plane.md](architecture/control-plane.md).

## Related

- [Goals](goals.md) · [Log](log.md) · [Index](index.md) · [Overview](overview.md)
