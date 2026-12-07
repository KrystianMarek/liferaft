use std::path::{Path, PathBuf};

/// GPT EFI System Partition Type GUID (`C12A7328-F81F-11D2-BA4B-00A0C93EC93B`)
/// in standard UEFI mixed-endian binary representation.
const GPT_ESP_TYPE_GUID: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];

/// Search common existing mount points for a `soft-bmc*.efi` UKI.
pub fn find_uki_in_existing_mounts() -> Option<PathBuf> {
    for candidate in ["/boot/efi", "/efi", "/boot/EFI", "/mnt/esp"] {
        let p = Path::new(candidate);
        if let Some(uki) = find_uki_in_esp(p) {
            return Some(uki);
        }
    }
    None
}

/// Find the first `EFI/Linux/soft-bmc*.efi` file under an ESP root directory.
pub fn find_uki_in_esp(esp_root: &Path) -> Option<PathBuf> {
    let linux_dir = esp_root.join("EFI").join("Linux");
    let entries = std::fs::read_dir(&linux_dir).ok()?;
    let mut candidates: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("soft-bmc") && n.ends_with(".efi"))
                .unwrap_or(false)
        })
        .collect();
    candidates.sort();
    candidates.into_iter().next()
}

/// Discover the first GPT EFI System Partition block device by reading GPT
/// partition tables directly from `/sys/block/*` (no external `blkid` needed).
pub fn discover_esp_device() -> Option<PathBuf> {
    let entries = std::fs::read_dir("/sys/block").ok()?;
    let mut disks: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| {
            !name.starts_with("loop")
                && !name.starts_with("ram")
                && !name.starts_with("dm-")
                && !name.starts_with("zram")
        })
        .collect();
    disks.sort();

    for disk in disks {
        let dev_path = PathBuf::from(format!("/dev/{disk}"));
        if let Some(part_num) = find_gpt_esp_partition_number(&dev_path) {
            let needs_p = disk
                .chars()
                .last()
                .map(|c| c.is_ascii_digit())
                .unwrap_or(false);
            let part_dev = if needs_p {
                PathBuf::from(format!("/dev/{disk}p{part_num}"))
            } else {
                PathBuf::from(format!("/dev/{disk}{part_num}"))
            };
            if part_dev.exists() {
                return Some(part_dev);
            }
        }
    }
    None
}

/// Retry ESP discovery briefly to tolerate asynchronous block device probing.
pub fn discover_esp_device_with_retry(attempts: usize, delay_ms: u64) -> Option<PathBuf> {
    for attempt in 0..attempts {
        if let Some(dev) = discover_esp_device() {
            return Some(dev);
        }
        if attempt + 1 < attempts {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
    }
    None
}

/// Parse a GPT primary header at LBA 1 and return the 1-based partition index
/// of the first EFI System Partition entry.
pub fn find_gpt_esp_partition_number(disk_dev: &Path) -> Option<u32> {
    use std::io::{Read, Seek, SeekFrom};

    let mut f = std::fs::File::open(disk_dev).ok()?;
    let mut hdr = [0u8; 92];
    f.seek(SeekFrom::Start(512)).ok()?;
    f.read_exact(&mut hdr).ok()?;
    if &hdr[0..8] != b"EFI PART" {
        return None;
    }

    let entries_lba = u64::from_le_bytes(hdr[72..80].try_into().ok()?);
    let num_entries = u32::from_le_bytes(hdr[80..84].try_into().ok()?) as usize;
    let entry_size = u32::from_le_bytes(hdr[84..88].try_into().ok()?) as usize;
    if entry_size < 128 || num_entries == 0 || num_entries > 1024 {
        return None;
    }

    f.seek(SeekFrom::Start(entries_lba * 512)).ok()?;
    let mut entry = vec![0u8; entry_size];
    for idx in 0..num_entries {
        if f.read_exact(&mut entry).is_err() {
            break;
        }
        if entry[0..16] == GPT_ESP_TYPE_GUID {
            return Some((idx + 1) as u32);
        }
    }
    None
}

/// Read the `soft-bmc*.efi` UKI bytes from the local GPT ESP (mounting read-only
/// temporarily and unmounting immediately afterwards).
pub fn read_local_esp_uki(mount_point: &Path) -> Result<(PathBuf, Vec<u8>), String> {
    if let Some(existing) = find_uki_in_existing_mounts() {
        let bytes = std::fs::read(&existing)
            .map_err(|e| format!("failed to read {}: {e}", existing.display()))?;
        return Ok((existing, bytes));
    }

    let dev = discover_esp_device_with_retry(10, 200)
        .ok_or_else(|| "could not locate GPT EFI System Partition device".to_string())?;
    mount_vfat_ro(&dev, mount_point)?;
    let res = match find_uki_in_esp(mount_point) {
        Some(uki_path) => std::fs::read(&uki_path)
            .map(|bytes| (uki_path.clone(), bytes))
            .map_err(|e| format!("failed to read {}: {e}", uki_path.display())),
        None => Err(format!(
            "no soft-bmc UKI found under {}/EFI/Linux",
            mount_point.display()
        )),
    };
    let _ = unmount_path(mount_point);
    res
}

#[cfg(target_os = "linux")]
pub fn mount_vfat_ro(dev: &Path, target: &Path) -> Result<(), String> {
    use std::ffi::CString;

    std::fs::create_dir_all(target)
        .map_err(|e| format!("failed to create mount dir {}: {e}", target.display()))?;
    let c_dev = CString::new(dev.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    let c_target = CString::new(target.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    let c_fs = CString::new("vfat").unwrap();
    let rc = unsafe {
        libc::mount(
            c_dev.as_ptr(),
            c_target.as_ptr(),
            c_fs.as_ptr(),
            libc::MS_RDONLY,
            std::ptr::null(),
        )
    };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!(
            "mount({}, {}, vfat, MS_RDONLY) failed: {err}",
            dev.display(),
            target.display()
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn mount_vfat_ro(_dev: &Path, _target: &Path) -> Result<(), String> {
    Err("mounting ESP is only supported on Linux".to_string())
}

#[cfg(target_os = "linux")]
pub fn unmount_path(target: &Path) -> Result<(), String> {
    use std::ffi::CString;
    let c_target = CString::new(target.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    let rc = unsafe { libc::umount2(c_target.as_ptr(), 0) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn unmount_path(_target: &Path) -> Result<(), String> {
    Ok(())
}
