# Consideration: Boot, Crash Kernel, Multi-Arch, and Self-Managed CAPI Risks

## Context

`soft-bmc` combines four ambitious mechanisms into one uniform bare-metal
lifecycle:

1. UKI as the **initial boot target** on every node (fronting iPXE and remote
   SSH/control).
2. **`kexec`** from the UKI into the target OS (**Talos Linux** by default).
3. The same UKI doubling as the **Linux crash kernel** (`crashkernel=` +
   `kexec -p`), so a main-OS kernel panic hands control back to the UKI.
4. **Uniform fleet coverage** (x86_64 UEFI, arm64 UEFI, and Raspberry Pi 5)
   enabling a **self-managing CAPI + Tinkerbell (CAPT) + Talos** cluster.

Each of these four areas carries concrete technical unknowns that must be proven
in Phase 0 spikes before committing to an implementation plan.

## Key Technical Unknowns & Options

### 1. UKI as Crash Kernel (`crashkernel=` + `kexec -p`) under Talos Linux

- **Mechanism:** Linux `kdump` requires (a) reserving contiguous RAM at boot via
  `crashkernel=<size>` on the target OS kernel command line, and (b) userspace
  loading a crash kernel + initramfs into that region via `kexec -p` (or
  `kexec_file_load`).
- **Open questions:**
  - **Memory footprint:** A full UKI containing kernel + initramfs + NIC
    firmware + SSH can easily require 128–512 MiB of reserved `crashkernel=`
    RAM. What is the minimum reliable footprint on both x86_64 and arm64?
  - **Talos integration:** Talos Linux is immutable and ships no shell or host
    SSH. How does Talos load the crash kernel on boot? Options include:
    - A custom **Talos System Extension** (built via Talos Image Factory) that
      bundles `kexec-tools` and a service loading the UKI from the ESP at boot.
    - A privileged **DaemonSet** in Kubernetes mounting `/sys/firmware/efi` and
      the ESP to run `kexec -p` (simpler to iterate, leaves a brief unprotected
      boot window before kubelet starts).
  - **PE/UKI format vs split kernel+initramfs:** `kexec_file_load` on x86_64 and
    arm64 expects a kernel image (`vmlinuz` / `Image`) + initrd, not necessarily
    a raw PE UKI stub. Either the loader extracts `.linux` + `.initrd` +
    `.cmdline` sections from the UKI on the ESP, or the build publishes both.
  - **PCIe / NIC reset after crash:** After a real kernel panic, devices (NVMe,
    NICs, GPUs) may be in dirty DMA states; `reset_devices` and driver reset
    behavior inside the crash kernel must be tested on real hardware.

### 2. Fronting iPXE vs Direct HTTPS + `kexec` into Talos

- **Option A — UKI fronts `ipxe.efi` via UEFI `BootNext` / chainload:** UKI sets
  one-shot boot to a local, uniform `ipxe.efi` on the ESP and reboots cleanly
  into iPXE/Tinkerbell. Avoids `kexec` quirks, keeps full Tinkerbell Smee iPXE
  compatibility, but requires a warm UEFI reboot.
- **Option B — UKI implements the HTTP/iPXE client in Linux and `kexec`s
  directly (LinuxBoot / `u-root` / Petitboot pattern):** UKI fetches the
  Tinkerbell/iPXE boot script or Talos kernel+initramfs directly over HTTP(S)
  using real Linux NIC drivers and runs `kexec -l` + `kexec -e`.
- **Known risks for `kexec`:**
  - **arm64 `kexec`:** Upstream Tinkerbell HookOS has documented arm64 `kexec`
    panics ([hook#334](https://github.com/tinkerbell/hook/issues/334)). Must be
    tested explicitly on arm64 QEMU, DGX Spark (GB10), and RPi 5.
  - **GPU passthrough hosts (`mind-pro`):** Khadas Mind 2 + RTX 5060 Ti relies
    on `NO-INIT` PCIe state for KubeVirt passthrough; passing hardware through a
    Linux UKI kernel and `kexec` could alter GPU/IOMMU state unless the UKI
    blacklists GPU drivers (`vfio-pci` / `modprobe.blacklist=nouveau,nvidia`).

### 3. Uniform Coverage on Raspberry Pi 5

- Raspberry Pi 5 (`BCM2712`) boots natively via EEPROM + `config.txt`, not
  UEFI.
- **Option A — UEFI firmware on Pi 5 (`rpi5-uefi` EDK2 or U-Boot UEFI):**
  Enables booting the exact same arm64 UKI binary as other arm64 UEFI hosts,
  but risks losing Pi HAT / NVMe / PCIe / Device Tree compatibility with Talos.
- **Option B — Shared initramfs + userspace, Pi-native boot wrapper:** Keep the
  exact same `soft-bmc` initramfs/SSH/agent/kexec logic, packaged as a standard
  arm64 UKI for UEFI nodes and as a Pi-native kernel+initramfs (with EEPROM
  `tryboot` fallback) for RPi 5.
- Must test whether BCM2712 supports multicore `kexec` and `kexec -p` crash
  kernels cleanly under Talos.

### 4. Self-Managing CAPI + Tinkerbell (`CAPT`) + Talos

- **Bootstrap & Pivot:** A self-managing cluster cannot create itself from
  nothing. Standard CAPI flow uses a temporary bootstrap cluster (e.g., `kind`
  on a workstation) to provision the initial control plane via Tinkerbell, then
  runs `clusterctl move` to pivot CAPI + CAPT + Tinkerbell resources onto the
  cluster itself.
- **Provider maturity:** Talos CAPI providers (`CABPT` / `CACPPT`) paired with
  `CAPT` must be validated at current versions (upstream `CAPT` has historically
  tracked kubeadm first and Talos as community-supported).
- **BMC contract for Rufio:** Tinkerbell's `Rufio` controller speaks Redfish /
  IPMI (`bmclib`/`gofish`). `soft-bmc` needs either:
  - A thin **Redfish shim** mapping `SetBootDevice` / `Reset` to `soft-bmc`
    SSH/HTTP when the node is up, and falling back to out-of-band power control
    (GL.iNet Comet X ATX board / UniFi PoE port cycle / Wake-on-LAN) when the
    host is powered off or hard-wedged.
- **Quorum-loss / cold-start resilience:** If the self-managing cluster loses
  quorum, in-cluster Tinkerbell/CAPI is unreachable. Because `soft-bmc` lives
  locally on each node's ESP with SSH and static fallback networking, operators
  still retain uniform SSH recovery access without needing the cluster up.

## Leaning

Undecided until Phase 0 spikes (`soft-bmc-arch-kexec`, `soft-bmc-arch-crashkernel`,
`soft-bmc-arch-arm64`, `soft-bmc-arch-capi`) produce empirical data in QEMU and
on real hardware.

## Open Questions

- Which UKI build toolchain gives the best maintainability across x86_64 + arm64
  (Yocto `uki.bbclass` as in `claras-laptop`, vs `ukify` + minimal
  Debian/Alpine/Buildroot initramfs)?
- Does Talos Linux accept `crashkernel=` and allow loading an arbitrary crash
  kernel cleanly via a System Extension without weakening Talos's security
  posture?
- Can `soft-bmc` parse Tinkerbell's iPXE script directly in Go/shell (like
  `u-root` `pxeboot`) so iPXE syntax stays 100% compatible without running
  `ipxe.efi`?

## Related

- [Initial Vision Source](../sources/2026-12-06-krystian-initial-vision.md)
- [Overview](../overview.md)
- [Goals](../goals.md)
- [Status](../status.md)
- `bd` epic: `soft-bmc-arch` (`soft-bmc-arch-kexec`, `soft-bmc-arch-crashkernel`, `soft-bmc-arch-arm64`, `soft-bmc-arch-capi`)
