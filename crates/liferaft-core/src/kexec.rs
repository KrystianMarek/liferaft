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
    unsafe {
        libc::sync();
        let r = libc::reboot(libc::LINUX_REBOOT_CMD_KEXEC);
        if r != 0 {
            let err = std::io::Error::last_os_error();
            return Err(KexecError::Syscall(format!(
                "reboot(LINUX_REBOOT_CMD_KEXEC) failed: {err}"
            )));
        }
    }

    Ok(())
}

/// Load a Linux kernel + optional combined initrd + explicit DTB + cmdline via
/// `/sbin/kexec -l` (classic `SYS_kexec_load`, which accepts `--dtb=` on
/// `aarch64`), then execute `reboot(KEXEC)`.
///
/// When `/sys/firmware/fdt` is readable, runtime board properties (memory map,
/// reserved-memory including TF-A, UEFI handoff tables, factory Ethernet MAC,
/// and firmware-enabled PCIe/UART ports) are merged from the live FDT into the
/// target DTB before loading.
#[cfg(target_os = "linux")]
pub fn kexec_load_with_dtb_and_boot(
    kernel_bytes: Vec<u8>,
    initrd_blobs: &[Vec<u8>],
    dtb_bytes: &[u8],
    cmdline: &str,
) -> Result<(), KexecError> {
    use std::io::Write;
    use std::path::Path;
    use std::process::Command;

    preflight_x86_la57_check()?;

    let kernel = normalize_kernel_image(kernel_bytes)?;
    let final_dtb = match std::fs::read("/sys/firmware/fdt") {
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
        std::fs::write(&kernel_path, &kernel)?;
        std::fs::write(&dtb_path, &final_dtb)?;

        let mut cmd = Command::new(kexec_bin);
        cmd.arg("-l")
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
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    unsafe {
        libc::sync();
        let r = libc::reboot(libc::LINUX_REBOOT_CMD_KEXEC);
        if r != 0 {
            let err = std::io::Error::last_os_error();
            return Err(KexecError::Syscall(format!(
                "reboot(LINUX_REBOOT_CMD_KEXEC) failed: {err}"
            )));
        }
    }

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

    let cname = CString::new(name).expect("static memfd name");
    let fd = unsafe { libc::memfd_create(cname.as_ptr(), 0) };
    if fd < 0 {
        return Err(KexecError::Io(std::io::Error::last_os_error()));
    }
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
}
