# Architecture: `arm64` / Raspberry Pi 5 End-to-End Boot, FDT Merge & Native `SYS_kexec_load`

## Purpose

This document explains the **current working `arm64` production boot architecture** on Raspberry Pi 5 (BCM2712 D0 + RP1 southbridge + NVMe HAT) — **how each stage works and why every mechanism exists**, from SPI EEPROM cold boot through `liferaft` UKI, Smee/local-fallback boot policy, pure-Rust Devicetree merging, native `SYS_kexec_load`, live GPIO 14/15 `ttyAMA0` serial console, and zero-touch `crashkernel=512M` arming into upstream **Talos Linux v1.14.7 (`6.18.65-talos`)**.

While the primary hardware reference is a 16 GiB Raspberry Pi 5 (`0xe04171`), the per-target DTB `kexec` pipeline (`liferaft-core::fdt` + `liferaft-core::kexec`) is designed for any `arm64` Devicetree board where the target OS kernel expects different DT bindings than `liferaft`'s own kernel.

---

## End-to-End Working Boot Flow

```mermaid
flowchart TB
    EEPROM["RPi 5 SPI EEPROM (stock)"] --> UBOOT["U-Boot v2026.10 UEFI (DMA/RP1 patches)"]
    UBOOT --> UKI["EFI/BOOT/BOOTAA64.EFI (liferaft UKI)"]
    UKI --> AGENT["liferaft-agent (rpi-6.18.y, 4K, nr_cpus=1)"]
    AGENT --> POLICY{"Smee allowPXE probe"}
    POLICY -- "HTTP 200 iPXE" --> FETCH["Fetch kernel + initrd + DTB"]
    POLICY -- "HTTP 403/404" --> LOCAL["Verify LIFERAFT-BOOT (Ed25519 + SHA-256)"]
    FETCH --> PREP["Merge FDT + RP1 SBSA + cmdline + preinit"]
    LOCAL --> PREP
    PREP --> KEXEC["Native arm64 SYS_kexec_load (48B stub)"]
    KEXEC --> TALOS["Talos v1.14.7 (6.18.65-talos, 4 CPUs)"]
    TALOS --> PREINIT["PID 1 /liferaft-preinit arms crashkernel=512M"]
    PREINIT --> READY["machined + kubelet Ready (live ttyAMA0)"]
    READY -. "kernel panic" .-> CRASH["liferaft crash mode (/proc/vmcore + :8443)"]
```

Measured hands-free cold boot time (Gate 5): **~33 s** from power-on / reset through U-Boot NVMe UEFI -> `liferaft` Smee `403` -> `LIFERAFT-BOOT` local fallback -> `6.18.65-talos` `machine is running and ready` (`kubelet` healthy, `192.168.10.127:50000` live, GPIO 14/15 `ttyAMA0` streaming, `kexec_crash_loaded=1` with `512M` reserved). Validated end-to-end in `home-lab` Phase 2 via full clean-wipe CAPT reprovisioning into a live mixed-arch CAPI/Talos control plane (`rpi5-cp-01`, VIP `192.168.10.250:6443`, `thinkpad-t490s` `amd64` worker).

---

## Stage-by-Stage: How It Works and Why

### 1. Cold Boot: Stock SPI EEPROM -> Patched U-Boot `v2026.10` UEFI -> NVMe ESP

- **How it works:** The stock Raspberry Pi 5 SPI EEPROM boots `u-boot.bin` from NVMe Partition 1 (`/dev/nvme0n1p1`, FAT32 ESP, provisioned once by the microSD bootstrap auto-installer and then run SD-less). U-Boot scans the external NVMe HAT (`pcie@1000110000`), mounts Partition 1, and launches `EFI/BOOT/BOOTAA64.EFI` (on the Pi 5 NVMe ESP, a direct copy of `liferaft-rpi5-<profile>.efi`; `EFI/Linux/liferaft-rpi5-dev.efi` and `EFI/Linux/liferaft-rpi5.efi` are kept in sync).
- **Why U-Boot needs `tools/builder/patch-uboot-rpi5.py`:**
  1. **Skip internal RP1 PCIe (`pcie@1000120000`):** Probing the RP1 southbridge inside U-Boot resets RP1 and kills the GPIO 14/15 serial console.
  2. **Inherit BCM2712 inbound `dma-ranges` (`0x10_0000_0000` offset):** Dynamically enumerated PCIe endpoints and `UCLASS_BLK` child devices lack DT nodes, so stock U-Boot `v2026.10` leaves `dma_size = 0` and NVMe Identify/I/O commands time out with `err=-110`. Inheriting the host bridge's inbound DMA window onto both `nvme_pci` and `nvme_blk` fixes NVMe reads cleanly.
  3. **RP1 `UART0` console mirroring:** Keeps firmware output visible on 40-pin GPIO pins 6/8/10 (`115200 8N1`).

### 2. First-Stage `liferaft` UKI (`rpi-6.18.y`, `4K`, `VA_BITS=48`, `nr_cpus=1`)

- **How it works:** `scripts/build-rpi5-artifacts.sh` compiles `raspberrypi/linux` (`rpi-6.18.y`, `6.18.67-v8-4k+`) with `CONFIG_ARM64_4K_PAGES=y`, `CONFIG_ARM64_VA_BITS_48=y`, `CONFIG_SUSPEND=y`, `CONFIG_KEXEC=y`, `CONFIG_KEXEC_FILE=y`, `CONFIG_CRASH_DUMP=y`, **both** `CONFIG_MFD_RP1=y` and `CONFIG_MISC_RP1=y`, and `tools/builder/patch-kernel-rpi5.py` (kdump NULL `pcie_irqd` guards across both RP1 drivers plus runtime `rp1_nexus` DT-topology handoff so cold U-Boot boots bind `mfd/rp1.c` while Talos `6.18` crash boots bind `rp1_pci.c`). `scripts/build-uki.sh` packages it with `liferaft-agent` and `liferaft-crashloader` into a ~`23.8 MiB` Ethernet-only Type #2 UKI (Wi-Fi omitted) with `nr_cpus=1` on its embedded cmdline.
- **Why each knob is required:**
  - **`4K` pages + `VA_BITS=48`:** Matches Talos `arm64` (`CONFIG_ARM64_VA_BITS_48=y`), avoids `VA_BITS=52` (`FEAT_LPA2`) `kexec` page-table panics, and supports `kexec` into either 4 KiB or 64 KiB target kernels.
  - **`CONFIG_SUSPEND=y` + `CONFIG_KEXEC=y`:** On `arm64`, `ARCH_SUPPORTS_KEXEC` depends on `PM_SLEEP_SMP` -> `CONFIG_SUSPEND`; `CONFIG_KEXEC=y` enables raw `SYS_kexec_load` needed for per-target DTB boot.
  - **`nr_cpus=1`:** Stock RPi 5 EEPROM BL31 permanently powers down secondary cores on PSCI `CPU_OFF` ([raspberrypi/arm-trusted-firmware#2](https://github.com/raspberrypi/arm-trusted-firmware/pull/2)). Booting `liferaft` on CPU 0 leaves CPUs 1–3 untouched in the firmware spin/hold pen so the kexec'd target OS wakes **all 4 Cortex-A76 cores (`ONLINE_CPUS=0-3`)** without flashing custom EEPROM firmware.
  - **No `earlycon=pl011,mmio32,0x1f00030000`:** `0x1f00030000` sits behind `pcie@1000120000` (RP1). When `brcm_pcie_setup()` asserts `bridge_sw_init_set(pcie, 1)` during probe, any MMIO write from `earlycon` permanently deadlocks the bus.

### 3. Boot Policy: Smee `allowPXE` Probe & Hands-Free `LIFERAFT-BOOT` Local Fallback

- **How it works:** On normal boot (`liferaft-agent/src/boot.rs`), `liferaft-agent` mounts Partition 1 ESP, loads `/liferaft/config.env` (`LIFERAFT_WAIT=0` in production) and `/liferaft/boot-config.json`, brings up wired RP1 `eth0` (`88:a2:9e:87:90:35`), and runs a bounded Smee probe (`4s` connect, `5s` read, instant 0-retry on HTTP `403`/`404` or `#!ipxe exit`):
  - **HTTP `200` (Tinkerbell `allowPXE: true`):** Immediately downloads the iPXE-specified kernel, initrd(s), and optional `dtb`, and `kexec`s into provisioning (e.g., CaptainOS / Talos install).
  - **HTTP `403`/`404` (steady-state `allowPXE: false`):** Immediately falls back with `0s` delay to the local verified boot target on Partition 2 (`PARTLABEL=LIFERAFT-BOOT`, `/dev/nvme0n1p2`), verifying the Ed25519 signature (`manifest.sig`) over `manifest.json` (`liferaft.io/v1alpha1` `BootTarget`) and the SHA-256 of `vmlinuz`, `initrd`, and `board.dtb` (`crates/liferaft-core/src/boot_target.rs`).
  - **Smee unreachable:** Enters the interruptible `autoBootTimeoutSecs` countdown (`POST /v1/boot/hold` pauses it) before booting the local verified target.
  - **Crash mode (`liferaft.mode=crash`):** Always holds in recovery with read-only ESP access (`BootMediaStatus::CrashRecovery`), exposing `/proc/vmcore` diagnostics on `:8443` and dev SSH.

### 4. Pure-Rust Live FDT Merge (`crates/liferaft-core/src/fdt.rs`)

- **Why a per-target DTB is required:** Cold-booted U-Boot provides downstream Raspberry Pi DT bindings (`pcie@1000120000/rp1`), whereas upstream Talos `v1.14.7` (`6.18.65-talos`) expects the upstream `rp1_nexus` / `drivers/misc/rp1/rp1_pci.c` topology (`sbc-raspberrypi` `bcm2712-rpi-5-b.dtb`). Passing U-Boot's live DT directly via `SYS_kexec_file_load` leaves upstream `6.18.65` without working RP1 peripherals, and Linux's `SYS_kexec_file_load` syscall has no DTB argument on `arm64`.
- **How `merge_live_board_fdt(target_dtb, live_fdt)` works:** Parses both FDT v17 blobs in pure Rust and grafts runtime hardware facts from `/sys/firmware/fdt` into the target OS's unpatched `board.dtb`:
  1. **Memory-reservation block & `/memory*` + `/reserved-memory` with cell-width translation:** The live firmware FDT uses `#size-cells = <1>` while Talos's `board.dtb` uses `#size-cells = <2>`. `convert_reg_tuples()` and `convert_size_cells()` translate `reg`, `alloc-ranges`, `size`, and `alignment` cell widths so the target kernel sees the full **16 GiB RAM map** and `atf@0` reservations without truncation.
  2. **Board identity & serial metadata:** Copies `serial-number`, `model`, `system` revision properties, and safe `/chosen` board properties (`stdout-path`, `rpi-boardrev-ext`, `rpi-duid`, `rpi-serial64`, `u-boot,version`).
  3. **Enabled PCIe & RP1 UART propagation:** Propagates `status = "okay"` for enabled `pcie@*` root ports (such as `pcie@1000110000` for the NVMe HAT) and enabled RP1 `serial@30000`.
  4. **Factory Ethernet MAC propagation:** Copies `local-mac-address` / `mac-address` from live `ethernet@100000` (`macb`) into the target tree regardless of wrapper nesting (`rp1_nexus`), preserving board MAC `88:a2:9e:87:90:35`.
  5. **Validated all-or-nothing UEFI & SMBIOS preservation:** Strips any stale target DTB pointers first, then validates all five live `/chosen/linux,uefi-*` properties (`system-table`, `mmap-start`, `mmap-size`, `mmap-desc-size >= 40`, `mmap-desc-ver == 1`) before copying them plus `smbios3-entrypoint` into the merged DTB (falling back cleanly to pure Devicetree if any property is missing or invalid). `kexec_load_arm64_native()` also extracts page-aligned ranges for these tables via `extract_uefi_reserved_ranges()` and subtracts them from `free_ram` before segment placement.

### 5. RP1 GPIO 14/15 `ttyAMA0` Console on Upstream `6.18.x` Kernels

Getting live serial output on the 40-pin GPIO header (pins 6/8/10 -> RP1 `UART0` = `ttyAMA0` at `0x1f00030000`) inside unmodified upstream Talos `6.18.65-talos` required solving **three distinct upstream kernel interactions**, all handled automatically by `liferaft`:

1. **Driver binding (`patch_rp1_uart_for_upstream_sbsa` in `fdt.rs`):**
   - Upstream `6.18.65` `drivers/tty/serial/amba-pl011.c` does not include Raspberry Pi's downstream `arm,pl011-axi` platform driver.
   - Unpatched DTBs declare `rp1_nexus/.../serial@30000` as either `"arm,pl011-axi"` (unbound on upstream) or `"arm,primecell"` (fails with `-EBUSY` / `OF: amba_device_add() failed (-16)` because `request_resource(&iomem_resource, ...)` collides with RP1's PCI BAR1 resource).
   - Scoped strictly to `rp1_nexus`, `liferaft` rewrites enabled `serial@30000` nodes matching `arm,primecell`, `arm,pl011-axi`, or `arm,pl011` to `compatible = "arm,sbsa-uart"` with `current-speed = <115200>` (removing `arm,primecell-periphid`), binding upstream `arm_sbsa_uart_platform_driver` (`devm_ioremap_resource()`, 32-bit MMIO).
2. **Clock gating (`adjust_cmdline_for_dtb` in `kexec.rs`):**
   - `sbsa_uart_probe()` does not claim DT clocks, and `drivers/clk/clk-rp1.c` defines `RP1_CLK_UART` with `flags = 0`. At `late_initcall_sync`, `clk_disable_unused()` shuts off the UART clock and silences output unless `clk_ignore_unused` is set.
   - Whenever `has_enabled_rp1_sbsa_uart()` is true and the cmdline targets `console=ttyAMA0*`, `adjust_cmdline_for_dtb()` automatically appends `clk_ignore_unused`.
3. **`amba_console` lockout (`adjust_cmdline_for_dtb` in `kexec.rs`):**
   - `amba-pl011.c` shares a single global `struct console amba_console`. When a cmdline contains both `console=ttyAMA10,115200` (3-pin JST-SH debug UART, probes at `t ≈ 0.05s`) and `console=ttyAMA0,115200` (RP1 UART, probes at `t ≈ 0.76s`), `ttyAMA10` claims `amba_console` first and `serial_core.c:2608` skips `register_console()` for `ttyAMA0` forever.
   - Whenever `has_enabled_rp1_sbsa_uart()` is true and `console=ttyAMA0*` is the last (preferred) `console=ttyAMA*` token, `adjust_cmdline_for_dtb()` automatically strips earlier conflicting `console=ttyAMA*` tokens.

### 6. Native `aarch64` `SYS_kexec_load` (`crates/liferaft-core/src/kexec.rs`)

- **Why native Rust `SYS_kexec_load` replaced `kexec-tools` on `aarch64`:** External `kexec-tools` on `aarch64` injects a C purgatory stub that proved brittle with custom DTB placement on RPi 5. Replacing it with pure Rust inside `liferaft-core` eliminates the C purgatory dependency and keeps segment placement deterministic and unit-tested.
- **How `kexec_load_arm64_native()` works:**
  1. Decompresses `EFI_ZBOOT` (`normalize_kernel_image()`) and parses the Linux `arm64` `Image` header (`parse_arm64_image_header()`: `text_offset`, `image_size`, endianness).
  2. Parses `/proc/iomem` (`parse_iomem_free_ram()`) to find contiguous free `System RAM` holes avoiding reserved regions and crashkernel areas.
  3. Plans non-overlapping, alignment-compliant physical addresses (`plan_arm64_kexec_layout()`) for:
     - **Kernel `Image`** (2 MiB aligned + `text_offset`, reserving full `image_size` BSS),
     - **Combined initrd** (page aligned, including the `liferaft-preinit` crashloader overlay),
     - **Patched FDT** (`patch_chosen_for_kexec()` sets `bootargs`, 64-bit big-endian `linux,initrd-start` / `linux,initrd-end`, empty `linux,booted-from-kexec`, fresh non-zero 8-byte BE `kaslr-seed` + 128-byte `rng-seed` from `/dev/urandom`, and retains only validated complete UEFI/SMBIOS pointers),
     - **48-byte bare-metal AArch64 trampoline** (`build_arm64_kexec_trampoline(kernel_entry, dtb_phys)`): loads `x0 = dtb_phys`, zeroes `x1..x3` per Linux `Documentation/arch/arm64/booting.rst`, and branches via `br x4` to `kernel_entry`.
  4. Invokes `SYS_kexec_load` (`syscall(104)`) directly with `KEXEC_ARCH_AARCH64` (`183 << 16`), syncs disks, and calls `LINUX_REBOOT_CMD_KEXEC`.
  - When **no `dtb`** is provided (e.g., generic `amd64` / `arm64` ACPI targets), `liferaft` continues using `SYS_kexec_file_load` unchanged.

### 7. Zero-Touch Crash-Kernel Arming & Talos KSPP Requirements

- **Crash-kernel arming (`liferaft-crashloader`):** When the target cmdline includes `crashkernel=512M` and omits `rdinit=`, `liferaft-agent` concatenates a small `newc` `cpio` overlay containing `/liferaft-preinit` and `/liferaft-crash.efi` onto the target initrd and sets `rdinit=/liferaft-preinit`. Inside `6.18.65-talos`, PID 1 `/liferaft-preinit` extracts `.linux`, `.initrd`, and `.cmdline` from `/liferaft-crash.efi`, loads `liferaft` via `KEXEC_FILE_ON_CRASH` before Talos `machined` drops `CAP_SYS_BOOT`, unlinks the overlay to reclaim RAM, and `execv`s Talos `/init`.
- **Talos v1.14.7 KSPP requirement (`pti=on`):** Talos's `enforceKSPPRequirements` (`external/talos/pkg/kernel/kspp/kspp.go:26-27`) unconditionally requires **both** `slab_nomerge` and `pti=on` on the kernel cmdline even on `arm64`. Omitting `pti=on` aborts `SequenceInitialize` at `t ≈ 2.0s` before networking or `:50000` starts.

---

## Resolved Follow-Ups & Remaining Invariants (Synced with `home-lab` Phase 2)

- **Resolved — Physical RPi 5 `6.18.65-talos` crashkernel panic drill (`liferaft-rpi5-talos-crash-drill`, closed):** Upgraded RPi 5 UKI kernel to `rpi-6.18.y` (`6.18.67-v8-4k+`) with dual `CONFIG_MFD_RP1=y` + `CONFIG_MISC_RP1=y` runtime `rp1_nexus` DT handoff and `liferaft-crashloader` `clk_ignore_unused` adjustment; passed live `sysrq c` drill on `rpi5-cp-01` (13.5 s crash boot, `16,713,920,512`-byte valid ELF64 `/proc/vmcore`, `:8443` + SSH, hands-free `POST :8443/v1/power/reset` recovery). See [2026-12-11-rpi5-talos-crash-drill.md](../development/2026-12-11-rpi5-talos-crash-drill.md).
- **Resolved — UEFI / SMBIOS preservation & fresh KASLR/RNG seeds across `arm64` `SYS_kexec_load` (`liferaft-arm64-kexec-uefi-smbios`, `liferaft-arm64-fdt-kaslr-seed`, closed):** `merge_live_board_fdt()` and `patch_chosen_for_kexec()` now preserve validated complete `/chosen/linux,uefi-*` + `smbios3-entrypoint` properties, `kexec_load_arm64_native()` subtracts page-aligned UEFI/SMBIOS physical ranges from `free_ram` before layout planning, and every native kexec injects fresh `/dev/urandom` `kaslr-seed` (8 B), `rng-seed` (128 B), and `linux,booted-from-kexec`. Verified on physical RPi 5 `6.18.65-talos`: `EFI v2.11 by Das U-Boot`, `SMBIOS 3.7.0 present.`, `DMI: raspberrypi Raspberry Pi 5 Model B Rev 1.1`, `KASLR enabled`, `random: crng init done`, and zero `hardware.SystemInfoController` `/dev/mem` errors.
- **Resolved — RPi 5 production mTLS UKI, RTC-less clock hardening & PE signing analysis (`liferaft-rpi5-prod-uki`, closed):**
  - Rolled out generic `liferaft-rpi5-prod.efi` (`LIFERAFT_PROFILE=prod`, `LIFERAFT_WAIT=0`, zero `dropbear`/SSH binaries, zero embedded PKI) onto physical `rpi5-cp-01` (`192.168.10.127`) with FluxCD `cert-manager` ECDSA P-256 PKCS#8 PKI staged at `/liferaft/pki/{ca.crt,node.crt,node.key}` (`EFI/Linux/liferaft-rpi5-dev.efi`, `/liferaft/authorized_keys`, and `LIFERAFT_ALLOW_INSECURE_DEV_API=1` removed).
  - Solved the RTC-less RPi 5 1970 cold-boot/crash-boot clock hazard with two layers: (1) zero-dep pure-Rust RFC 4330 SNTPv4 client (`crates/liferaft-agent/src/time.rs` + `set_realtime_clock()` in `crates/liferaft-core/src/sys.rs`, optional `LIFERAFT_NTP_SERVERS` + `/proc/net/route` gateway + Cloudflare fallback), and (2) `MonotonicFloorTimeProvider` (`crates/liferaft-agent/src/tls.rs`) parsing `node.crt` `notBefore` (`UTCTime`/`GeneralizedTime`) as an offline mTLS floor (`notBefore + 3600s`) until real wall clock catches up.
  - **Crash UKI PE signature analysis (`external/linux-6.18.65/kernel/kexec_file.c:175-201`, `verify_pefile.c:102-105`):** Talos `6.18.65-talos` compiles `CONFIG_KEXEC_SIG=y` with `# CONFIG_KEXEC_SIG_FORCE is not set`. On RPi 5 U-Boot without UEFI Secure Boot (`security_locked_down(LOCKDOWN_KEXEC) == 0`), `PEFILE: Unsigned PE binary` is a benign kernel warning and `kimage_validate_signature()` returns `0` (`kexec_crash_loaded=1`, verified with `liferaft-rpi5-prod.efi` armed as the crash kernel). On hosts with UEFI Secure Boot / `LOCKDOWN_KEXEC` enabled, `kimage_validate_signature()` returns `-EPERM` unless the inner `.linux` PE binary is signed with a key enrolled in UEFI `db`/MOK.
- **Invariant — CaptainOS kernel built-ins (`scripts/build-rpi5-artifacts.sh:241-262`):** Until `liferaft-native-tink-agent` eliminates the CaptainOS `kexec` hop, `home-lab` CAPT provisioning depends on `.cache/rpi5/vmlinuz.efi` built with built-in containerd features (`CONFIG_SQUASHFS`, `CONFIG_OVERLAY_FS`, `CONFIG_FUSE_FS`, `CONFIG_VETH`, `CONFIG_BRIDGE`, `CONFIG_BRIDGE_NETFILTER`, `CONFIG_NF_TABLES`, `CONFIG_NF_NAT`, `CONFIG_IP_NF_IPTABLES`, `CONFIG_NETFILTER_XT_*`, cgroups) because stock CaptainOS `v0.1.0` `arm64` lacks BCM2712/RP1 drivers. Keep these options intact until `liferaft-native-tink-agent` lands.
---

## References

- [ADR-0003: `arm64` UEFI Firmware, Kernel, and Raspberry Pi 5 Boot Strategy](../decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md)
- [System Architecture Overview](system-overview.md)
- [Spike Report: Raspberry Pi 5 EFI-Only UEFI Bring-Up](../development/2026-12-10-rpi5-uefi-spike.md)
- [Investigation Log: RPi 5 `kexec` -> Talos v1.14.7 (`6.18.65-talos`)](../development/2026-12-10-rpi5-talos-kexec-investigation.md)
- [Plan: Per-Target Device Tree (`dtb`) `kexec` Support](../plans/2026-12-10-per-target-dtb-kexec.md)
- Source modules: `crates/liferaft-core/src/fdt.rs`, `crates/liferaft-core/src/kexec.rs`, `crates/liferaft-core/src/boot_target.rs`, `crates/liferaft-agent/src/boot.rs`, `tools/builder/patch-uboot-rpi5.py`, `tools/builder/patch-kernel-rpi5.py`
- `bd` tickets: `liferaft-arch-arm64` (closed), `liferaft-per-target-dtb` (closed), `liferaft-rpi5-talos-kexec` (closed), `liferaft-rpi5-talos-crash-drill` (closed), `liferaft-arm64-kexec-uefi-smbios` (closed), `liferaft-arm64-fdt-kaslr-seed` (closed), `liferaft-rpi5-prod-uki` (closed); open follow-ups: `liferaft-uki-upgrade` (P2), `liferaft-native-tink-agent` (P2)
