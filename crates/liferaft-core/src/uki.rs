use thiserror::Error;

#[derive(Debug, Error)]
pub enum UkiError {
    #[error("invalid PE/COFF image: {0}")]
    InvalidPe(String),
    #[error("required UKI section `{0}` not found")]
    MissingSection(&'static str),
}

/// Extracted payload sections from a Type #2 UEFI Unified Kernel Image (UKI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UkiAssets {
    pub linux: Vec<u8>,
    pub initrd: Vec<u8>,
    pub cmdline: String,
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
}
