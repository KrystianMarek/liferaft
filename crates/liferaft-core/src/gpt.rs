use crc32fast::Hasher as Crc32Hasher;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// GPT EFI System Partition Type GUID (`C12A7328-F81F-11D2-BA4B-00A0C93EC93B`)
/// in standard UEFI mixed-endian binary representation.
pub const GPT_ESP_TYPE_GUID_RAW: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawGptHeader {
    pub my_lba: u64,
    pub alternate_lba: u64,
    pub first_usable_lba: u64,
    pub last_usable_lba: u64,
    pub disk_guid: [u8; 16],
    pub entries_lba: u64,
    pub num_entries: u32,
    pub entry_size: u32,
    pub header_crc32_valid: bool,
    pub entries_crc32_valid: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawGptEntry {
    pub number: u32,
    pub type_guid: [u8; 16],
    pub unique_guid: [u8; 16],
    pub start_lba: u64,
    pub end_lba: u64,
    pub attributes: u64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedGptTable {
    pub sector_size: u64,
    pub disk_size_bytes: u64,
    pub primary: RawGptHeader,
    pub backup: Option<RawGptHeader>,
    pub backup_valid: bool,
    pub backup_at_disk_end: bool,
    pub entries: Vec<RawGptEntry>,
    pub errors: Vec<String>,
}

/// Format a 16-byte UEFI/GPT mixed-endian GUID into lowercase hyphenated form.
pub fn format_gpt_guid_lower(raw: &[u8; 16]) -> String {
    let d1 = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let d2 = u16::from_le_bytes([raw[4], raw[5]]);
    let d3 = u16::from_le_bytes([raw[6], raw[7]]);
    format!(
        "{d1:08x}-{d2:04x}-{d3:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15]
    )
}

/// Format a 16-byte UEFI/GPT mixed-endian GUID into uppercase hyphenated form.
pub fn format_gpt_guid_upper(raw: &[u8; 16]) -> String {
    format_gpt_guid_lower(raw).to_ascii_uppercase()
}

/// Decode a GPT UTF-16LE partition name field (up to 72 bytes).
pub fn parse_gpt_part_name(raw: &[u8]) -> String {
    let mut u16s = Vec::with_capacity(raw.len() / 2);
    for &[lo, hi] in raw.as_chunks::<2>().0 {
        let code = u16::from_le_bytes([lo, hi]);
        if code == 0 {
            break;
        }
        u16s.push(code);
    }
    String::from_utf16_lossy(&u16s).trim().to_string()
}

/// Query logical block size of a block device on Linux via `BLKSSZGET` ioctl.
#[cfg(target_os = "linux")]
pub fn ioctl_logical_sector_size(file: &File) -> Option<u64> {
    use std::os::fd::AsRawFd;
    // _IO(0x12, 104) = 0x1268 on Linux across x86_64 and aarch64
    const BLKSSZGET: libc::Ioctl = 0x1268;
    let mut ssz: libc::c_int = 0;
    // SAFETY: `file` is an open descriptor and `BLKSSZGET` writes a single
    // `c_int` into `&mut ssz`, which is valid and aligned for the call.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), BLKSSZGET, &mut ssz) };
    if rc == 0 && (ssz == 512 || ssz == 4096) {
        Some(ssz as u64)
    } else {
        None
    }
}

#[cfg(not(target_os = "linux"))]
pub fn ioctl_logical_sector_size(_file: &File) -> Option<u64> {
    None
}

/// Query total byte size of a block device on Linux via `BLKGETSIZE64` ioctl,
/// falling back to `File::seek(SeekFrom::End(0))` for regular files.
#[cfg(target_os = "linux")]
pub fn device_or_file_size_bytes(file: &mut File) -> Result<u64, String> {
    use std::os::fd::AsRawFd;
    // _IOR(0x12, 114, size_t) = 0x80081272 on 64-bit Linux
    const BLKGETSIZE64: libc::Ioctl = 0x8008_1272u32 as libc::Ioctl;
    let mut size: u64 = 0;
    // SAFETY: `file` is an open descriptor and `BLKGETSIZE64` writes a single
    // `u64` into `&mut size`, which is valid and aligned for the call.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), BLKGETSIZE64, &mut size) };
    if rc == 0 && size > 0 {
        return Ok(size);
    }
    file.seek(SeekFrom::End(0))
        .map_err(|e| format!("failed to determine device/file size: {e}"))
}

#[cfg(not(target_os = "linux"))]
pub fn device_or_file_size_bytes(file: &mut File) -> Result<u64, String> {
    file.seek(SeekFrom::End(0))
        .map_err(|e| format!("failed to determine file size: {e}"))
}

/// Detect the logical sector size for a disk device (or raw image fixture).
///
/// Uses sysfs `/sys/block/<name>/queue/logical_block_size` when available,
/// then Linux `BLKSSZGET` ioctl, then probes LBA 1 at 512 and 4096 bytes.
pub fn detect_logical_sector_size(disk_name: Option<&str>, disk_dev: &Path) -> Option<u64> {
    if let Some(name) = disk_name {
        if let Ok(raw) =
            std::fs::read_to_string(format!("/sys/block/{name}/queue/logical_block_size"))
        {
            if let Ok(sz) = raw.trim().parse::<u64>() {
                if sz == 512 || sz == 4096 {
                    return Some(sz);
                }
            }
        }
    }
    let mut f = File::open(disk_dev).ok()?;
    if let Some(ssz) = ioctl_logical_sector_size(&f) {
        return Some(ssz);
    }
    // Probe LBA 1 signature at 512 then 4096 bytes for raw image fixtures.
    [512u64, 4096u64]
        .into_iter()
        .find(|&candidate| probe_gpt_header_at(&mut f, candidate, 1).is_some())
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut h = Crc32Hasher::new();
    h.update(bytes);
    h.finalize()
}

fn read_u32_le(buf: &[u8], offset: usize) -> Result<u32, String> {
    let bytes: [u8; 4] = buf
        .get(offset..offset + 4)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| format!("truncated GPT field at offset {offset} (need 4 bytes)"))?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64_le(buf: &[u8], offset: usize) -> Result<u64, String> {
    let bytes: [u8; 8] = buf
        .get(offset..offset + 8)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| format!("truncated GPT field at offset {offset} (need 8 bytes)"))?;
    Ok(u64::from_le_bytes(bytes))
}

fn read_bytes_16(buf: &[u8], offset: usize) -> Result<[u8; 16], String> {
    buf.get(offset..offset + 16)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| format!("truncated GPT GUID at offset {offset} (need 16 bytes)"))
}

fn read_header_at(
    f: &mut File,
    sector_size: u64,
    lba: u64,
) -> Result<Option<(RawGptHeader, u32)>, String> {
    let offset = lba
        .checked_mul(sector_size)
        .ok_or_else(|| format!("LBA overflow for lba={lba} sector_size={sector_size}"))?;
    f.seek(SeekFrom::Start(offset))
        .map_err(|e| format!("seek to LBA {lba} (offset {offset}) failed: {e}"))?;

    let mut base = [0u8; 92];
    if let Err(e) = f.read_exact(&mut base) {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            return Ok(None);
        }
        return Err(format!("read GPT header at LBA {lba} failed: {e}"));
    }

    if &base[0..8] != b"EFI PART" {
        return Ok(None);
    }

    let header_size = read_u32_le(&base, 12)? as usize;
    if header_size < 92 || header_size > sector_size as usize {
        return Err(format!(
            "invalid GPT header size {header_size} at LBA {lba} (sector_size={sector_size})"
        ));
    }

    let mut full_hdr = vec![0u8; header_size];
    full_hdr[..92].copy_from_slice(&base);
    if header_size > 92 {
        f.read_exact(&mut full_hdr[92..])
            .map_err(|e| format!("read extended GPT header at LBA {lba} failed: {e}"))?;
    }

    let stored_hdr_crc = read_u32_le(&full_hdr, 16)?;
    let mut crc_buf = full_hdr.clone();
    crc_buf[16..20].fill(0);
    let computed_hdr_crc = crc32(&crc_buf);

    let my_lba = read_u64_le(&full_hdr, 24)?;
    let alternate_lba = read_u64_le(&full_hdr, 32)?;
    let first_usable_lba = read_u64_le(&full_hdr, 40)?;
    let last_usable_lba = read_u64_le(&full_hdr, 48)?;
    let disk_guid = read_bytes_16(&full_hdr, 56)?;
    let entries_lba = read_u64_le(&full_hdr, 72)?;
    let num_entries = read_u32_le(&full_hdr, 80)?;
    let entry_size = read_u32_le(&full_hdr, 84)?;
    let stored_entries_crc = read_u32_le(&full_hdr, 88)?;

    Ok(Some((
        RawGptHeader {
            my_lba,
            alternate_lba,
            first_usable_lba,
            last_usable_lba,
            disk_guid,
            entries_lba,
            num_entries,
            entry_size,
            header_crc32_valid: stored_hdr_crc == computed_hdr_crc,
            entries_crc32_valid: false,
        },
        stored_entries_crc,
    )))
}

fn probe_gpt_header_at(f: &mut File, sector_size: u64, lba: u64) -> Option<RawGptHeader> {
    match read_header_at(f, sector_size, lba) {
        Ok(Some((hdr, _))) if hdr.header_crc32_valid && hdr.my_lba == lba => Some(hdr),
        _ => None,
    }
}

fn read_entries_array(
    f: &mut File,
    sector_size: u64,
    hdr: &RawGptHeader,
) -> Result<(Vec<u8>, Vec<RawGptEntry>), String> {
    let entry_size = hdr.entry_size as usize;
    let num_entries = hdr.num_entries as usize;
    if !(128..=4096).contains(&entry_size) || !(1..=4096).contains(&num_entries) {
        return Err(format!(
            "unsupported GPT entry array parameters: num_entries={num_entries} entry_size={entry_size}"
        ));
    }
    let total_bytes = num_entries
        .checked_mul(entry_size)
        .ok_or_else(|| "GPT entry array size overflow".to_string())?;
    let entries_offset = hdr
        .entries_lba
        .checked_mul(sector_size)
        .ok_or_else(|| "GPT entries_lba byte offset overflow".to_string())?;
    f.seek(SeekFrom::Start(entries_offset))
        .map_err(|e| format!("seek to GPT entries at LBA {} failed: {e}", hdr.entries_lba))?;

    let mut raw_array = vec![0u8; total_bytes];
    f.read_exact(&mut raw_array)
        .map_err(|e| format!("read GPT entry array ({total_bytes} bytes) failed: {e}"))?;

    let mut entries = Vec::new();
    for idx in 0..num_entries {
        let off = idx * entry_size;
        let slice = &raw_array[off..off + entry_size];
        if slice[0..16].iter().all(|&b| b == 0) {
            continue;
        }
        let type_guid = read_bytes_16(slice, 0)?;
        let unique_guid = read_bytes_16(slice, 16)?;
        let start_lba = read_u64_le(slice, 32)?;
        let end_lba = read_u64_le(slice, 40)?;
        let attributes = read_u64_le(slice, 48)?;
        let name = parse_gpt_part_name(&slice[56..128]);
        entries.push(RawGptEntry {
            number: (idx + 1) as u32,
            type_guid,
            unique_guid,
            start_lba,
            end_lba,
            attributes,
            name,
        });
    }
    Ok((raw_array, entries))
}

/// Parse and verify both primary and backup GPT headers and partition entry arrays.
///
/// Returns `Ok(None)` when the disk has no `"EFI PART"` GPT signature at LBA 1
/// (e.g., blank or MBR-only disk), and `Err(...)` when the device cannot be read.
pub fn parse_gpt_with_sector_size(
    disk_dev: &Path,
    sector_size: u64,
) -> Result<Option<ParsedGptTable>, String> {
    if sector_size != 512 && sector_size != 4096 {
        return Err(format!("unsupported logical sector size: {sector_size}"));
    }

    let mut f =
        File::open(disk_dev).map_err(|e| format!("failed to open {}: {e}", disk_dev.display()))?;
    let disk_size_bytes = device_or_file_size_bytes(&mut f)?;

    let Some((mut primary, primary_entries_crc)) = read_header_at(&mut f, sector_size, 1)? else {
        return Ok(None);
    };

    let mut errors = Vec::new();
    if primary.my_lba != 1 {
        errors.push(format!(
            "primary GPT my_lba={} (expected 1)",
            primary.my_lba
        ));
    }
    if !primary.header_crc32_valid {
        errors.push("primary GPT header CRC32 mismatch".to_string());
    }

    let (raw_primary_entries, entries) = match read_entries_array(&mut f, sector_size, &primary) {
        Ok(res) => res,
        Err(e) => {
            errors.push(format!("primary GPT entry array unreadable: {e}"));
            (Vec::new(), Vec::new())
        }
    };

    if !raw_primary_entries.is_empty() {
        primary.entries_crc32_valid = crc32(&raw_primary_entries) == primary_entries_crc;
        if !primary.entries_crc32_valid {
            errors.push("primary GPT partition array CRC32 mismatch".to_string());
        }
    }

    let total_sectors = disk_size_bytes / sector_size;
    let expected_end_lba = total_sectors.saturating_sub(1);
    let backup_at_disk_end = primary.alternate_lba == expected_end_lba && expected_end_lba > 1;

    // Verify backup GPT header at primary.alternate_lba (which may sit at old disk
    // end right after disk growth before `sgdisk -e` relocates it).
    let mut backup_opt = None;
    let mut backup_valid = false;
    if primary.alternate_lba > 1 && primary.alternate_lba <= expected_end_lba {
        match read_header_at(&mut f, sector_size, primary.alternate_lba) {
            Ok(Some((mut b_hdr, b_entries_crc))) => {
                if let Ok((b_raw_entries, _)) = read_entries_array(&mut f, sector_size, &b_hdr) {
                    b_hdr.entries_crc32_valid = crc32(&b_raw_entries) == b_entries_crc;
                    if b_raw_entries != raw_primary_entries {
                        errors.push(
                            "backup GPT partition entry array differs from primary".to_string(),
                        );
                    }
                } else {
                    errors.push("backup GPT partition entry array unreadable".to_string());
                }

                if !b_hdr.header_crc32_valid {
                    errors.push("backup GPT header CRC32 mismatch".to_string());
                }
                if !b_hdr.entries_crc32_valid {
                    errors.push("backup GPT partition array CRC32 mismatch".to_string());
                }
                if b_hdr.my_lba != primary.alternate_lba {
                    errors.push(format!(
                        "backup GPT my_lba={} != primary.alternate_lba={}",
                        b_hdr.my_lba, primary.alternate_lba
                    ));
                }
                if b_hdr.alternate_lba != 1 {
                    errors.push(format!(
                        "backup GPT alternate_lba={} (expected 1)",
                        b_hdr.alternate_lba
                    ));
                }
                if b_hdr.disk_guid != primary.disk_guid {
                    errors.push("backup GPT disk GUID differs from primary".to_string());
                }

                backup_valid = b_hdr.header_crc32_valid
                    && b_hdr.entries_crc32_valid
                    && b_hdr.my_lba == primary.alternate_lba
                    && b_hdr.alternate_lba == 1
                    && b_hdr.disk_guid == primary.disk_guid
                    && !errors
                        .iter()
                        .any(|e| e.contains("backup GPT partition entry array differs"));
                backup_opt = Some(b_hdr);
            }
            Ok(None) => {
                errors.push(format!(
                    "backup GPT header missing at alternate_lba={}",
                    primary.alternate_lba
                ));
            }
            Err(e) => {
                errors.push(format!("failed to read backup GPT header: {e}"));
            }
        }
    } else {
        errors.push(format!(
            "primary GPT alternate_lba={} out of disk range (last_lba={expected_end_lba})",
            primary.alternate_lba
        ));
    }

    Ok(Some(ParsedGptTable {
        sector_size,
        disk_size_bytes,
        primary,
        backup: backup_opt,
        backup_valid,
        backup_at_disk_end,
        entries,
        errors,
    }))
}

/// Auto-detect logical sector size (512 or 4096) and parse GPT from a disk or image file.
pub fn parse_gpt_auto(
    disk_dev: &Path,
    disk_name: Option<&str>,
) -> Result<Option<ParsedGptTable>, String> {
    let sector_size = detect_logical_sector_size(disk_name, disk_dev).unwrap_or(512);
    if let Some(table) = parse_gpt_with_sector_size(disk_dev, sector_size)? {
        return Ok(Some(table));
    }
    // If explicit sector_size failed to find GPT on a regular file fixture, try the other size.
    if disk_name.is_none() {
        let alt = if sector_size == 512 { 4096 } else { 512 };
        return parse_gpt_with_sector_size(disk_dev, alt);
    }
    Ok(None)
}

/// Compute lowercase hex SHA-256 over an exact byte range `[start_byte, start_byte + length)`
/// of a raw disk or file using bounded streaming I/O (256 KiB buffer).
pub fn sha256_byte_range(path: &Path, start_byte: u64, length: u64) -> Result<String, String> {
    let mut f = File::open(path)
        .map_err(|e| format!("failed to open {} for SHA-256: {e}", path.display()))?;
    f.seek(SeekFrom::Start(start_byte))
        .map_err(|e| format!("seek({}, {}) failed: {e}", path.display(), start_byte))?;

    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut remaining = length;
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = f
            .read(&mut buf[..want])
            .map_err(|e| format!("read error while hashing {}: {e}", path.display()))?;
        if n == 0 {
            return Err(format!(
                "unexpected EOF while hashing {} ({} bytes remaining of {})",
                path.display(),
                remaining,
                length
            ));
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }

    let digest = hasher.finalize();
    Ok(encode_hex_lower(&digest))
}

/// Encode bytes as lowercase hexadecimal string.
pub fn encode_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
pub mod test_fixtures {
    use super::*;

    /// Spec for building a synthetic GPT disk image in tests (supports both 512e and 4Kn).
    pub struct FixturePart {
        pub number: u32,
        pub type_guid: [u8; 16],
        pub unique_guid: [u8; 16],
        pub start_lba: u64,
        pub end_lba: u64,
        pub name: String,
        pub payload: Vec<u8>,
    }

    /// Build a valid GPT disk image with primary + backup headers, valid CRC32s,
    /// and optional partition payload data at `sector_size` (512 or 4096).
    pub fn build_gpt_image(
        sector_size: u64,
        total_sectors: u64,
        disk_guid: [u8; 16],
        parts: &[FixturePart],
    ) -> Vec<u8> {
        let ssz = sector_size as usize;
        let mut img = vec![0u8; (total_sectors as usize) * ssz];

        let num_entries: u32 = 128;
        let entry_size: u32 = 128;
        let entries_bytes_len = (num_entries * entry_size) as usize;
        let entries_sectors = (entries_bytes_len as u64).div_ceil(sector_size);

        let primary_entries_lba: u64 = 2;
        let first_usable_lba: u64 = primary_entries_lba + entries_sectors;
        let backup_hdr_lba: u64 = total_sectors - 1;
        let backup_entries_lba: u64 = backup_hdr_lba - entries_sectors;
        let last_usable_lba: u64 = backup_entries_lba - 1;

        let mut entries_buf = vec![0u8; entries_bytes_len];
        for p in parts {
            let off = ((p.number - 1) as usize) * (entry_size as usize);
            entries_buf[off..off + 16].copy_from_slice(&p.type_guid);
            entries_buf[off + 16..off + 32].copy_from_slice(&p.unique_guid);
            entries_buf[off + 32..off + 40].copy_from_slice(&p.start_lba.to_le_bytes());
            entries_buf[off + 40..off + 48].copy_from_slice(&p.end_lba.to_le_bytes());
            for (i, u) in p.name.encode_utf16().take(36).enumerate() {
                entries_buf[off + 56 + i * 2..off + 56 + i * 2 + 2]
                    .copy_from_slice(&u.to_le_bytes());
            }
            if !p.payload.is_empty() {
                let byte_off = (p.start_lba as usize) * ssz;
                img[byte_off..byte_off + p.payload.len()].copy_from_slice(&p.payload);
            }
        }
        let entries_crc = crc32(&entries_buf);

        let write_hdr = |buf: &mut [u8], my_lba: u64, alt_lba: u64, entries_lba: u64| {
            let off = (my_lba as usize) * ssz;
            let h = &mut buf[off..off + 92];
            h[0..8].copy_from_slice(b"EFI PART");
            h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
            h[12..16].copy_from_slice(&92u32.to_le_bytes());
            h[16..20].fill(0);
            h[24..32].copy_from_slice(&my_lba.to_le_bytes());
            h[32..40].copy_from_slice(&alt_lba.to_le_bytes());
            h[40..48].copy_from_slice(&first_usable_lba.to_le_bytes());
            h[48..56].copy_from_slice(&last_usable_lba.to_le_bytes());
            h[56..72].copy_from_slice(&disk_guid);
            h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
            h[80..84].copy_from_slice(&num_entries.to_le_bytes());
            h[84..88].copy_from_slice(&entry_size.to_le_bytes());
            h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
            let hc = crc32(h);
            h[16..20].copy_from_slice(&hc.to_le_bytes());
        };

        // Write primary and backup entry arrays
        let p_off = (primary_entries_lba as usize) * ssz;
        img[p_off..p_off + entries_bytes_len].copy_from_slice(&entries_buf);
        let b_off = (backup_entries_lba as usize) * ssz;
        img[b_off..b_off + entries_bytes_len].copy_from_slice(&entries_buf);

        write_hdr(&mut img, 1, backup_hdr_lba, primary_entries_lba);
        write_hdr(&mut img, backup_hdr_lba, 1, backup_entries_lba);
        img
    }
}

#[cfg(test)]
mod tests {
    use super::test_fixtures::{build_gpt_image, FixturePart};
    use super::*;

    fn write_temp_image(name: &str, data: &[u8]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "liferaft-gpt-test-{}-{}-{name}.img",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&p, data).unwrap();
        p
    }

    #[test]
    fn parses_512e_and_4kn_gpt_headers_and_verifies_backup_and_sha256() {
        let disk_guid = [0x11u8; 16];
        let esp_guid = [0x22u8; 16];

        for sector_size in [512u64, 4096u64] {
            let total_sectors = 256;
            let start_lba = 40;
            let end_lba = 100;
            let payload = b"LIFERAFT-ESP-TEST-PAYLOAD".to_vec();
            let img = build_gpt_image(
                sector_size,
                total_sectors,
                disk_guid,
                &[FixturePart {
                    number: 1,
                    type_guid: GPT_ESP_TYPE_GUID_RAW,
                    unique_guid: esp_guid,
                    start_lba,
                    end_lba,
                    name: "EFI System Partition".to_string(),
                    payload: payload.clone(),
                }],
            );
            let path = write_temp_image(&format!("ssz-{sector_size}"), &img);

            let parsed = parse_gpt_auto(&path, None)
                .expect("should parse GPT")
                .expect("GPT should be present");
            assert_eq!(parsed.sector_size, sector_size);
            assert!(parsed.primary.header_crc32_valid);
            assert!(parsed.primary.entries_crc32_valid);
            assert!(parsed.backup_valid);
            assert!(parsed.backup_at_disk_end);
            assert!(parsed.errors.is_empty(), "errors: {:?}", parsed.errors);
            assert_eq!(parsed.entries.len(), 1);
            assert_eq!(parsed.entries[0].number, 1);
            assert_eq!(parsed.entries[0].unique_guid, esp_guid);
            assert_eq!(parsed.entries[0].name, "EFI System Partition");

            let start_byte = start_lba * sector_size;
            let size_bytes = (end_lba - start_lba + 1) * sector_size;
            let hash = sha256_byte_range(&path, start_byte, size_bytes).unwrap();
            let expected = encode_hex_lower(&Sha256::digest(
                &img[start_byte as usize..(start_byte + size_bytes) as usize],
            ));
            assert_eq!(hash, expected);

            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn detects_corrupted_backup_gpt_header() {
        let mut img = build_gpt_image(
            4096,
            256,
            [0x33u8; 16],
            &[FixturePart {
                number: 1,
                type_guid: GPT_ESP_TYPE_GUID_RAW,
                unique_guid: [0x44u8; 16],
                start_lba: 40,
                end_lba: 100,
                name: "ESP".to_string(),
                payload: vec![],
            }],
        );
        // Corrupt a byte inside the backup GPT header at LBA 255
        let backup_off = 255 * 4096 + 60;
        img[backup_off] ^= 0xff;
        let path = write_temp_image("corrupt-backup", &img);

        let parsed = parse_gpt_with_sector_size(&path, 4096)
            .unwrap()
            .expect("primary GPT should still parse");
        assert!(parsed.primary.header_crc32_valid);
        assert!(!parsed.backup_valid);
        assert!(
            parsed.errors.iter().any(|e| e.contains("backup GPT")),
            "expected backup GPT error, got {:?}",
            parsed.errors
        );

        let _ = std::fs::remove_file(&path);
    }
}
