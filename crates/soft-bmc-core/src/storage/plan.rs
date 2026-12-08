use crate::storage::inspect::{
    partition_dev_path, DiskInfo, EspAttestation, FsProbeStatus, StorageState,
};
use crate::storage::schema::{
    FsType, OsPositioningMode, PvSize, ResizePolicy, SizeSpec, StorageTemplate,
};
use crate::storage::{GPT_LVM_TYPE_GUID_STR, MIB};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;

/// LVM extent alignment tolerance (4 MiB).
const ALIGN_TOLERANCE_BYTES: u64 = 4 * MIB;
/// Minimum unallocated tail space before emitting an ExpandGptPartition + ResizePv pair.
const EXPAND_THRESHOLD_BYTES: u64 = 16 * MIB;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum StorageError {
    #[error("no disk matched selector ({0})")]
    NoMatchingDisk(String),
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
        files: BTreeMap<String, String>,
    },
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
    pub actions: Vec<StorageAction>,
}

/// Pure reconciliation planner: computes deterministic storage actions from a
/// declarative `StorageTemplate` and a live `StorageState` snapshot.
pub fn plan_storage(
    template: &StorageTemplate,
    state: &StorageState,
) -> Result<StoragePlan, StorageError> {
    let disk = select_disk(template, state)?;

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

    let mut actions = Vec::new();
    let mut next_part_num = disk.partitions.iter().map(|p| p.number).max().unwrap_or(1) + 1;
    let mut allocated_bytes: u64 =
        disk.partitions.iter().map(|p| p.size_bytes).sum::<u64>() + 2 * MIB; // GPT header/alignment overhead

    // 1) Reconcile explicit fixed GPT partitions (e.g., Talos META/STATE/EPHEMERAL)
    for spec_part in &template.spec.gpt_partitions {
        if let Some(existing) = disk
            .partitions
            .iter()
            .find(|p| p.number != 1 && p.name == spec_part.name)
        {
            if spec_part.filesystem != FsType::Raw
                && existing.detected_fs.as_deref() != Some(spec_part.filesystem.as_str())
            {
                actions.push(StorageAction::FormatFs {
                    device: existing.path.clone(),
                    filesystem: spec_part.filesystem,
                    label: spec_part
                        .label
                        .clone()
                        .or_else(|| Some(spec_part.name.clone())),
                });
            }
        } else {
            let needed = spec_part.size_mib * MIB;
            if allocated_bytes + needed > disk.size_bytes {
                return Err(StorageError::InsufficientSpace(
                    disk.path.clone(),
                    format!("not enough space for GPT partition '{}'", spec_part.name),
                ));
            }
            let part_num = next_part_num;
            next_part_num += 1;
            let part_path = partition_dev_path(&disk.name, part_num);
            allocated_bytes += needed;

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
    }

    // 2) Reconcile LVM PV / VG / LVs
    if let Some(lvm) = &template.spec.lvm {
        let existing_pv_part = disk.partitions.iter().find(|p| {
            p.number != 1
                && (p.name == lvm.pv_partition_name
                    || p.type_guid.eq_ignore_ascii_case(GPT_LVM_TYPE_GUID_STR)
                    || p.detected_fs.as_deref() == Some("lvm2_pv"))
        });

        let (pv_dev, estimated_vg_bytes) = if let Some(part) = existing_pv_part {
            let mut pv_bytes = part.size_bytes;

            // Check if disk was expanded past the last partition and pvSize == Remaining.
            let is_last_part = disk
                .partitions
                .iter()
                .all(|other| other.end_lba <= part.end_lba);
            let part_end_bytes = (part.end_lba + 1).saturating_mul(disk.sector_size);
            let tail_free_bytes = disk.size_bytes.saturating_sub(part_end_bytes);

            if is_last_part
                && lvm.pv_size == PvSize::Remaining
                && tail_free_bytes >= EXPAND_THRESHOLD_BYTES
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

            (part.path.clone(), vg_bytes)
        } else {
            let part_num = next_part_num;
            let part_path = partition_dev_path(&disk.name, part_num);
            let (size_mib_opt, pv_bytes) = match lvm.pv_size {
                PvSize::Remaining => {
                    let rem = disk.size_bytes.saturating_sub(allocated_bytes);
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
                    if allocated_bytes + needed > disk.size_bytes {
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
                pv_device: part_path.clone(),
            });

            (part_path, pv_bytes.saturating_sub(8 * MIB))
        };

        let _ = pv_dev;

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
            let lv_path = format!("/dev/{}/{}", lvm.volume_group, lv.name);
            let existing_lv = state
                .lvs
                .iter()
                .find(|e| e.vg_name == lvm.volume_group && e.lv_name == lv.name);

            match lv.size {
                SizeSpec::FixedMiB(target_mib) => {
                    let target_bytes = target_mib * MIB;
                    planned_fixed_bytes += target_bytes;

                    if let Some(cur) = existing_lv {
                        let mut lv_ops = Vec::new();
                        reconcile_existing_lv(
                            &lvm.volume_group,
                            &lv.name,
                            &lv_path,
                            cur.lv_size_bytes,
                            target_bytes,
                            cur.detected_fs.as_deref(),
                            cur.fs_probe_status,
                            lv.filesystem,
                            lv.label.clone(),
                            lv.resize_policy,
                            &mut lv_ops,
                        )?;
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
                            vg_name: lvm.volume_group.clone(),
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
                }
                SizeSpec::PercentVg(pct) => {
                    let target_mib =
                        ((estimated_vg_bytes as u128 * pct as u128 / 100) as u64 / MIB).max(4);
                    let target_bytes = target_mib * MIB;
                    planned_fixed_bytes += target_bytes;

                    if let Some(cur) = existing_lv {
                        let mut lv_ops = Vec::new();
                        reconcile_existing_lv(
                            &lvm.volume_group,
                            &lv.name,
                            &lv_path,
                            cur.lv_size_bytes,
                            target_bytes,
                            cur.detected_fs.as_deref(),
                            cur.fs_probe_status,
                            lv.filesystem,
                            lv.label.clone(),
                            lv.resize_policy,
                            &mut lv_ops,
                        )?;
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
                            vg_name: lvm.volume_group.clone(),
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
                }
                SizeSpec::PercentFree(pct) => {
                    if let Some(cur) = existing_lv {
                        let vg_free = state
                            .vgs
                            .iter()
                            .find(|v| v.vg_name == lvm.volume_group)
                            .map(|v| v.vg_free_bytes)
                            .unwrap_or(0);
                        let expanded = actions
                            .iter()
                            .any(|a| matches!(a, StorageAction::ResizePv { .. }))
                            || !lv_shrink_actions.is_empty();
                        if pct == 100
                            && (vg_free >= EXPAND_THRESHOLD_BYTES || expanded)
                            && lv.resize_policy != ResizePolicy::Fixed
                        {
                            lv_percent_free_actions.push(StorageAction::ExtendLv {
                                vg_name: lvm.volume_group.clone(),
                                lv_name: lv.name.clone(),
                                lv_path: lv_path.clone(),
                                target_mib: None,
                                fill_free: true,
                            });
                            if lv.filesystem != FsType::Raw {
                                lv_percent_free_actions.push(StorageAction::GrowFs {
                                    device: lv_path.clone(),
                                    filesystem: lv.filesystem,
                                });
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
                    } else {
                        if estimated_vg_bytes <= planned_fixed_bytes + 4 * MIB {
                            return Err(StorageError::InsufficientSpace(
                                lvm.volume_group.clone(),
                                format!("no free VG extents left for %FREE LV '{}'", lv.name),
                            ));
                        }
                        lv_percent_free_actions.push(StorageAction::CreateLv {
                            vg_name: lvm.volume_group.clone(),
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
                    }
                }
            }
        }

        actions.extend(lv_shrink_actions);
        actions.extend(lv_grow_or_create_actions);
        actions.extend(lv_percent_free_actions);
    }

    // 3) Optional OS positioning step (write rootfs marker/config files onto root LV)
    if let Some(os_pos) = &template.spec.os_positioning {
        if os_pos.mode == OsPositioningMode::KexecLvmRoot && !os_pos.marker_files.is_empty() {
            if let Some(root_lv) = &os_pos.root_lv {
                let lv_path = if root_lv.starts_with("/dev/") {
                    root_lv.clone()
                } else {
                    format!("/dev/{root_lv}")
                };
                actions.push(StorageAction::PositionOsFiles {
                    lv_path,
                    files: os_pos.marker_files.clone(),
                });
            }
        }
    }

    let expanded_part_nums: std::collections::BTreeSet<u32> = actions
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

    // Verify no planned action touches partition 1 or overlaps the ESP byte range.
    let esp_untouched = esp_before.is_attested()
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
        });

    Ok(StoragePlan {
        template_name: template.metadata.name.clone(),
        target_disk: disk.path.clone(),
        target_disk_name: disk.name.clone(),
        disk_guid: disk.disk_guid.clone(),
        sector_size: disk.sector_size,
        target_vg: template.spec.lvm.as_ref().map(|l| l.volume_group.clone()),
        esp_partition: esp.path.clone(),
        esp_before,
        esp_preserved: esp_untouched,
        untouched_partitions,
        already_converged: actions.is_empty(),
        actions,
    })
}

#[allow(clippy::too_many_arguments)]
fn reconcile_existing_lv(
    vg: &str,
    lv: &str,
    lv_path: &str,
    current_bytes: u64,
    target_bytes: u64,
    detected_fs: Option<&str>,
    fs_probe_status: FsProbeStatus,
    target_fs: FsType,
    label: Option<String>,
    policy: ResizePolicy,
    actions: &mut Vec<StorageAction>,
) -> Result<(), StorageError> {
    let current_mib = current_bytes / MIB;
    let target_mib = target_bytes / MIB;

    if target_bytes > current_bytes.saturating_add(ALIGN_TOLERANCE_BYTES) {
        if policy == ResizePolicy::Fixed {
            return Err(StorageError::ResizeForbidden {
                vg: vg.to_string(),
                lv: lv.to_string(),
                current_mib,
                target_mib,
            });
        }
        actions.push(StorageAction::ExtendLv {
            vg_name: vg.to_string(),
            lv_name: lv.to_string(),
            lv_path: lv_path.to_string(),
            target_mib: Some(target_mib),
            fill_free: false,
        });
        if target_fs != FsType::Raw {
            if detected_fs == Some(target_fs.as_str())
                || fs_probe_status == FsProbeStatus::LvInactive
            {
                actions.push(StorageAction::GrowFs {
                    device: lv_path.to_string(),
                    filesystem: target_fs,
                });
            } else if fs_probe_status == FsProbeStatus::ProbedEmpty && detected_fs.is_none() {
                actions.push(StorageAction::FormatFs {
                    device: lv_path.to_string(),
                    filesystem: target_fs,
                    label,
                });
            }
        }
    } else if target_bytes.saturating_add(ALIGN_TOLERANCE_BYTES) < current_bytes {
        if target_fs == FsType::Xfs || detected_fs == Some("xfs") {
            return Err(StorageError::XfsCannotShrink {
                vg: vg.to_string(),
                lv: lv.to_string(),
                current_mib,
                target_mib,
            });
        }
        if policy != ResizePolicy::GrowAndShrink {
            return Err(StorageError::ShrinkNotPermitted {
                vg: vg.to_string(),
                lv: lv.to_string(),
                current_mib,
                target_mib,
                policy,
            });
        }
        if target_fs == FsType::Ext4 && detected_fs == Some("ext4") {
            // Safety invariant: always shrink the filesystem BEFORE lvreduce!
            actions.push(StorageAction::ShrinkFs {
                device: lv_path.to_string(),
                filesystem: FsType::Ext4,
                target_mib,
            });
        }
        actions.push(StorageAction::ShrinkLv {
            vg_name: vg.to_string(),
            lv_name: lv.to_string(),
            lv_path: lv_path.to_string(),
            target_mib,
        });
    } else if target_fs != FsType::Raw
        && fs_probe_status == FsProbeStatus::ProbedEmpty
        && detected_fs.is_none()
    {
        actions.push(StorageAction::FormatFs {
            device: lv_path.to_string(),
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
apiVersion: soft-bmc.io/v1alpha1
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
    pvPartitionName: soft-bmc-lvm
    pvSize: remaining
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: {root_mib}MiB
        filesystem: ext4
        label: softbmc-root
        resizePolicy: grow-and-shrink
      - name: var
        size: {var_mib}MiB
        filesystem: xfs
        label: softbmc-var
        resizePolicy: grow-only
      - name: data
        size: 100%FREE
        filesystem: ext4
        label: softbmc-data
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
            name: "soft-bmc-lvm".to_string(),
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
            name: "soft-bmc-lvm".to_string(),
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
apiVersion: soft-bmc.io/v1alpha1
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
    pvPartitionName: soft-bmc-data-lvm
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
                (5, "soft-bmc-data-lvm".to_string()),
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
            name: "soft-bmc-lvm".to_string(),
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
}
