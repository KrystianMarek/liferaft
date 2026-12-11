use crate::storage::{GPT_LINUX_FS_TYPE_GUID_STR, MIB};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SchemaError {
    #[error("failed to parse storage template as JSON or YAML: {0}")]
    Parse(String),
    #[error("invalid storage template: {0}")]
    Validation(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StorageTemplate {
    pub api_version: String,
    pub kind: String,
    pub metadata: TemplateMeta,
    pub spec: StorageSpec,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TemplateMeta {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StorageSpec {
    #[serde(default)]
    pub disk: DiskSelector,
    #[serde(default)]
    pub esp: EspPolicy,
    #[serde(default)]
    pub protected_vgs: Vec<String>,
    #[serde(default)]
    pub protected_part_labels: Vec<String>,
    #[serde(default)]
    pub gpt_partitions: Vec<GptPartitionSpec>,
    #[serde(default)]
    pub lvm: Option<LvmSpec>,
    #[serde(default)]
    pub os_positioning: Option<OsPositioningSpec>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiskSelector {
    #[serde(default)]
    pub by_path: Option<String>,
    #[serde(default, rename = "minSizeMiB", alias = "minSizeMib")]
    pub min_size_mib: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EspPolicy {
    #[serde(default = "default_true")]
    pub preserve: bool,
    #[serde(
        default = "default_esp_min_mib",
        rename = "minSizeMiB",
        alias = "minSizeMib"
    )]
    pub min_size_mib: u64,
}

impl Default for EspPolicy {
    fn default() -> Self {
        Self {
            preserve: true,
            min_size_mib: default_esp_min_mib(),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_esp_min_mib() -> u64 {
    128
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GptPartitionSpec {
    pub name: String,
    #[serde(rename = "sizeMiB", alias = "sizeMib")]
    pub size_mib: u64,
    #[serde(default = "default_linux_fs_guid")]
    pub type_guid: String,
    #[serde(default)]
    pub filesystem: FsType,
    #[serde(default)]
    pub label: Option<String>,
}

fn default_linux_fs_guid() -> String {
    GPT_LINUX_FS_TYPE_GUID_STR.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LvmSpec {
    #[serde(default = "default_pv_part_name")]
    pub pv_partition_name: String,
    #[serde(default)]
    pub pv_size: PvSize,
    pub volume_group: String,
    #[serde(default)]
    pub logical_volumes: Vec<LvSpec>,
}

fn default_pv_part_name() -> String {
    "liferaft-lvm".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PvSize {
    #[default]
    Remaining,
    FixedMiB(u64),
}

impl Serialize for PvSize {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            PvSize::Remaining => serializer.serialize_str("remaining"),
            PvSize::FixedMiB(m) => serializer.serialize_str(&format!("{m}MiB")),
        }
    }
}

impl<'de> Deserialize<'de> for PvSize {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("remaining") || trimmed.eq_ignore_ascii_case("100%free") {
            return Ok(PvSize::Remaining);
        }
        parse_byte_size_mib(trimmed)
            .map(PvSize::FixedMiB)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LvSpec {
    pub name: String,
    pub size: SizeSpec,
    #[serde(default)]
    pub filesystem: FsType,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub resize_policy: ResizePolicy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SizeSpec {
    FixedMiB(u64),
    PercentVg(u8),
    PercentFree(u8),
}

impl Serialize for SizeSpec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            SizeSpec::FixedMiB(m) => serializer.serialize_str(&format!("{m}MiB")),
            SizeSpec::PercentVg(p) => serializer.serialize_str(&format!("{p}%VG")),
            SizeSpec::PercentFree(p) => serializer.serialize_str(&format!("{p}%FREE")),
        }
    }
}

impl<'de> Deserialize<'de> for SizeSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        parse_size_spec(&raw).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FsType {
    #[default]
    Raw,
    Ext4,
    Xfs,
}

impl FsType {
    pub fn as_str(&self) -> &'static str {
        match self {
            FsType::Raw => "raw",
            FsType::Ext4 => "ext4",
            FsType::Xfs => "xfs",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResizePolicy {
    #[default]
    GrowOnly,
    GrowAndShrink,
    Fixed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OsPositioningSpec {
    #[serde(default)]
    pub mode: OsPositioningMode,
    #[serde(default)]
    pub root_lv: Option<String>,
    #[serde(default)]
    pub marker_files: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OsPositioningMode {
    #[default]
    None,
    KexecLvmRoot,
    TalosHybrid,
}

impl StorageTemplate {
    /// Parse a storage template from either JSON or YAML and validate invariants.
    pub fn parse_str(raw: &str) -> Result<Self, SchemaError> {
        let trimmed = raw.trim();
        let tpl: StorageTemplate = if trimmed.starts_with('{') {
            serde_json::from_str(trimmed).map_err(|e| SchemaError::Parse(e.to_string()))?
        } else {
            serde_yaml_ng::from_str(trimmed).map_err(|e| SchemaError::Parse(e.to_string()))?
        };
        tpl.validate()?;
        Ok(tpl)
    }

    /// Enforce hard safety invariants before any planning or execution.
    pub fn validate(&self) -> Result<(), SchemaError> {
        if self.api_version != "liferaft.io/v1alpha1" {
            return Err(SchemaError::Validation(format!(
                "unsupported apiVersion '{}'; expected 'liferaft.io/v1alpha1'",
                self.api_version
            )));
        }
        if self.kind != "StorageTemplate" {
            return Err(SchemaError::Validation(format!(
                "unsupported kind '{}'; expected 'StorageTemplate'",
                self.kind
            )));
        }
        if !is_safe_name(&self.metadata.name) {
            return Err(SchemaError::Validation(format!(
                "invalid template name '{}'",
                self.metadata.name
            )));
        }
        if !self.spec.esp.preserve {
            return Err(SchemaError::Validation(
                "spec.esp.preserve must be true; liferaft refuses templates that wipe the UEFI ESP"
                    .to_string(),
            ));
        }

        for vg in &self.spec.protected_vgs {
            if !is_safe_name(vg) {
                return Err(SchemaError::Validation(format!(
                    "invalid protectedVgs entry '{vg}'"
                )));
            }
        }
        for label in &self.spec.protected_part_labels {
            if !is_safe_name(label) {
                return Err(SchemaError::Validation(format!(
                    "invalid protectedPartLabels entry '{label}'"
                )));
            }
        }

        let mut gpt_names = BTreeSet::new();
        for p in &self.spec.gpt_partitions {
            if !is_safe_name(&p.name) {
                return Err(SchemaError::Validation(format!(
                    "invalid GPT partition name '{}'",
                    p.name
                )));
            }
            if p.size_mib == 0 {
                return Err(SchemaError::Validation(format!(
                    "GPT partition '{}' sizeMiB must be > 0",
                    p.name
                )));
            }
            if !gpt_names.insert(p.name.clone()) {
                return Err(SchemaError::Validation(format!(
                    "duplicate GPT partition name '{}'",
                    p.name
                )));
            }
        }

        if let Some(lvm) = &self.spec.lvm {
            if !is_safe_name(&lvm.pv_partition_name) {
                return Err(SchemaError::Validation(format!(
                    "invalid pvPartitionName '{}'",
                    lvm.pv_partition_name
                )));
            }
            if !is_safe_name(&lvm.volume_group) {
                return Err(SchemaError::Validation(format!(
                    "invalid volumeGroup name '{}'",
                    lvm.volume_group
                )));
            }
            let mut lv_names = BTreeSet::new();
            let mut percent_free_count = 0usize;
            for lv in &lvm.logical_volumes {
                if !is_safe_name(&lv.name) {
                    return Err(SchemaError::Validation(format!(
                        "invalid logical volume name '{}'",
                        lv.name
                    )));
                }
                if !lv_names.insert(lv.name.clone()) {
                    return Err(SchemaError::Validation(format!(
                        "duplicate logical volume name '{}'",
                        lv.name
                    )));
                }
                match lv.size {
                    SizeSpec::FixedMiB(0) => {
                        return Err(SchemaError::Validation(format!(
                            "LV '{}' size must be > 0",
                            lv.name
                        )));
                    }
                    SizeSpec::PercentVg(p) if p == 0 || p > 100 => {
                        return Err(SchemaError::Validation(format!(
                            "LV '{}' %VG must be in 1..=100",
                            lv.name
                        )));
                    }
                    SizeSpec::PercentFree(p) => {
                        if p == 0 || p > 100 {
                            return Err(SchemaError::Validation(format!(
                                "LV '{}' %FREE must be in 1..=100",
                                lv.name
                            )));
                        }
                        percent_free_count += 1;
                    }
                    _ => {}
                }
            }
            if percent_free_count > 1 {
                return Err(SchemaError::Validation(
                    "at most one logical volume may use %FREE sizing per VG".to_string(),
                ));
            }
        }

        if let Some(os_pos) = &self.spec.os_positioning {
            if let Some(root_lv) = &os_pos.root_lv {
                if root_lv.is_empty()
                    || root_lv.contains("..")
                    || root_lv.contains('\0')
                    || root_lv.chars().any(|c| c.is_whitespace())
                {
                    return Err(SchemaError::Validation(format!(
                        "invalid osPositioning.rootLv '{root_lv}'"
                    )));
                }
            }
            for rel_path in os_pos.marker_files.keys() {
                validate_marker_rel_path(rel_path).map_err(SchemaError::Validation)?;
            }
        }

        Ok(())
    }
}

/// Validate a relative marker file path intended for confined writes inside an
/// owned root LV mountpoint.
pub fn validate_marker_rel_path(rel_path: &str) -> Result<Vec<&str>, String> {
    if rel_path.is_empty() || rel_path.contains('\0') {
        return Err(format!("invalid marker file path '{rel_path}'"));
    }
    let trimmed = rel_path.trim_start_matches('/');
    if trimmed.is_empty() {
        return Err(format!("marker file path '{rel_path}' must name a file"));
    }
    let mut segments = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\0') {
            return Err(format!(
                "marker file path '{rel_path}' contains forbidden segment '{seg}'"
            ));
        }
        segments.push(seg);
    }
    Ok(segments)
}

pub fn parse_size_spec(raw: &str) -> Result<SizeSpec, String> {
    let s = raw.trim();
    let upper = s.to_ascii_uppercase();
    if let Some(num) = upper.strip_suffix("%FREE") {
        let p = num
            .trim()
            .parse::<u8>()
            .map_err(|_| format!("invalid %FREE size: '{raw}'"))?;
        return Ok(SizeSpec::PercentFree(p));
    }
    if let Some(num) = upper.strip_suffix("%VG") {
        let p = num
            .trim()
            .parse::<u8>()
            .map_err(|_| format!("invalid %VG size: '{raw}'"))?;
        return Ok(SizeSpec::PercentVg(p));
    }
    parse_byte_size_mib(s).map(SizeSpec::FixedMiB)
}

pub fn parse_byte_size_mib(raw: &str) -> Result<u64, String> {
    let s = raw.trim();
    let upper = s.to_ascii_uppercase();
    if let Some(num) = upper
        .strip_suffix("GIB")
        .or_else(|| upper.strip_suffix('G'))
    {
        let v = num
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("invalid GiB size: '{raw}'"))?;
        return Ok(v.saturating_mul(1024));
    }
    if let Some(num) = upper
        .strip_suffix("MIB")
        .or_else(|| upper.strip_suffix('M'))
    {
        let v = num
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("invalid MiB size: '{raw}'"))?;
        return Ok(v);
    }
    if let Some(num) = upper
        .strip_suffix("TIB")
        .or_else(|| upper.strip_suffix('T'))
    {
        let v = num
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("invalid TiB size: '{raw}'"))?;
        return Ok(v.saturating_mul(1024 * 1024));
    }
    if let Some(num) = upper.strip_suffix('B') {
        let v = num
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("invalid byte size: '{raw}'"))?;
        return Ok(v / MIB);
    }
    s.parse::<u64>().map_err(|_| {
        format!("unsupported size expression: '{raw}' (use e.g. 512MiB, 10GiB, 100%FREE)")
    })
}

fn is_safe_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_generic_lvm_yaml_template() {
        let yaml = r#"
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: generic-lvm-default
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
        size: 512MiB
        filesystem: ext4
        label: liferaft-root
        resizePolicy: grow-and-shrink
      - name: var
        size: 256MiB
        filesystem: xfs
        resizePolicy: grow-only
      - name: data
        size: 100%FREE
        filesystem: ext4
"#;
        let tpl = StorageTemplate::parse_str(yaml).unwrap();
        assert_eq!(tpl.metadata.name, "generic-lvm-default");
        assert_eq!(tpl.spec.disk.min_size_mib, Some(1024));
        assert_eq!(tpl.spec.esp.min_size_mib, 256);
        let lvm = tpl.spec.lvm.unwrap();
        assert_eq!(lvm.volume_group, "vg_sys");
        assert_eq!(lvm.logical_volumes.len(), 3);
        assert_eq!(lvm.logical_volumes[0].size, SizeSpec::FixedMiB(512));
        assert_eq!(lvm.logical_volumes[2].size, SizeSpec::PercentFree(100));
    }

    #[test]
    fn rejects_template_disabling_esp_preservation() {
        let yaml = r#"
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: bad-wipe-esp
spec:
  esp:
    preserve: false
"#;
        let err = StorageTemplate::parse_str(yaml).unwrap_err();
        assert!(err.to_string().contains("esp.preserve must be true"));
    }

    #[test]
    fn rejects_unknown_fields_and_traversal_marker_paths() {
        let unknown_yaml = r#"
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: bad-unknown
spec:
  esp:
    preserve: true
  unknownOption: true
"#;
        let err = StorageTemplate::parse_str(unknown_yaml).unwrap_err();
        assert!(matches!(err, SchemaError::Parse(_)));

        let traversal_yaml = r#"
apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: bad-traversal
spec:
  esp:
    preserve: true
  osPositioning:
    mode: kexec-lvm-root
    rootLv: vg_sys/root
    markerFiles:
      "/etc/../../escape": "bad"
"#;
        let err2 = StorageTemplate::parse_str(traversal_yaml).unwrap_err();
        assert!(matches!(err2, SchemaError::Validation(_)));
    }

    #[test]
    fn parses_json_size_specs_and_enforces_all_validation_invariants() {
        // JSON parsing path
        let json_tpl = r#"{
            "apiVersion": "liferaft.io/v1alpha1",
            "kind": "StorageTemplate",
            "metadata": { "name": "json-layout" },
            "spec": {
                "esp": { "preserve": true },
                "lvm": {
                    "volumeGroup": "vg_sys",
                    "logicalVolumes": [
                        { "name": "root", "size": "50%VG", "filesystem": "ext4" },
                        { "name": "data", "size": "100%FREE", "filesystem": "xfs" }
                    ]
                }
            }
        }"#;
        let parsed = StorageTemplate::parse_str(json_tpl).expect("valid JSON template");
        let lvm = parsed.spec.lvm.as_ref().unwrap();
        assert_eq!(lvm.logical_volumes[0].size, SizeSpec::PercentVg(50));
        assert_eq!(lvm.logical_volumes[1].size, SizeSpec::PercentFree(100));

        // Size expression parser variants & errors
        assert_eq!(parse_size_spec("2GiB").unwrap(), SizeSpec::FixedMiB(2048));
        assert_eq!(parse_size_spec("2G").unwrap(), SizeSpec::FixedMiB(2048));
        assert_eq!(parse_size_spec("256MiB").unwrap(), SizeSpec::FixedMiB(256));
        assert_eq!(parse_size_spec("256M").unwrap(), SizeSpec::FixedMiB(256));
        assert_eq!(
            parse_size_spec("1TiB").unwrap(),
            SizeSpec::FixedMiB(1024 * 1024)
        );
        assert_eq!(
            parse_size_spec("1T").unwrap(),
            SizeSpec::FixedMiB(1024 * 1024)
        );
        assert_eq!(
            parse_size_spec("10485760B").unwrap(),
            SizeSpec::FixedMiB(10)
        );
        assert_eq!(parse_size_spec("64").unwrap(), SizeSpec::FixedMiB(64));
        assert_eq!(parse_size_spec("25%VG").unwrap(), SizeSpec::PercentVg(25));
        assert_eq!(
            parse_size_spec("100%FREE").unwrap(),
            SizeSpec::PercentFree(100)
        );
        for bad in [
            "abc", "10XB", "abc%FREE", "xyz%VG", "badG", "badM", "badT", "badB",
        ] {
            assert!(parse_size_spec(bad).is_err(), "expected error for {bad}");
        }

        // Marker relative path edge cases
        assert_eq!(
            validate_marker_rel_path("/etc/liferaft/marker.txt").unwrap(),
            vec!["etc", "liferaft", "marker.txt"]
        );
        for bad_path in ["", "/", "/etc/./x", "/etc/../x", "etc//x", "etc/bad\0name"] {
            assert!(
                validate_marker_rel_path(bad_path).is_err(),
                "expected error for {bad_path:?}"
            );
        }

        // Validation invariants
        let bad_cases = [
            // bad apiVersion
            "apiVersion: v1
kind: StorageTemplate
metadata:
  name: a
spec:
  esp:
    preserve: true
",
            // bad kind
            "apiVersion: liferaft.io/v1alpha1
kind: Other
metadata:
  name: a
spec:
  esp:
    preserve: true
",
            // bad template name
            "apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: 'bad name!'
spec:
  esp:
    preserve: true
",
            // bad protectedVgs entry
            "apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: a
spec:
  esp:
    preserve: true
  protectedVgs: ['bad/vg']
",
            // bad protectedPartLabels entry
            "apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: a
spec:
  esp:
    preserve: true
  protectedPartLabels: ['bad label']
",
            // zero-size GPT partition
            "apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: a
spec:
  esp:
    preserve: true
  gptPartitions:
    - name: p1
      sizeMiB: 0
",
            // duplicate GPT partition
            "apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: a
spec:
  esp:
    preserve: true
  gptPartitions:
    - name: p1
      sizeMiB: 64
    - name: p1
      sizeMiB: 128
",
            // duplicate LV name
            "apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: a
spec:
  esp:
    preserve: true
  lvm:
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: 128MiB
      - name: root
        size: 256MiB
",
            // FixedMiB(0)
            "apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: a
spec:
  esp:
    preserve: true
  lvm:
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: 0MiB
",
            // PercentVg(0)
            "apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: a
spec:
  esp:
    preserve: true
  lvm:
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: 0%VG
",
            // PercentVg(101)
            "apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: a
spec:
  esp:
    preserve: true
  lvm:
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: 101%VG
",
            // PercentFree(0)
            "apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: a
spec:
  esp:
    preserve: true
  lvm:
    volumeGroup: vg_sys
    logicalVolumes:
      - name: root
        size: 0%FREE
",
            // Two %FREE LVs in same VG
            "apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: a
spec:
  esp:
    preserve: true
  lvm:
    volumeGroup: vg_sys
    logicalVolumes:
      - name: a
        size: 50%FREE
      - name: b
        size: 50%FREE
",
            // Unsafe osPositioning.rootLv
            "apiVersion: liferaft.io/v1alpha1
kind: StorageTemplate
metadata:
  name: a
spec:
  esp:
    preserve: true
  osPositioning:
    mode: kexec-lvm-root
    rootLv: ../escape
",
        ];
        for (idx, yaml) in bad_cases.iter().enumerate() {
            let err = StorageTemplate::parse_str(yaml).unwrap_err();
            assert!(
                matches!(err, SchemaError::Validation(_)),
                "case {idx} expected Validation error, got {err:?}"
            );
        }
    }
}
