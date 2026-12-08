use crate::storage::GPT_ESP_TYPE_GUID_STR;
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageState {
    pub disks: Vec<DiskInfo>,
    pub pvs: Vec<PvInfo>,
    pub vgs: Vec<VgInfo>,
    pub lvs: Vec<LvInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskInfo {
    pub path: String,
    pub name: String,
    pub size_bytes: u64,
    pub sector_size: u64,
    #[serde(default)]
    pub removable: bool,
    pub has_gpt: bool,
    pub last_usable_lba: u64,
    pub partitions: Vec<GptPartInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GptPartInfo {
    pub number: u32,
    pub path: String,
    pub name: String,
    pub type_guid: String,
    pub start_lba: u64,
    pub end_lba: u64,
    pub size_bytes: u64,
    pub is_esp: bool,
    pub detected_fs: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PvInfo {
    pub pv_name: String,
    pub vg_name: String,
    pub pv_size_bytes: u64,
    pub pv_free_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VgInfo {
    pub vg_name: String,
    pub vg_size_bytes: u64,
    pub vg_free_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LvInfo {
    pub lv_name: String,
    pub vg_name: String,
    pub path: String,
    pub lv_size_bytes: u64,
    pub detected_fs: Option<String>,
}

/// Inspect live disks, GPT partitions, LVM PV/VG/LV metadata, and filesystem
/// signatures on the running Linux host.
pub fn inspect_storage() -> Result<StorageState, String> {
    let disks = inspect_disks()?;
    let pvs = inspect_lvm_pvs();
    let vgs = inspect_lvm_vgs();
    let lvs = inspect_lvm_lvs();
    Ok(StorageState {
        disks,
        pvs,
        vgs,
        lvs,
    })
}

fn inspect_disks() -> Result<Vec<DiskInfo>, String> {
    let entries = match std::fs::read_dir("/sys/block") {
        Ok(e) => e,
        Err(_) => return Ok(Vec::new()),
    };

    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| {
            !name.starts_with("loop")
                && !name.starts_with("ram")
                && !name.starts_with("dm-")
                && !name.starts_with("zram")
                && !name.starts_with("sr")
        })
        .collect();
    names.sort();

    let mut disks = Vec::new();
    for name in names {
        let size_sectors: u64 = std::fs::read_to_string(format!("/sys/block/{name}/size"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        if size_sectors == 0 {
            continue;
        }
        let sector_size: u64 =
            std::fs::read_to_string(format!("/sys/block/{name}/queue/logical_block_size"))
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(512);
        let size_bytes = size_sectors.saturating_mul(512);
        let path = format!("/dev/{name}");
        let removable = std::fs::read_to_string(format!("/sys/block/{name}/removable"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false);

        let (has_gpt, last_usable_lba, partitions) =
            parse_gpt_table(Path::new(&path), &name, sector_size).unwrap_or((false, 0, Vec::new()));

        disks.push(DiskInfo {
            path,
            name,
            size_bytes,
            sector_size,
            removable,
            has_gpt,
            last_usable_lba,
            partitions,
        });
    }
    Ok(disks)
}

pub fn partition_dev_path(disk_name: &str, part_num: u32) -> String {
    let needs_p = disk_name
        .chars()
        .last()
        .map(|c| c.is_ascii_digit())
        .unwrap_or(false);
    if needs_p {
        format!("/dev/{disk_name}p{part_num}")
    } else {
        format!("/dev/{disk_name}{part_num}")
    }
}

/// Parse a GPT primary header + partition array directly from a raw block device.
pub fn parse_gpt_table(
    disk_dev: &Path,
    disk_name: &str,
    sector_size: u64,
) -> Option<(bool, u64, Vec<GptPartInfo>)> {
    let mut f = std::fs::File::open(disk_dev).ok()?;
    let mut hdr = [0u8; 92];
    f.seek(SeekFrom::Start(sector_size)).ok()?;
    f.read_exact(&mut hdr).ok()?;
    if &hdr[0..8] != b"EFI PART" {
        return Some((false, 0, Vec::new()));
    }

    let last_usable_lba = u64::from_le_bytes(hdr[48..56].try_into().ok()?);
    let entries_lba = u64::from_le_bytes(hdr[72..80].try_into().ok()?);
    let num_entries = u32::from_le_bytes(hdr[80..84].try_into().ok()?) as usize;
    let entry_size = u32::from_le_bytes(hdr[84..88].try_into().ok()?) as usize;
    if entry_size < 128 || num_entries == 0 || num_entries > 1024 {
        return Some((true, last_usable_lba, Vec::new()));
    }

    f.seek(SeekFrom::Start(entries_lba.saturating_mul(sector_size)))
        .ok()?;
    let mut entry = vec![0u8; entry_size];
    let mut parts = Vec::new();
    for idx in 0..num_entries {
        if f.read_exact(&mut entry).is_err() {
            break;
        }
        if entry[0..16].iter().all(|&b| b == 0) {
            continue;
        }
        let type_guid = format_mixed_endian_guid(&entry[0..16]);
        let start_lba = u64::from_le_bytes(entry[32..40].try_into().ok()?);
        let end_lba = u64::from_le_bytes(entry[40..48].try_into().ok()?);
        let size_bytes = end_lba
            .saturating_sub(start_lba)
            .saturating_add(1)
            .saturating_mul(sector_size);
        let name = decode_utf16le_name(&entry[56..128]);
        let number = (idx + 1) as u32;
        let path = partition_dev_path(disk_name, number);
        let is_esp = type_guid.eq_ignore_ascii_case(GPT_ESP_TYPE_GUID_STR);
        let detected_fs = detect_fs_signature(Path::new(&path));

        parts.push(GptPartInfo {
            number,
            path,
            name,
            type_guid,
            start_lba,
            end_lba,
            size_bytes,
            is_esp,
            detected_fs,
        });
    }

    Some((true, last_usable_lba, parts))
}

/// Detect common filesystem / LVM signatures directly from the first 4 KiB
/// of a block device without requiring external `blkid`.
pub fn detect_fs_signature(dev: &Path) -> Option<String> {
    let mut f = std::fs::File::open(dev).ok()?;
    let mut buf = [0u8; 4096];
    let n = f.read(&mut buf).ok()?;
    if n >= 4 && &buf[0..4] == b"XFSB" {
        return Some("xfs".to_string());
    }
    if n >= 1082 && buf[1080] == 0x53 && buf[1081] == 0xef {
        return Some("ext4".to_string());
    }
    if n >= 520 && &buf[512..520] == b"LABELONE" {
        return Some("lvm2_pv".to_string());
    }
    if n >= 512
        && buf[510] == 0x55
        && buf[511] == 0xaa
        && ((n >= 90 && &buf[82..87] == b"FAT32") || (n >= 62 && &buf[54..57] == b"FAT"))
    {
        return Some("vfat".to_string());
    }
    None
}

fn format_mixed_endian_guid(raw: &[u8]) -> String {
    let d1 = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let d2 = u16::from_le_bytes([raw[4], raw[5]]);
    let d3 = u16::from_le_bytes([raw[6], raw[7]]);
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        d1, d2, d3, raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15]
    )
}

fn decode_utf16le_name(raw: &[u8]) -> String {
    let units: Vec<u16> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

fn run_lvm_json(subcmd: &str, columns: &str) -> Option<serde_json::Value> {
    let out = Command::new(crate::storage::resolve_bin("lvm"))
        .args([
            subcmd,
            "--reportformat",
            "json",
            "--units",
            "b",
            "--nosuffix",
            "-o",
            columns,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn inspect_lvm_pvs() -> Vec<PvInfo> {
    let Some(val) = run_lvm_json("pvs", "pv_name,vg_name,pv_size,pv_free") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(reports) = val.get("report").and_then(|v| v.as_array()) {
        for r in reports {
            if let Some(pvs) = r.get("pv").and_then(|v| v.as_array()) {
                for row in pvs {
                    let pv_name = row
                        .get("pv_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if pv_name.is_empty() {
                        continue;
                    }
                    out.push(PvInfo {
                        pv_name,
                        vg_name: row
                            .get("vg_name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        pv_size_bytes: parse_json_u64(row.get("pv_size")),
                        pv_free_bytes: parse_json_u64(row.get("pv_free")),
                    });
                }
            }
        }
    }
    out
}

fn inspect_lvm_vgs() -> Vec<VgInfo> {
    let Some(val) = run_lvm_json("vgs", "vg_name,vg_size,vg_free") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(reports) = val.get("report").and_then(|v| v.as_array()) {
        for r in reports {
            if let Some(vgs) = r.get("vg").and_then(|v| v.as_array()) {
                for row in vgs {
                    let vg_name = row
                        .get("vg_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if vg_name.is_empty() {
                        continue;
                    }
                    out.push(VgInfo {
                        vg_name,
                        vg_size_bytes: parse_json_u64(row.get("vg_size")),
                        vg_free_bytes: parse_json_u64(row.get("vg_free")),
                    });
                }
            }
        }
    }
    out
}

fn inspect_lvm_lvs() -> Vec<LvInfo> {
    let Some(val) = run_lvm_json("lvs", "lv_name,vg_name,lv_path,lv_size") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(reports) = val.get("report").and_then(|v| v.as_array()) {
        for r in reports {
            if let Some(lvs) = r.get("lv").and_then(|v| v.as_array()) {
                for row in lvs {
                    let lv_name = row
                        .get("lv_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let vg_name = row
                        .get("vg_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if lv_name.is_empty() || vg_name.is_empty() {
                        continue;
                    }
                    let path = row
                        .get("lv_path")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("/dev/{vg_name}/{lv_name}"));
                    let detected_fs = detect_fs_signature(Path::new(&path));
                    out.push(LvInfo {
                        lv_name,
                        vg_name,
                        path,
                        lv_size_bytes: parse_json_u64(row.get("lv_size")),
                        detected_fs,
                    });
                }
            }
        }
    }
    out
}

fn parse_json_u64(val: Option<&serde_json::Value>) -> u64 {
    match val {
        Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(serde_json::Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_uefi_esp_mixed_endian_guid_correctly() {
        let esp_raw: [u8; 16] = [
            0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e,
            0xc9, 0x3b,
        ];
        assert_eq!(
            format_mixed_endian_guid(&esp_raw),
            "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"
        );
    }

    #[test]
    fn formats_partition_paths_for_virtio_and_nvme() {
        assert_eq!(partition_dev_path("vda", 1), "/dev/vda1");
        assert_eq!(partition_dev_path("sda", 2), "/dev/sda2");
        assert_eq!(partition_dev_path("nvme0n1", 1), "/dev/nvme0n1p1");
    }
}
