use std::collections::HashMap;
use thiserror::Error;

const FDT_MAGIC: u32 = 0xd00d_feed;
const FDT_VERSION: u32 = 17;
const FDT_LAST_COMP_VERSION: u32 = 16;
const FDT_HEADER_SIZE: usize = 40;

const FDT_BEGIN_NODE: u32 = 0x0000_0001;
const FDT_END_NODE: u32 = 0x0000_0002;
const FDT_PROP: u32 = 0x0000_0003;
const FDT_NOP: u32 = 0x0000_0004;
const FDT_END: u32 = 0x0000_0009;

#[derive(Debug, Error)]
pub enum FdtError {
    #[error("invalid FDT header: {0}")]
    InvalidHeader(String),
    #[error("malformed FDT structure block: {0}")]
    InvalidStructure(String),
    #[error("invalid FDT string offset: {0}")]
    InvalidStringOffset(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FdtProperty {
    pub name: String,
    pub value: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FdtNode {
    pub name: String,
    pub props: Vec<FdtProperty>,
    pub children: Vec<FdtNode>,
}

impl FdtNode {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            props: Vec::new(),
            children: Vec::new(),
        }
    }

    pub fn prop(&self, name: &str) -> Option<&[u8]> {
        self.props
            .iter()
            .find(|p| p.name == name)
            .map(|p| p.value.as_slice())
    }

    pub fn set_prop(&mut self, name: impl Into<String>, value: Vec<u8>) {
        let name = name.into();
        if let Some(existing) = self.props.iter_mut().find(|p| p.name == name) {
            existing.value = value;
        } else {
            self.props.push(FdtProperty { name, value });
        }
    }

    pub fn remove_prop(&mut self, name: &str) {
        self.props.retain(|p| p.name != name);
    }

    pub fn child(&self, name: &str) -> Option<&FdtNode> {
        self.children.iter().find(|c| c.name == name)
    }

    pub fn child_mut(&mut self, name: &str) -> Option<&mut FdtNode> {
        self.children.iter_mut().find(|c| c.name == name)
    }

    pub fn ensure_child_mut(&mut self, name: &str) -> &mut FdtNode {
        if let Some(idx) = self.children.iter().position(|c| c.name == name) {
            return &mut self.children[idx];
        }
        self.children.push(FdtNode::new(name));
        self.children.last_mut().expect("just pushed")
    }

    fn strip_phandles_recursive(&mut self) {
        self.remove_prop("phandle");
        self.remove_prop("linux,phandle");
        for child in &mut self.children {
            child.strip_phandles_recursive();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FdtBlob {
    pub boot_cpuid_phys: u32,
    pub mem_rsvmap: Vec<(u64, u64)>,
    pub root: FdtNode,
}

fn read_be_u32(bytes: &[u8], off: usize) -> Result<u32, FdtError> {
    let slice = bytes
        .get(off..off + 4)
        .ok_or_else(|| FdtError::InvalidStructure(format!("truncated u32 at offset {off}")))?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_be_u64(bytes: &[u8], off: usize) -> Result<u64, FdtError> {
    let slice = bytes
        .get(off..off + 8)
        .ok_or_else(|| FdtError::InvalidStructure(format!("truncated u64 at offset {off}")))?;
    Ok(u64::from_be_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

fn read_cstr(buf: &[u8], start: usize) -> Result<(String, usize), FdtError> {
    if start >= buf.len() {
        return Err(FdtError::InvalidStringOffset(start));
    }
    let rel_nul = buf[start..]
        .iter()
        .position(|&b| b == 0)
        .ok_or(FdtError::InvalidStringOffset(start))?;
    let s = String::from_utf8_lossy(&buf[start..start + rel_nul]).into_owned();
    Ok((s, start + rel_nul + 1))
}

impl FdtBlob {
    pub fn parse(bytes: &[u8]) -> Result<Self, FdtError> {
        if bytes.len() < FDT_HEADER_SIZE {
            return Err(FdtError::InvalidHeader(format!(
                "blob too small ({} bytes < {FDT_HEADER_SIZE})",
                bytes.len()
            )));
        }
        let magic = read_be_u32(bytes, 0)?;
        if magic != FDT_MAGIC {
            return Err(FdtError::InvalidHeader(format!(
                "bad magic 0x{magic:08x} (expected 0x{FDT_MAGIC:08x})"
            )));
        }
        let totalsize = read_be_u32(bytes, 4)? as usize;
        let off_dt_struct = read_be_u32(bytes, 8)? as usize;
        let off_dt_strings = read_be_u32(bytes, 12)? as usize;
        let off_mem_rsvmap = read_be_u32(bytes, 16)? as usize;
        let version = read_be_u32(bytes, 20)?;
        let last_comp_version = read_be_u32(bytes, 24)?;
        let boot_cpuid_phys = read_be_u32(bytes, 28)?;
        let size_dt_strings = read_be_u32(bytes, 32)? as usize;
        let size_dt_struct = read_be_u32(bytes, 36)? as usize;

        if totalsize > bytes.len() || totalsize < FDT_HEADER_SIZE {
            return Err(FdtError::InvalidHeader(format!(
                "invalid totalsize {totalsize} (buffer len {})",
                bytes.len()
            )));
        }
        if version < FDT_LAST_COMP_VERSION || last_comp_version > FDT_VERSION {
            return Err(FdtError::InvalidHeader(format!(
                "unsupported FDT version {version} (last_comp={last_comp_version})"
            )));
        }
        if off_dt_struct
            .checked_add(size_dt_struct)
            .is_none_or(|end| end > totalsize)
        {
            return Err(FdtError::InvalidHeader(
                "structure block exceeds totalsize".to_string(),
            ));
        }
        if off_dt_strings
            .checked_add(size_dt_strings)
            .is_none_or(|end| end > totalsize)
        {
            return Err(FdtError::InvalidHeader(
                "strings block exceeds totalsize".to_string(),
            ));
        }
        if off_mem_rsvmap >= totalsize {
            return Err(FdtError::InvalidHeader(
                "mem_rsvmap offset exceeds totalsize".to_string(),
            ));
        }

        // Parse memory reservation entries until (0, 0) terminator.
        let mut mem_rsvmap = Vec::new();
        let mut rsv_off = off_mem_rsvmap;
        loop {
            if rsv_off + 16 > totalsize {
                return Err(FdtError::InvalidHeader(
                    "unterminated mem_rsvmap block".to_string(),
                ));
            }
            let addr = read_be_u64(bytes, rsv_off)?;
            let size = read_be_u64(bytes, rsv_off + 8)?;
            rsv_off += 16;
            if addr == 0 && size == 0 {
                break;
            }
            mem_rsvmap.push((addr, size));
        }

        let struct_block = &bytes[off_dt_struct..off_dt_struct + size_dt_struct];
        let strings_block = &bytes[off_dt_strings..off_dt_strings + size_dt_strings];

        let mut pos = 0usize;
        let mut stack: Vec<FdtNode> = Vec::new();
        let mut root: Option<FdtNode> = None;

        while pos < struct_block.len() {
            let token = read_be_u32(struct_block, pos)?;
            pos += 4;
            match token {
                FDT_NOP => {}
                FDT_BEGIN_NODE => {
                    let (name, end_nul) = read_cstr(struct_block, pos)?;
                    pos = align4(end_nul);
                    stack.push(FdtNode::new(name));
                }
                FDT_END_NODE => {
                    let finished = stack.pop().ok_or_else(|| {
                        FdtError::InvalidStructure("unexpected FDT_END_NODE".to_string())
                    })?;
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(finished);
                    } else if root.is_none() {
                        root = Some(finished);
                    } else {
                        return Err(FdtError::InvalidStructure(
                            "multiple root nodes in FDT".to_string(),
                        ));
                    }
                }
                FDT_PROP => {
                    let len = read_be_u32(struct_block, pos)? as usize;
                    let nameoff = read_be_u32(struct_block, pos + 4)? as usize;
                    pos += 8;
                    let val_end = pos.checked_add(len).ok_or_else(|| {
                        FdtError::InvalidStructure("property length overflow".to_string())
                    })?;
                    if val_end > struct_block.len() {
                        return Err(FdtError::InvalidStructure(format!(
                            "property value truncated at offset {pos}"
                        )));
                    }
                    let (name, _) = read_cstr(strings_block, nameoff)?;
                    let value = struct_block[pos..val_end].to_vec();
                    pos = align4(val_end);
                    let cur = stack.last_mut().ok_or_else(|| {
                        FdtError::InvalidStructure("FDT_PROP outside node".to_string())
                    })?;
                    cur.props.push(FdtProperty { name, value });
                }
                FDT_END => break,
                other => {
                    return Err(FdtError::InvalidStructure(format!(
                        "unknown FDT token 0x{other:08x} at offset {}",
                        pos - 4
                    )));
                }
            }
        }

        if !stack.is_empty() {
            return Err(FdtError::InvalidStructure(
                "unclosed FDT node before FDT_END".to_string(),
            ));
        }
        let root = root
            .ok_or_else(|| FdtError::InvalidStructure("FDT contains no root node".to_string()))?;

        Ok(Self {
            boot_cpuid_phys,
            mem_rsvmap,
            root,
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut struct_buf = Vec::new();
        let mut strings_buf = Vec::new();
        let mut string_offsets: HashMap<String, u32> = HashMap::new();

        encode_node(
            &self.root,
            &mut struct_buf,
            &mut strings_buf,
            &mut string_offsets,
        );
        struct_buf.extend_from_slice(&FDT_END.to_be_bytes());

        // Header is 40 bytes (already 8-byte aligned), followed by mem_rsvmap,
        // struct block, and strings block.
        let off_mem_rsvmap = FDT_HEADER_SIZE;
        let rsv_size = (self.mem_rsvmap.len() + 1) * 16;
        let off_dt_struct = off_mem_rsvmap + rsv_size;
        let size_dt_struct = struct_buf.len();
        let off_dt_strings = off_dt_struct + size_dt_struct;
        let size_dt_strings = strings_buf.len();
        let totalsize = off_dt_strings + size_dt_strings;

        let mut out = Vec::with_capacity(totalsize);
        out.extend_from_slice(&FDT_MAGIC.to_be_bytes());
        out.extend_from_slice(&(totalsize as u32).to_be_bytes());
        out.extend_from_slice(&(off_dt_struct as u32).to_be_bytes());
        out.extend_from_slice(&(off_dt_strings as u32).to_be_bytes());
        out.extend_from_slice(&(off_mem_rsvmap as u32).to_be_bytes());
        out.extend_from_slice(&FDT_VERSION.to_be_bytes());
        out.extend_from_slice(&FDT_LAST_COMP_VERSION.to_be_bytes());
        out.extend_from_slice(&self.boot_cpuid_phys.to_be_bytes());
        out.extend_from_slice(&(size_dt_strings as u32).to_be_bytes());
        out.extend_from_slice(&(size_dt_struct as u32).to_be_bytes());

        for &(addr, size) in &self.mem_rsvmap {
            out.extend_from_slice(&addr.to_be_bytes());
            out.extend_from_slice(&size.to_be_bytes());
        }
        out.extend_from_slice(&0u64.to_be_bytes());
        out.extend_from_slice(&0u64.to_be_bytes());

        out.extend_from_slice(&struct_buf);
        out.extend_from_slice(&strings_buf);
        out
    }
}

fn intern_string(
    name: &str,
    strings_buf: &mut Vec<u8>,
    string_offsets: &mut HashMap<String, u32>,
) -> u32 {
    if let Some(&off) = string_offsets.get(name) {
        return off;
    }
    let off = strings_buf.len() as u32;
    strings_buf.extend_from_slice(name.as_bytes());
    strings_buf.push(0);
    string_offsets.insert(name.to_string(), off);
    off
}

fn pad4(buf: &mut Vec<u8>) {
    let rem = buf.len() & 3;
    if rem != 0 {
        buf.resize(buf.len() + (4 - rem), 0);
    }
}

fn encode_node(
    node: &FdtNode,
    struct_buf: &mut Vec<u8>,
    strings_buf: &mut Vec<u8>,
    string_offsets: &mut HashMap<String, u32>,
) {
    struct_buf.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
    struct_buf.extend_from_slice(node.name.as_bytes());
    struct_buf.push(0);
    pad4(struct_buf);

    for prop in &node.props {
        let nameoff = intern_string(&prop.name, strings_buf, string_offsets);
        struct_buf.extend_from_slice(&FDT_PROP.to_be_bytes());
        struct_buf.extend_from_slice(&(prop.value.len() as u32).to_be_bytes());
        struct_buf.extend_from_slice(&nameoff.to_be_bytes());
        struct_buf.extend_from_slice(&prop.value);
        pad4(struct_buf);
    }

    for child in &node.children {
        encode_node(child, struct_buf, strings_buf, string_offsets);
    }

    struct_buf.extend_from_slice(&FDT_END_NODE.to_be_bytes());
}

fn is_status_okay(node: &FdtNode) -> bool {
    matches!(node.prop("status"), Some(b"okay\0") | Some(b"ok\0"))
}

fn is_memory_node_name(name: &str) -> bool {
    name == "memory" || name.starts_with("memory@")
}

fn collect_okay_nodes_by_prefix(node: &FdtNode, prefix: &str, out: &mut Vec<String>) {
    if node.name.starts_with(prefix) && is_status_okay(node) && !out.contains(&node.name) {
        out.push(node.name.clone());
    }
    for child in &node.children {
        collect_okay_nodes_by_prefix(child, prefix, out);
    }
}

fn set_status_okay_by_name(node: &mut FdtNode, target_name: &str) -> usize {
    let mut updated = 0;
    if node.name == target_name {
        node.set_prop("status", b"okay\0".to_vec());
        updated += 1;
    }
    for child in &mut node.children {
        updated += set_status_okay_by_name(child, target_name);
    }
    updated
}

fn is_macb_compatible(node: &FdtNode) -> bool {
    node.prop("compatible")
        .is_some_and(|c| c.windows(9).any(|w| w == b"cdns,macb"))
}

struct EthernetMac {
    src_name: String,
    local_mac: Vec<u8>,
    mac: Option<Vec<u8>>,
}

fn collect_ethernet_macs(node: &FdtNode, out: &mut Vec<EthernetMac>) {
    if node.name.starts_with("ethernet@") || is_macb_compatible(node) {
        let local_mac = node.prop("local-mac-address").map(ToOwned::to_owned);
        let mac = node.prop("mac-address").map(ToOwned::to_owned);
        if let Some(lm) = local_mac {
            out.push(EthernetMac {
                src_name: node.name.clone(),
                local_mac: lm,
                mac,
            });
        } else if let Some(m) = mac {
            out.push(EthernetMac {
                src_name: node.name.clone(),
                local_mac: m.clone(),
                mac: Some(m),
            });
        }
    }
    for child in &node.children {
        collect_ethernet_macs(child, out);
    }
}

fn apply_ethernet_mac(
    node: &mut FdtNode,
    src_name: &str,
    local_mac: &[u8],
    mac: Option<&[u8]>,
) -> usize {
    let mut updated = 0;
    if node.name == src_name || (src_name.starts_with("ethernet@") && is_macb_compatible(node)) {
        node.set_prop("local-mac-address", local_mac.to_vec());
        if let Some(m) = mac {
            node.set_prop("mac-address", m.to_vec());
        }
        updated += 1;
    }
    for child in &mut node.children {
        updated += apply_ethernet_mac(child, src_name, local_mac, mac);
    }
    updated
}

/// Merge runtime board properties from the currently booted live FDT
/// (`/sys/firmware/fdt`) into a target OS's hardware DTB so the target kernel
/// inherits accurate RAM layout, reserved memory (TF-A/BL31), UEFI handoff
/// tables, factory Ethernet MAC address, and firmware-enabled PCIe/UART ports.
pub fn merge_live_board_fdt(target_dtb: &[u8], live_fdt: &[u8]) -> Result<Vec<u8>, FdtError> {
    let mut target = FdtBlob::parse(target_dtb)?;
    let live = FdtBlob::parse(live_fdt)?;

    target.boot_cpuid_phys = live.boot_cpuid_phys;

    // 1. Preserve memory reservation entries from live FDT first, deduplicated.
    let mut merged_rsv = live.mem_rsvmap.clone();
    for entry in target.mem_rsvmap {
        if !merged_rsv.contains(&entry) {
            merged_rsv.push(entry);
        }
    }
    target.mem_rsvmap = merged_rsv;

    // 2. Copy root board identity properties (serial-number, model).
    for prop_name in ["serial-number", "model"] {
        if let Some(val) = live.root.prop(prop_name) {
            target.root.set_prop(prop_name, val.to_vec());
        }
    }

    // 3. Replace /memory* nodes with live FDT memory nodes.
    let live_mem_nodes: Vec<FdtNode> = live
        .root
        .children
        .iter()
        .filter(|c| is_memory_node_name(&c.name))
        .cloned()
        .collect();
    if !live_mem_nodes.is_empty() {
        target
            .root
            .children
            .retain(|c| !is_memory_node_name(&c.name));
        for mut mem in live_mem_nodes {
            mem.strip_phandles_recursive();
            target.root.children.push(mem);
        }
    }

    // 4. Merge /reserved-memory children from live FDT (e.g. atf@0, nvram@*, linux,cma).
    if let Some(live_rsv) = live.root.child("reserved-memory") {
        let target_rsv = target.root.ensure_child_mut("reserved-memory");
        for meta_prop in ["#address-cells", "#size-cells", "ranges"] {
            if target_rsv.prop(meta_prop).is_none() {
                if let Some(val) = live_rsv.prop(meta_prop) {
                    target_rsv.set_prop(meta_prop, val.to_vec());
                }
            }
        }
        for live_child in &live_rsv.children {
            if let Some(existing) = target_rsv.child_mut(&live_child.name) {
                // Preserve target's phandle/linux,phandle so internal target references remain valid.
                let saved_phandle = existing.prop("phandle").map(ToOwned::to_owned);
                let saved_linux_phandle = existing.prop("linux,phandle").map(ToOwned::to_owned);
                let mut replacement = live_child.clone();
                replacement.strip_phandles_recursive();
                if let Some(ph) = saved_phandle {
                    replacement.set_prop("phandle", ph);
                }
                if let Some(lph) = saved_linux_phandle {
                    replacement.set_prop("linux,phandle", lph);
                }
                *existing = replacement;
            } else {
                let mut cloned = live_child.clone();
                cloned.strip_phandles_recursive();
                target_rsv.children.push(cloned);
            }
        }
    }

    // 5. Merge /chosen UEFI + board properties (never bootargs or initrd pointers).
    if let Some(live_chosen) = live.root.child("chosen") {
        let target_chosen = target.root.ensure_child_mut("chosen");
        for prop in &live_chosen.props {
            let keep = prop.name.starts_with("linux,uefi-")
                || matches!(
                    prop.name.as_str(),
                    "stdout-path"
                        | "kaslr-seed"
                        | "smbios3-entrypoint"
                        | "rpi-boardrev-ext"
                        | "rpi-duid"
                        | "rpi-serial64"
                        | "u-boot,version"
                );
            if keep {
                target_chosen.set_prop(prop.name.clone(), prop.value.clone());
            }
        }
    }

    // 6. Propagate enabled PCIe root ports (e.g. pcie@1000110000 for RPi 5 NVMe HAT)
    //    and enabled RP1 UART0 (serial@30000).
    let mut enabled_pcie = Vec::new();
    collect_okay_nodes_by_prefix(&live.root, "pcie@", &mut enabled_pcie);
    for pcie_name in enabled_pcie {
        set_status_okay_by_name(&mut target.root, &pcie_name);
    }
    let mut enabled_serial = Vec::new();
    collect_okay_nodes_by_prefix(&live.root, "serial@30000", &mut enabled_serial);
    for serial_name in enabled_serial {
        set_status_okay_by_name(&mut target.root, &serial_name);
    }

    // 7. Propagate factory Ethernet MAC addresses (works even when the target DTB
    //    nests ethernet@100000 under a different wrapper such as rp1_nexus).
    let mut live_macs = Vec::new();
    collect_ethernet_macs(&live.root, &mut live_macs);
    for entry in live_macs {
        apply_ethernet_mac(
            &mut target.root,
            &entry.src_name,
            &entry.local_mac,
            entry.mac.as_deref(),
        );
    }

    Ok(target.to_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_target_fdt() -> FdtBlob {
        let mut root = FdtNode::new("");
        root.set_prop(
            "compatible",
            b"raspberrypi,5-model-b\0brcm,bcm2712\0".to_vec(),
        );
        root.set_prop("model", b"Raspberry Pi 5 Model B\0".to_vec());

        let mut mem = FdtNode::new("memory@0");
        mem.set_prop("device_type", b"memory\0".to_vec());
        mem.set_prop(
            "reg",
            vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0, 0, 0],
        );
        root.children.push(mem);

        let mut rsv = FdtNode::new("reserved-memory");
        rsv.set_prop("#address-cells", 2u32.to_be_bytes().to_vec());
        rsv.set_prop("#size-cells", 2u32.to_be_bytes().to_vec());
        rsv.set_prop("ranges", Vec::new());
        let mut cma = FdtNode::new("linux,cma");
        cma.set_prop("phandle", 0x42u32.to_be_bytes().to_vec());
        cma.set_prop("size", 0x0400_0000u64.to_be_bytes().to_vec());
        rsv.children.push(cma);
        root.children.push(rsv);

        let mut axi = FdtNode::new("axi");
        let mut pcie1 = FdtNode::new("pcie@1000110000");
        pcie1.set_prop("status", b"disabled\0".to_vec());
        axi.children.push(pcie1);

        let mut pcie2 = FdtNode::new("pcie@1000120000");
        pcie2.set_prop("status", b"okay\0".to_vec());
        let mut nexus = FdtNode::new("rp1_nexus");
        let mut rp1 = FdtNode::new("rp1");
        let mut eth = FdtNode::new("ethernet@100000");
        eth.set_prop("compatible", b"raspberrypi,rp1-gem\0cdns,macb\0".to_vec());
        eth.set_prop("local-mac-address", vec![0, 0, 0, 0, 0, 0]);
        rp1.children.push(eth);
        let mut uart = FdtNode::new("serial@30000");
        uart.set_prop("status", b"disabled\0".to_vec());
        rp1.children.push(uart);
        nexus.children.push(rp1);
        pcie2.children.push(nexus);
        axi.children.push(pcie2);
        root.children.push(axi);

        FdtBlob {
            boot_cpuid_phys: 0,
            mem_rsvmap: vec![],
            root,
        }
    }

    fn sample_live_fdt() -> FdtBlob {
        let mut root = FdtNode::new("");
        root.set_prop("model", b"Raspberry Pi 5 Model B Rev 1.1\0".to_vec());
        root.set_prop("serial-number", b"deadbeef01234567\0".to_vec());

        let mut mem = FdtNode::new("memory@0");
        mem.set_prop("device_type", b"memory\0".to_vec());
        mem.set_prop(
            "reg",
            vec![
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x3f, 0xc0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0,
                0, 3, 0, 0, 0, 0,
            ],
        );
        root.children.push(mem);

        let mut rsv = FdtNode::new("reserved-memory");
        rsv.set_prop("#address-cells", 2u32.to_be_bytes().to_vec());
        rsv.set_prop("#size-cells", 2u32.to_be_bytes().to_vec());
        rsv.set_prop("ranges", Vec::new());
        let mut atf = FdtNode::new("atf@0");
        atf.set_prop(
            "reg",
            vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x08, 0, 0],
        );
        atf.set_prop("no-map", Vec::new());
        atf.set_prop("phandle", 0x99u32.to_be_bytes().to_vec());
        rsv.children.push(atf);
        let mut cma = FdtNode::new("linux,cma");
        cma.set_prop("phandle", 0x88u32.to_be_bytes().to_vec());
        cma.set_prop("size", 0x1000_0000u64.to_be_bytes().to_vec());
        rsv.children.push(cma);
        root.children.push(rsv);

        let mut chosen = FdtNode::new("chosen");
        chosen.set_prop("bootargs", b"old-liferaft-cmdline\0".to_vec());
        chosen.set_prop("linux,initrd-start", 0x1234_0000u64.to_be_bytes().to_vec());
        chosen.set_prop(
            "linux,uefi-system-table",
            0x3f00_1000u64.to_be_bytes().to_vec(),
        );
        chosen.set_prop("stdout-path", b"serial10:115200n8\0".to_vec());
        root.children.push(chosen);

        let mut axi = FdtNode::new("axi");
        let mut pcie1 = FdtNode::new("pcie@1000110000");
        pcie1.set_prop("status", b"okay\0".to_vec());
        axi.children.push(pcie1);

        // Downstream rpi-6.12.y nests rp1 directly under pcie@1000120000 (no rp1_nexus).
        let mut pcie2 = FdtNode::new("pcie@1000120000");
        pcie2.set_prop("status", b"okay\0".to_vec());
        let mut rp1 = FdtNode::new("rp1");
        let mut eth = FdtNode::new("ethernet@100000");
        eth.set_prop("compatible", b"raspberrypi,rp1-gem\0cdns,macb\0".to_vec());
        eth.set_prop(
            "local-mac-address",
            vec![0x88, 0xa2, 0x9e, 0x87, 0x90, 0x35],
        );
        rp1.children.push(eth);
        let mut uart = FdtNode::new("serial@30000");
        uart.set_prop("status", b"okay\0".to_vec());
        rp1.children.push(uart);
        pcie2.children.push(rp1);
        axi.children.push(pcie2);
        root.children.push(axi);

        FdtBlob {
            boot_cpuid_phys: 0,
            mem_rsvmap: vec![(0x3f00_0000, 0x1000)],
            root,
        }
    }

    #[test]
    fn roundtrips_fdt_losslessly() {
        let orig = sample_target_fdt();
        let bytes = orig.to_bytes();
        let parsed = FdtBlob::parse(&bytes).unwrap();
        assert_eq!(parsed, orig);
    }

    #[test]
    fn merges_live_board_properties_into_target_dtb() {
        let target_bytes = sample_target_fdt().to_bytes();
        let live_bytes = sample_live_fdt().to_bytes();

        let merged_bytes = merge_live_board_fdt(&target_bytes, &live_bytes).unwrap();
        let merged = FdtBlob::parse(&merged_bytes).unwrap();

        // Memory reservation preserved
        assert_eq!(merged.mem_rsvmap, vec![(0x3f00_0000, 0x1000)]);

        // Root board identity copied
        assert_eq!(
            merged.root.prop("serial-number"),
            Some(b"deadbeef01234567\0".as_slice())
        );
        assert_eq!(
            merged.root.prop("model"),
            Some(b"Raspberry Pi 5 Model B Rev 1.1\0".as_slice())
        );

        // /memory@0 replaced with live RAM layout
        let mem = merged.root.child("memory@0").unwrap();
        assert_eq!(mem.prop("reg").unwrap().len(), 32);

        // /reserved-memory has live atf@0 (without conflicting phandle) and updated linux,cma (preserving target phandle 0x42)
        let rsv = merged.root.child("reserved-memory").unwrap();
        let atf = rsv.child("atf@0").unwrap();
        assert!(atf.prop("no-map").is_some());
        assert!(atf.prop("phandle").is_none());
        let cma = rsv.child("linux,cma").unwrap();
        assert_eq!(cma.prop("phandle"), Some(0x42u32.to_be_bytes().as_slice()));
        assert_eq!(
            cma.prop("size"),
            Some(0x1000_0000u64.to_be_bytes().as_slice())
        );

        // /chosen inherits UEFI table + stdout-path, NOT old bootargs or initrd
        let chosen = merged.root.child("chosen").unwrap();
        assert_eq!(
            chosen.prop("linux,uefi-system-table"),
            Some(0x3f00_1000u64.to_be_bytes().as_slice())
        );
        assert!(chosen.prop("bootargs").is_none());
        assert!(chosen.prop("linux,initrd-start").is_none());

        // PCIe1 (NVMe HAT) enabled
        let axi = merged.root.child("axi").unwrap();
        assert_eq!(
            axi.child("pcie@1000110000").unwrap().prop("status"),
            Some(b"okay\0".as_slice())
        );

        // Ethernet MAC propagated into rp1_nexus/rp1/ethernet@100000 and UART0 enabled
        let rp1 = axi
            .child("pcie@1000120000")
            .unwrap()
            .child("rp1_nexus")
            .unwrap()
            .child("rp1")
            .unwrap();
        assert_eq!(
            rp1.child("ethernet@100000")
                .unwrap()
                .prop("local-mac-address"),
            Some([0x88u8, 0xa2, 0x9e, 0x87, 0x90, 0x35].as_slice())
        );
        assert_eq!(
            rp1.child("serial@30000").unwrap().prop("status"),
            Some(b"okay\0".as_slice())
        );
    }

    #[test]
    fn rejects_invalid_fdt_magic() {
        let err = FdtBlob::parse(&[0u8; 64]).unwrap_err();
        assert!(matches!(err, FdtError::InvalidHeader(_)));
    }
}
