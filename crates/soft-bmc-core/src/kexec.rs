use flate2::read::GzDecoder;
use std::io::Read;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum KexecError {
    #[error("x86_64 5-level paging (LA57) is active in this kernel; boot soft-bmc with `no5lvl` or `CONFIG_X86_5LEVEL=n` to safely kexec into Talos/4-level kernels")]
    La57Active,
    #[error("failed to decompress kernel image: {0}")]
    Decompress(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("kexec_file_load failed: {0}")]
    Syscall(String),
    #[error("kexec_file_load is only supported on Linux")]
    UnsupportedOs,
}

/// Normalize kernel bytes before passing them to `SYS_kexec_file_load`.
///
/// - On `aarch64`, kernels served over iPXE (including Talos `vmlinuz-arm64`)
///   are frequently gzip-compressed `Image.gz`, whereas Linux `arm64`'s
///   `kexec_file_load` requires an uncompressed ARM64 `Image` (or EFI zboot).
/// - Transparently gunzips gzip-framed kernel payloads while leaving x86_64
///   `bzImage` and raw ARM64 `Image` binaries untouched.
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
        // Only warn/fail if /proc/cpuinfo reports active address sizes > 48 bits
        // or la57 flag without no5lvl.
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
    use std::ffi::CString;
    use std::io::Write;
    use std::os::fd::FromRawFd;

    preflight_x86_la57_check()?;

    let kernel = normalize_kernel_image(kernel_bytes)?;
    let kernel_fd = create_memfd("soft-bmc-kernel", &kernel)?;

    let mut flags: libc::c_ulong = 0;
    let initrd_fd = if initrd_blobs.is_empty() {
        flags |= 0x0000_0004; // KEXEC_FILE_NO_INITRAMFS
        -1
    } else {
        let combined = combine_initrds(initrd_blobs);
        create_memfd("soft-bmc-initrd", &combined)?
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

    // Keep memfds alive until kexec_file_load returns, then close them.
    unsafe {
        let _ = std::fs::File::from_raw_fd(kernel_fd);
        if initrd_fd >= 0 {
            let _ = std::fs::File::from_raw_fd(initrd_fd);
        }
    }

    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return Err(KexecError::Syscall(format!(
            "SYS_kexec_file_load returned {rc}: {err}"
        )));
    }

    println!(
        "[SOFT-BMC] KEXEC_FILE_LOAD_OK normalized_kernel_bytes={} invoking reboot(KEXEC)...",
        kernel.len()
    );
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    unsafe {
        libc::sync();
        // LINUX_REBOOT_CMD_KEXEC = 0x45584543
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
}
