use thiserror::Error;

#[derive(Debug, Error)]
pub enum UkiError {
    #[error("invalid PE/COFF image: {0}")]
    InvalidPe(String),
    #[error("required UKI section `{0}` not found")]
    MissingSection(&'static str),
}

/// COFF `Machine` constant for `x86_64` (`IMAGE_FILE_MACHINE_AMD64`).
pub const PE_MACHINE_AMD64: u16 = 0x8664;
/// COFF `Machine` constant for `aarch64` (`IMAGE_FILE_MACHINE_ARM64`).
pub const PE_MACHINE_ARM64: u16 = 0xAA64;

/// Extracted payload sections from a Type #2 UEFI Unified Kernel Image (UKI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UkiAssets {
    pub linux: Vec<u8>,
    pub initrd: Vec<u8>,
    pub cmdline: String,
}

/// Structural metadata inspected from a PE/COFF UKI binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UkiPeMetadata {
    pub machine: u16,
    pub arch: Option<&'static str>,
    pub cmdline: String,
    pub uname: Option<String>,
    pub profile: Option<String>,
    pub linux_bytes: usize,
    pub initrd_bytes: usize,
}

/// Map a COFF `Machine` field to a normalized `liferaft` architecture string.
pub fn pe_machine_to_arch(machine: u16) -> Option<&'static str> {
    match machine {
        PE_MACHINE_AMD64 => Some("x86_64"),
        PE_MACHINE_ARM64 => Some("aarch64"),
        _ => None,
    }
}

/// Inspect a PE/COFF UKI binary without allocating full kernel/initrd buffers,
/// returning COFF machine/architecture, `.cmdline`, optional `.uname`, parsed
/// `liferaft.profile=...`, and section sizes.
pub fn inspect_uki_pe(pe_bytes: &[u8]) -> Result<UkiPeMetadata, UkiError> {
    if pe_bytes.len() < 0x40 || &pe_bytes[0..2] != b"MZ" {
        return Err(UkiError::InvalidPe("missing MZ DOS header".to_string()));
    }
    let pe_offset = read_u32_le(pe_bytes, 0x3c)? as usize;
    if pe_offset + 24 > pe_bytes.len() || &pe_bytes[pe_offset..pe_offset + 4] != b"PE\0\0" {
        return Err(UkiError::InvalidPe(
            "missing PE\\0\\0 signature".to_string(),
        ));
    }
    let coff = pe_offset + 4;
    let machine = read_u16_le(pe_bytes, coff)?;
    let num_sections = read_u16_le(pe_bytes, coff + 2)? as usize;
    let ptr_symbol_table = read_u32_le(pe_bytes, coff + 8)? as usize;
    let num_symbols = read_u32_le(pe_bytes, coff + 12)? as usize;
    let opt_hdr_size = read_u16_le(pe_bytes, coff + 16)? as usize;

    let string_table_offset = if ptr_symbol_table > 0 && num_symbols > 0 {
        ptr_symbol_table.checked_add(num_symbols.saturating_mul(18))
    } else {
        None
    };

    let section_table = coff
        .checked_add(20)
        .and_then(|v| v.checked_add(opt_hdr_size))
        .ok_or_else(|| UkiError::InvalidPe("section table offset overflow".to_string()))?;

    let mut linux_bytes: Option<usize> = None;
    let mut initrd_bytes: Option<usize> = None;
    let mut cmdline: Option<String> = None;
    let mut uname: Option<String> = None;

    for i in 0..num_sections {
        let off = section_table
            .checked_add(i * 40)
            .ok_or_else(|| UkiError::InvalidPe("section header overflow".to_string()))?;
        if off + 40 > pe_bytes.len() {
            return Err(UkiError::InvalidPe(
                "truncated PE section header table".to_string(),
            ));
        }

        let name = decode_section_name(&pe_bytes[off..off + 8], pe_bytes, string_table_offset);
        let virtual_size = read_u32_le(pe_bytes, off + 8)? as usize;
        let raw_size = read_u32_le(pe_bytes, off + 16)? as usize;
        let raw_ptr = read_u32_le(pe_bytes, off + 20)? as usize;

        if !matches!(name.as_str(), ".linux" | ".initrd" | ".cmdline" | ".uname") {
            continue;
        }
        let data_len = if virtual_size > 0 {
            virtual_size.min(raw_size)
        } else {
            raw_size
        };
        let end = raw_ptr
            .checked_add(data_len)
            .ok_or_else(|| UkiError::InvalidPe(format!("section `{name}` offset overflow")))?;
        if end > pe_bytes.len() {
            return Err(UkiError::InvalidPe(format!(
                "section `{name}` extends beyond end of PE file"
            )));
        }

        let slice = &pe_bytes[raw_ptr..end];
        match name.as_str() {
            ".linux" if linux_bytes.is_none() => linux_bytes = Some(data_len),
            ".initrd" if initrd_bytes.is_none() => initrd_bytes = Some(data_len),
            ".cmdline" if cmdline.is_none() => {
                cmdline = Some(
                    String::from_utf8_lossy(slice)
                        .trim_matches(|c: char| c == '\0' || c.is_whitespace())
                        .to_string(),
                );
            }
            ".uname" if uname.is_none() => {
                let text = String::from_utf8_lossy(slice)
                    .trim_matches(|c: char| c == '\0' || c.is_whitespace())
                    .to_string();
                if !text.is_empty() {
                    uname = Some(text);
                }
            }
            _ => {}
        }
    }

    let linux_bytes = linux_bytes.ok_or(UkiError::MissingSection(".linux"))?;
    let initrd_bytes = initrd_bytes.ok_or(UkiError::MissingSection(".initrd"))?;
    let cmdline = cmdline.ok_or(UkiError::MissingSection(".cmdline"))?;
    if linux_bytes == 0 || initrd_bytes == 0 {
        return Err(UkiError::InvalidPe(
            "UKI .linux and .initrd sections must be non-empty".to_string(),
        ));
    }
    let profile = cmdline
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("liferaft.profile="))
        .map(ToString::to_string);

    Ok(UkiPeMetadata {
        machine,
        arch: pe_machine_to_arch(machine),
        cmdline,
        uname,
        profile,
        linux_bytes,
        initrd_bytes,
    })
}

/// Validate that `pe_bytes` is a structurally valid Type #2 UKI compiled for
/// `expected_arch` (`aarch64` or `x86_64`) and optionally matching `expected_profile`.
pub fn validate_uki_pe_for_arch(
    pe_bytes: &[u8],
    expected_arch: &str,
    expected_profile: Option<&str>,
) -> Result<UkiPeMetadata, UkiError> {
    let meta = inspect_uki_pe(pe_bytes)?;
    match meta.arch {
        Some(actual) if actual == expected_arch => {}
        Some(actual) => {
            return Err(UkiError::InvalidPe(format!(
                "UKI PE architecture mismatch: binary is {actual} (machine 0x{:04x}), expected {expected_arch}",
                meta.machine
            )));
        }
        None => {
            return Err(UkiError::InvalidPe(format!(
                "unsupported PE COFF machine 0x{:04x} (expected {expected_arch})",
                meta.machine
            )));
        }
    }
    if let Some(want_profile) = expected_profile {
        match meta.profile.as_deref() {
            Some(actual) if actual == want_profile => {}
            Some(actual) => {
                return Err(UkiError::InvalidPe(format!(
                    "UKI cmdline profile mismatch: found liferaft.profile={actual}, expected {want_profile}"
                )));
            }
            None => {
                return Err(UkiError::InvalidPe(format!(
                    "UKI cmdline missing liferaft.profile={want_profile}"
                )));
            }
        }
    }
    Ok(meta)
}

/// Parse a PE/COFF UKI binary in pure Rust and extract `.linux`, `.initrd`, and
/// `.cmdline` sections using `VirtualSize` (excluding PE file alignment padding).
pub fn extract_uki(pe_bytes: &[u8]) -> Result<UkiAssets, UkiError> {
    if pe_bytes.len() < 0x40 || &pe_bytes[0..2] != b"MZ" {
        return Err(UkiError::InvalidPe("missing MZ DOS header".to_string()));
    }

    let pe_offset = read_u32_le(pe_bytes, 0x3c)? as usize;
    if pe_offset + 24 > pe_bytes.len() || &pe_bytes[pe_offset..pe_offset + 4] != b"PE\0\0" {
        return Err(UkiError::InvalidPe(
            "missing PE\\0\\0 signature".to_string(),
        ));
    }

    let coff = pe_offset + 4;
    let num_sections = read_u16_le(pe_bytes, coff + 2)? as usize;
    let ptr_symbol_table = read_u32_le(pe_bytes, coff + 8)? as usize;
    let num_symbols = read_u32_le(pe_bytes, coff + 12)? as usize;
    let opt_hdr_size = read_u16_le(pe_bytes, coff + 16)? as usize;

    let string_table_offset = if ptr_symbol_table > 0 && num_symbols > 0 {
        ptr_symbol_table.checked_add(num_symbols.saturating_mul(18))
    } else {
        None
    };

    let section_table = coff
        .checked_add(20)
        .and_then(|v| v.checked_add(opt_hdr_size))
        .ok_or_else(|| UkiError::InvalidPe("section table offset overflow".to_string()))?;

    let mut linux: Option<Vec<u8>> = None;
    let mut initrd: Option<Vec<u8>> = None;
    let mut cmdline: Option<String> = None;

    for i in 0..num_sections {
        let off = section_table
            .checked_add(i * 40)
            .ok_or_else(|| UkiError::InvalidPe("section header overflow".to_string()))?;
        if off + 40 > pe_bytes.len() {
            return Err(UkiError::InvalidPe(
                "truncated PE section header table".to_string(),
            ));
        }

        let name = decode_section_name(&pe_bytes[off..off + 8], pe_bytes, string_table_offset);
        let virtual_size = read_u32_le(pe_bytes, off + 8)? as usize;
        let raw_size = read_u32_le(pe_bytes, off + 16)? as usize;
        let raw_ptr = read_u32_le(pe_bytes, off + 20)? as usize;

        if !matches!(name.as_str(), ".linux" | ".initrd" | ".cmdline") {
            continue;
        }

        let data_len = if virtual_size > 0 {
            virtual_size.min(raw_size)
        } else {
            raw_size
        };
        let end = raw_ptr
            .checked_add(data_len)
            .ok_or_else(|| UkiError::InvalidPe(format!("section `{name}` offset overflow")))?;
        if end > pe_bytes.len() {
            return Err(UkiError::InvalidPe(format!(
                "section `{name}` extends beyond end of PE file"
            )));
        }

        let slice = &pe_bytes[raw_ptr..end];
        match name.as_str() {
            ".linux" if linux.is_none() => linux = Some(slice.to_vec()),
            ".initrd" if initrd.is_none() => initrd = Some(slice.to_vec()),
            ".cmdline" if cmdline.is_none() => {
                let text = String::from_utf8_lossy(slice)
                    .trim_matches(|c: char| c == '\0' || c.is_whitespace())
                    .to_string();
                cmdline = Some(text);
            }
            _ => {}
        }
    }

    Ok(UkiAssets {
        linux: linux.ok_or(UkiError::MissingSection(".linux"))?,
        initrd: initrd.ok_or(UkiError::MissingSection(".initrd"))?,
        cmdline: cmdline.ok_or(UkiError::MissingSection(".cmdline"))?,
    })
}

fn decode_section_name(
    raw_name: &[u8],
    pe_bytes: &[u8],
    string_table_offset: Option<usize>,
) -> String {
    let trimmed = raw_name
        .iter()
        .take_while(|&&b| b != 0)
        .copied()
        .collect::<Vec<u8>>();
    let s = String::from_utf8_lossy(&trimmed).into_owned();
    if let (Some(rest), Some(strtab)) = (s.strip_prefix('/'), string_table_offset) {
        if let Ok(rel) = rest.parse::<usize>() {
            if let Some(start) = strtab.checked_add(rel) {
                if start < pe_bytes.len() {
                    let bytes: Vec<u8> = pe_bytes[start..]
                        .iter()
                        .take_while(|&&b| b != 0)
                        .copied()
                        .collect();
                    return String::from_utf8_lossy(&bytes).into_owned();
                }
            }
        }
    }
    s
}

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, UkiError> {
    if off + 2 > buf.len() {
        return Err(UkiError::InvalidPe(
            "unexpected EOF reading u16".to_string(),
        ));
    }
    Ok(u16::from_le_bytes([buf[off], buf[off + 1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, UkiError> {
    if off + 4 > buf.len() {
        return Err(UkiError::InvalidPe(
            "unexpected EOF reading u32".to_string(),
        ));
    }
    Ok(u32::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_synthetic_uki(sections: &[(&str, &[u8], usize)]) -> Vec<u8> {
        let pe_offset: usize = 0x80;
        let opt_hdr_size: usize = 0;
        let sec_table_offset = pe_offset + 24 + opt_hdr_size;
        let mut raw_cursor = (sec_table_offset + sections.len() * 40 + 0x1ff) & !0x1ff;

        let mut img = vec![0u8; raw_cursor];
        img[0..2].copy_from_slice(b"MZ");
        img[0x3c..0x40].copy_from_slice(&(pe_offset as u32).to_le_bytes());
        img[pe_offset..pe_offset + 4].copy_from_slice(b"PE\0\0");
        img[pe_offset + 6..pe_offset + 8].copy_from_slice(&(sections.len() as u16).to_le_bytes());
        img[pe_offset + 20..pe_offset + 22].copy_from_slice(&(opt_hdr_size as u16).to_le_bytes());

        for (idx, (name, data, padded_raw_size)) in sections.iter().enumerate() {
            let hdr = sec_table_offset + idx * 40;
            let name_bytes = name.as_bytes();
            let copy_len = name_bytes.len().min(8);
            img[hdr..hdr + copy_len].copy_from_slice(&name_bytes[..copy_len]);
            // VirtualSize = exact logical size; SizeOfRawData = padded file size
            img[hdr + 8..hdr + 12].copy_from_slice(&(data.len() as u32).to_le_bytes());
            img[hdr + 16..hdr + 20].copy_from_slice(&(*padded_raw_size as u32).to_le_bytes());
            img[hdr + 20..hdr + 24].copy_from_slice(&(raw_cursor as u32).to_le_bytes());

            img.resize(raw_cursor + *padded_raw_size, 0);
            img[raw_cursor..raw_cursor + data.len()].copy_from_slice(data);
            raw_cursor += *padded_raw_size;
        }

        img
    }

    #[test]
    fn extracts_uki_sections_using_virtual_size() {
        let pe = build_synthetic_uki(&[
            (".osrel", b"ID=liferaft\n", 512),
            (".cmdline", b"console=ttyS0,115200 no5lvl\0", 512),
            (".linux", b"FAKE_LINUX_KERNEL", 512),
            (".initrd", b"FAKE_INITRD_CPIO", 512),
        ]);

        let assets = extract_uki(&pe).unwrap();
        assert_eq!(assets.linux, b"FAKE_LINUX_KERNEL");
        assert_eq!(assets.initrd, b"FAKE_INITRD_CPIO");
        assert_eq!(assets.cmdline, "console=ttyS0,115200 no5lvl");
    }

    #[test]
    fn rejects_non_pe_and_missing_sections() {
        assert!(matches!(
            extract_uki(b"not a pe"),
            Err(UkiError::InvalidPe(_))
        ));

        let pe = build_synthetic_uki(&[(".linux", b"K", 512)]);
        assert!(matches!(
            extract_uki(&pe),
            Err(UkiError::MissingSection(".initrd"))
        ));
    }

    #[test]
    fn validates_uki_pe_machine_arch_and_profile() {
        let mut arm_pe = build_synthetic_uki(&[
            (".uname", b"6.18.67-v8-4k+\0", 512),
            (
                ".cmdline",
                b"console=ttyAMA0,115200 nr_cpus=1 liferaft.profile=prod liferaft.wait=0\0",
                512,
            ),
            (".linux", b"ARM64_KERNEL", 512),
            (".initrd", b"ARM64_INITRD", 512),
        ]);
        let pe_off = u32::from_le_bytes(arm_pe[0x3c..0x40].try_into().unwrap()) as usize;
        arm_pe[pe_off + 4..pe_off + 6].copy_from_slice(&PE_MACHINE_ARM64.to_le_bytes());

        let meta = validate_uki_pe_for_arch(&arm_pe, "aarch64", Some("prod")).unwrap();
        assert_eq!(meta.arch, Some("aarch64"));
        assert_eq!(meta.profile.as_deref(), Some("prod"));
        assert_eq!(meta.uname.as_deref(), Some("6.18.67-v8-4k+"));

        assert!(validate_uki_pe_for_arch(&arm_pe, "x86_64", Some("prod")).is_err());
        assert!(validate_uki_pe_for_arch(&arm_pe, "aarch64", Some("dev")).is_err());
    }
}
