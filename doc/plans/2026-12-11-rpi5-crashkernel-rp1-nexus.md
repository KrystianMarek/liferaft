# Plan: RPi 5 Dual-RP1 Crash Kernel (`rpi-6.18.y`) & `rp1_nexus` Cmdline Fix (`liferaft-rpi5-talos-crash-drill`)

**Status:** Complete (verified on physical RPi 5 `rpi5-cp-01` — see [2026-12-11-rpi5-talos-crash-drill.md](../development/2026-12-11-rpi5-talos-crash-drill.md))
**Ticket:** `liferaft-rpi5-talos-crash-drill` (P1)
**Related:** [arm64 Kexec & FDT Architecture](../architecture/arm64-kexec-and-fdt.md) · [RPi 5 Talos Kexec Investigation](../development/2026-12-10-rpi5-talos-kexec-investigation.md) · [ADR-0003](../decisions/ADR-0003-arm64-uefi-and-rpi5-boot-strategy.md)

## Root Cause Observed on Physical RPi 5 (`rpi5-cp-01`, `192.168.10.127`)

During the live `liferaft-rpi5-talos-crash-drill` run on `liferaft@4eadc56` + Talos v1.14.7 (`6.18.65-talos`), `echo c > /proc/sysrq-trigger` panicked cleanly (`kexec_crash_loaded=1`, `crashkernel=512M` reserved at `0xe0000000..0x100000000`) and reached `Starting crashdump kernel... Bye!`, after which both serial (`ttyAMA0`) and Ethernet (`192.168.10.127` `:8443` / `:22`) stayed completely silent.

Code-level root cause (3 interlocking facts):

1. **Talos `6.18.65-talos` only enables `CONFIG_KEXEC_FILE=y` (`# CONFIG_KEXEC is not set`)** (`external/siderolabs-pkgs/kernel/build/config-arm64:298-299`). Therefore `liferaft-preinit` arms the crash kernel via `SYS_kexec_file_load(KEXEC_FILE_ON_CRASH)`, which **always passes the currently running kernel's live FDT** to the crash kernel (custom DTBs are not supported by `SYS_kexec_file_load`).
2. **Talos's live FDT (`bcm2712-rpi-5-b.dtb` from Linux 6.18) wraps RP1 inside `rp1_nexus` (`compatible = "pci1de4,1"`), whereas `liferaft-rpi5-dev.efi` runs downstream `rpi-6.12.y` (`6.12.121-v8-4k+`) with only `drivers/mfd/rp1.c` (`CONFIG_MFD_RP1=y`):**
   - `drivers/mfd/rp1.c` executes:
     ```c
     rp1_node = of_find_node_by_name(NULL, "rp1");
     pcie_pdev = of_find_device_by_node(rp1_node->parent);
     of_platform_populate(rp1_node, NULL, NULL, &pcie_pdev->dev);
     ```
   - On `rp1_nexus`-wrapped DTBs, `rp1_node->parent` is `rp1_nexus` (not `pcie@1000120000`), so `of_find_device_by_node()` returns `NULL` and `&pcie_pdev->dev` dereferences `NULL` during `rp1_probe()` — before either `ttyAMA0` (`serial@30000`) or `eth0` (`ethernet@100000`) ever probes.
   - `scripts/build-rpi5-artifacts.sh:224` already passed `--enable CONFIG_MISC_RP1`, which `rpi-6.12.y` silently dropped during `make olddefconfig` because `drivers/misc/rp1/rp1_pci.c` was introduced in Linux 6.18.
3. **`liferaft-crashloader` did not apply `adjust_cmdline_for_dtb()` to the crash cmdline:**
   - When `serial@30000` under `rp1_nexus` is bound as `arm,sbsa-uart`, `sbsa_uart_probe()` does not claim `rp1_clocks`'s `uartclk`. Without `clk_ignore_unused` on the crash kernel command line, `clk_disable_unused()` at `late_initcall` gates `ttyAMA0`.

## Objective

Make the RPi 5 `liferaft` UKI boot cleanly on **both** DT topologies — downstream RPi 5 EEPROM/U-Boot FDT (`pcie@1000120000/rp1`) **and** upstream Linux 6.18+ / Talos FDT (`pcie@1000120000/rp1_nexus/rp1` with `arm,sbsa-uart`) — without changing the ESP's `/bcm2712-rpi-5-b.dtb` or regressing CaptainOS containerd built-ins.

## Scope

### Included

1. **`scripts/build-rpi5-artifacts.sh`:**
   - Bump default `RPI5_LINUX_BRANCH` from `rpi-6.12.y` to `rpi-6.18.y`.
   - Ensure `CONFIG_MFD_RP1=y` and `CONFIG_MISC_RP1=y` are both enabled and verified in the post-`olddefconfig` required-options gate.
   - Preserve every CaptainOS containerd built-in (`CONFIG_SQUASHFS`, `CONFIG_OVERLAY_FS`, `CONFIG_FUSE_FS`, `CONFIG_VETH`, `CONFIG_BRIDGE*`, `CONFIG_NF_*`, `CONFIG_IP_NF_*`, `CONFIG_NETFILTER_*`, `CONFIG_MEMCG`, `CONFIG_CGROUP_*`, `CONFIG_BLK_CGROUP`) and all 4K/`VA_BITS=48`/`EFI_ZBOOT`/`KEXEC`/`CRASH_DUMP` invariants.
   - Reset both `drivers/mfd/rp1.c` and `drivers/misc/rp1/rp1_pci.c` before running `patch-kernel-rpi5.py`.
2. **`tools/builder/patch-kernel-rpi5.py`:**
   - Update `drivers/mfd/rp1.c` patches for `rpi-6.18.y` (keep NULL `pcie_irqd` guards in `rp1_mask_irq`, `rp1_unmask_irq`, and `rpi-6.18.y`'s `rp1_irq_set_affinity`).
   - Add clean runtime DT-topology handoff so `CONFIG_MFD_RP1=y` and `CONFIG_MISC_RP1=y` coexist without competing for PCI `0x1de4:0x0001`:
     - `drivers/mfd/rp1.c` `rp1_probe()`: return `-ENODEV` immediately if `of_find_node_by_name(NULL, "rp1_nexus")` is present (yields to `rp1_pci.c`).
     - `drivers/misc/rp1/rp1_pci.c` `rp1_probe()`: return `-ENODEV` immediately if `of_find_node_by_name(NULL, "rp1_nexus")` is absent (yields to `mfd/rp1.c` on downstream U-Boot DTBs).
   - Add NULL `pcie_irqd` guards in `drivers/misc/rp1/rp1_pci.c` `rp1_mask_irq()` / `rp1_unmask_irq()` for kdump safety if the crash kernel itself ever panics.
3. **`crates/liferaft-crashloader/src/main.rs`:**
   - In `arm_from_uki()`, when `/sys/firmware/fdt` is readable (Linux `arm64`), pass `crash_cmdline` through `liferaft_core::kexec::adjust_cmdline_for_dtb(&crash_cmdline, &live_fdt)` so `clk_ignore_unused` is appended whenever `has_enabled_rp1_sbsa_uart` is true.
   - Add unit tests covering `arm,sbsa-uart` under `rp1_nexus` -> `clk_ignore_unused` propagation in crash cmdline (and no-op when absent).
4. **Live RPi 5 validation (`liferaft-rpi5-talos-crash-drill`):**
   - Rebuild RPi 5 `rpi-6.18.y` kernel + `liferaft-rpi5-dev.efi`.
   - Deploy atomically to `rpi5-cp-01` ESP (`/dev/nvme0n1p1` all 3 EFI paths) and confirm cold U-Boot boot (`mfd/rp1.c`) -> Smee `403` -> native `SYS_kexec_load` -> `6.18.65-talos` (`talos-lab` Ready).
   - Trigger live `echo c > /proc/sysrq-trigger` on `rpi5-cp-01` (with `t14`), observe `6.18.x` crash-mode `liferaft` bind `rp1_nexus` (`rp1_pci.c`) + `ttyAMA0` (`arm,sbsa-uart`) + `eth0` (`192.168.10.127`).
   - Verify `/proc/vmcore` ELF magic, `GET :8443/v1/status` (`mode=crash`), `GET :8443/v1/diagnostics/crash`, SSH `:22`, and read-only / unmutated ESP.
   - Recover `rpi5-cp-01` back to healthy Talos v1.14.7 (`POST :8443/v1/power/reset` or clean reboot), confirm `talos-lab` + `etcd` 100% healthy with `t14`.

### Excluded

- Changing `/bcm2712-rpi-5-b.dtb` on the NVMe ESP (dual-RP1 handoff keeps existing ESP DTBs working unchanged).
- UEFI/SMBIOS preservation across `SYS_kexec_load` (`liferaft-arm64-kexec-uefi-smbios`, handled next).
- `kaslr-seed` FDT refresh (`liferaft-arm64-fdt-kaslr-seed`, handled next).

## Tasks

- [x] Update `scripts/build-rpi5-artifacts.sh` to `rpi-6.18.y` with `CONFIG_MFD_RP1=y` + `CONFIG_MISC_RP1=y` verification while keeping all CaptainOS built-ins.
- [x] Update `tools/builder/patch-kernel-rpi5.py` with `rpi-6.18.y` kdump NULL guards and `rp1_nexus` runtime handoff between `drivers/mfd/rp1.c` and `drivers/misc/rp1/rp1_pci.c`.
- [x] Update `crates/liferaft-crashloader/src/main.rs` to apply `adjust_cmdline_for_dtb` against `/sys/firmware/fdt` when arming the crash kernel, plus unit tests.
- [x] Run `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, and rebuild RPi 5 `rpi-6.18.y` artifacts + `liferaft-rpi5-dev.efi`.
- [x] Deploy to `rpi5-cp-01` and pass the full live Talos `sysrq c` -> crash-mode `liferaft` -> `/proc/vmcore` + `:8443` + SSH -> recovery drill with `t14`.
- [x] Document findings in `doc/development/` + `doc/status.md` + `doc/log.md`, close `liferaft-rpi5-talos-crash-drill`, commit and push.

## Milestones

1. **Dual-RP1 `rpi-6.18.y` UKI built & unit-tested** — `CONFIG_MFD_RP1=y` + `CONFIG_MISC_RP1=y` + CaptainOS built-ins verified, workspace tests & clippy green.
2. **Cold boot + Talos kexec verified on `rpi5-cp-01`** — U-Boot (`live-rpi5.dts` via `mfd/rp1.c`) boots `liferaft` -> `6.18.65-talos` hands-free.
3. **Live Talos crash drill passed end-to-end** — `sysrq c` -> `rp1_nexus` (`rp1_pci.c`) -> `ttyAMA0` + `eth0` + `/proc/vmcore` + `:8443/v1/diagnostics/crash` + clean recovery to `talos-lab`.

## Dependencies

- Physical power-cycle of `rpi5-cp-01` to recover from the initial hung crash drill and allow `t14` to delete `sysrq-shell` and verify `talos-lab`.
- User approval of this plan before editing code/scripts.

## Success Criteria

- `liferaft-rpi5-dev.efi` (`rpi-6.18.y`) cold-boots from U-Boot NVMe ESP (`mfd/rp1.c`) with working `ttyAMA0`, `eth0`, and NVMe.
- Live `echo c > /proc/sysrq-trigger` on `6.18.65-talos` lands cleanly in crash-mode `liferaft` (`rp1_pci.c` on `rp1_nexus`) with full serial output, `GET :8443/v1/status` (`mode=crash`), `GET :8443/v1/diagnostics/crash`, non-empty `/proc/vmcore` with ELF magic, SSH `:22`, and zero ESP writes.
- `rpi5-cp-01` recovers cleanly back into healthy `talos-lab` (`Ready`, `etcd` 0 errors, `kexec_crash_loaded=1`).
