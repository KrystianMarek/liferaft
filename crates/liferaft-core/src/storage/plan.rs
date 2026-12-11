use crate::storage::inspect::{
    partition_dev_path, DiskInfo, EspAttestation, FsProbeStatus, GptPartInfo, LvInfo, StorageState,
};
use crate::storage::schema::{
    FsType, LvSpec, LvmSpec, OsPositioningMode, PvSize, ResizePolicy, SizeSpec, StorageTemplate,
};
use crate::storage::{GPT_LVM_TYPE_GUID_STR, MIB};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

/// LVM extent alignment tolerance (4 MiB).
const ALIGN_TOLERANCE_BYTES: u64 = 4 * MIB;
/// Minimum unallocated tail space before emitting an ExpandGptPartition + ResizePv pair.
const EXPAND_THRESHOLD_BYTES: u64 = 16 * MIB;

/// Server-side storage protection policy (configured via ESP config / kernel
/// cmdline / booted USB identity). Templates may add additional protections,
/// never weaken server-side protections.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoragePolicy {
    #[serde(default)]
    pub protected_disks: BTreeSet<String>,
    #[serde(default)]
    pub protected_vgs: BTreeSet<String>,
    #[serde(default)]
    pub protected_part_labels: BTreeSet<String>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum StorageError {
    #[error("storage inspection probe was incomplete; refusing to plan mutations ({0})")]
    IncompleteProbe(String),
    #[error("no disk matched selector ({0})")]
    NoMatchingDisk(String),
    #[error("target disk {0} is protected by storage policy")]
    ProtectedDisk(String),
    #[error("volume group '{0}' is protected by storage policy")]
    ProtectedVg(String),
    #[error("partition label '{0}' is protected by storage policy")]
    ProtectedPartition(String),
    #[error("disk {0} has an invalid or corrupted GPT table: {1}")]
    InvalidGpt(String, String),
    #[error("disk {0} does not have a valid GPT table with a preserved UEFI ESP on partition 1")]
    MissingEsp(String),
    #[error("ESP on {0} could not be attested (missing raw SHA-256 or PARTUUID)")]
    EspUnattested(String),
    #[error("ESP on {disk} is {actual_mib} MiB, below required minSizeMiB ({min_mib} MiB)")]
    EspTooSmall {
        disk: String,
        actual_mib: u64,
        min_mib: u64,
    },
    #[error("ambiguous LVM PV candidates on {0}: {1}")]
    AmbiguousPv(String, String),
    #[error("PV {device} belongs to foreign volume group '{actual_vg}' (template expects '{expected_vg}')")]
    ForeignPv {
        device: String,
        actual_vg: String,
        expected_vg: String,
    },
    #[error("volume group '{vg}' is not exclusively owned by target disk {target_disk} (backing PVs: {pvs:?})")]
    ForeignVgOwnership {
        vg: String,
        target_disk: String,
        pvs: Vec<String>,
    },
    #[error(
        "refusing to implicitly overwrite existing '{detected_fs}' signature on partition {device}"
    )]
    ExistingDataOnPartition { device: String, detected_fs: String },
    #[error("cannot verify partition {0} is empty (filesystem probe failed/unreadable)")]
    UnprobedPartition(String),
    #[error("refusing to implicitly reformat LV {lv_path}: detected '{detected_fs}' does not match template '{expected_fs:?}'")]
    ExistingDataOnLv {
        lv_path: String,
        detected_fs: String,
        expected_fs: FsType,
    },
    #[error("refusing to shrink LV '{vg}/{lv}' without verified filesystem shrink: {reason}")]
    UnverifiedFsShrink {
        vg: String,
        lv: String,
        reason: String,
    },
    #[error("osPositioning.rootLv '{0}' is not an owned formatted LV in the target volume group")]
    UnownedRootLv(String),
    #[error("cannot shrink LV '{vg}/{lv}' ({current_mib} MiB -> {target_mib} MiB): XFS filesystems do not support shrinking")]
    XfsCannotShrink {
        vg: String,
        lv: String,
        current_mib: u64,
        target_mib: u64,
    },
    #[error("cannot shrink LV '{vg}/{lv}' ({current_mib} MiB -> {target_mib} MiB): resizePolicy is {policy:?} (requires grow-and-shrink)")]
    ShrinkNotPermitted {
        vg: String,
        lv: String,
        current_mib: u64,
        target_mib: u64,
        policy: ResizePolicy,
    },
    #[error("cannot resize LV '{vg}/{lv}' ({current_mib} MiB -> {target_mib} MiB): resizePolicy is fixed")]
    ResizeForbidden {
        vg: String,
        lv: String,
        current_mib: u64,
        target_mib: u64,
    },
    #[error("insufficient space on {0}: {1}")]
    InsufficientSpace(String, String),
}

impl StorageError {
    pub fn error_code(&self) -> &'static str {
        match self {
            StorageError::ProtectedDisk(_)
            | StorageError::ProtectedVg(_)
            | StorageError::ProtectedPartition(_)
            | StorageError::ForeignPv { .. }
            | StorageError::ForeignVgOwnership { .. }
            | StorageError::ExistingDataOnPartition { .. }
            | StorageError::ExistingDataOnLv { .. }
            | StorageError::UnverifiedFsShrink { .. }
            | StorageError::UnownedRootLv(_)
            | StorageError::ShrinkNotPermitted { .. }
            | StorageError::ResizeForbidden { .. } => "policy_violation",
            StorageError::IncompleteProbe(_)
            | StorageError::NoMatchingDisk(_)
            | StorageError::InvalidGpt(_, _)
            | StorageError::MissingEsp(_)
            | StorageError::EspUnattested(_)
            | StorageError::EspTooSmall { .. }
            | StorageError::AmbiguousPv(_, _)
            | StorageError::UnprobedPartition(_)
            | StorageError::XfsCannotShrink { .. }
            | StorageError::InsufficientSpace(_, _) => "planner_error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum StorageAction {
    CreateGptPartition {
        disk: String,
        part_num: u32,
        part_path: String,
        name: String,
        type_guid: String,
        /// `None` means fill remaining space to end of disk.
        size_mib: Option<u64>,
    },
    ExpandGptPartition {
        disk: String,
        part_num: u32,
        part_path: String,
        part_uuid: String,
        name: String,
        type_guid: String,
        start_lba: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        vg_name: Option<String>,
    },
    CreatePv {
        device: String,
    },
    ResizePv {
        device: String,
    },
    CreateVg {
        vg_name: String,
        pv_device: String,
    },
    CreateLv {
        vg_name: String,
        lv_name: String,
        lv_path: String,
        /// `None` means `100%FREE` (or `percent_free` when set).
        size_mib: Option<u64>,
        percent_free: Option<u8>,
    },
    ExtendLv {
        vg_name: String,
        lv_name: String,
        lv_path: String,
        target_mib: Option<u64>,
        fill_free: bool,
    },
    ShrinkFs {
        device: String,
        filesystem: FsType,
        target_mib: u64,
    },
    ShrinkLv {
        vg_name: String,
        lv_name: String,
        lv_path: String,
        target_mib: u64,
        #[serde(default)]
        allow_raw_shrink: bool,
    },
    FormatFs {
        device: String,
        filesystem: FsType,
        label: Option<String>,
    },
    GrowFs {
        device: String,
        filesystem: FsType,
    },
    PositionOsFiles {
        lv_path: String,
        #[serde(default = "default_ext4_fs")]
        filesystem: FsType,
        files: BTreeMap<String, String>,
    },
}

fn default_ext4_fs() -> FsType {
    FsType::Ext4
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartitionIdentitySnapshot {
    pub number: u32,
    pub part_uuid: String,
    pub type_guid: String,
    pub start_lba: u64,
    pub end_lba: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoragePlan {
    pub template_name: String,
    pub target_disk: String,
    pub target_disk_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_guid: Option<String>,
    pub sector_size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_vg: Option<String>,
    pub esp_partition: String,
    pub esp_before: EspAttestation,
    pub esp_preserved: bool,
    pub untouched_partitions: Vec<PartitionIdentitySnapshot>,
    pub already_converged: bool,
    pub state_digest: String,
    pub plan_digest: String,
    pub actions: Vec<StorageAction>,
}

/// Pure reconciliation planner with default (empty) server-side policy.
pub fn plan_storage(
    template: &StorageTemplate,
    state: &StorageState,
) -> Result<StoragePlan, StorageError> {
    plan_storage_with_policy(template, state, &StoragePolicy::default())
}

/// Pure reconciliation planner enforcing strict backing-device ownership,
/// probe completeness, non-destructive safety invariants, and server + template
/// protection policy.
struct ValidatedTarget<'a> {
    disk: &'a DiskInfo,
    esp: &'a GptPartInfo,
    esp_before: EspAttestation,
    protected_vgs: BTreeSet<String>,
    protected_part_labels: BTreeSet<String>,
}

struct DiskLayoutCursor {
    next_part_num: u32,
    allocated_bytes: u64,
}

fn validate_target_and_esp<'a>(
    template: &StorageTemplate,
    state: &'a StorageState,
    policy: &StoragePolicy,
) -> Result<ValidatedTarget<'a>, StorageError> {
    if !state.probe_complete || !state.probes.all_complete() {
        let errs = state.probes.summary_errors();
        let detail = if errs.is_empty() {
            "storage inventory probe reported probe_complete=false".to_string()
        } else {
            errs.join("; ")
        };
        return Err(StorageError::IncompleteProbe(detail));
    }

    let disk = select_disk(template, state)?;

    if policy.protected_disks.contains(&disk.path) {
        return Err(StorageError::ProtectedDisk(disk.path.clone()));
    }

    // Effective protections are strictly additive: server policy U template policy.
    let mut protected_vgs = policy.protected_vgs.clone();
    for vg in &template.spec.protected_vgs {
        protected_vgs.insert(vg.clone());
    }
    let mut protected_part_labels = policy.protected_part_labels.clone();
    for lbl in &template.spec.protected_part_labels {
        protected_part_labels.insert(lbl.clone());
    }

    // Hard invariant: primary and backup GPT headers must be valid.
    if !disk.has_gpt || !disk.gpt_header_valid || !disk.backup_gpt_valid {
        let detail = if disk.gpt_errors.is_empty() {
            format!(
                "has_gpt={} primary_valid={} backup_valid={}",
                disk.has_gpt, disk.gpt_header_valid, disk.backup_gpt_valid
            )
        } else {
            disk.gpt_errors.join("; ")
        };
        return Err(StorageError::InvalidGpt(disk.path.clone(), detail));
    }

    // Hard invariant: Partition 1 must exist, be a valid UEFI ESP, and be attested.
    let esp = disk
        .partitions
        .iter()
        .find(|p| p.number == 1 && p.is_esp)
        .ok_or_else(|| StorageError::MissingEsp(disk.path.clone()))?;

    let esp_before = disk
        .esp_attestation
        .clone()
        .filter(|a| a.is_attested())
        .ok_or_else(|| StorageError::EspUnattested(disk.path.clone()))?;

    let esp_mib = esp.size_bytes / MIB;
    if esp_mib < template.spec.esp.min_size_mib {
        return Err(StorageError::EspTooSmall {
            disk: disk.path.clone(),
            actual_mib: esp_mib,
            min_mib: template.spec.esp.min_size_mib,
        });
    }

    Ok(ValidatedTarget {
        disk,
        esp,
        esp_before,
        protected_vgs,
        protected_part_labels,
    })
}

fn plan_gpt_partitions(
    disk: &DiskInfo,
    template: &StorageTemplate,
    protected_part_labels: &BTreeSet<String>,
    cursor: &mut DiskLayoutCursor,
    actions: &mut Vec<StorageAction>,
) -> Result<(), StorageError> {
    for spec_part in &template.spec.gpt_partitions {
        if protected_part_labels.contains(&spec_part.name) {
            return Err(StorageError::ProtectedPartition(spec_part.name.clone()));
        }
        if let Some(lbl) = &spec_part.label {
            if protected_part_labels.contains(lbl) {
                return Err(StorageError::ProtectedPartition(lbl.clone()));
            }
        }
        if let Some(existing) = disk
            .partitions
            .iter()
            .find(|p| p.number != 1 && p.name == spec_part.name)
        {
            if spec_part.filesystem != FsType::Raw {
                if existing.detected_fs.as_deref() == Some(spec_part.filesystem.as_str()) {
                    // Already formatted with the desired filesystem -> idempotent no-op.
                } else if let Some(sig) = &existing.detected_fs {
                    return Err(StorageError::ExistingDataOnPartition {
                        device: existing.path.clone(),
                        detected_fs: sig.clone(),
                    });
                } else if existing.fs_probe_status != FsProbeStatus::ProbedEmpty {
                    return Err(StorageError::UnprobedPartition(existing.path.clone()));
                } else {
                    actions.push(StorageAction::FormatFs {
                        device: existing.path.clone(),
                        filesystem: spec_part.filesystem,
                        label: spec_part
                            .label
                            .clone()
                            .or_else(|| Some(spec_part.name.clone())),
                    });
                }
            }
            continue;
        }

        let needed = spec_part.size_mib * MIB;
        if cursor.allocated_bytes + needed > disk.size_bytes {
            return Err(StorageError::InsufficientSpace(
                disk.path.clone(),
                format!("not enough space for GPT partition '{}'", spec_part.name),
            ));
        }
        let part_num = cursor.next_part_num;
        cursor.next_part_num += 1;
        let part_path = partition_dev_path(&disk.name, part_num);
        cursor.allocated_bytes += needed;

        actions.push(StorageAction::CreateGptPartition {
            disk: disk.path.clone(),
            part_num,
            part_path: part_path.clone(),
            name: spec_part.name.clone(),
            type_guid: spec_part.type_guid.clone(),
            size_mib: Some(spec_part.size_mib),
        });

        if spec_part.filesystem != FsType::Raw {
            actions.push(StorageAction::FormatFs {
                device: part_path,
                filesystem: spec_part.filesystem,
                label: spec_part
                    .label
                    .clone()
                    .or_else(|| Some(spec_part.name.clone())),
            });
        }
    }
    Ok(())
}

fn find_and_validate_existing_pv<'a>(
    disk: &'a DiskInfo,
    state: &StorageState,
    lvm: &LvmSpec,
) -> Result<Option<&'a GptPartInfo>, StorageError> {
    let pv_candidates: Vec<_> = disk
        .partitions
        .iter()
        .filter(|p| {
            p.number != 1
                && (p.name == lvm.pv_partition_name
                    || p.type_guid.eq_ignore_ascii_case(GPT_LVM_TYPE_GUID_STR)
                    || p.detected_fs.as_deref() == Some("lvm2_pv")
                    || state.pvs.iter().any(|pv| pv.pv_name == p.path))
        })
        .collect();

    if pv_candidates.len() > 1 {
        let paths: Vec<String> = pv_candidates.iter().map(|p| p.path.clone()).collect();
        return Err(StorageError::AmbiguousPv(
            disk.path.clone(),
            format!("multiple candidate PV partitions found: {paths:?}"),
        ));
    }

    let existing_pv_part = pv_candidates.into_iter().next();

    // Check global VG ownership before touching anything.
    let vg_exists_globally = state.vgs.iter().any(|v| v.vg_name == lvm.volume_group);
    let vg_pvs: Vec<String> = state
        .pvs
        .iter()
        .filter(|pv| pv.vg_name == lvm.volume_group)
        .map(|pv| pv.pv_name.clone())
        .collect();

    if vg_exists_globally || !vg_pvs.is_empty() {
        let owned_by_part = existing_pv_part.is_some_and(|part| {
            !vg_pvs.is_empty() && vg_pvs.iter().all(|pv_name| pv_name == &part.path)
        });
        if !owned_by_part {
            return Err(StorageError::ForeignVgOwnership {
                vg: lvm.volume_group.clone(),
                target_disk: disk.path.clone(),
                pvs: vg_pvs,
            });
        }
    }

    Ok(existing_pv_part)
}

fn plan_existing_pv_partition(
    target: &ValidatedTarget<'_>,
    state: &StorageState,
    lvm: &LvmSpec,
    part: &GptPartInfo,
    actions: &mut Vec<StorageAction>,
) -> Result<u64, StorageError> {
    let disk = target.disk;
    if target.protected_part_labels.contains(&part.name) {
        return Err(StorageError::ProtectedPartition(part.name.clone()));
    }
    if let Some(sig) = &part.detected_fs {
        if sig != "lvm2_pv" {
            return Err(StorageError::ExistingDataOnPartition {
                device: part.path.clone(),
                detected_fs: sig.clone(),
            });
        }
    }
    if let Some(pv_rec) = state.pvs.iter().find(|p| p.pv_name == part.path) {
        if !pv_rec.vg_name.is_empty() && pv_rec.vg_name != lvm.volume_group {
            if target.protected_vgs.contains(&pv_rec.vg_name) {
                return Err(StorageError::ProtectedVg(pv_rec.vg_name.clone()));
            }
            return Err(StorageError::ForeignPv {
                device: part.path.clone(),
                actual_vg: pv_rec.vg_name.clone(),
                expected_vg: lvm.volume_group.clone(),
            });
        }
    } else if part.detected_fs.as_deref() == Some("lvm2_pv") {
        return Err(StorageError::AmbiguousPv(
            disk.path.clone(),
            format!(
                "partition {} has an lvm2_pv signature but is absent from LVM PV inventory",
                part.path
            ),
        ));
    } else if part.fs_probe_status != FsProbeStatus::ProbedEmpty {
        return Err(StorageError::UnprobedPartition(part.path.clone()));
    }

    let mut pv_bytes = part.size_bytes;

    // Check if disk was expanded past the last partition and pvSize == Remaining.
    let is_last_part = disk
        .partitions
        .iter()
        .all(|other| other.end_lba <= part.end_lba);
    let part_end_bytes = (part.end_lba + 1).saturating_mul(disk.sector_size);
    let tail_free_bytes = disk.size_bytes.saturating_sub(part_end_bytes);

    if is_last_part && lvm.pv_size == PvSize::Remaining && tail_free_bytes >= EXPAND_THRESHOLD_BYTES
    {
        actions.push(StorageAction::ExpandGptPartition {
            disk: disk.path.clone(),
            part_num: part.number,
            part_path: part.path.clone(),
            part_uuid: part.part_uuid.clone(),
            name: if part.name.is_empty() {
                lvm.pv_partition_name.clone()
            } else {
                part.name.clone()
            },
            type_guid: GPT_LVM_TYPE_GUID_STR.to_string(),
            start_lba: part.start_lba,
            vg_name: state
                .pvs
                .iter()
                .find(|p| p.pv_name == part.path && !p.vg_name.is_empty())
                .map(|p| p.vg_name.clone()),
        });
        actions.push(StorageAction::ResizePv {
            device: part.path.clone(),
        });
        pv_bytes = part.size_bytes + tail_free_bytes.saturating_sub(2 * MIB);
    }

    let pv_registered = state.pvs.iter().any(|p| p.pv_name == part.path);
    if !pv_registered && part.detected_fs.as_deref() != Some("lvm2_pv") {
        actions.push(StorageAction::CreatePv {
            device: part.path.clone(),
        });
    }

    let vg_exists = state.vgs.iter().any(|v| v.vg_name == lvm.volume_group);
    if !vg_exists {
        actions.push(StorageAction::CreateVg {
            vg_name: lvm.volume_group.clone(),
            pv_device: part.path.clone(),
        });
    }

    let vg_bytes = state
        .vgs
        .iter()
        .find(|v| v.vg_name == lvm.volume_group)
        .map(|v| v.vg_size_bytes.max(pv_bytes.saturating_sub(8 * MIB)))
        .unwrap_or_else(|| pv_bytes.saturating_sub(8 * MIB));
    Ok(vg_bytes)
}

fn plan_new_pv_partition(
    disk: &DiskInfo,
    lvm: &LvmSpec,
    cursor: &DiskLayoutCursor,
    actions: &mut Vec<StorageAction>,
) -> Result<u64, StorageError> {
    let part_num = cursor.next_part_num;
    let part_path = partition_dev_path(&disk.name, part_num);
    let (size_mib_opt, pv_bytes) = match lvm.pv_size {
        PvSize::Remaining => {
            let rem = disk.size_bytes.saturating_sub(cursor.allocated_bytes);
            if rem < 32 * MIB {
                return Err(StorageError::InsufficientSpace(
                    disk.path.clone(),
                    "less than 32 MiB remaining for LVM PV partition".to_string(),
                ));
            }
            (None, rem)
        }
        PvSize::FixedMiB(m) => {
            let needed = m * MIB;
            if cursor.allocated_bytes + needed > disk.size_bytes {
                return Err(StorageError::InsufficientSpace(
                    disk.path.clone(),
                    format!("not enough space for {m} MiB LVM PV partition"),
                ));
            }
            (Some(m), needed)
        }
    };

    actions.push(StorageAction::CreateGptPartition {
        disk: disk.path.clone(),
        part_num,
        part_path: part_path.clone(),
        name: lvm.pv_partition_name.clone(),
        type_guid: GPT_LVM_TYPE_GUID_STR.to_string(),
        size_mib: size_mib_opt,
    });
    actions.push(StorageAction::CreatePv {
        device: part_path.clone(),
    });
    actions.push(StorageAction::CreateVg {
        vg_name: lvm.volume_group.clone(),
        pv_device: part_path,
    });

    Ok(pv_bytes.saturating_sub(8 * MIB))
}

fn plan_sized_lv(
    vg_name: &str,
    lv: &LvSpec,
    existing_lv: Option<&LvInfo>,
    target_mib: u64,
    lv_shrink_actions: &mut Vec<StorageAction>,
    lv_grow_or_create_actions: &mut Vec<StorageAction>,
) -> Result<(), StorageError> {
    let lv_path = format!("/dev/{vg_name}/{}", lv.name);
    let target_bytes = target_mib * MIB;
    if let Some(cur) = existing_lv {
        let mut lv_ops = Vec::new();
        reconcile_existing_lv(vg_name, lv, cur, target_bytes, &mut lv_ops)?;
        let is_shrink = lv_ops.iter().any(|a| {
            matches!(
                a,
                StorageAction::ShrinkFs { .. } | StorageAction::ShrinkLv { .. }
            )
        });
        if is_shrink {
            lv_shrink_actions.extend(lv_ops);
        } else {
            lv_grow_or_create_actions.extend(lv_ops);
        }
    } else {
        lv_grow_or_create_actions.push(StorageAction::CreateLv {
            vg_name: vg_name.to_string(),
            lv_name: lv.name.clone(),
            lv_path: lv_path.clone(),
            size_mib: Some(target_mib),
            percent_free: None,
        });
        if lv.filesystem != FsType::Raw {
            lv_grow_or_create_actions.push(StorageAction::FormatFs {
                device: lv_path,
                filesystem: lv.filesystem,
                label: lv.label.clone(),
            });
        }
    }
    Ok(())
}

struct PercentFreeContext<'a> {
    vg_name: &'a str,
    state: &'a StorageState,
    estimated_vg_bytes: u64,
    planned_fixed_bytes: u64,
    vg_space_expanded: bool,
}

fn plan_percent_free_lv(
    ctx: &PercentFreeContext<'_>,
    lv: &LvSpec,
    existing_lv: Option<&LvInfo>,
    pct: u8,
    lv_percent_free_actions: &mut Vec<StorageAction>,
) -> Result<(), StorageError> {
    let lv_path = format!("/dev/{}/{}", ctx.vg_name, lv.name);
    if let Some(cur) = existing_lv {
        let vg_free = ctx
            .state
            .vgs
            .iter()
            .find(|v| v.vg_name == ctx.vg_name)
            .map(|v| v.vg_free_bytes)
            .unwrap_or(0);
        if lv.filesystem != FsType::Raw {
            if let Some(sig) = &cur.detected_fs {
                if sig != lv.filesystem.as_str() {
                    return Err(StorageError::ExistingDataOnLv {
                        lv_path,
                        detected_fs: sig.clone(),
                        expected_fs: lv.filesystem,
                    });
                }
            }
        }
        if pct == 100
            && (vg_free >= EXPAND_THRESHOLD_BYTES || ctx.vg_space_expanded)
            && lv.resize_policy != ResizePolicy::Fixed
        {
            lv_percent_free_actions.push(StorageAction::ExtendLv {
                vg_name: ctx.vg_name.to_string(),
                lv_name: lv.name.clone(),
                lv_path: lv_path.clone(),
                target_mib: None,
                fill_free: true,
            });
            if lv.filesystem != FsType::Raw {
                if cur.detected_fs.as_deref() == Some(lv.filesystem.as_str())
                    || cur.fs_probe_status == FsProbeStatus::LvInactive
                {
                    lv_percent_free_actions.push(StorageAction::GrowFs {
                        device: lv_path,
                        filesystem: lv.filesystem,
                    });
                } else if cur.fs_probe_status == FsProbeStatus::ProbedEmpty
                    && cur.detected_fs.is_none()
                {
                    lv_percent_free_actions.push(StorageAction::FormatFs {
                        device: lv_path,
                        filesystem: lv.filesystem,
                        label: lv.label.clone(),
                    });
                }
            }
        } else if lv.filesystem != FsType::Raw
            && cur.fs_probe_status == FsProbeStatus::ProbedEmpty
            && cur.detected_fs.is_none()
        {
            lv_percent_free_actions.push(StorageAction::FormatFs {
                device: lv_path,
                filesystem: lv.filesystem,
                label: lv.label.clone(),
            });
        }
        return Ok(());
    }

    if ctx.estimated_vg_bytes <= ctx.planned_fixed_bytes + 4 * MIB {
        return Err(StorageError::InsufficientSpace(
            ctx.vg_name.to_string(),
            format!("no free VG extents left for %FREE LV '{}'", lv.name),
        ));
    }
    lv_percent_free_actions.push(StorageAction::CreateLv {
        vg_name: ctx.vg_name.to_string(),
        lv_name: lv.name.clone(),
        lv_path: lv_path.clone(),
        size_mib: None,
        percent_free: Some(pct),
    });
    if lv.filesystem != FsType::Raw {
        lv_percent_free_actions.push(StorageAction::FormatFs {
            device: lv_path,
            filesystem: lv.filesystem,
            label: lv.label.clone(),
        });
    }
    Ok(())
}

fn plan_lvm_reconciliation(
    target: &ValidatedTarget<'_>,
    state: &StorageState,
    lvm: &LvmSpec,
    cursor: &DiskLayoutCursor,
    actions: &mut Vec<StorageAction>,
) -> Result<(), StorageError> {
    if target.protected_vgs.contains(&lvm.volume_group) {
        return Err(StorageError::ProtectedVg(lvm.volume_group.clone()));
    }
    if target
        .protected_part_labels
        .contains(&lvm.pv_partition_name)
    {
        return Err(StorageError::ProtectedPartition(
            lvm.pv_partition_name.clone(),
        ));
    }

    let existing_pv_part = find_and_validate_existing_pv(target.disk, state, lvm)?;
    let estimated_vg_bytes = if let Some(part) = existing_pv_part {
        plan_existing_pv_partition(target, state, lvm, part, actions)?
    } else {
        plan_new_pv_partition(target.disk, lvm, cursor, actions)?
    };

    // Plan fixed / %VG LVs first, then %FREE LVs last so free space is accurate.
    // Emit shrink actions before create/extend actions so freed extents are
    // immediately available to growing LVs within the same template apply.
    let mut ordered_lvs: Vec<_> = lvm.logical_volumes.iter().collect();
    ordered_lvs.sort_by_key(|lv| matches!(lv.size, SizeSpec::PercentFree(_)) as u8);

    let mut planned_fixed_bytes: u64 = 0;
    let mut lv_shrink_actions = Vec::new();
    let mut lv_grow_or_create_actions = Vec::new();
    let mut lv_percent_free_actions = Vec::new();

    for lv in ordered_lvs {
        let existing_lv = state
            .lvs
            .iter()
            .find(|e| e.vg_name == lvm.volume_group && e.lv_name == lv.name);

        match lv.size {
            SizeSpec::FixedMiB(target_mib) => {
                planned_fixed_bytes += target_mib * MIB;
                plan_sized_lv(
                    &lvm.volume_group,
                    lv,
                    existing_lv,
                    target_mib,
                    &mut lv_shrink_actions,
                    &mut lv_grow_or_create_actions,
                )?;
            }
            SizeSpec::PercentVg(pct) => {
                let target_mib =
                    ((estimated_vg_bytes as u128 * pct as u128 / 100) as u64 / MIB).max(4);
                planned_fixed_bytes += target_mib * MIB;
                plan_sized_lv(
                    &lvm.volume_group,
                    lv,
                    existing_lv,
                    target_mib,
                    &mut lv_shrink_actions,
                    &mut lv_grow_or_create_actions,
                )?;
            }
            SizeSpec::PercentFree(pct) => {
                let pf_ctx = PercentFreeContext {
                    vg_name: &lvm.volume_group,
                    state,
                    estimated_vg_bytes,
                    planned_fixed_bytes,
                    vg_space_expanded: actions
                        .iter()
                        .any(|a| matches!(a, StorageAction::ResizePv { .. }))
                        || !lv_shrink_actions.is_empty(),
                };
                plan_percent_free_lv(&pf_ctx, lv, existing_lv, pct, &mut lv_percent_free_actions)?;
            }
        }
    }

    actions.extend(lv_shrink_actions);
    actions.extend(lv_grow_or_create_actions);
    actions.extend(lv_percent_free_actions);
    Ok(())
}

fn plan_os_positioning(
    template: &StorageTemplate,
    actions: &mut Vec<StorageAction>,
) -> Result<(), StorageError> {
    let Some(os_pos) = &template.spec.os_positioning else {
        return Ok(());
    };
    if os_pos.mode != OsPositioningMode::KexecLvmRoot || os_pos.marker_files.is_empty() {
        return Ok(());
    }
    let root_lv = os_pos
        .root_lv
        .as_deref()
        .ok_or_else(|| StorageError::UnownedRootLv("<missing>".to_string()))?;
    let lvm = template
        .spec
        .lvm
        .as_ref()
        .ok_or_else(|| StorageError::UnownedRootLv(root_lv.to_string()))?;

    let stripped = root_lv.strip_prefix("/dev/").unwrap_or(root_lv);
    let (vg, lv_name) = stripped
        .split_once('/')
        .ok_or_else(|| StorageError::UnownedRootLv(root_lv.to_string()))?;
    if vg != lvm.volume_group || lv_name.contains('/') || lv_name.is_empty() {
        return Err(StorageError::UnownedRootLv(root_lv.to_string()));
    }
    let lv_spec = lvm
        .logical_volumes
        .iter()
        .find(|l| l.name == lv_name)
        .ok_or_else(|| StorageError::UnownedRootLv(root_lv.to_string()))?;
    if lv_spec.filesystem == FsType::Raw {
        return Err(StorageError::UnownedRootLv(format!(
            "{root_lv} (raw filesystem cannot be mounted)"
        )));
    }
    actions.push(StorageAction::PositionOsFiles {
        lv_path: format!("/dev/{vg}/{lv_name}"),
        filesystem: lv_spec.filesystem,
        files: os_pos.marker_files.clone(),
    });
    Ok(())
}

fn verify_esp_untouched(
    esp: &GptPartInfo,
    esp_before: &EspAttestation,
    actions: &[StorageAction],
) -> bool {
    esp_before.is_attested()
        && !actions.iter().any(|a| match a {
            StorageAction::CreateGptPartition {
                part_num,
                part_path,
                ..
            } => *part_num == 1 || part_path == &esp.path,
            StorageAction::ExpandGptPartition {
                part_num,
                part_path,
                start_lba,
                ..
            } => *part_num == 1 || part_path == &esp.path || *start_lba <= esp.end_lba,
            StorageAction::CreatePv { device }
            | StorageAction::ResizePv { device }
            | StorageAction::ShrinkFs { device, .. }
            | StorageAction::FormatFs { device, .. }
            | StorageAction::GrowFs { device, .. } => device == &esp.path,
            StorageAction::CreateVg { pv_device, .. } => pv_device == &esp.path,
            StorageAction::PositionOsFiles { lv_path, .. } => lv_path == &esp.path,
            StorageAction::CreateLv { .. }
            | StorageAction::ExtendLv { .. }
            | StorageAction::ShrinkLv { .. } => false,
        })
}

pub fn plan_storage_with_policy(
    template: &StorageTemplate,
    state: &StorageState,
    policy: &StoragePolicy,
) -> Result<StoragePlan, StorageError> {
    let target = validate_target_and_esp(template, state, policy)?;
    let disk = target.disk;

    let mut actions = Vec::new();
    let mut cursor = DiskLayoutCursor {
        next_part_num: disk.partitions.iter().map(|p| p.number).max().unwrap_or(1) + 1,
        allocated_bytes: disk.partitions.iter().map(|p| p.size_bytes).sum::<u64>() + 2 * MIB,
    };

    // 1) Reconcile explicit fixed GPT partitions (e.g., Talos META/STATE/EPHEMERAL)
    plan_gpt_partitions(
        disk,
        template,
        &target.protected_part_labels,
        &mut cursor,
        &mut actions,
    )?;

    // 2) Reconcile LVM PV / VG / LVs with strict disk -> PV -> VG -> LV ownership.
    if let Some(lvm) = &template.spec.lvm {
        plan_lvm_reconciliation(&target, state, lvm, &cursor, &mut actions)?;
    }

    // 3) Optional OS positioning step (strictly confined to an owned LV in the target VG)
    plan_os_positioning(template, &mut actions)?;

    let expanded_part_nums: BTreeSet<u32> = actions
        .iter()
        .filter_map(|a| match a {
            StorageAction::ExpandGptPartition { part_num, .. } => Some(*part_num),
            _ => None,
        })
        .collect();

    let untouched_partitions: Vec<PartitionIdentitySnapshot> = disk
        .partitions
        .iter()
        .filter(|p| !expanded_part_nums.contains(&p.number))
        .map(|p| PartitionIdentitySnapshot {
            number: p.number,
            part_uuid: p.part_uuid.clone(),
            type_guid: p.type_guid.clone(),
            start_lba: p.start_lba,
            end_lba: p.end_lba,
        })
        .collect();

    let esp_untouched = verify_esp_untouched(target.esp, &target.esp_before, &actions);
    let state_digest = state.state_digest();
    let mut plan = StoragePlan {
        template_name: template.metadata.name.clone(),
        target_disk: disk.path.clone(),
        target_disk_name: disk.name.clone(),
        disk_guid: disk.disk_guid.clone(),
        sector_size: disk.sector_size,
        target_vg: template.spec.lvm.as_ref().map(|l| l.volume_group.clone()),
        esp_partition: target.esp.path.clone(),
        esp_before: target.esp_before,
        esp_preserved: esp_untouched,
        untouched_partitions,
        already_converged: actions.is_empty(),
        state_digest,
        plan_digest: String::new(),
        actions,
    };
    plan.plan_digest = compute_plan_digest(&plan);
    Ok(plan)
}

/// Compute the canonical SHA-256 hex digest of a `StoragePlan` (binding both
/// the inspected state digest and all planned actions and identities).
pub fn compute_plan_digest(plan: &StoragePlan) -> String {
    let mut canonical = plan.clone();
    canonical.plan_digest.clear();
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn reconcile_existing_lv(
    vg: &str,
    lv: &LvSpec,
    cur: &LvInfo,
    target_bytes: u64,
    actions: &mut Vec<StorageAction>,
) -> Result<(), StorageError> {
    let lv_path = format!("/dev/{vg}/{}", lv.name);
    let current_bytes = cur.lv_size_bytes;
    let current_mib = current_bytes / MIB;
    let target_mib = target_bytes / MIB;
    let detected_fs = cur.detected_fs.as_deref();
    let fs_probe_status = cur.fs_probe_status;
    let target_fs = lv.filesystem;
    let label = lv.label.clone();
    let policy = lv.resize_policy;

    if target_fs != FsType::Raw {
        if let Some(sig) = detected_fs {
            if sig != target_fs.as_str() {
                return Err(StorageError::ExistingDataOnLv {
                    lv_path,
                    detected_fs: sig.to_string(),
                    expected_fs: target_fs,
                });
            }
        }
    }

    if target_bytes > current_bytes.saturating_add(ALIGN_TOLERANCE_BYTES) {
        if policy == ResizePolicy::Fixed {
            return Err(StorageError::ResizeForbidden {
                vg: vg.to_string(),
                lv: lv.name.clone(),
                current_mib,
                target_mib,
            });
        }
        actions.push(StorageAction::ExtendLv {
            vg_name: vg.to_string(),
            lv_name: lv.name.clone(),
            lv_path: lv_path.clone(),
            target_mib: Some(target_mib),
            fill_free: false,
        });
        if target_fs != FsType::Raw {
            if detected_fs == Some(target_fs.as_str())
                || fs_probe_status == FsProbeStatus::LvInactive
            {
                actions.push(StorageAction::GrowFs {
                    device: lv_path,
                    filesystem: target_fs,
                });
            } else if fs_probe_status == FsProbeStatus::ProbedEmpty && detected_fs.is_none() {
                actions.push(StorageAction::FormatFs {
                    device: lv_path,
                    filesystem: target_fs,
                    label,
                });
            }
        }
    } else if target_bytes.saturating_add(ALIGN_TOLERANCE_BYTES) < current_bytes {
        if target_fs == FsType::Xfs || detected_fs == Some("xfs") {
            return Err(StorageError::XfsCannotShrink {
                vg: vg.to_string(),
                lv: lv.name.clone(),
                current_mib,
                target_mib,
            });
        }
        if policy != ResizePolicy::GrowAndShrink {
            return Err(StorageError::ShrinkNotPermitted {
                vg: vg.to_string(),
                lv: lv.name.clone(),
                current_mib,
                target_mib,
                policy,
            });
        }
        let allow_raw_shrink = match target_fs {
            FsType::Ext4 => {
                if detected_fs == Some("ext4") && fs_probe_status == FsProbeStatus::Probed {
                    // Safety invariant: always shrink the filesystem BEFORE lvreduce!
                    actions.push(StorageAction::ShrinkFs {
                        device: lv_path.clone(),
                        filesystem: FsType::Ext4,
                        target_mib,
                    });
                    false
                } else {
                    return Err(StorageError::UnverifiedFsShrink {
                        vg: vg.to_string(),
                        lv: lv.name.clone(),
                        reason: format!(
                            "expected probed ext4 signature before shrink, observed fs={detected_fs:?} probe={fs_probe_status:?}"
                        ),
                    });
                }
            }
            FsType::Raw => {
                if detected_fs.is_none() && fs_probe_status == FsProbeStatus::ProbedEmpty {
                    true
                } else {
                    return Err(StorageError::UnverifiedFsShrink {
                        vg: vg.to_string(),
                        lv: lv.name.clone(),
                        reason: format!(
                            "raw LV shrink requires empty probed device, observed fs={detected_fs:?} probe={fs_probe_status:?}"
                        ),
                    });
                }
            }
            FsType::Xfs => unreachable!(),
        };
        actions.push(StorageAction::ShrinkLv {
            vg_name: vg.to_string(),
            lv_name: lv.name.clone(),
            lv_path,
            target_mib,
            allow_raw_shrink,
        });
    } else if target_fs != FsType::Raw
        && fs_probe_status == FsProbeStatus::ProbedEmpty
        && detected_fs.is_none()
    {
        actions.push(StorageAction::FormatFs {
            device: lv_path,
            filesystem: target_fs,
            label,
        });
    }

    Ok(())
}

fn select_disk<'a>(
    template: &StorageTemplate,
    state: &'a StorageState,
) -> Result<&'a DiskInfo, StorageError> {
    let min_bytes = template.spec.disk.min_size_mib.unwrap_or(0) * MIB;
    if let Some(by_path) = &template.spec.disk.by_path {
        return state
            .disks
            .iter()
            .find(|d| d.path == *by_path && d.size_bytes >= min_bytes)
            .ok_or_else(|| StorageError::NoMatchingDisk(format!("byPath={by_path}")));
    }

    // Prefer disk that already hosts an ESP and meets min_size_mib.
    state
        .disks
        .iter()
        .find(|d| d.size_bytes >= min_bytes && d.partitions.iter().any(|p| p.is_esp))
        .or_else(|| state.disks.iter().find(|d| d.size_bytes >= min_bytes))
        .ok_or_else(|| StorageError::NoMatchingDisk(format!("minSizeMiB={}", min_bytes / MIB)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::esp::DiskTransport;
    use crate::storage::inspect::{
        EspAttestation, EspObservationStatus, GptPartInfo, LvInfo, PvInfo, StorageProbes, VgInfo,
    };
    use crate::storage::GPT_ESP_TYPE_GUID_STR;

    fn fresh_esp_only_state(disk_gib: u64) -> StorageState {
        StorageState {
            probe_complete: true,
            probes: StorageProbes::default(),
            disks: vec![DiskInfo {
                path: "/dev/vda".to_string(),
                name: "vda".to_string(),
                size_bytes: disk_gib * 1024 * MIB,
                sector_size: 512,
                removable: false,
                transport: DiskTransport::Virtio,
                has_gpt: true,
                disk_guid: Some("11111111-1111-1111-1111-111111111111".to_string()),
                gpt_header_valid: true,
                backup_gpt_valid: true,
                backup_at_disk_end: true,
                gpt_errors: vec![],
                esp_attestation: Some(EspAttestation {
                    part_number: 1,
                    part_path: "/dev/vda1".to_string(),
                    part_uuid: "22222222-2222-2222-2222-222222222222".to_string(),
                    start_lba: 2048,
                    end_lba: 526335,
                    start_byte: 2048 * 512,
                    end_byte: 526336 * 512 - 1,
                    size_bytes: 256 * MIB,
                    raw_sha256: Some("a".repeat(64)),
                    observation_status: EspObservationStatus::Observed,
                    observation_error: None,
                }),
                last_usable_lba: (disk_gib * 1024 * MIB / 512) - 34,
                partitions: vec![GptPartInfo {
                    number: 1,
                    path: "/dev/vda1".to_string(),
                    name: "EFI System Partition".to_string(),
                    type_guid: GPT_ESP_TYPE_GUID_STR.to_string(),
                    part_uuid: "22222222-2222-2222-2222-222222222222".to_string(),
                    start_lba: 2048,
                    end_lba: 526335,
                    start_byte: 2048 * 512,
                    end_byte: 526336 * 512 - 1,
                    size_bytes: 256 * MIB,
                    is_esp: true,
                    detected_fs: Some("vfat".to_string()),
                    fs_probe_status: FsProbeStatus::Probed,
                }],
            }],
            pvs: vec![],
            vgs: vec![],
            lvs: vec![],
        }
    }

    fn generic_template(root_mib: u64, var_mib: u64) -> StorageTemplate {
        let yaml = format!(
            r#"
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: generic-lvm
spec:
  disk:
    byPath: /dev/vda
    minSizeMiB: 1024
  esp:
    preserve: true
    minSizeMiB: 256
  lvm:
    pvPartitionName: liferaft-lvm
    pvSize: remaining
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: {root_mib}MiB
        filesystem: ext4
        label: liferaft-root
        resizePolicy: grow-and-shrink
      - name: var
        size: {var_mib}MiB
        filesystem: xfs
        label: liferaft-var
        resizePolicy: grow-only
      - name: data
        size: 100%FREE
        filesystem: ext4
        label: liferaft-data
        resizePolicy: grow-only
"#
        );
        StorageTemplate::parse_str(&yaml).unwrap()
    }

    #[test]
    fn plans_full_lvm_layout_while_preserving_esp() {
        let state = fresh_esp_only_state(2);
        let tpl = generic_template(512, 256);
        let plan = plan_storage(&tpl, &state).unwrap();

        assert!(plan.esp_preserved);
        assert_eq!(plan.esp_partition, "/dev/vda1");
        assert!(!plan.already_converged);
        // Must create partition 2 (never partition 1), PV, VG, and 3 LVs + 3 formats
        assert!(matches!(
            &plan.actions[0],
            StorageAction::CreateGptPartition { part_num: 2, .. }
        ));
        assert!(plan.actions.iter().any(|a| matches!(
            a,
            StorageAction::CreateLv {
                lv_name,
                percent_free: Some(100),
                ..
            } if lv_name == "data"
        )));
    }

    #[test]
    fn reapplying_converged_state_is_idempotent_noop() {
        let mut state = fresh_esp_only_state(2);
        let last_lba = state.disks[0].last_usable_lba;
        state.disks[0].partitions.push(GptPartInfo {
            number: 2,
            path: "/dev/vda2".to_string(),
            name: "liferaft-lvm".to_string(),
            type_guid: GPT_LVM_TYPE_GUID_STR.to_string(),
            part_uuid: "33333333-3333-3333-3333-333333333333".to_string(),
            start_lba: 526336,
            end_lba: last_lba,
            start_byte: 526336 * 512,
            end_byte: (last_lba + 1) * 512 - 1,
            size_bytes: 1790 * MIB,
            is_esp: false,
            detected_fs: Some("lvm2_pv".to_string()),
            fs_probe_status: FsProbeStatus::Probed,
        });
        state.pvs.push(PvInfo {
            pv_name: "/dev/vda2".to_string(),
            vg_name: "vg_sys".to_string(),
            pv_uuid: "pv-uuid-1".to_string(),
            pv_size_bytes: 1788 * MIB,
            pv_free_bytes: 0,
        });
        state.vgs.push(VgInfo {
            vg_name: "vg_sys".to_string(),
            vg_uuid: "vg-uuid-1".to_string(),
            vg_size_bytes: 1788 * MIB,
            vg_free_bytes: 0,
        });
        state.lvs = vec![
            LvInfo {
                lv_name: "root".to_string(),
                vg_name: "vg_sys".to_string(),
                path: "/dev/vg_sys/root".to_string(),
                lv_size_bytes: 512 * MIB,
                active: true,
                detected_fs: Some("ext4".to_string()),
                fs_probe_status: FsProbeStatus::Probed,
            },
            LvInfo {
                lv_name: "var".to_string(),
                vg_name: "vg_sys".to_string(),
                path: "/dev/vg_sys/var".to_string(),
                lv_size_bytes: 256 * MIB,
                active: true,
                detected_fs: Some("xfs".to_string()),
                fs_probe_status: FsProbeStatus::Probed,
            },
            LvInfo {
                lv_name: "data".to_string(),
                vg_name: "vg_sys".to_string(),
                path: "/dev/vg_sys/data".to_string(),
                lv_size_bytes: 1020 * MIB,
                active: true,
                detected_fs: Some("ext4".to_string()),
                fs_probe_status: FsProbeStatus::Probed,
            },
        ];

        let tpl = generic_template(512, 256);
        let plan = plan_storage(&tpl, &state).unwrap();
        assert!(plan.already_converged);
        assert!(plan.actions.is_empty());
    }

    #[test]
    fn enforces_shrink_fs_before_shrink_lv_for_ext4_and_rejects_xfs_shrink() {
        let mut state = fresh_esp_only_state(2);
        let last_lba = state.disks[0].last_usable_lba;
        state.disks[0].partitions.push(GptPartInfo {
            number: 2,
            path: "/dev/vda2".to_string(),
            name: "liferaft-lvm".to_string(),
            type_guid: GPT_LVM_TYPE_GUID_STR.to_string(),
            part_uuid: "33333333-3333-3333-3333-333333333333".to_string(),
            start_lba: 526336,
            end_lba: last_lba,
            start_byte: 526336 * 512,
            end_byte: (last_lba + 1) * 512 - 1,
            size_bytes: 1790 * MIB,
            is_esp: false,
            detected_fs: Some("lvm2_pv".to_string()),
            fs_probe_status: FsProbeStatus::Probed,
        });
        state.pvs.push(PvInfo {
            pv_name: "/dev/vda2".to_string(),
            vg_name: "vg_sys".to_string(),
            pv_uuid: "pv-uuid-1".to_string(),
            pv_size_bytes: 1788 * MIB,
            pv_free_bytes: 0,
        });
        state.vgs.push(VgInfo {
            vg_name: "vg_sys".to_string(),
            vg_uuid: "vg-uuid-1".to_string(),
            vg_size_bytes: 1788 * MIB,
            vg_free_bytes: 0,
        });
        state.lvs = vec![
            LvInfo {
                lv_name: "root".to_string(),
                vg_name: "vg_sys".to_string(),
                path: "/dev/vg_sys/root".to_string(),
                lv_size_bytes: 640 * MIB,
                active: true,
                detected_fs: Some("ext4".to_string()),
                fs_probe_status: FsProbeStatus::Probed,
            },
            LvInfo {
                lv_name: "var".to_string(),
                vg_name: "vg_sys".to_string(),
                path: "/dev/vg_sys/var".to_string(),
                lv_size_bytes: 256 * MIB,
                active: true,
                detected_fs: Some("xfs".to_string()),
                fs_probe_status: FsProbeStatus::Probed,
            },
            LvInfo {
                lv_name: "data".to_string(),
                vg_name: "vg_sys".to_string(),
                path: "/dev/vg_sys/data".to_string(),
                lv_size_bytes: 892 * MIB,
                active: true,
                detected_fs: Some("ext4".to_string()),
                fs_probe_status: FsProbeStatus::Probed,
            },
        ];

        // Shrinking ext4 root (640 -> 512) must emit ShrinkFs BEFORE ShrinkLv,
        // and then let the 100%FREE data LV reclaim the freed VG extents.
        let shrink_ok = plan_storage(&generic_template(512, 256), &state).unwrap();
        assert_eq!(
            shrink_ok.actions,
            vec![
                StorageAction::ShrinkFs {
                    device: "/dev/vg_sys/root".to_string(),
                    filesystem: FsType::Ext4,
                    target_mib: 512,
                },
                StorageAction::ShrinkLv {
                    vg_name: "vg_sys".to_string(),
                    lv_name: "root".to_string(),
                    lv_path: "/dev/vg_sys/root".to_string(),
                    target_mib: 512,
                    allow_raw_shrink: false,
                },
                StorageAction::ExtendLv {
                    vg_name: "vg_sys".to_string(),
                    lv_name: "data".to_string(),
                    lv_path: "/dev/vg_sys/data".to_string(),
                    target_mib: None,
                    fill_free: true,
                },
                StorageAction::GrowFs {
                    device: "/dev/vg_sys/data".to_string(),
                    filesystem: FsType::Ext4,
                },
            ]
        );

        // Attempting to shrink XFS var (256 -> 128) must be rejected.
        let shrink_xfs = plan_storage(&generic_template(640, 128), &state).unwrap_err();
        assert!(matches!(shrink_xfs, StorageError::XfsCannotShrink { .. }));
    }

    #[test]
    fn plans_talos_hybrid_gpt_plus_lvm_and_disk_expansion() {
        let yaml = r#"
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: talos-hybrid
spec:
  disk:
    byPath: /dev/vda
  esp:
    preserve: true
    minSizeMiB: 256
  gptPartitions:
    - name: META
      sizeMiB: 1
      filesystem: raw
    - name: STATE
      sizeMiB: 100
      filesystem: xfs
    - name: EPHEMERAL
      sizeMiB: 512
      filesystem: xfs
  lvm:
    pvPartitionName: liferaft-data-lvm
    pvSize: remaining
    volumeGroup: vg_data
    logicalVolumes:
      - name: workloads
        size: 100%FREE
        filesystem: ext4
"#;
        let tpl = StorageTemplate::parse_str(yaml).unwrap();
        let state = fresh_esp_only_state(2);
        let plan = plan_storage(&tpl, &state).unwrap();

        let created_parts: Vec<(u32, String)> = plan
            .actions
            .iter()
            .filter_map(|a| match a {
                StorageAction::CreateGptPartition { part_num, name, .. } => {
                    Some((*part_num, name.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            created_parts,
            vec![
                (2, "META".to_string()),
                (3, "STATE".to_string()),
                (4, "EPHEMERAL".to_string()),
                (5, "liferaft-data-lvm".to_string()),
            ]
        );
    }

    #[test]
    fn plans_pv_expansion_when_disk_grows() {
        // Disk grew from 2 GiB to 4 GiB while PV partition still ends at ~2 GiB.
        let mut state = fresh_esp_only_state(4);
        let two_gib_lba = (2 * 1024 * MIB / 512) - 34;
        state.disks[0].partitions.push(GptPartInfo {
            number: 2,
            path: "/dev/vda2".to_string(),
            name: "liferaft-lvm".to_string(),
            type_guid: GPT_LVM_TYPE_GUID_STR.to_string(),
            part_uuid: "33333333-3333-3333-3333-333333333333".to_string(),
            start_lba: 526336,
            end_lba: two_gib_lba,
            start_byte: 526336 * 512,
            end_byte: (two_gib_lba + 1) * 512 - 1,
            size_bytes: 1790 * MIB,
            is_esp: false,
            detected_fs: Some("lvm2_pv".to_string()),
            fs_probe_status: FsProbeStatus::Probed,
        });
        state.pvs.push(PvInfo {
            pv_name: "/dev/vda2".to_string(),
            vg_name: "vg_sys".to_string(),
            pv_uuid: "pv-uuid-1".to_string(),
            pv_size_bytes: 1788 * MIB,
            pv_free_bytes: 0,
        });
        state.vgs.push(VgInfo {
            vg_name: "vg_sys".to_string(),
            vg_uuid: "vg-uuid-1".to_string(),
            vg_size_bytes: 1788 * MIB,
            vg_free_bytes: 0,
        });
        state.lvs = vec![
            LvInfo {
                lv_name: "root".to_string(),
                vg_name: "vg_sys".to_string(),
                path: "/dev/vg_sys/root".to_string(),
                lv_size_bytes: 512 * MIB,
                active: true,
                detected_fs: Some("ext4".to_string()),
                fs_probe_status: FsProbeStatus::Probed,
            },
            LvInfo {
                lv_name: "var".to_string(),
                vg_name: "vg_sys".to_string(),
                path: "/dev/vg_sys/var".to_string(),
                lv_size_bytes: 256 * MIB,
                active: true,
                detected_fs: Some("xfs".to_string()),
                fs_probe_status: FsProbeStatus::Probed,
            },
            LvInfo {
                lv_name: "data".to_string(),
                vg_name: "vg_sys".to_string(),
                path: "/dev/vg_sys/data".to_string(),
                lv_size_bytes: 1020 * MIB,
                active: true,
                detected_fs: Some("ext4".to_string()),
                fs_probe_status: FsProbeStatus::Probed,
            },
        ];

        let plan = plan_storage(&generic_template(512, 256), &state).unwrap();
        assert!(matches!(
            plan.actions[0],
            StorageAction::ExpandGptPartition { part_num: 2, .. }
        ));
        assert!(matches!(plan.actions[1], StorageAction::ResizePv { .. }));
        assert!(matches!(
            plan.actions[2],
            StorageAction::ExtendLv {
                fill_free: true,
                ..
            }
        ));
        assert!(matches!(plan.actions[3], StorageAction::GrowFs { .. }));
    }

    #[test]
    fn rejects_plan_when_backup_gpt_corrupt_or_esp_unattested() {
        let mut bad_gpt = fresh_esp_only_state(2);
        bad_gpt.disks[0].backup_gpt_valid = false;
        bad_gpt.disks[0].gpt_errors = vec!["backup GPT header CRC32 mismatch".to_string()];
        let err = plan_storage(&generic_template(512, 256), &bad_gpt).unwrap_err();
        assert!(matches!(err, StorageError::InvalidGpt(_, _)));

        let mut unattested = fresh_esp_only_state(2);
        unattested.disks[0]
            .esp_attestation
            .as_mut()
            .unwrap()
            .raw_sha256 = None;
        unattested.disks[0]
            .esp_attestation
            .as_mut()
            .unwrap()
            .observation_status = EspObservationStatus::Unreadable;
        let err2 = plan_storage(&generic_template(512, 256), &unattested).unwrap_err();
        assert!(matches!(err2, StorageError::EspUnattested(_)));
    }

    #[test]
    fn refuses_incomplete_probes_and_protected_vgs_disks_partitions() {
        let mut incomplete = fresh_esp_only_state(2);
        incomplete.probe_complete = false;
        incomplete.probes.vgs.complete = false;
        incomplete.probes.vgs.errors = vec!["vgs failed".to_string()];
        let err = plan_storage(&generic_template(512, 256), &incomplete).unwrap_err();
        assert!(matches!(err, StorageError::IncompleteProbe(_)));

        let state = fresh_esp_only_state(2);
        let mut policy = StoragePolicy::default();
        policy.protected_disks.insert("/dev/vda".to_string());
        assert!(matches!(
            plan_storage_with_policy(&generic_template(512, 256), &state, &policy).unwrap_err(),
            StorageError::ProtectedDisk(_)
        ));

        let mut vg_policy = StoragePolicy::default();
        vg_policy.protected_vgs.insert("vg_sys".to_string());
        assert!(matches!(
            plan_storage_with_policy(&generic_template(512, 256), &state, &vg_policy).unwrap_err(),
            StorageError::ProtectedVg(_)
        ));

        let mut part_policy = StoragePolicy::default();
        part_policy
            .protected_part_labels
            .insert("liferaft-lvm".to_string());
        assert!(matches!(
            plan_storage_with_policy(&generic_template(512, 256), &state, &part_policy)
                .unwrap_err(),
            StorageError::ProtectedPartition(_)
        ));
    }

    fn converged_state(disk_gib: u64) -> StorageState {
        let mut state = fresh_esp_only_state(disk_gib);
        let last_lba = state.disks[0].last_usable_lba;
        state.disks[0].partitions.push(GptPartInfo {
            number: 2,
            path: "/dev/vda2".to_string(),
            name: "liferaft-lvm".to_string(),
            type_guid: GPT_LVM_TYPE_GUID_STR.to_string(),
            part_uuid: "33333333-3333-3333-3333-333333333333".to_string(),
            start_lba: 526336,
            end_lba: last_lba,
            start_byte: 526336 * 512,
            end_byte: (last_lba + 1) * 512 - 1,
            size_bytes: 1790 * MIB,
            is_esp: false,
            detected_fs: Some("lvm2_pv".to_string()),
            fs_probe_status: FsProbeStatus::Probed,
        });
        state.pvs.push(PvInfo {
            pv_name: "/dev/vda2".to_string(),
            vg_name: "vg_sys".to_string(),
            pv_uuid: "pv-uuid-1".to_string(),
            pv_size_bytes: 1788 * MIB,
            pv_free_bytes: 0,
        });
        state.vgs.push(VgInfo {
            vg_name: "vg_sys".to_string(),
            vg_uuid: "vg-uuid-1".to_string(),
            vg_size_bytes: 1788 * MIB,
            vg_free_bytes: 0,
        });
        state.lvs = vec![
            LvInfo {
                lv_name: "root".to_string(),
                vg_name: "vg_sys".to_string(),
                path: "/dev/vg_sys/root".to_string(),
                lv_size_bytes: 512 * MIB,
                active: true,
                detected_fs: Some("ext4".to_string()),
                fs_probe_status: FsProbeStatus::Probed,
            },
            LvInfo {
                lv_name: "var".to_string(),
                vg_name: "vg_sys".to_string(),
                path: "/dev/vg_sys/var".to_string(),
                lv_size_bytes: 256 * MIB,
                active: true,
                detected_fs: Some("xfs".to_string()),
                fs_probe_status: FsProbeStatus::Probed,
            },
            LvInfo {
                lv_name: "data".to_string(),
                vg_name: "vg_sys".to_string(),
                path: "/dev/vg_sys/data".to_string(),
                lv_size_bytes: 1020 * MIB,
                active: true,
                detected_fs: Some("ext4".to_string()),
                fs_probe_status: FsProbeStatus::Probed,
            },
        ];
        state
    }

    #[test]
    fn refuses_foreign_vg_multi_pv_vg_and_foreign_pv_ownership() {
        // Case 1: VG already exists on a foreign disk (/dev/sdb2) while targeting /dev/vda.
        let mut foreign_vg = fresh_esp_only_state(2);
        foreign_vg.pvs.push(PvInfo {
            pv_name: "/dev/sdb2".to_string(),
            vg_name: "vg_sys".to_string(),
            pv_uuid: "pv-foreign-1".to_string(),
            pv_size_bytes: 1700 * MIB,
            pv_free_bytes: 1700 * MIB,
        });
        foreign_vg.vgs.push(VgInfo {
            vg_name: "vg_sys".to_string(),
            vg_uuid: "vg-foreign".to_string(),
            vg_size_bytes: 1700 * MIB,
            vg_free_bytes: 1700 * MIB,
        });
        assert!(matches!(
            plan_storage(&generic_template(512, 256), &foreign_vg).unwrap_err(),
            StorageError::ForeignVgOwnership { .. }
        ));

        // Case 2: Multi-PV VG spanning target disk (/dev/vda2) AND another disk (/dev/sdb2).
        let mut multi_pv = converged_state(2);
        multi_pv.pvs.push(PvInfo {
            pv_name: "/dev/sdb2".to_string(),
            vg_name: "vg_sys".to_string(),
            pv_uuid: "pv-foreign-2".to_string(),
            pv_size_bytes: 1700 * MIB,
            pv_free_bytes: 1700 * MIB,
        });
        assert!(matches!(
            plan_storage(&generic_template(512, 256), &multi_pv).unwrap_err(),
            StorageError::ForeignVgOwnership { .. }
        ));

        // Case 3: Candidate PV on /dev/vda2 already belongs to another VG (vg_prod).
        let mut foreign_pv = converged_state(2);
        foreign_pv.pvs[0].vg_name = "vg_prod".to_string();
        foreign_pv.vgs[0].vg_name = "vg_prod".to_string();
        assert!(matches!(
            plan_storage(&generic_template(512, 256), &foreign_pv).unwrap_err(),
            StorageError::ForeignPv { .. }
        ));
    }

    #[test]
    fn refuses_implicit_overwrite_unverified_shrink_and_unowned_root_lv() {
        // Case 1: Existing partition with LUKS signature refuses pvcreate/format.
        let mut luks_state = fresh_esp_only_state(2);
        luks_state.disks[0].partitions.push(GptPartInfo {
            number: 2,
            path: "/dev/vda2".to_string(),
            name: "liferaft-lvm".to_string(),
            type_guid: GPT_LVM_TYPE_GUID_STR.to_string(),
            part_uuid: "33333333-3333-3333-3333-333333333333".to_string(),
            start_lba: 526336,
            end_lba: 4194270,
            start_byte: 526336 * 512,
            end_byte: 4194271 * 512 - 1,
            size_bytes: 1790 * MIB,
            is_esp: false,
            detected_fs: Some("crypto_LUKS".to_string()),
            fs_probe_status: FsProbeStatus::Probed,
        });
        assert!(matches!(
            plan_storage(&generic_template(512, 256), &luks_state).unwrap_err(),
            StorageError::ExistingDataOnPartition { .. }
        ));

        // Case 2: Existing LV with xfs signature refuses ext4 template (no silent reformat).
        let mut mismatch_lv = converged_state(2);
        mismatch_lv.lvs[0].detected_fs = Some("xfs".to_string());
        assert!(matches!(
            plan_storage(&generic_template(512, 256), &mismatch_lv).unwrap_err(),
            StorageError::ExistingDataOnLv { .. }
        ));

        // Case 3: Inactive LV refusing shrink without verified probed ext4 signature.
        let mut inactive_shrink = converged_state(2);
        inactive_shrink.lvs[0].active = false;
        inactive_shrink.lvs[0].detected_fs = None;
        inactive_shrink.lvs[0].fs_probe_status = FsProbeStatus::LvInactive;
        assert!(matches!(
            plan_storage(&generic_template(384, 256), &inactive_shrink).unwrap_err(),
            StorageError::UnverifiedFsShrink { .. }
        ));

        // Case 4: osPositioning.rootLv targeting an unowned VG is rejected.
        let bad_root_tpl = StorageTemplate::parse_str(
            r#"
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: bad-root-lv
spec:
  disk:
    byPath: /dev/vda
  esp:
    preserve: true
    minSizeMiB: 256
  lvm:
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: 512MiB
        filesystem: ext4
  osPositioning:
    mode: kexec-lvm-root
    rootLv: vg_other/root
    markerFiles:
      /etc/marker: "ok"
"#,
        )
        .unwrap();
        assert!(matches!(
            plan_storage(&bad_root_tpl, &fresh_esp_only_state(2)).unwrap_err(),
            StorageError::UnownedRootLv(_)
        ));
    }

    #[test]
    fn plans_percent_vg_sizing_and_deterministic_plan_digest() {
        let tpl = StorageTemplate::parse_str(
            r#"
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: percent-vg-layout
spec:
  esp:
    preserve: true
  lvm:
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: 40%VG
        filesystem: ext4
        label: ROOT
      - name: data
        size: 100%FREE
        filesystem: xfs
        label: DATA
"#,
        )
        .unwrap();
        let state = fresh_esp_only_state(4);
        let plan_a = plan_storage(&tpl, &state).expect("percent VG plan should succeed");
        let plan_b = plan_storage(&tpl, &state).expect("repeat plan should succeed");
        assert_eq!(plan_a.plan_digest, plan_b.plan_digest);
        assert_eq!(plan_a.plan_digest.len(), 64);

        let create_root = plan_a
            .actions
            .iter()
            .find_map(|a| match a {
                StorageAction::CreateLv {
                    lv_name, size_mib, ..
                } if lv_name == "root" => *size_mib,
                _ => None,
            })
            .expect("should plan CreateLv for root");
        // 4 GiB disk minus 256 MiB ESP ≈ 3800+ MiB PV; 40% should be ~1500 MiB (>1200 MiB)
        assert!(
            create_root > 1200 && create_root < 1800,
            "got {create_root}"
        );
    }

    #[test]
    fn storage_policy_blocks_protected_disk_and_enforces_resize_policy_and_error_codes() {
        // Explicit protected_disks policy refuses targeting that disk
        let tpl = generic_template(512, 512);
        let state = fresh_esp_only_state(2);
        let policy = StoragePolicy {
            protected_disks: ["/dev/vda".to_string()].into_iter().collect(),
            ..StoragePolicy::default()
        };
        let err = plan_storage_with_policy(&tpl, &state, &policy).unwrap_err();
        assert_eq!(err.error_code(), "policy_violation");

        // ResizePolicy::GrowOnly refuses shrinking an existing ext4 LV
        let mut grow_only_tpl = generic_template(256, 512);
        grow_only_tpl.spec.lvm.as_mut().unwrap().logical_volumes[0].resize_policy =
            ResizePolicy::GrowOnly;
        let cur = converged_state(2);
        let err = plan_storage(&grow_only_tpl, &cur).unwrap_err();
        assert!(matches!(err, StorageError::ShrinkNotPermitted { .. }));
        assert_eq!(err.error_code(), "policy_violation");

        // ResizePolicy::Fixed refuses growing an existing LV
        let mut fixed_tpl = generic_template(768, 512);
        fixed_tpl.spec.lvm.as_mut().unwrap().logical_volumes[0].resize_policy = ResizePolicy::Fixed;
        let err = plan_storage(&fixed_tpl, &cur).unwrap_err();
        assert!(matches!(err, StorageError::ResizeForbidden { .. }));
        assert_eq!(err.error_code(), "policy_violation");

        // Error code mapping covers policy_violation vs planner_error variants
        assert_eq!(
            StorageError::ProtectedVg("vg_other".into()).error_code(),
            "policy_violation"
        );
        assert_eq!(
            StorageError::ProtectedPartition("EFI".into()).error_code(),
            "policy_violation"
        );
        assert_eq!(
            StorageError::IncompleteProbe("pvs failed".into()).error_code(),
            "planner_error"
        );
        assert_eq!(
            StorageError::NoMatchingDisk("none".into()).error_code(),
            "planner_error"
        );
        assert_eq!(
            StorageError::InsufficientSpace("/dev/vda".into(), "full".into()).error_code(),
            "planner_error"
        );
    }
}
