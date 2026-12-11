use flate2::read::GzDecoder;
use std::io::Read;
use thiserror::Error;

/// Linux `kexec_file_load(2)` flags (`include/uapi/linux/kexec.h`).
pub const KEXEC_FILE_UNLOAD: u64 = 0x0000_0001;
pub const KEXEC_FILE_ON_CRASH: u64 = 0x0000_0002;
pub const KEXEC_FILE_NO_INITRAMFS: u64 = 0x0000_0004;

#[derive(Debug, Error)]
pub enum KexecError {
    #[error("x86_64 5-level paging (LA57) is active in this kernel; boot liferaft with `no5lvl` or `CONFIG_X86_5LEVEL=n` to safely kexec into Talos/4-level kernels")]
    La57Active,
    #[error("no crashkernel memory reserved (/sys/kernel/kexec_crash_size == 0); boot target kernel with `crashkernel=256M`")]
    NoCrashMemoryReserved,
    #[error("failed to decompress kernel image: {0}")]
    Decompress(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("kexec_file_load failed: {0}")]
    Syscall(String),
    #[error("FDT merge failed: {0}")]
    Fdt(String),
    #[error("kexec tool failed: {0}")]
    Tool(String),
    #[error("kexec_file_load is only supported on Linux")]
    UnsupportedOs,
}

/// Normalize kernel bytes before passing them to `SYS_kexec_file_load`.
///
/// - On `aarch64`, kernels served over iPXE (including Talos `vmlinuz-arm64`)
///   are frequently gzip-compressed `Image.gz` or `EFI_ZBOOT` (`MZ` + `zimg`
///   with `gzip`/`zstd`), whereas Linux `arm64`'s `kexec_file_load` requires
///   an uncompressed ARM64 `Image`.
/// - Leaves x86_64 `bzImage` and raw ARM64 `Image` binaries untouched.
pub fn normalize_kernel_image(raw: Vec<u8>) -> Result<Vec<u8>, KexecError> {
    if raw.len() >= 2 && raw[0] == 0x1f && raw[1] == 0x8b {
        let mut decoder = GzDecoder::new(&raw[..]);
        let mut out = Vec::with_capacity(raw.len() * 3);
        decoder
            .read_to_end(&mut out)
            .map_err(|e| KexecError::Decompress(e.to_string()))?;
        return Ok(out);
    }

    // Check for ARM64 EFI_ZBOOT ("MZ" + "zimg" at offset 4) with gzip or zstd payload.
    // Header layout (Linux drivers/firmware/efi/libstub/zboot-header.S):
    //   0x00: "MZ"
    //   0x04: "zimg"
    //   0x08: u32 LE payload_offset
    //   0x0c: u32 LE payload_size
    //   0x18: null-terminated compression algorithm name ("gzip", "zstd", ...)
    if raw.len() >= 0x20 && &raw[0..2] == b"MZ" && &raw[4..8] == b"zimg" {
        let offset = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]) as usize;
        let size = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]) as usize;
        let comp_slice = &raw[0x18..0x20];
        if offset + size <= raw.len() {
            let payload = &raw[offset..offset + size];
            if comp_slice.starts_with(b"gzip") {
                let mut decoder = GzDecoder::new(payload);
                let mut out = Vec::with_capacity(size * 3);
                decoder
                    .read_to_end(&mut out)
                    .map_err(|e| KexecError::Decompress(e.to_string()))?;
                return Ok(out);
            } else if comp_slice.starts_with(b"zstd") {
                let mut decoder = ruzstd::decoding::StreamingDecoder::new(payload)
                    .map_err(|e| KexecError::Decompress(e.to_string()))?;
                let mut out = Vec::with_capacity(size * 3);
                decoder
                    .read_to_end(&mut out)
                    .map_err(|e| KexecError::Decompress(e.to_string()))?;
                return Ok(out);
            }
        }
    }

    Ok(raw)
}

/// Concatenate multiple initrd blobs with 4-byte NUL alignment (standard Linux
/// initramfs multi-cpio concatenation rule).
pub fn combine_initrds(initrds: &[Vec<u8>]) -> Vec<u8> {
    let total: usize = initrds.iter().map(|b| b.len() + 4).sum();
    let mut combined = Vec::with_capacity(total);
    for blob in initrds {
        combined.extend_from_slice(blob);
        let rem = combined.len() % 4;
        if rem != 0 {
            combined.resize(combined.len() + (4 - rem), 0);
        }
    }
    combined
}

/// Build the kernel command line for `liferaft` when armed as a Linux crash
/// kernel. Preserves console and platform flags (such as `no5lvl` on `x86_64`),
/// removes conflicting normal-boot parameters, and appends standard kdump flags.
pub fn build_crash_cmdline(base_cmdline: &str, extra_args: &[&str]) -> String {
    let mut tokens: Vec<String> = base_cmdline
        .split_whitespace()
        .filter(|tok| {
            !tok.starts_with("liferaft.mode=")
                && !tok.starts_with("liferaft.wait=")
                && !tok.starts_with("crashkernel=")
                && !tok.starts_with("nr_cpus=")
                && !tok.starts_with("maxcpus=")
                && *tok != "reset_devices"
                && *tok != "quiet"
        })
        .map(ToString::to_string)
        .collect();

    tokens.push("liferaft.mode=crash".to_string());
    tokens.push("liferaft.wait=1".to_string());
    tokens.push("nr_cpus=1".to_string());
    tokens.push("reset_devices".to_string());

    for arg in extra_args {
        for tok in arg.split_whitespace() {
            tokens.push(tok.to_string());
        }
    }

    tokens.join(" ")
}

/// Read `/sys/kernel/kexec_crash_loaded` (`true` when `"1"`).
pub fn is_crash_kernel_loaded() -> Result<bool, std::io::Error> {
    let raw = std::fs::read_to_string("/sys/kernel/kexec_crash_loaded")?;
    Ok(raw.trim() == "1")
}

/// Read `/sys/kernel/kexec_crash_size` (bytes reserved by `crashkernel=`).
pub fn crash_reserved_bytes() -> Result<u64, std::io::Error> {
    let raw = std::fs::read_to_string("/sys/kernel/kexec_crash_size")?;
    raw.trim()
        .parse::<u64>()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Inspect `/proc/cpuinfo` and `/proc/cmdline` text to detect whether 5-level
/// paging (`la57`) is likely active without `no5lvl` on `x86_64`.
pub fn check_la57_risk(cpuinfo: &str, cmdline: &str) -> bool {
    let has_la57_flag = cpuinfo
        .lines()
        .any(|line| line.starts_with("flags") && line.split_whitespace().any(|tok| tok == "la57"));
    let has_no5lvl = cmdline.split_whitespace().any(|tok| tok == "no5lvl");
    has_la57_flag && !has_no5lvl
}

/// Check live host state for the x86_64 LA57 kexec landmine.
pub fn preflight_x86_la57_check() -> Result<(), KexecError> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
        let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
        let active_57bit_va = cpuinfo
            .lines()
            .any(|l| l.starts_with("address sizes") && l.contains("57 bits virtual"));
        if active_57bit_va && check_la57_risk(&cpuinfo, &cmdline) {
            return Err(KexecError::La57Active);
        }
    }
    Ok(())
}

/// Load a Linux kernel + optional combined initrd + cmdline using
/// `memfd_create` + `SYS_kexec_file_load`, then execute `reboot(KEXEC)`.
#[cfg(target_os = "linux")]
pub fn kexec_file_load_and_boot(
    kernel_bytes: Vec<u8>,
    initrd_blobs: &[Vec<u8>],
    cmdline: &str,
) -> Result<(), KexecError> {
    use std::io::Write;

    preflight_x86_la57_check()?;
    let normalized_len = kexec_file_load_raw(kernel_bytes, initrd_blobs, cmdline, 0)?;

    println!(
        "[LIFERAFT] KEXEC_FILE_LOAD_OK normalized_kernel_bytes={} invoking reboot(KEXEC)...",
        normalized_len
    );
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    crate::sys::sync_and_reboot(crate::sys::RebootCommand::Kexec).map_err(|err| {
        KexecError::Syscall(format!("reboot(LINUX_REBOOT_CMD_KEXEC) failed: {err}"))
    })?;

    Ok(())
}

/// Parsed ARM64 Linux kernel `Image` header fields (`Documentation/arch/arm64/booting.rst`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arm64ImageHeader {
    pub text_offset: u64,
    pub image_size: u64,
    pub flags: u64,
}

/// ARM64 Linux `Image` magic (`"ARM\x64"` at offset `0x38`).
const ARM64_IMAGE_MAGIC: &[u8; 4] = b"ARM\x64";
/// Required kernel base alignment on `aarch64` (2 MiB).
const ARM64_MIN_KIMG_ALIGN: u64 = 2 * 1024 * 1024;
/// Maximum Devicetree blob size allowed by the ARM64 boot protocol (2 MiB).
const ARM64_MAX_DTB_SIZE: usize = 2 * 1024 * 1024;

/// Parse and validate an uncompressed ARM64 Linux `Image` header.
pub fn parse_arm64_image_header(image: &[u8]) -> Result<Arm64ImageHeader, KexecError> {
    if image.len() < 64 {
        return Err(KexecError::Tool(format!(
            "ARM64 kernel Image too small ({} bytes < 64)",
            image.len()
        )));
    }
    if &image[0x38..0x3c] != ARM64_IMAGE_MAGIC {
        return Err(KexecError::Tool(format!(
            "invalid ARM64 kernel Image magic {:?} (expected {:?})",
            &image[0x38..0x3c],
            ARM64_IMAGE_MAGIC
        )));
    }
    let text_offset = u64::from_le_bytes(image[0x08..0x10].try_into().expect("8 bytes"));
    let image_size = u64::from_le_bytes(image[0x10..0x18].try_into().expect("8 bytes"));
    let flags = u64::from_le_bytes(image[0x18..0x20].try_into().expect("8 bytes"));
    Ok(Arm64ImageHeader {
        text_offset,
        image_size,
        flags,
    })
}

fn align_up_u64(val: u64, align: u64) -> Option<u64> {
    if align == 0 || !align.is_power_of_two() {
        return None;
    }
    let mask = align - 1;
    val.checked_add(mask).map(|v| v & !mask)
}

/// Parse `/proc/iomem` text into sorted, non-overlapping inclusive `[start, end]`
/// physical ranges of usable `System RAM`, excluding nested `reserved` and
/// `Crash kernel` sub-ranges.
pub fn parse_iomem_free_ram(iomem: &str) -> Vec<(u64, u64)> {
    let mut ram: Vec<(u64, u64)> = Vec::new();
    let mut excluded: Vec<(u64, u64)> = Vec::new();
    let mut in_system_ram = false;

    for line in iomem.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let is_indented = trimmed.len() < line.len();
        let Some((range_part, label_part)) = trimmed.split_once(':') else {
            continue;
        };
        let label = label_part.trim();
        let Some((start_hex, end_hex)) = range_part.trim().split_once('-') else {
            continue;
        };
        let (Ok(start), Ok(end)) = (
            u64::from_str_radix(start_hex.trim(), 16),
            u64::from_str_radix(end_hex.trim(), 16),
        ) else {
            continue;
        };
        if end < start {
            continue;
        }

        if !is_indented {
            in_system_ram = label == "System RAM";
            if in_system_ram {
                ram.push((start, end));
            }
        } else if in_system_ram {
            excluded.push((start, end));
        }
    }

    subtract_reserved_ranges(&ram, &excluded)
}

/// Subtract inclusive `(start, end)` reserved physical ranges from a list of
/// free `System RAM` ranges, returning sorted non-empty remaining ranges.
pub fn subtract_reserved_ranges(
    free_ram: &[(u64, u64)],
    reserved: &[(u64, u64)],
) -> Vec<(u64, u64)> {
    let mut ram: Vec<(u64, u64)> = free_ram.iter().copied().filter(|&(s, e)| s <= e).collect();
    for &(ex_start, ex_end) in reserved {
        if ex_end < ex_start {
            continue;
        }
        let mut next = Vec::with_capacity(ram.len() + 1);
        for (a, b) in ram {
            if ex_end < a || ex_start > b {
                next.push((a, b));
            } else {
                if ex_start > a {
                    next.push((a, ex_start - 1));
                }
                if ex_end < b {
                    next.push((ex_end + 1, b));
                }
            }
        }
        ram = next;
    }
    ram.sort_unstable_by_key(|&(s, _)| s);
    ram
}

/// Planned physical memory layout for a direct `aarch64` `SYS_kexec_load`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arm64KexecLayout {
    pub kernel_phys: u64,
    pub kernel_memsz: u64,
    pub initrd_phys: Option<u64>,
    pub initrd_memsz: u64,
    pub dtb_phys: u64,
    pub dtb_memsz: u64,
    pub trampoline_phys: u64,
    pub trampoline_memsz: u64,
}

/// Compute non-overlapping, page-aligned physical addresses for kernel, optional
/// initrd, DTB, and the 48-byte ARM64 trampoline inside a free `System RAM` hole.
pub fn plan_arm64_kexec_layout(
    free_ram: &[(u64, u64)],
    header: &Arm64ImageHeader,
    kernel_len: usize,
    initrd_len: usize,
    dtb_max_len: usize,
    page_size: u64,
) -> Result<Arm64KexecLayout, KexecError> {
    if page_size == 0 || !page_size.is_power_of_two() {
        return Err(KexecError::Tool(format!("invalid page_size {page_size}")));
    }
    if dtb_max_len > ARM64_MAX_DTB_SIZE {
        return Err(KexecError::Tool(format!(
            "DTB size {dtb_max_len} exceeds ARM64 2 MiB limit"
        )));
    }

    let raw_kernel_memsz = header.image_size.max(kernel_len as u64);
    let kernel_memsz = align_up_u64(raw_kernel_memsz, page_size)
        .ok_or_else(|| KexecError::Tool("kernel memsz overflow".to_string()))?;
    let initrd_memsz = if initrd_len == 0 {
        0
    } else {
        align_up_u64(initrd_len as u64, page_size)
            .ok_or_else(|| KexecError::Tool("initrd memsz overflow".to_string()))?
    };
    let dtb_memsz = align_up_u64(dtb_max_len as u64, page_size)
        .ok_or_else(|| KexecError::Tool("dtb memsz overflow".to_string()))?;
    let trampoline_memsz = page_size;

    // Prefer the largest contiguous free System RAM hole below 4 GiB (avoiding
    // low-memory firmware/UEFI/DTB/CMA regions like RPi 5's 0x0..0x3e400000
    // where `RPI_EFI.fd` / `device_tree_address=0x1f0000..0x210000` /
    // `MEMBLOCK_NOMAP` pages may not be individually listed in `/proc/iomem`),
    // then fall back to the largest free hole anywhere in RAM.
    const FOUR_GIB: u64 = 0x1_0000_0000;
    const EDGE_SLACK: u64 = 64 * 1024 * 1024;
    let mut candidates: Vec<(bool, u64, u64, u64)> = free_ram
        .iter()
        .filter_map(|&(s, e)| {
            if e < s {
                return None;
            }
            let below_4g = e < FOUR_GIB;
            let len = e.saturating_sub(s).saturating_add(1);
            Some((below_4g, len, s, e))
        })
        .collect();
    candidates.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let try_place = |start_hint: u64, hole_end: u64| -> Option<Arm64KexecLayout> {
        let base_2m = align_up_u64(start_hint, ARM64_MIN_KIMG_ALIGN)?;
        let kernel_phys = base_2m.checked_add(header.text_offset)?;
        if kernel_phys % page_size != 0 {
            return None;
        }
        let after_kernel = kernel_phys.checked_add(kernel_memsz)?;
        let (initrd_phys, after_initrd) = if initrd_memsz > 0 {
            let p = align_up_u64(after_kernel, page_size)?;
            let end = p.checked_add(initrd_memsz)?;
            (Some(p), end)
        } else {
            (None, after_kernel)
        };
        // Align DTB to 2 MiB (matching Linux arch/arm64/kernel/machine_kexec_file.c
        // `kbuf.buf_align = SZ_2M`) so it can never straddle a 2 MiB boundary.
        let dtb_phys = align_up_u64(after_initrd, ARM64_MIN_KIMG_ALIGN)?;
        let after_dtb = dtb_phys.checked_add(dtb_memsz)?;
        let trampoline_phys = align_up_u64(after_dtb, page_size)?;
        let end_excl = trampoline_phys.checked_add(trampoline_memsz)?;
        let end_incl = end_excl.checked_sub(1)?;
        if end_incl <= hole_end {
            Some(Arm64KexecLayout {
                kernel_phys,
                kernel_memsz,
                initrd_phys,
                initrd_memsz,
                dtb_phys,
                dtb_memsz,
                trampoline_phys,
                trampoline_memsz,
            })
        } else {
            None
        }
    };

    for &(_, _, hole_start, hole_end) in &candidates {
        // Leave 64 MiB of edge headroom from hole_start when the hole is large
        // enough, staying clear of unlabeled firmware/bootloader reservations at
        // the start of a System RAM bank.
        if let Some(buffered_start) = hole_start.checked_add(EDGE_SLACK) {
            if let Some(layout) = try_place(buffered_start, hole_end) {
                return Ok(layout);
            }
        }
        if let Some(layout) = try_place(hole_start, hole_end) {
            return Ok(layout);
        }
    }

    Err(KexecError::Tool(format!(
        "no contiguous free System RAM hole in /proc/iomem can hold kernel(0x{kernel_memsz:x}) + initrd(0x{initrd_memsz:x}) + dtb(0x{dtb_memsz:x}) + trampoline(0x{trampoline_memsz:x})"
    )))
}

/// Build a 48-byte bare-metal `aarch64` kexec entry trampoline.
///
/// Unlike `kexec-tools`' C `purgatory` (which runs `printf`/`vsprintf`/SHA-256
/// with MMU and D-cache disabled under `Device-nGnRnE`, where GCC-generated
/// unaligned stack/string accesses trap immediately), this trampoline performs
/// strictly 8-byte-aligned literal loads with zero stack usage and jumps
/// straight into Linux `arch/arm64/kernel/head.S` per `booting.rst`:
///
/// ```text
///   0x00: ldr x0,  0x20    ; x0  = dtb_phys
///   0x04: ldr x17, 0x28    ; x17 = kernel_entry
///   0x08: mov x1,  xzr     ; x1  = 0
///   0x0c: mov x2,  xzr     ; x2  = 0
///   0x10: mov x3,  xzr     ; x3  = 0
///   0x14: br  x17          ; jump to kernel
///   0x18: nop
///   0x1c: nop
///   0x20: .quad dtb_phys
///   0x28: .quad kernel_entry
/// ```
pub fn build_arm64_kexec_trampoline(kernel_entry: u64, dtb_phys: u64) -> [u8; 48] {
    const INSNS: [u32; 8] = [
        0x5800_0100, // ldr x0,  [pc, #0x20]
        0x5800_0131, // ldr x17, [pc, #0x24]
        0xaa1f_03e1, // mov x1,  xzr
        0xaa1f_03e2, // mov x2,  xzr
        0xaa1f_03e3, // mov x3,  xzr
        0xd61f_0220, // br  x17
        0xd503_201f, // nop
        0xd503_201f, // nop
    ];
    let mut out = [0u8; 48];
    for (i, word) in INSNS.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    out[0x20..0x28].copy_from_slice(&dtb_phys.to_le_bytes());
    out[0x28..0x30].copy_from_slice(&kernel_entry.to_le_bytes());
    out
}

fn is_console_ttyama0(tok: &str) -> bool {
    tok == "console=ttyAMA0" || tok.starts_with("console=ttyAMA0,")
}

fn is_console_ttyama(tok: &str) -> bool {
    tok.starts_with("console=ttyAMA")
}

/// Adjust the kernel command line for an FDT whose RP1 UART was bound via
/// `arm,sbsa-uart` when `console=ttyAMA0` is the preferred `ttyAMA*` console:
///
/// 1. Drop earlier conflicting `console=ttyAMA*` tokens (such as
///    `console=ttyAMA10,115200`). Upstream `amba-pl011.c` shares a single global
///    `struct console amba_console` (`drivers/tty/serial/serial_core.c:2608`),
///    so an early-probing BCM2712 `ttyAMA10` permanently blocks the late-probing
///    RP1 `ttyAMA0` from ever registering as a kernel console.
/// 2. Append `clk_ignore_unused` if absent, because `sbsa_uart_probe()` does not
///    acquire DT clocks and `clk_disable_unused()` would otherwise gate
///    `RP1_CLK_UART` before userspace starts.
pub fn adjust_cmdline_for_dtb(cmdline: &str, dtb_bytes: &[u8]) -> String {
    let tokens: Vec<&str> = cmdline.split_whitespace().collect();
    let last_ttyama = tokens.iter().copied().rev().find(|t| is_console_ttyama(t));
    if !last_ttyama.is_some_and(is_console_ttyama0)
        || !crate::fdt::has_enabled_rp1_sbsa_uart(dtb_bytes)
    {
        return cmdline.to_string();
    }

    let mut out: Vec<&str> = Vec::with_capacity(tokens.len() + 1);
    let mut has_clk_ignore = false;
    let mut dropped_conflicting = false;
    for tok in tokens {
        if is_console_ttyama(tok) && !is_console_ttyama0(tok) {
            dropped_conflicting = true;
            continue;
        }
        if tok == "clk_ignore_unused" {
            has_clk_ignore = true;
        }
        out.push(tok);
    }
    if !has_clk_ignore {
        out.push("clk_ignore_unused");
    }
    if !dropped_conflicting && has_clk_ignore {
        cmdline.to_string()
    } else {
        out.join(" ")
    }
}

/// Load a Linux kernel + optional combined initrd + explicit DTB + cmdline via
/// classic `SYS_kexec_load`, then execute `reboot(KEXEC)`.
///
/// On `aarch64`, invokes `SYS_kexec_load` directly from Rust with a 48-byte
/// pure-assembly trampoline (bypassing `kexec-tools` and its C `purgatory`).
/// When `/sys/firmware/fdt` is readable, runtime board properties (memory map,
/// reserved-memory including TF-A, factory Ethernet MAC, and firmware-enabled
/// PCIe/UART ports) are merged from the live FDT into the target DTB before
/// patching `/chosen` (`bootargs`, `linux,initrd-start`, `linux,initrd-end`).
#[cfg(target_os = "linux")]
pub fn kexec_load_with_dtb_and_boot(
    kernel_bytes: Vec<u8>,
    initrd_blobs: &[Vec<u8>],
    dtb_bytes: &[u8],
    cmdline: &str,
) -> Result<(), KexecError> {
    use std::io::Write;

    preflight_x86_la57_check()?;

    let kernel = normalize_kernel_image(kernel_bytes)?;
    let merged_dtb = match std::fs::read("/sys/firmware/fdt") {
        Ok(live_fdt) => {
            let merged = crate::fdt::merge_live_board_fdt(dtb_bytes, &live_fdt)
                .map_err(|e| KexecError::Fdt(e.to_string()))?;
            println!(
                "[LIFERAFT] FDT_MERGED target_dtb_bytes={} live_fdt_bytes={} merged_dtb_bytes={}",
                dtb_bytes.len(),
                live_fdt.len(),
                merged.len()
            );
            merged
        }
        Err(err) => {
            println!(
                "[LIFERAFT] FDT_MERGE_SKIPPED reason={} using raw target_dtb_bytes={}",
                err,
                dtb_bytes.len()
            );
            dtb_bytes.to_vec()
        }
    };

    let effective_cmdline = adjust_cmdline_for_dtb(cmdline, &merged_dtb);
    if effective_cmdline != cmdline {
        println!(
            "[LIFERAFT] CMDLINE_ADJUSTED rp1_sbsa_ttyama0 effective_cmdline={effective_cmdline}"
        );
    }

    #[cfg(target_arch = "aarch64")]
    {
        kexec_load_arm64_native(&kernel, initrd_blobs, &merged_dtb, &effective_cmdline)?;
    }

    #[cfg(not(target_arch = "aarch64"))]
    {
        kexec_load_via_tool(&kernel, initrd_blobs, &merged_dtb, &effective_cmdline)?;
    }

    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    crate::sys::sync_and_reboot(crate::sys::RebootCommand::Kexec).map_err(|err| {
        KexecError::Syscall(format!("reboot(LINUX_REBOOT_CMD_KEXEC) failed: {err}"))
    })?;

    Ok(())
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn kexec_load_arm64_native(
    kernel: &[u8],
    initrd_blobs: &[Vec<u8>],
    merged_dtb: &[u8],
    cmdline: &str,
) -> Result<(), KexecError> {
    #[repr(C)]
    struct KexecSegment {
        buf: *const libc::c_void,
        bufsz: libc::size_t,
        mem: *const libc::c_void,
        memsz: libc::size_t,
    }

    const KEXEC_ARCH_AARCH64: libc::c_ulong = 183 << 16;

    let header = parse_arm64_image_header(kernel)?;
    let combined_initrd = if initrd_blobs.is_empty() {
        Vec::new()
    } else {
        combine_initrds(initrd_blobs)
    };

    // SAFETY: `libc::sysconf(_SC_PAGESIZE)` is a pure query taking no pointers.
    let page_size_raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let page_size = if page_size_raw > 0 {
        page_size_raw as u64
    } else {
        4096
    };

    let iomem = std::fs::read_to_string("/proc/iomem")?;
    let uefi_reserved = crate::fdt::extract_uefi_reserved_ranges(merged_dtb, page_size);
    if !uefi_reserved.is_empty() {
        println!(
            "[LIFERAFT] ARM64_KEXEC_UEFI_PRESERVED reserved_ranges={}",
            uefi_reserved.len()
        );
    }
    let free_ram = subtract_reserved_ranges(&parse_iomem_free_ram(&iomem), &uefi_reserved);

    // Reserve generous headroom for patching /chosen (bootargs + initrd-start/end + seeds).
    let dtb_budget = merged_dtb
        .len()
        .saturating_add(cmdline.len())
        .saturating_add(4096);
    let layout = plan_arm64_kexec_layout(
        &free_ram,
        &header,
        kernel.len(),
        combined_initrd.len(),
        dtb_budget,
        page_size,
    )?;

    let initrd_range = layout
        .initrd_phys
        .map(|start| (start, start + combined_initrd.len() as u64));
    let final_dtb = crate::fdt::patch_chosen_for_kexec(merged_dtb, cmdline, initrd_range)
        .map_err(|e| KexecError::Fdt(e.to_string()))?;

    if final_dtb.len() as u64 > layout.dtb_memsz {
        return Err(KexecError::Fdt(format!(
            "patched DTB ({} bytes) exceeded reserved DTB segment ({} bytes)",
            final_dtb.len(),
            layout.dtb_memsz
        )));
    }

    let trampoline = build_arm64_kexec_trampoline(layout.kernel_phys, layout.dtb_phys);

    let mut segments = Vec::with_capacity(4);
    segments.push(KexecSegment {
        buf: kernel.as_ptr().cast(),
        bufsz: kernel.len(),
        mem: layout.kernel_phys as *const libc::c_void,
        memsz: layout.kernel_memsz as libc::size_t,
    });
    if let Some(initrd_phys) = layout.initrd_phys {
        segments.push(KexecSegment {
            buf: combined_initrd.as_ptr().cast(),
            bufsz: combined_initrd.len(),
            mem: initrd_phys as *const libc::c_void,
            memsz: layout.initrd_memsz as libc::size_t,
        });
    }
    segments.push(KexecSegment {
        buf: final_dtb.as_ptr().cast(),
        bufsz: final_dtb.len(),
        mem: layout.dtb_phys as *const libc::c_void,
        memsz: layout.dtb_memsz as libc::size_t,
    });
    segments.push(KexecSegment {
        buf: trampoline.as_ptr().cast(),
        bufsz: trampoline.len(),
        mem: layout.trampoline_phys as *const libc::c_void,
        memsz: layout.trampoline_memsz as libc::size_t,
    });

    // SAFETY: Every `KexecSegment` buffer (`kernel`, `combined_initrd`,
    // `final_dtb`, `trampoline`) stays alive and immutable across the syscall,
    // `segments.as_ptr()` points to `segments.len()` initialized entries, and
    // each physical target range is page-aligned within verified free RAM.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_kexec_load,
            layout.trampoline_phys as libc::c_ulong,
            segments.len() as libc::c_ulong,
            segments.as_ptr(),
            KEXEC_ARCH_AARCH64,
        )
    };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return Err(KexecError::Syscall(format!(
            "SYS_kexec_load(entry=0x{:x}, nr_segments={}, flags=0x{:x}) returned {rc}: {err}",
            layout.trampoline_phys,
            segments.len(),
            KEXEC_ARCH_AARCH64
        )));
    }

    println!(
        "[LIFERAFT] KEXEC_LOAD_DTB_OK native_arm64 kernel=0x{:x} (bytes={}, memsz=0x{:x}) initrd={:?} (bytes={}) dtb=0x{:x} (bytes={}) trampoline=0x{:x} invoking reboot(KEXEC)...",
        layout.kernel_phys,
        kernel.len(),
        layout.kernel_memsz,
        layout.initrd_phys.map(|p| format!("0x{p:x}")),
        combined_initrd.len(),
        layout.dtb_phys,
        final_dtb.len(),
        layout.trampoline_phys,
    );
    Ok(())
}

#[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
fn kexec_load_via_tool(
    kernel: &[u8],
    initrd_blobs: &[Vec<u8>],
    final_dtb: &[u8],
    cmdline: &str,
) -> Result<(), KexecError> {
    use std::path::Path;
    use std::process::Command;

    let kexec_bin = if Path::new("/sbin/kexec").exists() {
        "/sbin/kexec"
    } else if Path::new("/usr/sbin/kexec").exists() {
        "/usr/sbin/kexec"
    } else {
        "kexec"
    };

    let stage_dir = Path::new("/run/liferaft-kexec");
    let _ = std::fs::remove_dir_all(stage_dir);
    std::fs::create_dir_all(stage_dir)?;

    let kernel_path = stage_dir.join("kernel");
    let initrd_path = stage_dir.join("initrd");
    let dtb_path = stage_dir.join("board.dtb");

    let load_res = (|| -> Result<(), KexecError> {
        std::fs::write(&kernel_path, kernel)?;
        std::fs::write(&dtb_path, final_dtb)?;

        let mut cmd = Command::new(kexec_bin);
        cmd.arg("-c")
            .arg("-i")
            .arg("-l")
            .arg(&kernel_path)
            .arg(format!("--dtb={}", dtb_path.display()));

        if !initrd_blobs.is_empty() {
            let combined = combine_initrds(initrd_blobs);
            std::fs::write(&initrd_path, &combined)?;
            cmd.arg(format!("--initrd={}", initrd_path.display()));
        }
        if !cmdline.is_empty() {
            cmd.arg(format!("--command-line={cmdline}"));
        }

        let output = cmd
            .output()
            .map_err(|e| KexecError::Tool(format!("failed to execute {kexec_bin} -l: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Err(KexecError::Tool(format!(
                "{kexec_bin} -l exited with {}: stdout='{}' stderr='{}'",
                output.status,
                stdout.trim(),
                stderr.trim()
            )));
        }
        Ok(())
    })();

    let _ = std::fs::remove_dir_all(stage_dir);
    load_res?;

    println!(
        "[LIFERAFT] KEXEC_LOAD_DTB_OK normalized_kernel_bytes={} merged_dtb_bytes={} invoking reboot(KEXEC)...",
        kernel.len(),
        final_dtb.len()
    );
    Ok(())
}

/// Arm a crash kernel into the reserved `crashkernel=` region using
/// `memfd_create` + `SYS_kexec_file_load(..., KEXEC_FILE_ON_CRASH)`.
///
/// Returns the normalized (decompressed if needed) kernel image length in bytes.
#[cfg(target_os = "linux")]
pub fn kexec_file_load_crash(
    kernel_bytes: Vec<u8>,
    initrd_blobs: &[Vec<u8>],
    cmdline: &str,
) -> Result<usize, KexecError> {
    if let Ok(reserved) = crash_reserved_bytes() {
        if reserved == 0 {
            return Err(KexecError::NoCrashMemoryReserved);
        }
    }
    kexec_file_load_raw(kernel_bytes, initrd_blobs, cmdline, KEXEC_FILE_ON_CRASH)
}

#[cfg(target_os = "linux")]
fn kexec_file_load_raw(
    kernel_bytes: Vec<u8>,
    initrd_blobs: &[Vec<u8>],
    cmdline: &str,
    base_flags: u64,
) -> Result<usize, KexecError> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd;

    let kernel = normalize_kernel_image(kernel_bytes)?;
    let kernel_len = kernel.len();
    let kernel_fd = create_memfd("liferaft-kernel", &kernel)?;

    let mut flags: libc::c_ulong = base_flags as libc::c_ulong;
    let initrd_fd = if initrd_blobs.is_empty() {
        flags |= KEXEC_FILE_NO_INITRAMFS as libc::c_ulong;
        -1
    } else {
        let combined = combine_initrds(initrd_blobs);
        create_memfd("liferaft-initrd", &combined)?
    };

    let c_cmdline = CString::new(cmdline)
        .map_err(|e| KexecError::Syscall(format!("cmdline contains NUL byte: {e}")))?;
    let cmdline_ptr = if cmdline.is_empty() {
        std::ptr::null()
    } else {
        c_cmdline.as_ptr()
    };
    let cmdline_len = if cmdline.is_empty() {
        0
    } else {
        cmdline.len() + 1
    };

    #[cfg(target_arch = "aarch64")]
    const SYS_KEXEC_FILE_LOAD: libc::c_long = 294;
    #[cfg(target_arch = "x86_64")]
    const SYS_KEXEC_FILE_LOAD: libc::c_long = 320;

    // SAFETY: `kernel_fd` and (when non-negative) `initrd_fd` are valid open
    // memfds owned by this function; `cmdline_ptr` is either null (when
    // `cmdline_len == 0`) or a valid NUL-terminated C string of length
    // `cmdline_len` kept alive by `c_cmdline` for the duration of the syscall.
    let rc = unsafe {
        libc::syscall(
            SYS_KEXEC_FILE_LOAD,
            kernel_fd as libc::c_long,
            initrd_fd as libc::c_long,
            cmdline_len as libc::c_ulong,
            cmdline_ptr,
            flags,
        )
    };

    // SAFETY: `kernel_fd` and any non-negative `initrd_fd` were freshly created
    // by `create_memfd` and are uniquely owned here; wrapping them in `File`
    // closes each descriptor exactly once on drop.
    unsafe {
        let _ = std::fs::File::from_raw_fd(kernel_fd);
        if initrd_fd >= 0 {
            let _ = std::fs::File::from_raw_fd(initrd_fd);
        }
    }

    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return Err(KexecError::Syscall(format!(
            "SYS_kexec_file_load(flags=0x{flags:x}) returned {rc}: {err}"
        )));
    }

    Ok(kernel_len)
}

#[cfg(target_os = "linux")]
fn create_memfd(name: &str, data: &[u8]) -> Result<libc::c_int, KexecError> {
    use std::ffi::CString;
    use std::io::{Seek, SeekFrom, Write};
    use std::os::fd::{FromRawFd, IntoRawFd};

    let cname = CString::new(name)
        .map_err(|e| KexecError::Syscall(format!("invalid memfd name '{name}': {e}")))?;
    // SAFETY: `cname` is a valid NUL-terminated C string alive for the call.
    let fd = unsafe { libc::memfd_create(cname.as_ptr(), 0) };
    if fd < 0 {
        return Err(KexecError::Io(std::io::Error::last_os_error()));
    }
    // SAFETY: `fd >= 0` is a newly created, uniquely owned file descriptor.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    file.write_all(data)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(file.into_raw_fd())
}

#[cfg(not(target_os = "linux"))]
pub fn kexec_file_load_and_boot(
    _kernel_bytes: Vec<u8>,
    _initrd_blobs: &[Vec<u8>],
    _cmdline: &str,
) -> Result<(), KexecError> {
    Err(KexecError::UnsupportedOs)
}

#[cfg(not(target_os = "linux"))]
pub fn kexec_load_with_dtb_and_boot(
    _kernel_bytes: Vec<u8>,
    _initrd_blobs: &[Vec<u8>],
    _dtb_bytes: &[u8],
    _cmdline: &str,
) -> Result<(), KexecError> {
    Err(KexecError::UnsupportedOs)
}

#[cfg(not(target_os = "linux"))]
pub fn kexec_file_load_crash(
    _kernel_bytes: Vec<u8>,
    _initrd_blobs: &[Vec<u8>],
    _cmdline: &str,
) -> Result<usize, KexecError> {
    Err(KexecError::UnsupportedOs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    #[test]
    fn gunzips_compressed_kernel_image() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(b"RAW_ARM64_IMAGE_PAYLOAD").unwrap();
        let gz = encoder.finish().unwrap();

        let normalized = normalize_kernel_image(gz).unwrap();
        assert_eq!(normalized, b"RAW_ARM64_IMAGE_PAYLOAD");
    }

    #[test]
    fn leaves_uncompressed_kernel_untouched() {
        let raw = b"MZ\x90\x00bzImage-bytes".to_vec();
        let normalized = normalize_kernel_image(raw.clone()).unwrap();
        assert_eq!(normalized, raw);
    }

    #[test]
    fn pads_multi_initrd_to_4_byte_boundaries() {
        let combined = combine_initrds(&[vec![1, 2, 3], vec![4, 5]]);
        assert_eq!(combined, vec![1, 2, 3, 0, 4, 5, 0, 0]);
    }

    #[test]
    fn detects_la57_without_no5lvl() {
        let cpuinfo = "flags\t\t: fpu vme la57 avx2\n";
        assert!(check_la57_risk(cpuinfo, "console=ttyS0"));
        assert!(!check_la57_risk(cpuinfo, "console=ttyS0 no5lvl"));
    }

    #[test]
    fn builds_crash_cmdline_preserving_platform_flags() {
        let base = "console=ttyS0,115200 no5lvl quiet loglevel=4 liferaft.profile=dev liferaft.ipxe_url=http://10.0.2.2:18080/auto.ipxe liferaft.wait=0 crashkernel=256M";
        let crash = build_crash_cmdline(base, &["earlycon=uart8250,io,0x3f8,115200n8"]);
        assert!(crash.contains("console=ttyS0,115200"));
        assert!(crash.contains("no5lvl"));
        assert!(crash.contains("liferaft.mode=crash"));
        assert!(crash.contains("liferaft.wait=1"));
        assert!(crash.contains("nr_cpus=1"));
        assert!(crash.contains("reset_devices"));
        assert!(crash.contains("earlycon=uart8250,io,0x3f8,115200n8"));
        assert!(!crash.contains("liferaft.wait=0"));
        assert!(!crash.contains("crashkernel=256M"));
        assert!(!crash.contains(" quiet"));
    }

    #[test]
    fn parses_arm64_image_header_and_rejects_bad_magic() {
        let mut img = vec![0u8; 64];
        img[0x08..0x10].copy_from_slice(&0u64.to_le_bytes());
        img[0x10..0x18].copy_from_slice(&0x0482_0000u64.to_le_bytes());
        img[0x18..0x20].copy_from_slice(&0x0au64.to_le_bytes());
        img[0x38..0x3c].copy_from_slice(b"ARM\x64");

        let hdr = parse_arm64_image_header(&img).unwrap();
        assert_eq!(hdr.text_offset, 0);
        assert_eq!(hdr.image_size, 0x0482_0000);
        assert_eq!(hdr.flags, 0x0a);

        img[0x38] = b'X';
        assert!(parse_arm64_image_header(&img).is_err());
    }

    #[test]
    fn parses_rpi5_iomem_and_plans_non_overlapping_arm64_layout() {
        let rpi5_iomem = "\
00000000-0007ffff : reserved
00080000-3e3fffff : System RAM
  22920000-23e2ffff : Kernel code
  23e30000-2403ffff : reserved
  24040000-2437ffff : Kernel data
  36800000-3a7fffff : reserved
40000000-3ffffffff : System RAM
  fbfff000-ffffefff : reserved
  3ec600000-3fddfffff : reserved
";
        let free = parse_iomem_free_ram(rpi5_iomem);
        assert_eq!(free[0], (0x0008_0000, 0x2291_ffff));
        assert_eq!(free[1], (0x2438_0000, 0x367f_ffff));
        assert_eq!(free[2], (0x3a80_0000, 0x3e3f_ffff));
        assert_eq!(free[3], (0x4000_0000, 0xfbff_efff));
        assert_eq!(free[4], (0xffff_f000, 0x3_ec5f_ffff));

        let with_uefi_guard = subtract_reserved_ranges(
            &free,
            &[(0x4000_0000, 0x4000_ffff), (0x5000_0000, 0x5000_ffff)],
        );
        assert_eq!(with_uefi_guard[3], (0x4001_0000, 0x4fff_ffff));
        assert_eq!(with_uefi_guard[4], (0x5001_0000, 0xfbff_efff));

        let hdr = Arm64ImageHeader {
            text_offset: 0,
            image_size: 0x0482_0000,
            flags: 0x0a,
        };
        let layout =
            plan_arm64_kexec_layout(&free, &hdr, 75_628_544, 111_913_781, 85_275 + 4096, 4096)
                .unwrap();
        // Selects the largest <4 GiB free hole (0x4000_0000..0xfbff_efff) with 64 MiB edge headroom.
        assert_eq!(layout.kernel_phys, 0x4400_0000);
        assert_eq!(layout.kernel_phys % (2 * 1024 * 1024), 0);
        assert_eq!(layout.dtb_phys % (2 * 1024 * 1024), 0);
        let initrd_phys = layout.initrd_phys.unwrap();
        assert!(initrd_phys >= layout.kernel_phys + layout.kernel_memsz);
        assert!(layout.dtb_phys >= initrd_phys + layout.initrd_memsz);
        assert!(layout.trampoline_phys >= layout.dtb_phys + layout.dtb_memsz);
        assert!(layout.trampoline_phys + layout.trampoline_memsz - 1 <= free[3].1);
    }

    #[test]
    fn builds_48_byte_arm64_kexec_trampoline() {
        let tramp = build_arm64_kexec_trampoline(0x0020_0000, 0x0b50_0000);
        assert_eq!(tramp.len(), 48);
        assert_eq!(
            u32::from_le_bytes(tramp[0..4].try_into().unwrap()),
            0x5800_0100
        );
        assert_eq!(
            u32::from_le_bytes(tramp[4..8].try_into().unwrap()),
            0x5800_0131
        );
        assert_eq!(
            u32::from_le_bytes(tramp[20..24].try_into().unwrap()),
            0xd61f_0220
        );
        assert_eq!(
            u64::from_le_bytes(tramp[0x20..0x28].try_into().unwrap()),
            0x0b50_0000
        );
        assert_eq!(
            u64::from_le_bytes(tramp[0x28..0x30].try_into().unwrap()),
            0x0020_0000
        );
    }

    #[test]
    fn appends_clk_ignore_unused_only_for_rp1_sbsa_ttyama0() {
        let mut root = crate::fdt::FdtNode::new("");
        let mut pcie = crate::fdt::FdtNode::new("pcie@1000120000");
        let mut nexus = crate::fdt::FdtNode::new("rp1_nexus");
        let mut rp1 = crate::fdt::FdtNode::new("rp1");
        let mut uart = crate::fdt::FdtNode::new("serial@30000");
        uart.set_prop("compatible", b"arm,sbsa-uart\0".to_vec());
        uart.set_prop("status", b"okay\0".to_vec());
        rp1.children.push(uart);
        nexus.children.push(rp1);
        pcie.children.push(nexus);
        root.children.push(pcie);
        let dtb = crate::fdt::FdtBlob {
            boot_cpuid_phys: 0,
            mem_rsvmap: Vec::new(),
            root,
        }
        .to_bytes();

        assert!(crate::fdt::has_enabled_rp1_sbsa_uart(&dtb));
        assert_eq!(
            adjust_cmdline_for_dtb("console=tty0 console=ttyAMA0,115200 pti=on", &dtb),
            "console=tty0 console=ttyAMA0,115200 pti=on clk_ignore_unused"
        );
        // Drops earlier conflicting ttyAMA10 when ttyAMA0 is the preferred (last) ttyAMA console.
        assert_eq!(
            adjust_cmdline_for_dtb(
                "console=tty0 console=ttyAMA10,115200 console=ttyAMA0,115200 pti=on",
                &dtb
            ),
            "console=tty0 console=ttyAMA0,115200 pti=on clk_ignore_unused"
        );
        // Does not duplicate when already present.
        assert_eq!(
            adjust_cmdline_for_dtb("console=ttyAMA0,115200 clk_ignore_unused", &dtb),
            "console=ttyAMA0,115200 clk_ignore_unused"
        );
        // Untouched when ttyAMA10 is requested alone or listed after ttyAMA0.
        assert_eq!(
            adjust_cmdline_for_dtb("console=ttyAMA10,115200 pti=on", &dtb),
            "console=ttyAMA10,115200 pti=on"
        );
        assert_eq!(
            adjust_cmdline_for_dtb(
                "console=ttyAMA0,115200 console=ttyAMA10,115200 pti=on",
                &dtb
            ),
            "console=ttyAMA0,115200 console=ttyAMA10,115200 pti=on"
        );
        // Untouched when DTB does not have enabled RP1 SBSA UART.
        assert_eq!(
            adjust_cmdline_for_dtb("console=ttyAMA10,115200 console=ttyAMA0,115200", &[0u8; 8]),
            "console=ttyAMA10,115200 console=ttyAMA0,115200"
        );
    }

    #[test]
    fn arm64_kexec_layout_handles_no_initrd_high_ram_fallback_and_errors() {
        let header = Arm64ImageHeader {
            text_offset: 0,
            image_size: 32 * 1024 * 1024,
            flags: 0,
        };

        // Invalid page size (0 or non-power-of-two)
        assert!(plan_arm64_kexec_layout(&[(0, 0x1000_0000)], &header, 1024, 0, 4096, 0).is_err());
        assert!(
            plan_arm64_kexec_layout(&[(0, 0x1000_0000)], &header, 1024, 0, 4096, 3000).is_err()
        );

        // Oversized DTB (> 2 MiB)
        assert!(plan_arm64_kexec_layout(
            &[(0, 0x1000_0000)],
            &header,
            1024,
            0,
            ARM64_MAX_DTB_SIZE + 1,
            4096
        )
        .is_err());

        // No initrd (initrd_len == 0) + fallback to >4 GiB RAM when low hole is too small
        let holes = [
            (0x0000_0000, 0x00ff_ffff),     // 16 MiB <4G (too small for 32 MiB kernel)
            (0x1_0000_0000, 0x1_3fff_ffff), // 1 GiB >=4G (fits comfortably)
        ];
        let layout =
            plan_arm64_kexec_layout(&holes, &header, 24 * 1024 * 1024, 0, 128 * 1024, 4096)
                .expect("should fall back to >4 GiB RAM hole");
        assert!(layout.initrd_phys.is_none());
        assert_eq!(layout.initrd_memsz, 0);
        assert!(layout.kernel_phys >= 0x1_0000_0000);
        assert_eq!(layout.kernel_phys % (2 * 1024 * 1024), 0);
        assert_eq!(layout.dtb_phys % (2 * 1024 * 1024), 0);
        assert!(layout.dtb_phys >= layout.kernel_phys + layout.kernel_memsz);
        assert!(layout.trampoline_phys >= layout.dtb_phys + layout.dtb_memsz);

        // Tight hole without 64 MiB edge slack still fits via fallback to hole_start
        let tight = [(0x4000_0000, 0x42ff_ffff)]; // 48 MiB total
        let tight_layout =
            plan_arm64_kexec_layout(&tight, &header, 24 * 1024 * 1024, 0, 128 * 1024, 4096)
                .expect("should fit in tight hole without 64 MiB edge slack");
        assert_eq!(tight_layout.kernel_phys, 0x4000_0000);

        // Insufficient RAM fails cleanly
        assert!(plan_arm64_kexec_layout(
            &[(0x0000_0000, 0x00ff_ffff)],
            &header,
            24 * 1024 * 1024,
            0,
            4096,
            4096
        )
        .is_err());

        // parse_iomem_free_ram ignores malformed lines and splits around multiple exclusions
        let iomem = "not-a-valid-line
00000000-0fffffff : System RAM
  01000000-01ffffff : Kernel code
  05000000-05ffffff : Crash kernel
  bad-hex : ignored
10000000-0fffffff : Inverted range
20000000-2fffffff : PCI Bus 0000:00
  21000000-21ffffff : not under System RAM
";
        let free = parse_iomem_free_ram(iomem);
        assert_eq!(
            free,
            vec![
                (0x0000_0000, 0x00ff_ffff),
                (0x0200_0000, 0x04ff_ffff),
                (0x0600_0000, 0x0fff_ffff),
            ]
        );
    }
}
