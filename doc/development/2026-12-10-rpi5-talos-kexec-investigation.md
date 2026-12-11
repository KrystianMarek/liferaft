# Raspberry Pi 5 `kexec` -> Talos v1.14.7 (`Linux 6.18.65-talos`) Investigation Log

> **Status:** Resolved & Verified on Hardware (`bd`: `liferaft-rpi5-talos-kexec`, `liferaft-rpi5-talos-kexec-pcie-rp1`, `liferaft-rpi5-talos-kexec-console`, `liferaft-rpi5-talos-kexec-cleanup`)
> **Hardware:** Raspberry Pi 5 Model B Rev 1.1, 16 GiB (`0xe04171`, BCM2712 D0), 52Pi P33 M.2 NVMe HAT (`Lexar SSD NM620 1TB` `/dev/nvme0n1`), wired RP1 `eth0` (`88:a2:9e:87:90:35`, DHCP `192.168.10.127`), USB-UART wired to **GPIO 14/15** (RP1 `UART0` = `ttyAMA0` at `0x1f00030000`, *not* the 3-pin JST-SH debug header `UART10` = `ttyAMA10` at `0x107d001000`).
> **Host/Target Kernels:**
> - Host (`liferaft` UKI): `raspberrypi/linux` `6.12.121-v8-4k` (4K pages, `VA_BITS=48`, `nr_cpus=1`, `drivers/mfd/rp1.c` downstream RP1 driver).
> - Target (Talos `v1.14.7`): upstream-derived `6.18.65-talos` (`drivers/misc/rp1/rp1_pci.c` upstream RP1 nexus driver + `sbc-raspberrypi` DTB `bcm2712d0-rpi-5-b.dtb`).
> **Local Primary Sources:** Shallow clones under `external/` (`linux-6.18.65`, `linux-rpi-6.12`, `talos`, `siderolabs-pkgs`, `sbc-raspberrypi`).

---

## Executive Summary of Verified Findings

| # | Finding | Status | Source Evidence |
|---|---|---|---|
| F1 | `SYS_kexec_file_load` cannot pass a per-target DTB on `arm64`; `kexec` into Talos requires native `SYS_kexec_load` with a merged target DTB (`bcm2712d0-rpi-5-b.dtb` + live `/sys/firmware/fdt`). | **Solved / Verified** | Run #1 reached `Linux 6.18.65-talos` early boot, 4/4 CPUs at EL2, GIC, `ttyAMA10`, firmware mailbox, and `pcie@1000110000` NVMe link-up. |
| F2 | Target `board.dtb` (`#size-cells = <2>`) vs live `/sys/firmware/fdt` (`#size-cells = <1>`) requires `(addr, size)` tuple and scalar cell-width conversion for `/memory*` and `/reserved-memory`, plus stripping stale `linux,uefi-*` / `smbios3-entrypoint` properties from `/chosen`. | **Solved / Verified** | `crates/liferaft-core/src/fdt.rs` (`convert_reg_tuples`, `convert_size_cells`, `merge_live_board_fdt`); Run #1 booted with full 16 GiB RAM map and no `efi_init()` crash. |
| F3 | `earlycon=pl011,mmio32,0x1f00030000` **freezes the board** the moment `brcm_pcie_setup()` probes `pcie@1000120000` (RP1), because `bridge_sw_init_set(pcie, 1)` takes RP1 offline while `earlycon` writes directly to `0x1f00030000`. | **Confirmed (Do NOT use RP1 `earlycon`)** | Run #1 froze at `brcm-pcie 1000120000.pcie` (`drivers/pci/controller/pcie-brcmstb.c:1083`). |
| F4 | Upstream `6.18.65` `amba-pl011.c` lacks RPi's downstream `arm,pl011-axi` platform driver. When `serial@30000` advertises `"arm,primecell"` inside `rp1_nexus`, `amba_device_add() -> request_resource(&iomem_resource, ...)` fails with `-EBUSY` (`OF: amba_device_add() failed (-16)`, observed live in Run #7C). Rewriting `serial@30000` to `compatible = "arm,sbsa-uart"` + `current-speed = <115200>` (removing `arm,primecell-periphid`) binds `arm_sbsa_uart_platform_driver` (`devm_ioremap_resource()`, 32-bit MMIO) and registers `ttyAMA0`. | **Solved & Verified Live (Runs #7D, #8A)** | `external/linux-6.18.65/drivers/tty/serial/amba-pl011.c`, `crates/liferaft-core/src/fdt.rs` (`patch_rp1_uart_for_upstream_sbsa`). |
| F5 | Passing **both** `console=ttyAMA10,115200` and `console=ttyAMA0,115200` permanently locks out `ttyAMA0` as a kernel console. `amba-pl011.c` has a single global `struct console amba_console`; `ttyAMA10` (`107d001000.serial`) probes at `t ≈ 0.05s` and claims `amba_console`, so `serial_core.c:2608` skips `register_console()` for `ttyAMA0`. Verified live: Run #8A (`ttyAMA0`-only) streamed full kernel + Talos logs to GPIO 14/15; Run #8B (both `ttyAMA10` and `ttyAMA0`) booted Talos cleanly in 10s with silent `ttyAMA0`. | **Confirmed in Source & Verified Live (Runs #8A vs #8B)** | `external/linux-6.18.65/drivers/tty/serial/serial_core.c:2608`, `drivers/of/base.c:2002`. |
| F6 | Talos `6.18.65-talos` `config-arm64` sets `CONFIG_PANIC_ON_OOPS=y` and `CONFIG_PANIC_TIMEOUT=-1` (infinite hang on any oops/panic unless `panic=N` is passed on cmdline). `CONFIG_NETCONSOLE=y` and `CONFIG_BCM2835_WDT=y` are built-in; `CONFIG_PSTORE_RAM` is unset; `CONFIG_BLK_DEV_NVME=m`. All required RPi 5 PCIe/RP1/MACB/pinctrl/clock/reset drivers are built-in (`=y`). | **Verified in `siderolabs-pkgs`** | `external/siderolabs-pkgs/kernel/build/config-arm64`. |
| F7 | `6.12.121` vs `6.18.65` `pcie-brcmstb.c` diffs (`HARD_DEBUG` `CLKREQ#` / `L1SS_ENABLE` clear and `post_setup_bcm2712` UBUS/AXI bits) were suspected of hanging `1000120000.pcie` across `kexec`. | **Benign / Falsified as Blocker (Runs #6, #7C, #7D, #8A, #8B)** | Even with `HARD_DEBUG` (`0x1000124304`) untouched at `0x00200000`, `6.18.65-talos` brings up `1000110000.pcie`, `1000120000.pcie`, `rp1_pci`, and `macb` (`eth0`) cleanly in `< 0.72s`. |
| F8 | `6.18.65` `clk-rp1.c` defines `clk_uart_desc` (`RP1_CLK_UART`) with `flags = 0`, while `sbsa_uart_probe()` does not acquire DT clocks. At `late_initcall_sync`, `clk_disable_unused()` gates `RP1_CLK_UART` unless `clk_ignore_unused` is set. `liferaft` now automatically appends `clk_ignore_unused` (`adjust_cmdline_for_dtb`) whenever `has_enabled_rp1_sbsa_uart()` is true and `cmdline` selects `console=ttyAMA0`. | **Solved & Verified Live (Runs #7D, #8A, #8B)** | `external/linux-6.18.65/drivers/clk/clk-rp1.c:1641-1647`, `crates/liferaft-core/src/kexec.rs` (`adjust_cmdline_for_dtb`). |
| F9 | `6.18.62+` backported `"misc: rp1: clear chained IRQ handlers on teardown"` (`82aa033fef52`), which can oops on `rp1_probe()` error paths. Did not trigger once normal boot succeeded. | **Not hit on working boot** | `external/linux-6.18.65/drivers/misc/rp1/rp1_pci.c:169-175,283-305`. |
| F10 | `board-talos.dts` (`/chosen/bootargs`) specifies `reboot=w coherent_pool=1M 8250.nr_uarts=1 pci=pcie_bus_safe cgroup_disable=memory numa_policy=interleave nvme.max_host_mem_size_mb=32`. Run #8B proved `6.18.65-talos` boots cleanly into `rpi5-worker-01` even without copying those defaults, though `home-lab` may include them if desired. | **Verified Live (Run #8B)** | `board.dtb`, `external/sbc-raspberrypi/artifacts/dtb/raspberrypi/patches/`. |
| F11 | On the Pi 5 NVMe ESP (`/dev/nvme0n1p1`), U-Boot UEFI boots `EFI/BOOT/BOOTAA64.EFI` (a 24 MiB direct copy of the UKI, not `systemd-boot`). Runs #4–#7C still booted an older `EFI/BOOT/BOOTAA64.EFI` (`7102c1e...`) that lacked `patch_rp1_uart_for_upstream_sbsa`, explaining why `serial@30000` still failed with `-16` in Run #7C. | **Solved & Verified Live (Run #8B)** | Updated `EFI/BOOT/BOOTAA64.EFI`, `EFI/Linux/liferaft-rpi5-dev.efi`, and `EFI/Linux/liferaft-rpi5.efi` to `ce98e8af...`; verified live `/init` contains `CMDLINE_ADJUSTED` and `arm,sbsa-uart`. |
| F12 | **ROOT CAUSE OF TALOS BOOT/NETWORK FAILURE:** Tinkerbell's RPi 5 iPXE cmdline (`manifest.json`) had 6 of the 7 Talos v1.14 default KSPP parameters (`slab_nomerge`, `consoleblank=0`, `printk.devkmsg=on`, `selinux=1`, `module.sig_enforce=1`, `proc_mem.force_override=never`) and **omitted `pti=on`**. Talos v1.14.7 `enforceKSPPRequirements` unconditionally requires both `slab_nomerge` and `pti=on` even on `arm64`, failing `phase systemRequirements (1/8)` at `t = 2.07s` and putting `machined` into termination (`UdevServiceController: service "udevd" not defined`, `eth0` and `:50000` never started). Adding `pti=on` in Run #8B immediately booted `rpi5-worker-01` in 10 seconds! | **ROOT CAUSE SOLVED & VERIFIED LIVE (Run #8B)** | `build/rpi5-serial.log:37830-37834`, `external/talos/pkg/kernel/kspp/kspp.go:26-27`, `external/talos/pkg/machinery/kernel/kernel.go:36-37`. |
| F13 | **KNOWN CAVEAT — Talos `hardware.SystemInfoController` `open /dev/mem: no such file or directory`:** First-stage `liferaft` receives valid UEFI + `SMBIOS 3.7.0` (`SMBIOS 3.0=0x3f71a000`) from U-Boot, but `fdt.rs:720-726,803-815` strips `linux,uefi-*` before `SYS_kexec_load`. On `arm64`, `dmi_scan.c:678-762` only creates `/sys/firmware/dmi/tables` when `efi_enabled(EFI_CONFIG_TABLES)` is true. Talos `hardware.SystemInfoController` (`system.go:80-111`) -> `smbios.go:21-27` (`sync.Once` caches error permanently) -> `go-smbios` (`stream_linux.go:31-42`) falls back to `/dev/mem`, which Talos disables (`# CONFIG_DEVMEM is not set`). Benign for CAPI/Tinkerbell node Ready, but leaves `systeminformations` empty and blocks SideroLink/Omni & nodeID encryption. | **Root-Caused & Tracked (`liferaft-arm64-kexec-uefi-smbios`)** | `crates/liferaft-core/src/fdt.rs`, `external/linux-6.18.65/drivers/firmware/dmi_scan.c`, `external/talos/internal/app/machined/pkg/controllers/hardware/system.go`, `external/siderolabs-pkgs/kernel/build/config-arm64:3903`. |

---

## Hypothesis Outcomes

### H1 — `console=ttyAMA10` starved `ttyAMA0` on Run #4 *(CONFIRMED by Runs #8A vs #8B; Run #5 was additionally masked by stale `BOOTAA64.EFI` F11)*

- **Outcome:** **Confirmed.** Run #5 was silent only because `EFI/BOOT/BOOTAA64.EFI` on NVMe ESP was stale (`7102c1e...`, lacking `patch_rp1_uart_for_upstream_sbsa`, F11). Once `arm,sbsa-uart` + `clk_ignore_unused` were active, Run #8A (`console=tty0 console=ttyAMA0,115200`) produced full live serial output, whereas Run #8B (`console=tty0 console=ttyAMA10,115200 console=ttyAMA0,115200`) was silent on `ttyAMA0` because `ttyAMA10` claimed `amba_console` first (`serial_core.c:2608`, F5).

### H2 — `brcm-pcie` (`pcie@1000120000`) or `rp1_pci` hangs across `kexec` from `6.12.121` -> `6.18.65` *(FALSIFIED in Runs #6, #7C, #7D, #8A, #8B)*

- **Outcome:** **Falsified.** `6.18.65-talos` never hung on PCIe/RP1. Even with `1000120000.pcie` `HARD_DEBUG` (`0x1000124304`) untouched at `0x00200000` (`L1SS_ENABLE`), `6.18.65-talos` brings up `1000110000.pcie`, `1000120000.pcie` (x4 5.0 GT/s), `rp1_pci`, and `macb` (`eth0` 1Gbps/Full, `88:a2:9e:87:90:35`) in `< 0.72s`.

### H3 — `arm,sbsa-uart` fails to output on RP1 `UART0` after `brcm-pcie` bridge reset *(FALSIFIED in Runs #7D and #8A)*

- **Outcome:** **Falsified.** With `compatible = "arm,sbsa-uart"`, `current-speed = <115200>`, `arm,primecell-periphid` removed, and `clk_ignore_unused` on cmdline, `1f00030000.serial` probes cleanly as `ttyAMA0` (`is a SBSA`) and streams clean 115200 8N1 kernel + Talos `machined` output over GPIO 14/15.

---

## Experiment Log (Runs)

### Run #1 — Native `SYS_kexec_load` + merged `board.dtb` + `earlycon=pl011,mmio32,0x1f00030000`

- **Date:** 2026-12-10
- **Goal:** Verify native `arm64` `SYS_kexec_load` + `merge_live_board_fdt` enters `6.18.65-talos` and capture early boot log.
- **Cmdline:** Included `earlycon=pl011,mmio32,0x1f00030000 console=tty0 console=ttyAMA10,115200 console=ttyAMA0,115200`.
- **Result:** **Partial success / expected freeze.**
  - **What worked:** Trampoline handed off cleanly to `6.18.65-talos`; booted all 4 CPUs at EL2, GIC, `107d001000.serial: ttyAMA10`, `bcm2835-mbox`, `raspberrypi-firmware`, and `brcm-pcie 1000110000.pcie` (NVMe PCIe Gen2 x1 link up, BAR0 assigned).
  - **What failed:** Hard freeze right after `brcm-pcie 1000120000.pcie` (`build/rpi5-serial.log:30623-30997`).
  - **Root cause:** F3 (`earlycon` MMIO writes to `0x1f00030000` behind `pcie@1000120000` while `brcm_pcie_setup()` asserts `bridge_sw_init_set(pcie, 1)`).

### Run #2 & Run #3 — Without `earlycon` (prior to `arm,sbsa-uart` DTB patch)

- **Date:** 2026-12-10
- **Goal:** Remove RP1 `earlycon` so `brcm_pcie_setup()` on `pcie@1000120000` does not deadlock on earlycon MMIO.
- **Result:** **Failed (silent `ttyAMA0`, no network).**
  - **Root causes identified:** F4 (`serial@30000` had `arm,primecell` which fails `request_resource` `-EBUSY` inside PCI BAR1 on upstream `6.18.65`) and F5 (`console=ttyAMA10,115200` on cmdline).

### Run #4 — Added `patch_rp1_uart_for_upstream_sbsa` (`compatible = "arm,sbsa-uart"`), no `earlycon`

- **Date:** 2026-12-10
- **Goal:** Enable `ttyAMA0` on upstream `6.18.65` via `arm_sbsa_uart_platform_driver`.
- **Config:** Built new UKI with `patch_rp1_uart_for_upstream_sbsa` in `crates/liferaft-core/src/fdt.rs`. `manifest.json` still had `console=tty0 console=ttyAMA10,115200 console=ttyAMA0,115200`.
- **Observed log before `Bye!`:**
  - `[LIFERAFT] FDT_MERGED target_dtb_bytes=81151 live_fdt_bytes=80300 merged_dtb_bytes=81617`
  - `[LIFERAFT] KEXEC_LOAD_DTB_OK native_arm64 kernel=0x44000000 ... dtb=0x4f400000 (bytes=81885) trampoline=0x4f416000 uart=Some("0x107d001000")`
  - `kexec_core: Starting new kernel` -> `Bye!`
- **Result:** **Failed** — zero output on GPIO 14/15 (`minicom`), `192.168.10.127` did not respond to `ping` or TCP `:50000`/`:8443` over `en0`. Required power cycle.
- **Post-run diagnosis:** Discovered **F5** (`console=ttyAMA10,115200` claims the single `amba_console` struct at `t=0.42s`, permanently blocking `ttyAMA0` from ever registering as a console). Also noted `uart=Some("0x107d001000")` pointed the diagnostic trampoline at `UART10`, not `UART0`.

### Run #5 — `ttyAMA0`-only console (no `console=ttyAMA10`, no `earlycon`)

- **Date:** 2026-12-10
- **Goal:** Test H1 by removing `console=ttyAMA10,115200` from the `kexec` cmdline.
- **Config:** Served `/tmp/rpi5-run5/{run5.ipxe,vmlinuz,initrd-0.img,board.dtb}` from `192.168.10.75:18099` via `POST /v1/boot/kexec` (`mode: "ipxe"`), cmdline `console=tty0 console=ttyAMA0,115200 loglevel=7`.
- **Observed log before `Bye!`:**
  - `liferaft` downloaded all artifacts, merged FDT (`81151 -> 81617` bytes), ran native `SYS_kexec_load`, and printed `kexec_core: Starting new kernel` -> `Bye!` (`build/rpi5-serial.log:33480-33496`).
- **Result:** **Failed / wedged** — zero output on GPIO 14/15 (`minicom`), no `ping` or TCP `:50000` response on `192.168.10.127`. Required power cycle.
- **Conclusion:** Falsifies H1. Offline diffing after Run #5 uncovered **F6** (`CONFIG_PANIC_ON_OOPS=y`, `CONFIG_PANIC_TIMEOUT=-1`), **F7** (`6.18.65` missing `PCIE_CLKREQ_MASK` clear before `perst_set(0)` + missing `post_setup_bcm2712` UBUS/AXI settings), **F8** (`RP1_CLK_UART` gated by `clk_disable_unused`), **F9** (`rp1_unregister_interrupts` oops on `rp1_probe` failure in `6.18.62+`), and **F10** (`board.dtb` default `bootargs` including `pci=pcie_bus_safe`).

### Run #6 — `netconsole` proof that `6.18.65-talos` boots past PCIe/RP1/`eth0` into Talos `machined`

- **Date:** 2026-12-10
- **Goal:** Capture `6.18.65-talos` logs over UDP `netconsole` (`192.168.10.75:6666`) with `panic=5 clk_ignore_unused`.
- **Result:** **Breakthrough — H2 falsified.** `netconsole` streamed live packets from `6.18.65-talos` over RP1 `eth0` straight into Talos `machined` (`[talos] controller failed ... network.DNSResolveCacheController` and `runtime.UdevServiceController: service "udevd" not defined`), proving `1000120000.pcie`, `rp1_pci`, and `macb` (`eth0`) all initialized cleanly across `kexec`.

### Run #7C & Run #7D — Diagnostic initrd (`dmesg` over TCP + auto-reboot) & `arm,sbsa-uart` live console verification

- **Date:** 2026-12-10
- **Goal:** Capture the full `t = 0.0s .. 1.0s` `6.18.65-talos` `dmesg` cleanly without wedging the board (using a lightweight BusyBox initrd `/tmp/rpi5-run7/diag.cpio` that brings up `eth0`, posts `dmesg` to `192.168.10.75:6667`, and executes `reboot -f`), and test `arm,sbsa-uart` with `HARD_DEBUG` untouched.
- **Run #7C (unpatched `board.dtb` via stale `BOOTAA64.EFI` `7102c1e...`):**
  - Captured full `dmesg` (`/tmp/rpi5-run7/report-7c.txt`) and auto-rebooted cleanly back to `liferaft`.
  - Proved F4 & F11: `serial@30000` still had `arm,primecell`, failing with `OF: amba_device_add() failed (-16)`, because `EFI/BOOT/BOOTAA64.EFI` on NVMe ESP was an older UKI without `patch_rp1_uart_for_upstream_sbsa`.
  - Proved F7 benign: `1000110000.pcie`, `1000120000.pcie` (with `HARD_DEBUG = 0x00200000` untouched), `rp1_pci`, and `macb` (`eth0`) all came up cleanly.
- **Run #7D (`board-sbsa.dtb` with `compatible = "arm,sbsa-uart"`, `current-speed = <115200>`, `console=tty0 console=ttyAMA0,115200 clk_ignore_unused`):**
  - **SUCCESS:** `1f00030000.serial: ttyAMA0 at MMIO 0x1f00030000 (irq = 115, base_baud = 0) is a SBSA` -> `printk: console [ttyAMA0] enabled`. Full kernel log streamed live to `minicom` on GPIO 14/15 and auto-rebooted cleanly back to `liferaft`.

### Run #8A — Full Talos `initrd-0.img` with live `ttyAMA0` console (root cause captured!)

- **Date:** 2026-12-10
- **Goal:** Boot full Talos v1.14.7 `initrd-0.img` with live `ttyAMA0` serial output to observe why Talos `machined` failed `UdevServiceController`.
- **Observed live on `minicom` (`build/rpi5-serial.log:37770-37846`):**
  - `macb 1f00100000.ethernet eth0: Cadence GEM rev 0x00070109 at 0x1f00100000 irq 96 (88:a2:9e:87:90:35)`
  - `1f00030000.serial: ttyAMA0 at MMIO 0x1f00030000 (irq = 115, base_baud = 0) is a SBSA`
  - `printk: console [ttyAMA0] enabled`
  - `[talos] [initramfs] booting Talos v1.14.7` -> SELinux policy loaded -> `/sbin/init` -> `machined` early startup done.
  - **Exact failure at `t = 2.070s` (`build/rpi5-serial.log:37830-37834`):**
    ```text
    [    2.070180] [talos] task enforceKSPPRequirements (1/1): failed: 1 error occurred:
    [    2.070233]  * KSPP kernel parameter pti is required
    [    2.070300] [talos] phase systemRequirements (1/8): failed
    [    2.070312] [talos] initialize sequence: failed
    ```
  - **Root cause (F12):** Tinkerbell's RPi 5 cmdline (`manifest.json`) omitted `pti=on`. `external/talos/pkg/kernel/kspp/kspp.go:26-27` enforces both `slab_nomerge` and `pti=on` unconditionally on all architectures (including `arm64`). When `SequenceInitialize` returns an error, `machined` sets `terminating`, so `UdevServiceController` (`service "udevd" not defined`) and `DNSResolveCacheController` loop and `eth0` / Talos API `:50000` never start.

### Run #8B — Final clean `liferaft` UKI + unpatched upstream `board.dtb` + Tinkerbell cmdline with `pti=on`

- **Date:** 2026-12-11
- **Setup:**
  - Cleaned up diagnostic UART trampoline in `crates/liferaft-core/src/kexec.rs`, added `has_enabled_rp1_sbsa_uart` (`fdt.rs`) + automatic `adjust_cmdline_for_dtb` (`clk_ignore_unused` append for `arm,sbsa-uart` + `console=ttyAMA0`), removed stray `./-`, verified `make lint && make test-unit` (90/90 tests).
  - Built `build/aarch64/liferaft-rpi5-dev.efi` (SHA-256 `ce98e8af733eac7a2046b13953a5b5e446f40ac76e0c95361b729983c2c68684`) and deployed to `/mnt/esp/EFI/BOOT/BOOTAA64.EFI`, `/mnt/esp/EFI/Linux/liferaft-rpi5-dev.efi`, and `/mnt/esp/EFI/Linux/liferaft-rpi5.efi`.
  - Triggered `POST /v1/boot/kexec` with original unpatched upstream Talos `vmlinuz`, `initrd-0.img`, and `board.dtb` (`283f30e7...`), plus Tinkerbell's exact `manifest.json` cmdline with **`pti=on`** added (no manual `board-sbsa.dtb`, no manual `clk_ignore_unused`, no manual `rdinit=`).
- **Observed (`build/rpi5-serial.log:40139-40156` + LAN verification):**
  - `liferaft` automatically injected `liferaft-preinit` (crash UKI), merged live FDT (`81151 -> 81607` bytes), patched RP1 `serial@30000` to `arm,sbsa-uart`, logged `[LIFERAFT] CMDLINE_ADJUSTED appended clk_ignore_unused for RP1 arm,sbsa-uart ttyAMA0 console`, and invoked native `arm64` `SYS_kexec_load`.
  - **`t = 8s`:** `192.168.10.127` responded to `ping`.
  - **`t = 10s`:** TCP **`192.168.10.127:50000`** opened (TLS 1.3 `TLS_AES_128_GCM_SHA256`).
  - **Live X.509 certificate from `192.168.10.127:50000`:**
    - `subject=CN=rpi5-worker-01`
    - `issuer=O=talos`
    - `SAN: DNS:rpi5-worker-01, IP Address:127.0.0.1, IP Address:192.168.10.127`
  - Talos v1.14.7 (`6.18.65-talos`) booted cleanly via `kexec`, pulled its machine config from Tootles (`192.168.10.244:7080`), and came up live as `rpi5-worker-01`.
  - **Console note (confirms F5):** Because Tinkerbell's `manifest.json` cmdline included both `console=ttyAMA10,115200` and `console=ttyAMA0,115200`, `ttyAMA10` claimed `amba_console` first (`serial_core.c:2608`), leaving GPIO 14/15 (`ttyAMA0`) quiet after `Bye!`. Dropping `console=ttyAMA10,115200` (as proven in Run #8A) restores full live `ttyAMA0` output.

### Run #8C & Run #8C-2 — Combined live `ttyAMA0` console + Talos `rpi5-worker-01` in the same boot

- **Date:** 2026-12-11
- **Goal:** Verify both a live GPIO 14/15 `ttyAMA0` console in `minicom` (`tmux 0:1.1`) and a fully booted Talos `rpi5-worker-01` (`192.168.10.127:50000`) in the **same** boot, even when the iPXE cmdline contains conflicting `console=ttyAMA10,115200 console=ttyAMA0,115200` and uses `t14`'s newly published unpatched Talos `bcm2712-rpi-5-b.dtb` (85,275 bytes).
- **Run #8C (`liferaft-rpi5-dev.efi` `7cd315bd...`, `kexec.rs` `amba_console` fix only):**
  - Caught a real DTB compatibility gap: `t14`'s unpatched Talos `board.dtb` (85,275 bytes) declares RP1 `serial@30000` with `compatible = "arm,pl011-axi"` only (without `"arm,primecell"`) and `status = "disabled"`. Step 6 propagated `status = "okay"` from `/sys/firmware/fdt`, creating `/sys/bus/platform/devices/1f00030000.serial`, while `1f000d0000.gpio` bound to `pinctrl-rp1` and `sbsa-uart` was loaded — but `patch_rp1_uart_for_upstream_sbsa` only checked `"arm,primecell"`, so `1f00030000.serial` remained unbound and `adjust_cmdline_for_dtb` did not fire.
- **Fix (`crates/liferaft-core/src/fdt.rs` + `crates/liferaft-core/src/kexec.rs`):**
  - Scoped `patch_rp1_uart_for_upstream_sbsa` strictly under `rp1_nexus` and matched `"arm,primecell"`, `"arm,pl011-axi"`, or `"arm,pl011"` -> `"arm,sbsa-uart"` with `current-speed = <115200>`.
  - Updated `adjust_cmdline_for_dtb` so that when `has_enabled_rp1_sbsa_uart()` is true and `console=ttyAMA0*` is the last (preferred) `console=ttyAMA*` token, `liferaft` drops earlier conflicting `console=ttyAMA*` tokens (such as `console=ttyAMA10,115200`) and appends `clk_ignore_unused`.
  - Verified `cargo fmt --all && make lint && make test-unit` (91/91 tests pass), rebuilt `build/aarch64/liferaft-rpi5-dev.efi` (`3f85fa9fc58da60c53fdda5a2e1542e3b45be0003c4cf29438e59665cb714e8b`), and deployed to all 3 NVMe ESP paths.
- **Run #8C-2 (`3f85fa9f...` + `run8b.ipxe` with conflicting `console=ttyAMA10,115200 console=ttyAMA0,115200` + unpatched 85,275-byte `board.dtb`):**
  - **SUCCESS (`build/rpi5-serial.log:42250-43036`, +786 lines live in `minicom`):**
    - `[LIFERAFT] FDT_MERGED target_dtb_bytes=85275 live_fdt_bytes=80332 merged_dtb_bytes=81591`
    - `[LIFERAFT] CMDLINE_ADJUSTED rp1_sbsa_ttyama0 effective_cmdline=... console=tty0 console=ttyAMA0,115200 ... pti=on ... rdinit=/liferaft-preinit clk_ignore_unused`
    - `[    0.000000] Linux version 6.18.65-talos ...`
    - `[    0.763734] 1f00030000.serial: ttyAMA0 at MMIO 0x1f00030000 (irq = 115, base_baud = 0) is a SBSA`
    - `[    0.763800] printk: console [ttyAMA0] enabled`
    - `[    0.855181] Run /liferaft-preinit as init process` -> `PEFILE: Unsigned PE binary` (crash UKI loaded)
    - `[    2.572433] [talos] task enforceKSPPRequirements (1/1): done, 137.404426ms`
    - `[   14.928058] [talos] boot sequence: done: 11.030802734s`
    - `[   16.027158] [talos] service[kubelet](Running): Health check successful`
    - `[   16.454984] [talos] machine is running and ready`
  - **Verified via `talosctl` against `192.168.10.127:50000`:** `Talos v1.14.7` (`linux/arm64`), `/sys/bus/platform/devices/1f00030000.serial/driver -> sbsa-uart`, `/proc/cmdline` has `console=tty0 console=ttyAMA0,115200 ... clk_ignore_unused` (no `ttyAMA10`).
- **Gate 5 — Hands-Free Production Reboot (2026-12-11):** After `home-lab` synced signed `manifest.json`, `manifest.sig`, and unpatched 85,275-byte `board.dtb` to `LIFERAFT-BOOT` (`/dev/nvme0n1p2`) and set `LIFERAFT_WAIT=0` + production `boot-config.json`, a cold reboot completed hands-free in **~33 s** (U-Boot -> `liferaft` Smee `403` -> `LIFERAFT-BOOT` local fallback -> `6.18.65-talos` live `ttyAMA0` console + `liferaft-preinit` crashloader armed -> `machine is running and ready`).

---

## Required Changes in `home-lab` (`t14`)

1. **Required (`pti=on`):** Add `pti=on` to the RPi 5 Talos v1.14.7 Tinkerbell iPXE kernel cmdline alongside `slab_nomerge`. Without `pti=on`, Talos `enforceKSPPRequirements` fails `initialize sequence` at `t = 2.07s` even on `arm64`.
2. **Recommended for GPIO 14/15 serial console (`ttyAMA0`):** Keep `console=tty0 console=ttyAMA0,115200` (and drop `console=ttyAMA10,115200`). `liferaft` now also resolves both unpatched `arm,pl011-axi` RP1 DTBs and conflicting earlier `console=ttyAMA10*` tokens automatically when `console=ttyAMA0*` is the preferred `ttyAMA*` console.

---

## Related

- [`arm64` / Raspberry Pi 5 End-to-End Boot, FDT Merge & Native `SYS_kexec_load`](../architecture/arm64-kexec-and-fdt.md) — Current working architecture & F13 UEFI/SMBIOS caveat
- [2026-12-10-rpi5-uefi-spike.md](2026-12-10-rpi5-uefi-spike.md) — Completed RPi 5 EFI-only UEFI bring-up (`liferaft-arch-arm64`)
- [ADR-0003](../decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md) — `arm64` UEFI & RPi 5 boot strategy
- `bd` tickets: `liferaft-rpi5-talos-kexec`, `liferaft-rpi5-talos-kexec-pcie-rp1`, `liferaft-rpi5-talos-kexec-console`, `liferaft-rpi5-talos-kexec-cleanup`, `liferaft-per-target-dtb` (all closed); follow-up `liferaft-arm64-kexec-uefi-smbios` (open)
