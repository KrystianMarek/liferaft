pub mod apply;
pub mod inspect;
pub mod plan;
pub mod schema;

pub use apply::{
    activate_scoped_vg, apply_plan, apply_plan_detailed, deactivate_scoped_vg, ApplyOutcome,
    ApplyReport,
};
pub use inspect::{
    attest_disk_esp, inspect_storage, DiskInfo, EspAttestation, EspObservationStatus,
    FsProbeStatus, GptPartInfo, LvInfo, ProbeStatus, PvInfo, StorageProbes, StorageState, VgInfo,
};
pub use plan::{
    compute_plan_digest, plan_storage, plan_storage_with_policy, PartitionIdentitySnapshot,
    StorageAction, StorageError, StoragePlan, StoragePolicy,
};
pub use schema::{
    DiskSelector, EspPolicy, FsType, GptPartitionSpec, LvSpec, LvmSpec, OsPositioningMode,
    OsPositioningSpec, PvSize, ResizePolicy, SizeSpec, StorageSpec, StorageTemplate, TemplateMeta,
};

/// GPT Type GUID for UEFI EFI System Partition (`C12A7328-F81F-11D2-BA4B-00A0C93EC93B`).
pub const GPT_ESP_TYPE_GUID_STR: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";

/// GPT Type GUID for Linux LVM (`E6D6D379-F507-44C2-A23C-238F2A3DF928`).
pub const GPT_LVM_TYPE_GUID_STR: &str = "E6D6D379-F507-44C2-A23C-238F2A3DF928";

/// GPT Type GUID for Linux filesystem data (`0FC63DAF-8483-4772-8E79-3D69D8477DE4`).
pub const GPT_LINUX_FS_TYPE_GUID_STR: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";

pub const MIB: u64 = 1024 * 1024;

/// Resolve a system storage tool across standard sbin/bin directories even when
/// running as Linux PID 1 without a populated PATH environment variable.
pub fn resolve_bin(name: &str) -> String {
    for dir in ["/sbin", "/usr/sbin", "/bin", "/usr/bin"] {
        let candidate = format!("{dir}/{name}");
        if std::path::Path::new(&candidate).exists() {
            return candidate;
        }
    }
    name.to_string()
}
