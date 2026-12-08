use crate::esp::{detect_disk_transport, DiskTransport};
use crate::gpt::{
    format_gpt_guid_lower, format_gpt_guid_upper, parse_gpt_with_sector_size, sha256_byte_range,
    ParsedGptTable, GPT_ESP_TYPE_GUID_RAW,
};
use crate::storage::GPT_ESP_TYPE_GUID_STR;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeStatus {
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

impl Default for ProbeStatus {
    fn default() -> Self {
        Self {
            complete: true,
            errors: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageProbes {
    pub disks: ProbeStatus,
    pub pvs: ProbeStatus,
    pub vgs: ProbeStatus,
    pub lvs: ProbeStatus,
}

impl StorageProbes {
    pub fn all_complete(&self) -> bool {
        self.disks.complete && self.pvs.complete && self.vgs.complete && self.lvs.complete
    }

    pub fn summary_errors(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (name, p) in [
            ("disks", &self.disks),
            ("pvs", &self.pvs),
            ("vgs", &self.vgs),
            ("lvs", &self.lvs),
        ] {
            if !p.complete {
                if p.errors.is_empty() {
                    out.push(format!("{name}: probe incomplete"));
                } else {
                    for e in &p.errors {
                        out.push(format!("{name}: {e}"));
                    }
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FsProbeStatus {
    /// Device was read and matched a known filesystem or volume signature.
    Probed,
    /// Device was read and no known filesystem or volume signature was present.
    #[default]
    ProbedEmpty,
    /// Logical volume is inactive under passive inspection; block node not probed.
    LvInactive,
    /// Device node was missing or could not be read.
    Unreadable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EspObservationStatus {
    Observed,
    Missing,
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EspAttestation {
    pub part_number: u32,
    pub part_path: String,
    pub part_uuid: String,
    pub start_lba: u64,
    pub end_lba: u64,
    pub start_byte: u64,
    pub end_byte: u64,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_sha256: Option<String>,
    pub observation_status: EspObservationStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_error: Option<String>,
}

impl EspAttestation {
    pub fn is_attested(&self) -> bool {
        self.observation_status == EspObservationStatus::Observed
            && self.raw_sha256.is_some()
            && !self.part_uuid.is_empty()
    }

    pub fn matches_identity(&self, other: &EspAttestation) -> bool {
        self.is_attested()
            && other.is_attested()
            && self.part_number == other.part_number
            && self.part_uuid.eq_ignore_ascii_case(&other.part_uuid)
            && self.start_lba == other.start_lba
            && self.end_lba == other.end_lba
            && self.start_byte == other.start_byte
            && self.end_byte == other.end_byte
            && self.size_bytes == other.size_bytes
            && self.raw_sha256 == other.raw_sha256
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageState {
    pub probe_complete: bool,
    pub probes: StorageProbes,
    pub disks: Vec<DiskInfo>,
    pub pvs: Vec<PvInfo>,
    pub vgs: Vec<VgInfo>,
    pub lvs: Vec<LvInfo>,
}

impl StorageState {
    /// Compute a canonical lowercase SHA-256 hex digest of this inspected storage
    /// state snapshot so write-intent callers can bind apply calls to live state.
    pub fn state_digest(&self) -> String {
        let bytes = serde_json::to_vec(self).unwrap_or_default();
        let digest = Sha256::digest(&bytes);
        let mut out = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }
}

impl Default for StorageState {
    fn default() -> Self {
        Self {
            probe_complete: true,
            probes: StorageProbes::default(),
            disks: Vec::new(),
            pvs: Vec::new(),
            vgs: Vec::new(),
            lvs: Vec::new(),
        }
    }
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
    #[serde(default)]
    pub transport: DiskTransport,
    pub has_gpt: bool,
    #[serde(default)]
    pub disk_guid: Option<String>,
    #[serde(default)]
    pub gpt_header_valid: bool,
    #[serde(default)]
    pub backup_gpt_valid: bool,
    #[serde(default)]
    pub backup_at_disk_end: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpt_errors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub esp_attestation: Option<EspAttestation>,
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
    #[serde(default)]
    pub part_uuid: String,
    pub start_lba: u64,
    pub end_lba: u64,
    #[serde(default)]
    pub start_byte: u64,
    #[serde(default)]
    pub end_byte: u64,
    pub size_bytes: u64,
    pub is_esp: bool,
    pub detected_fs: Option<String>,
    #[serde(default)]
    pub fs_probe_status: FsProbeStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PvInfo {
    pub pv_name: String,
    pub vg_name: String,
    #[serde(default)]
    pub pv_uuid: String,
    pub pv_size_bytes: u64,
    pub pv_free_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VgInfo {
    pub vg_name: String,
    #[serde(default)]
    pub vg_uuid: String,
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
    #[serde(default = "default_true")]
    pub active: bool,
    pub detected_fs: Option<String>,
    #[serde(default)]
    pub fs_probe_status: FsProbeStatus,
}

fn default_true() -> bool {
    true
}

/// Strictly passive inspection of live disks, GPT partitions, ESP attestation,
/// LVM PV/VG/LV metadata, and filesystem signatures on the running Linux host.
///
/// Never runs `vgscan --mknodes`, `vgchange`, or `vgmknodes`, and never
/// activates or deactivates device-mapper targets. Failed or incomplete probes
/// are recorded explicitly in `StorageState::probes` rather than masked as
/// empty inventories.
pub fn inspect_storage() -> Result<StorageState, String> {
    let (disks, disk_probe) = inspect_disks();
    let (mut pvs, pv_probe) = inspect_lvm_pvs();
    pvs.sort_by(|a, b| a.pv_name.cmp(&b.pv_name));
    let (mut vgs, vg_probe) = inspect_lvm_vgs();
    vgs.sort_by(|a, b| a.vg_name.cmp(&b.vg_name));
    let (mut lvs, lv_probe) = inspect_lvm_lvs();
    lvs.sort_by(|a, b| (&a.vg_name, &a.lv_name).cmp(&(&b.vg_name, &b.lv_name)));
    let probes = StorageProbes {
        disks: disk_probe,
        pvs: pv_probe,
        vgs: vg_probe,
        lvs: lv_probe,
    };
    let probe_complete = probes.all_complete();
    Ok(StorageState {
        probe_complete,
        probes,
        disks,
        pvs,
        vgs,
        lvs,
    })
}

fn inspect_disks() -> (Vec<DiskInfo>, ProbeStatus) {
    let entries = match std::fs::read_dir("/sys/block") {
        Ok(e) => e,
        Err(err) => {
            return (
                Vec::new(),
                ProbeStatus {
                    complete: false,
                    errors: vec![format!("failed to read /sys/block: {err}")],
                },
            );
        }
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
    let mut errors = Vec::new();
    for name in names {
        let size_sectors: u64 = match std::fs::read_to_string(format!("/sys/block/{name}/size")) {
            Ok(s) => match s.trim().parse() {
                Ok(v) => v,
                Err(e) => {
                    errors.push(format!("/sys/block/{name}/size parse error: {e}"));
                    continue;
                }
            },
            Err(e) => {
                errors.push(format!("failed to read /sys/block/{name}/size: {e}"));
                continue;
            }
        };
        if size_sectors == 0 {
            continue;
        }
        let sector_size: u64 =
            match std::fs::read_to_string(format!("/sys/block/{name}/queue/logical_block_size")) {
                Ok(s) => match s.trim().parse::<u64>() {
                    Ok(v) if v == 512 || v == 4096 => v,
                    Ok(v) => {
                        errors.push(format!("/dev/{name}: unsupported logical_block_size {v}"));
                        continue;
                    }
                    Err(e) => {
                        errors.push(format!("/dev/{name}: invalid logical_block_size: {e}"));
                        continue;
                    }
                },
                Err(e) => {
                    errors.push(format!(
                        "/dev/{name}: failed to read logical_block_size: {e}"
                    ));
                    continue;
                }
            };
        // Linux /sys/block/<name>/size is always reported in 512-byte sectors.
        let size_bytes = size_sectors.saturating_mul(512);
        let path = format!("/dev/{name}");
        let removable = std::fs::read_to_string(format!("/sys/block/{name}/removable"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        let transport = detect_disk_transport(&name);

        let inspected = match inspect_gpt_and_esp(Path::new(&path), &name, sector_size) {
            Ok(res) => res,
            Err(e) => {
                errors.push(format!("{path}: {e}"));
                continue;
            }
        };

        disks.push(DiskInfo {
            path,
            name,
            size_bytes,
            sector_size,
            removable,
            transport,
            has_gpt: inspected.has_gpt,
            disk_guid: inspected.disk_guid,
            gpt_header_valid: inspected.gpt_header_valid,
            backup_gpt_valid: inspected.backup_gpt_valid,
            backup_at_disk_end: inspected.backup_at_disk_end,
            gpt_errors: inspected.gpt_errors,
            esp_attestation: inspected.esp_attestation,
            last_usable_lba: inspected.last_usable_lba,
            partitions: inspected.partitions,
        });
    }

    let status = ProbeStatus {
        complete: errors.is_empty(),
        errors,
    };
    (disks, status)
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

pub fn partition_sysfs_name(disk_name: &str, part_num: u32) -> String {
    let needs_p = disk_name
        .chars()
        .last()
        .map(|c| c.is_ascii_digit())
        .unwrap_or(false);
    if needs_p {
        format!("{disk_name}p{part_num}")
    } else {
        format!("{disk_name}{part_num}")
    }
}

pub struct InspectedDiskGpt {
    pub has_gpt: bool,
    pub disk_guid: Option<String>,
    pub gpt_header_valid: bool,
    pub backup_gpt_valid: bool,
    pub backup_at_disk_end: bool,
    pub gpt_errors: Vec<String>,
    pub esp_attestation: Option<EspAttestation>,
    pub last_usable_lba: u64,
    pub partitions: Vec<GptPartInfo>,
}

/// Inspect a disk's primary + backup GPT headers, partitions, and Partition 1
/// ESP raw SHA-256 attestation.
pub fn inspect_gpt_and_esp(
    disk_dev: &Path,
    disk_name: &str,
    sector_size: u64,
) -> Result<InspectedDiskGpt, String> {
    let Some(table) = parse_gpt_with_sector_size(disk_dev, sector_size)? else {
        return Ok(InspectedDiskGpt {
            has_gpt: false,
            disk_guid: None,
            gpt_header_valid: false,
            backup_gpt_valid: false,
            backup_at_disk_end: false,
            gpt_errors: Vec::new(),
            esp_attestation: None,
            last_usable_lba: 0,
            partitions: Vec::new(),
        });
    };

    let disk_guid = Some(format_gpt_guid_lower(&table.primary.disk_guid));
    let gpt_header_valid = table.primary.header_crc32_valid
        && table.primary.entries_crc32_valid
        && table.primary.my_lba == 1;

    let mut parts = Vec::with_capacity(table.entries.len());
    let mut esp_attestation = None;

    for entry in &table.entries {
        let type_guid = format_gpt_guid_upper(&entry.type_guid);
        let part_uuid = format_gpt_guid_lower(&entry.unique_guid);
        let start_byte = entry.start_lba.saturating_mul(sector_size);
        let size_bytes = entry
            .end_lba
            .saturating_sub(entry.start_lba)
            .saturating_add(1)
            .saturating_mul(sector_size);
        let end_byte = start_byte.saturating_add(size_bytes).saturating_sub(1);
        let path = partition_dev_path(disk_name, entry.number);
        let is_esp = type_guid.eq_ignore_ascii_case(GPT_ESP_TYPE_GUID_STR);
        let (detected_fs, fs_probe_status) = probe_fs_signature(Path::new(&path));

        if entry.number == 1 && is_esp {
            esp_attestation = Some(build_esp_attestation(
                disk_dev,
                entry.number,
                &path,
                &part_uuid,
                entry.start_lba,
                entry.end_lba,
                sector_size,
            ));
        }

        parts.push(GptPartInfo {
            number: entry.number,
            path,
            name: entry.name.clone(),
            type_guid,
            part_uuid,
            start_lba: entry.start_lba,
            end_lba: entry.end_lba,
            start_byte,
            end_byte,
            size_bytes,
            is_esp,
            detected_fs,
            fs_probe_status,
        });
    }

    Ok(InspectedDiskGpt {
        has_gpt: true,
        disk_guid,
        gpt_header_valid,
        backup_gpt_valid: table.backup_valid,
        backup_at_disk_end: table.backup_at_disk_end,
        gpt_errors: table.errors,
        esp_attestation,
        last_usable_lba: table.primary.last_usable_lba,
        partitions: parts,
    })
}

/// Directly re-parse GPT and re-hash Partition 1 ESP from raw disk bytes.
pub fn attest_disk_esp(
    disk_dev: &Path,
    disk_name: &str,
    sector_size: u64,
) -> Result<(ParsedGptTable, EspAttestation), String> {
    let table = parse_gpt_with_sector_size(disk_dev, sector_size)?
        .ok_or_else(|| format!("no GPT header found on {}", disk_dev.display()))?;
    let p1 = table
        .entries
        .iter()
        .find(|e| e.number == 1 && e.type_guid == GPT_ESP_TYPE_GUID_RAW)
        .ok_or_else(|| format!("partition 1 UEFI ESP missing on {}", disk_dev.display()))?;
    let part_path = partition_dev_path(disk_name, 1);
    let part_uuid = format_gpt_guid_lower(&p1.unique_guid);
    let att = build_esp_attestation(
        disk_dev,
        1,
        &part_path,
        &part_uuid,
        p1.start_lba,
        p1.end_lba,
        sector_size,
    );
    Ok((table, att))
}

fn build_esp_attestation(
    disk_dev: &Path,
    part_number: u32,
    part_path: &str,
    part_uuid: &str,
    start_lba: u64,
    end_lba: u64,
    sector_size: u64,
) -> EspAttestation {
    let start_byte = start_lba.saturating_mul(sector_size);
    let size_bytes = end_lba
        .saturating_sub(start_lba)
        .saturating_add(1)
        .saturating_mul(sector_size);
    let end_byte = start_byte.saturating_add(size_bytes).saturating_sub(1);

    match sha256_byte_range(disk_dev, start_byte, size_bytes) {
        Ok(hash) => EspAttestation {
            part_number,
            part_path: part_path.to_string(),
            part_uuid: part_uuid.to_string(),
            start_lba,
            end_lba,
            start_byte,
            end_byte,
            size_bytes,
            raw_sha256: Some(hash),
            observation_status: EspObservationStatus::Observed,
            observation_error: None,
        },
        Err(err) => EspAttestation {
            part_number,
            part_path: part_path.to_string(),
            part_uuid: part_uuid.to_string(),
            start_lba,
            end_lba,
            start_byte,
            end_byte,
            size_bytes,
            raw_sha256: None,
            observation_status: EspObservationStatus::Unreadable,
            observation_error: Some(err),
        },
    }
}

/// Probe common filesystem / LVM signatures directly from a block device,
/// distinguishing empty devices from unreadable/missing device nodes.
pub fn probe_fs_signature(dev: &Path) -> (Option<String>, FsProbeStatus) {
    let mut f = match std::fs::File::open(dev) {
        Ok(f) => f,
        Err(_) => return (None, FsProbeStatus::Unreadable),
    };
    // 68 KiB covers ext4, xfs, LVM2 PV (512e + 4Kn label offsets), LUKS,
    // swap (4K/16K/64K pages), NTFS/exFAT/FAT, ISO9660 (32 KiB), and btrfs (64 KiB + 64).
    let mut buf = vec![0u8; 69_632];
    let mut total = 0usize;
    while total < buf.len() {
        match f.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(_) => {
                if total == 0 {
                    return (None, FsProbeStatus::Unreadable);
                }
                break;
            }
        }
    }
    if total < 512 {
        return (None, FsProbeStatus::Unreadable);
    }
    if let Some(sig) = detect_fs_signature_bytes(&buf[..total]) {
        (Some(sig), FsProbeStatus::Probed)
    } else {
        (None, FsProbeStatus::ProbedEmpty)
    }
}

/// Detect common filesystem / LVM / LUKS signatures directly from the leading
/// 68 KiB of a block device without requiring external `blkid`.
pub fn detect_fs_signature(dev: &Path) -> Option<String> {
    probe_fs_signature(dev).0
}

pub fn detect_fs_signature_bytes(buf: &[u8]) -> Option<String> {
    let n = buf.len();
    if n >= 6 && (&buf[0..6] == b"LUKS\xba\xbe" || &buf[0..6] == b"SKUL\xba\xbe") {
        return Some("crypto_LUKS".to_string());
    }
    if n >= 4 && &buf[0..4] == b"XFSB" {
        return Some("xfs".to_string());
    }
    if n >= 1082 && buf[1080] == 0x53 && buf[1081] == 0xef {
        return Some("ext4".to_string());
    }
    for offset in [0usize, 512, 1024, 1536, 4096] {
        if n >= offset + 8 && &buf[offset..offset + 8] == b"LABELONE" {
            return Some("lvm2_pv".to_string());
        }
    }
    if n >= 65_608 && &buf[65_600..65_608] == b"_BHRfS_M" {
        return Some("btrfs".to_string());
    }
    if n >= 32_774 && &buf[32_769..32_774] == b"CD001" {
        return Some("iso9660".to_string());
    }
    for offset in [4086usize, 16_374, 65_526] {
        if n >= offset + 10
            && (&buf[offset..offset + 10] == b"SWAPSPACE2"
                || &buf[offset..offset + 10] == b"SWAP-SPACE")
        {
            return Some("swap".to_string());
        }
    }
    if n >= 11 && &buf[3..11] == b"NTFS    " {
        return Some("ntfs".to_string());
    }
    if n >= 11 && &buf[3..11] == b"EXFAT   " {
        return Some("exfat".to_string());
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

fn run_lvm_json(subcmd: &str, columns: &str) -> Result<serde_json::Value, String> {
    let out = Command::new(crate::storage::resolve_bin("lvm"))
        .args([
            subcmd,
            "--readonly",
            "--reportformat",
            "json",
            "--units",
            "b",
            "--nosuffix",
            "-o",
            columns,
        ])
        .output()
        .map_err(|e| format!("failed to run lvm {subcmd}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "lvm {subcmd} exited with {}: {}",
            out.status,
            stderr.trim()
        ));
    }
    serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("failed to parse lvm {subcmd} JSON output: {e}"))
}

fn inspect_lvm_pvs() -> (Vec<PvInfo>, ProbeStatus) {
    let val = match run_lvm_json("pvs", "pv_name,vg_name,pv_uuid,pv_size,pv_free") {
        Ok(v) => v,
        Err(e) => {
            return (
                Vec::new(),
                ProbeStatus {
                    complete: false,
                    errors: vec![e],
                },
            );
        }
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
                        pv_uuid: row
                            .get("pv_uuid")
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
    (out, ProbeStatus::default())
}

fn inspect_lvm_vgs() -> (Vec<VgInfo>, ProbeStatus) {
    let val = match run_lvm_json("vgs", "vg_name,vg_uuid,vg_size,vg_free") {
        Ok(v) => v,
        Err(e) => {
            return (
                Vec::new(),
                ProbeStatus {
                    complete: false,
                    errors: vec![e],
                },
            );
        }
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
                        vg_uuid: row
                            .get("vg_uuid")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        vg_size_bytes: parse_json_u64(row.get("vg_size")),
                        vg_free_bytes: parse_json_u64(row.get("vg_free")),
                    });
                }
            }
        }
    }
    (out, ProbeStatus::default())
}

fn inspect_lvm_lvs() -> (Vec<LvInfo>, ProbeStatus) {
    let val = match run_lvm_json("lvs", "lv_name,vg_name,lv_path,lv_size,lv_active") {
        Ok(v) => v,
        Err(e) => {
            return (
                Vec::new(),
                ProbeStatus {
                    complete: false,
                    errors: vec![e],
                },
            );
        }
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
                    let dm_path = format!(
                        "/dev/mapper/{}-{}",
                        vg_name.replace('-', "--"),
                        lv_name.replace('-', "--")
                    );
                    // `lvm lvs --readonly` skips device-mapper queries on some LVM2 builds and
                    // leaves `lv_active` empty even when the LV is already active in `/dev`.
                    // Checking whether the LV block device node already exists is strictly passive
                    // (read-only stat/open, zero vgchange/vgmknodes).
                    let existing_dev = if Path::new(&path).exists() {
                        Some(path.as_str())
                    } else if Path::new(&dm_path).exists() {
                        Some(dm_path.as_str())
                    } else {
                        None
                    };
                    let active = row
                        .get("lv_active")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().eq_ignore_ascii_case("active"))
                        .unwrap_or(false)
                        || existing_dev.is_some();
                    let (detected_fs, fs_probe_status) = if let Some(dev) = existing_dev {
                        probe_fs_signature(Path::new(dev))
                    } else if active {
                        probe_fs_signature(Path::new(&path))
                    } else {
                        (None, FsProbeStatus::LvInactive)
                    };
                    out.push(LvInfo {
                        lv_name,
                        vg_name,
                        path,
                        lv_size_bytes: parse_json_u64(row.get("lv_size")),
                        active,
                        detected_fs,
                        fs_probe_status,
                    });
                }
            }
        }
    }
    (out, ProbeStatus::default())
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
    use crate::gpt::test_fixtures::{build_gpt_image, FixturePart};
    use crate::gpt::{format_gpt_guid_upper, GPT_ESP_TYPE_GUID_RAW};

    #[test]
    fn formats_uefi_esp_mixed_endian_guid_correctly() {
        assert_eq!(
            format_gpt_guid_upper(&GPT_ESP_TYPE_GUID_RAW),
            "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"
        );
    }

    #[test]
    fn formats_partition_paths_for_virtio_and_nvme() {
        assert_eq!(partition_dev_path("vda", 1), "/dev/vda1");
        assert_eq!(partition_dev_path("sda", 2), "/dev/sda2");
        assert_eq!(partition_dev_path("nvme0n1", 1), "/dev/nvme0n1p1");
        assert_eq!(partition_sysfs_name("vda", 1), "vda1");
        assert_eq!(partition_sysfs_name("nvme0n1", 2), "nvme0n1p2");
    }

    #[test]
    fn attests_512e_and_4kn_esp_identity_and_raw_sha256() {
        for ssz in [512u64, 4096u64] {
            let esp_guid = [0x66u8; 16];
            let img = build_gpt_image(
                ssz,
                256,
                [0x55; 16],
                &[FixturePart {
                    number: 1,
                    type_guid: GPT_ESP_TYPE_GUID_RAW,
                    unique_guid: esp_guid,
                    start_lba: 40,
                    end_lba: 100,
                    name: "EFI System Partition".to_string(),
                    payload: b"ESP-RAW-PAYLOAD-FOR-ATTESTATION".to_vec(),
                }],
            );
            let p = std::env::temp_dir().join(format!(
                "soft-bmc-inspect-attest-{}-{ssz}.img",
                std::process::id()
            ));
            std::fs::write(&p, &img).unwrap();

            let res = inspect_gpt_and_esp(&p, "nvme0n1", ssz).unwrap();
            assert!(res.has_gpt);
            assert!(res.gpt_header_valid);
            assert!(res.backup_gpt_valid);
            assert!(res.backup_at_disk_end);
            assert!(res.gpt_errors.is_empty());
            let att = res.esp_attestation.expect("ESP should be attested");
            assert!(att.is_attested());
            assert_eq!(att.part_number, 1);
            assert_eq!(att.part_uuid, format_gpt_guid_lower(&esp_guid));
            assert_eq!(att.start_lba, 40);
            assert_eq!(att.end_lba, 100);
            assert_eq!(att.start_byte, 40 * ssz);
            assert_eq!(att.size_bytes, 61 * ssz);
            assert_eq!(att.end_byte, 101 * ssz - 1);
            assert_eq!(att.raw_sha256.as_ref().unwrap().len(), 64);

            // Second independent attestation must match bit-for-bit.
            let (_, att2) = attest_disk_esp(&p, "nvme0n1", ssz).unwrap();
            assert!(att.matches_identity(&att2));

            let _ = std::fs::remove_file(&p);
        }
    }

    #[test]
    fn incomplete_probe_status_is_distinct_from_empty_inventory() {
        let state = StorageState {
            probe_complete: false,
            probes: StorageProbes {
                disks: ProbeStatus::default(),
                pvs: ProbeStatus {
                    complete: false,
                    errors: vec!["lvm binary missing".to_string()],
                },
                vgs: ProbeStatus::default(),
                lvs: ProbeStatus::default(),
            },
            disks: vec![],
            pvs: vec![],
            vgs: vec![],
            lvs: vec![],
        };
        assert!(!state.probe_complete);
        assert!(!state.probes.all_complete());
        assert_eq!(
            state.probes.summary_errors(),
            vec!["pvs: lvm binary missing".to_string()]
        );
    }

    #[test]
    fn detects_luks_btrfs_swap_ntfs_exfat_iso9660_and_4kn_lvm() {
        let mut luks = vec![0u8; 4096];
        luks[0..6].copy_from_slice(b"LUKS\xba\xbe");
        assert_eq!(
            detect_fs_signature_bytes(&luks).as_deref(),
            Some("crypto_LUKS")
        );

        let mut btrfs = vec![0u8; 69_632];
        btrfs[65_600..65_608].copy_from_slice(b"_BHRfS_M");
        assert_eq!(detect_fs_signature_bytes(&btrfs).as_deref(), Some("btrfs"));

        let mut swap = vec![0u8; 4096];
        swap[4086..4096].copy_from_slice(b"SWAPSPACE2");
        assert_eq!(detect_fs_signature_bytes(&swap).as_deref(), Some("swap"));

        let mut ntfs = vec![0u8; 4096];
        ntfs[3..11].copy_from_slice(b"NTFS    ");
        assert_eq!(detect_fs_signature_bytes(&ntfs).as_deref(), Some("ntfs"));

        let mut exfat = vec![0u8; 4096];
        exfat[3..11].copy_from_slice(b"EXFAT   ");
        assert_eq!(detect_fs_signature_bytes(&exfat).as_deref(), Some("exfat"));

        let mut iso = vec![0u8; 40_000];
        iso[32_769..32_774].copy_from_slice(b"CD001");
        assert_eq!(detect_fs_signature_bytes(&iso).as_deref(), Some("iso9660"));

        let mut lvm4k = vec![0u8; 8192];
        lvm4k[4096..4104].copy_from_slice(b"LABELONE");
        assert_eq!(
            detect_fs_signature_bytes(&lvm4k).as_deref(),
            Some("lvm2_pv")
        );
    }
}
