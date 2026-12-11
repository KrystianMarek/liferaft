use std::collections::HashMap;
use std::io::Read;
use thiserror::Error;

const UEFI_REQUIRED_PROPS: [&str; 5] = [
    "linux,uefi-system-table",
    "linux,uefi-mmap-start",
    "linux,uefi-mmap-size",
    "linux,uefi-mmap-desc-size",
    "linux,uefi-mmap-desc-ver",
];
const UEFI_DESC_SIZE_MIN: u32 = 40;
const UEFI_DESC_VER_SUPPORTED: u32 = 1;
const UEFI_TABLE_GUARD_BYTES: u64 = 64 * 1024;
const RNG_SEED_SIZE: usize = 128;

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

fn read_cells_prop(node: &FdtNode, name: &str, default: u32) -> u32 {
    node.prop(name)
        .and_then(|v| v.try_into().ok().map(u32::from_be_bytes))
        .unwrap_or(default)
}

fn read_be_cells(bytes: &[u8], cells: u32) -> Option<u64> {
    match cells {
        1 => Some(u64::from(u32::from_be_bytes(bytes.try_into().ok()?))),
        2 => Some(u64::from_be_bytes(bytes.try_into().ok()?)),
        _ => None,
    }
}

fn write_be_cells(out: &mut Vec<u8>, value: u64, cells: u32) -> Option<()> {
    match cells {
        1 => {
            let v = u32::try_from(value).ok()?;
            out.extend_from_slice(&v.to_be_bytes());
            Some(())
        }
        2 => {
            out.extend_from_slice(&value.to_be_bytes());
            Some(())
        }
        _ => None,
    }
}

/// Convert a Devicetree `#size-cells`-wide scalar property (such as `size` or
/// `alignment` inside `/reserved-memory`) between cell widths.
fn convert_size_cells(raw: &[u8], src_size_cells: u32, dst_size_cells: u32) -> Option<Vec<u8>> {
    if src_size_cells == dst_size_cells {
        return Some(raw.to_vec());
    }
    let src_bytes = usize::try_from(src_size_cells).ok()?.checked_mul(4)?;
    if raw.len() != src_bytes {
        return None;
    }
    let val = read_be_cells(raw, src_size_cells)?;
    let mut out = Vec::with_capacity(usize::try_from(dst_size_cells).ok()? * 4);
    write_be_cells(&mut out, val, dst_size_cells)?;
    Some(out)
}

/// Convert a Devicetree `(address, size)` tuple array (such as `reg` or
/// `alloc-ranges`) between different `(#address-cells, #size-cells)` widths.
fn convert_reg_tuples(
    raw: &[u8],
    src_addr_cells: u32,
    src_size_cells: u32,
    dst_addr_cells: u32,
    dst_size_cells: u32,
) -> Option<Vec<u8>> {
    if src_addr_cells == dst_addr_cells && src_size_cells == dst_size_cells {
        return Some(raw.to_vec());
    }
    let src_addr_bytes = usize::try_from(src_addr_cells).ok()?.checked_mul(4)?;
    let src_size_bytes = usize::try_from(src_size_cells).ok()?.checked_mul(4)?;
    let stride = src_addr_bytes.checked_add(src_size_bytes)?;
    if stride == 0 || !raw.len().is_multiple_of(stride) {
        return None;
    }
    let mut out = Vec::with_capacity(
        (raw.len() / stride) * (usize::try_from(dst_addr_cells + dst_size_cells).ok()? * 4),
    );
    for chunk in raw.chunks_exact(stride) {
        let addr = read_be_cells(&chunk[..src_addr_bytes], src_addr_cells)?;
        let size = read_be_cells(&chunk[src_addr_bytes..], src_size_cells)?;
        write_be_cells(&mut out, addr, dst_addr_cells)?;
        write_be_cells(&mut out, size, dst_size_cells)?;
    }
    Some(out)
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

fn has_node_named(node: &FdtNode, name: &str) -> bool {
    if node.name == name {
        return true;
    }
    node.children.iter().any(|c| has_node_named(c, name))
}

fn prop_contains_nul_str(prop: &[u8], needle: &[u8]) -> bool {
    prop.split(|&b| b == 0).any(|entry| entry == needle)
}

/// On upstream Linux (>= 6.18) with RP1 bound via `drivers/misc/rp1/rp1_pci.c`
/// (`rp1_nexus`), `serial@30000` lives inside RP1's PCI BAR1
/// (`0x1f00000000..0x1f003fffff`). Upstream `amba-pl011.c` has no downstream
/// `arm,pl011-axi` platform driver; if `serial@30000` advertises
/// `"arm,primecell"`, `of_platform_bus_create()` creates an AMBA device whose
/// `amba_device_add() -> request_resource(&iomem_resource, ...)` fails with
/// `-EBUSY` against the parent PCI host bridge resource, leaving `ttyAMA0`
/// unregistered.
///
/// Rewriting enabled RP1 `serial@30000` inside `rp1_nexus` to
/// `compatible = "arm,sbsa-uart"` with `current-speed = <115200>` binds
/// upstream `amba-pl011.c`'s built-in `arm_sbsa_uart_platform_driver`, which
/// uses `devm_ioremap_resource() -> __request_region()` (descending cleanly
/// into PCI BAR1), uses 32-bit MMIO (`vendor_sbsa.access_32b = true`), and
/// registers `ttyAMA0` via the `serial0` DT alias.
fn patch_rp1_uart_for_upstream_sbsa(
    node: &mut FdtNode,
    target_name: &str,
    under_rp1_nexus: bool,
) -> usize {
    let in_nexus = under_rp1_nexus || node.name == "rp1_nexus";
    let mut updated = 0;
    if in_nexus
        && node.name == target_name
        && is_status_okay(node)
        && node.prop("compatible").is_some_and(|c| {
            prop_contains_nul_str(c, b"arm,primecell")
                || prop_contains_nul_str(c, b"arm,pl011-axi")
                || prop_contains_nul_str(c, b"arm,pl011")
        })
    {
        node.set_prop("compatible", b"arm,sbsa-uart\0".to_vec());
        if node.prop("current-speed").is_none() {
            node.set_prop("current-speed", 115_200u32.to_be_bytes().to_vec());
        }
        node.remove_prop("arm,primecell-periphid");
        updated += 1;
    }
    for child in &mut node.children {
        updated += patch_rp1_uart_for_upstream_sbsa(child, target_name, in_nexus);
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
/// inherits accurate RAM layout, reserved memory (TF-A/BL31), factory Ethernet
/// MAC address, and firmware-enabled PCIe/UART ports.
///
/// Note: `linux,uefi-*` and `smbios3-entrypoint` properties are intentionally
/// NOT copied into `/chosen` because userspace `kexec -l --dtb=...` does not
/// preserve or remap the boot-time UEFI memory map; leaving stale UEFI mmap
/// pointers in `/chosen` causes early-boot `efi_init()` crashes on `arm64`.
/// Instead, `/memory*` and `/reserved-memory` are converted to the target DTB's
/// `(#address-cells, #size-cells)` widths so the target kernel boots cleanly
/// via pure Devicetree.
pub fn merge_live_board_fdt(target_dtb: &[u8], live_fdt: &[u8]) -> Result<Vec<u8>, FdtError> {
    let mut target = FdtBlob::parse(target_dtb)?;
    let live = FdtBlob::parse(live_fdt)?;

    target.boot_cpuid_phys = live.boot_cpuid_phys;

    let live_root_ac = read_cells_prop(&live.root, "#address-cells", 2);
    let live_root_sc = read_cells_prop(&live.root, "#size-cells", 1);
    let target_root_ac = read_cells_prop(&target.root, "#address-cells", 2);
    let target_root_sc = read_cells_prop(&target.root, "#size-cells", 1);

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

    // 3. Replace /memory* nodes with live FDT memory nodes, translating `reg`
    //    cell widths from live root (#address-cells, #size-cells) to target root.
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
            if let Some(reg) = mem.prop("reg") {
                if let Some(converted) = convert_reg_tuples(
                    reg,
                    live_root_ac,
                    live_root_sc,
                    target_root_ac,
                    target_root_sc,
                ) {
                    mem.set_prop("reg", converted);
                }
            }
            target.root.children.push(mem);
        }
    }

    // 4. Merge /reserved-memory children from live FDT (e.g. atf@0, nvram@*, linux,cma),
    //    translating `reg` and `alloc-ranges` cell widths to match target's /reserved-memory.
    if let Some(live_rsv) = live.root.child("reserved-memory") {
        let live_rsv_ac = read_cells_prop(live_rsv, "#address-cells", live_root_ac);
        let live_rsv_sc = read_cells_prop(live_rsv, "#size-cells", live_root_sc);
        let target_rsv = target.root.ensure_child_mut("reserved-memory");
        for meta_prop in ["#address-cells", "#size-cells", "ranges"] {
            if target_rsv.prop(meta_prop).is_none() {
                if let Some(val) = live_rsv.prop(meta_prop) {
                    target_rsv.set_prop(meta_prop, val.to_vec());
                }
            }
        }
        let target_rsv_ac = read_cells_prop(target_rsv, "#address-cells", target_root_ac);
        let target_rsv_sc = read_cells_prop(target_rsv, "#size-cells", target_root_sc);

        for live_child in &live_rsv.children {
            let mut converted_child = live_child.clone();
            converted_child.strip_phandles_recursive();
            for tuple_prop in ["reg", "alloc-ranges"] {
                if let Some(raw) = converted_child.prop(tuple_prop) {
                    if let Some(converted) = convert_reg_tuples(
                        raw,
                        live_rsv_ac,
                        live_rsv_sc,
                        target_rsv_ac,
                        target_rsv_sc,
                    ) {
                        converted_child.set_prop(tuple_prop, converted);
                    }
                }
            }
            for size_prop in ["size", "alignment"] {
                if let Some(raw) = converted_child.prop(size_prop) {
                    if let Some(converted) = convert_size_cells(raw, live_rsv_sc, target_rsv_sc) {
                        converted_child.set_prop(size_prop, converted);
                    }
                }
            }

            if let Some(existing) = target_rsv.child_mut(&live_child.name) {
                // Preserve target's phandle/linux,phandle so internal target references remain valid.
                let saved_phandle = existing.prop("phandle").map(ToOwned::to_owned);
                let saved_linux_phandle = existing.prop("linux,phandle").map(ToOwned::to_owned);
                if let Some(ph) = saved_phandle {
                    converted_child.set_prop("phandle", ph);
                }
                if let Some(lph) = saved_linux_phandle {
                    converted_child.set_prop("linux,phandle", lph);
                }
                *existing = converted_child;
            } else {
                target_rsv.children.push(converted_child);
            }
        }
    }

    // 5. Merge safe /chosen board & console properties, plus validated UEFI/SMBIOS
    //    handoff pointers when the live firmware provided a complete, valid UEFI set.
    //    Always strip stale target DTB UEFI/SMBIOS pointers first.
    if let Some(target_chosen) = target.root.child_mut("chosen") {
        strip_uefi_and_smbios_props(target_chosen);
    }
    if let Some(live_chosen) = live.root.child("chosen") {
        let target_chosen = target.root.ensure_child_mut("chosen");
        for prop in &live_chosen.props {
            let keep = matches!(
                prop.name.as_str(),
                "stdout-path" | "rpi-boardrev-ext" | "rpi-duid" | "rpi-serial64" | "u-boot,version"
            );
            if keep {
                target_chosen.set_prop(prop.name.clone(), prop.value.clone());
            }
        }
        if let Some(uefi) = extract_valid_uefi_chosen(live_chosen) {
            write_valid_uefi_chosen(target_chosen, &uefi);
        }
    }

    // 6. Propagate enabled PCIe root ports (e.g. pcie@1000110000 for RPi 5 NVMe HAT)
    //    and enabled RP1 UART0 (serial@30000).
    let mut enabled_pcie = Vec::new();
    collect_okay_nodes_by_prefix(&live.root, "pcie@", &mut enabled_pcie);
    for pcie_name in enabled_pcie {
        set_status_okay_by_name(&mut target.root, &pcie_name);
    }
    let has_rp1_nexus = has_node_named(&target.root, "rp1_nexus");
    let mut enabled_serial = Vec::new();
    collect_okay_nodes_by_prefix(&live.root, "serial@30000", &mut enabled_serial);
    for serial_name in enabled_serial {
        set_status_okay_by_name(&mut target.root, &serial_name);
        if has_rp1_nexus {
            patch_rp1_uart_for_upstream_sbsa(&mut target.root, &serial_name, false);
        }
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

fn has_enabled_sbsa_uart_under_rp1(node: &FdtNode, under_rp1_nexus: bool) -> bool {
    let in_nexus = under_rp1_nexus || node.name == "rp1_nexus";
    if in_nexus
        && node.name.starts_with("serial@")
        && is_status_okay(node)
        && node
            .prop("compatible")
            .is_some_and(|c| prop_contains_nul_str(c, b"arm,sbsa-uart"))
    {
        return true;
    }
    node.children
        .iter()
        .any(|c| has_enabled_sbsa_uart_under_rp1(c, in_nexus))
}

/// Return `true` when `dtb_bytes` contains an enabled RP1 UART node under
/// `rp1_nexus` bound via `arm,sbsa-uart`. Because `sbsa_uart_probe()` does not
/// claim DT clocks, upstream Linux's `clk_disable_unused()` will gate
/// `RP1_CLK_UART` before userspace starts unless `clk_ignore_unused` is set.
pub fn has_enabled_rp1_sbsa_uart(dtb_bytes: &[u8]) -> bool {
    FdtBlob::parse(dtb_bytes)
        .map(|blob| has_enabled_sbsa_uart_under_rp1(&blob.root, false))
        .unwrap_or(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ValidUefiChosen {
    system_table: u64,
    mmap_start: u64,
    mmap_size: u32,
    mmap_desc_size: u32,
    mmap_desc_ver: u32,
    smbios3_entrypoint: Option<u64>,
}

fn parse_be_u64(bytes: &[u8]) -> Option<u64> {
    let arr: [u8; 8] = bytes.try_into().ok()?;
    Some(u64::from_be_bytes(arr))
}

fn parse_be_u32(bytes: &[u8]) -> Option<u32> {
    let arr: [u8; 4] = bytes.try_into().ok()?;
    Some(u32::from_be_bytes(arr))
}

fn strip_uefi_and_smbios_props(chosen: &mut FdtNode) {
    chosen
        .props
        .retain(|p| !p.name.starts_with("linux,uefi-") && p.name != "smbios3-entrypoint");
}

fn extract_valid_uefi_chosen(chosen: &FdtNode) -> Option<ValidUefiChosen> {
    let system_table = parse_be_u64(chosen.prop(UEFI_REQUIRED_PROPS[0])?)?;
    let mmap_start = parse_be_u64(chosen.prop(UEFI_REQUIRED_PROPS[1])?)?;
    let mmap_size = parse_be_u32(chosen.prop(UEFI_REQUIRED_PROPS[2])?)?;
    let mmap_desc_size = parse_be_u32(chosen.prop(UEFI_REQUIRED_PROPS[3])?)?;
    let mmap_desc_ver = parse_be_u32(chosen.prop(UEFI_REQUIRED_PROPS[4])?)?;

    if system_table == 0
        || mmap_start == 0
        || mmap_size == 0
        || mmap_desc_size < UEFI_DESC_SIZE_MIN
        || mmap_desc_size > mmap_size
        || mmap_desc_ver != UEFI_DESC_VER_SUPPORTED
    {
        return None;
    }

    let smbios3_entrypoint = chosen
        .prop("smbios3-entrypoint")
        .and_then(parse_be_u64)
        .filter(|&addr| addr != 0);

    Some(ValidUefiChosen {
        system_table,
        mmap_start,
        mmap_size,
        mmap_desc_size,
        mmap_desc_ver,
        smbios3_entrypoint,
    })
}

fn write_valid_uefi_chosen(chosen: &mut FdtNode, uefi: &ValidUefiChosen) {
    chosen.set_prop(
        UEFI_REQUIRED_PROPS[0],
        uefi.system_table.to_be_bytes().to_vec(),
    );
    chosen.set_prop(
        UEFI_REQUIRED_PROPS[1],
        uefi.mmap_start.to_be_bytes().to_vec(),
    );
    chosen.set_prop(
        UEFI_REQUIRED_PROPS[2],
        uefi.mmap_size.to_be_bytes().to_vec(),
    );
    chosen.set_prop(
        UEFI_REQUIRED_PROPS[3],
        uefi.mmap_desc_size.to_be_bytes().to_vec(),
    );
    chosen.set_prop(
        UEFI_REQUIRED_PROPS[4],
        uefi.mmap_desc_ver.to_be_bytes().to_vec(),
    );
    if let Some(smbios) = uefi.smbios3_entrypoint {
        chosen.set_prop("smbios3-entrypoint", smbios.to_be_bytes().to_vec());
    }
}

fn page_align_range_inclusive(start: u64, len: u64, page_size: u64) -> Option<(u64, u64)> {
    if len == 0 || page_size == 0 || !page_size.is_power_of_two() {
        return None;
    }
    let mask = page_size - 1;
    let aligned_start = start & !mask;
    let raw_end_incl = start.checked_add(len)?.checked_sub(1)?;
    let aligned_end_incl = raw_end_incl | mask;
    Some((aligned_start, aligned_end_incl))
}

/// Extract page-aligned inclusive `(start, end)` physical memory ranges for
/// any validated UEFI memory map, UEFI system table, and SMBIOS 3.x entry point
/// recorded in `/chosen`. Callers subtract these from free `System RAM` before
/// planning `SYS_kexec_load` segment placements so kexec never overwrites live
/// firmware tables.
pub fn extract_uefi_reserved_ranges(dtb_bytes: &[u8], page_size: u64) -> Vec<(u64, u64)> {
    let Ok(blob) = FdtBlob::parse(dtb_bytes) else {
        return Vec::new();
    };
    let Some(chosen) = blob.root.child("chosen") else {
        return Vec::new();
    };
    let Some(uefi) = extract_valid_uefi_chosen(chosen) else {
        return Vec::new();
    };

    let mut ranges = Vec::with_capacity(3);
    if let Some(r) =
        page_align_range_inclusive(uefi.mmap_start, u64::from(uefi.mmap_size), page_size)
    {
        ranges.push(r);
    }
    if let Some(r) =
        page_align_range_inclusive(uefi.system_table, UEFI_TABLE_GUARD_BYTES, page_size)
    {
        ranges.push(r);
    }
    if let Some(smbios) = uefi.smbios3_entrypoint {
        if let Some(r) = page_align_range_inclusive(smbios, UEFI_TABLE_GUARD_BYTES, page_size) {
            ranges.push(r);
        }
    }
    ranges
}

fn read_os_kexec_seeds() -> Option<(u64, [u8; RNG_SEED_SIZE])> {
    let mut urandom = std::fs::File::open("/dev/urandom").ok()?;
    let mut kaslr_bytes = [0u8; 8];
    let mut kaslr_seed = 0u64;
    for _ in 0..4 {
        urandom.read_exact(&mut kaslr_bytes).ok()?;
        kaslr_seed = u64::from_ne_bytes(kaslr_bytes);
        if kaslr_seed != 0 {
            break;
        }
    }
    if kaslr_seed == 0 {
        return None;
    }
    let mut rng_seed = [0u8; RNG_SEED_SIZE];
    urandom.read_exact(&mut rng_seed).ok()?;
    Some((kaslr_seed, rng_seed))
}

/// Patch `/chosen` in a Devicetree blob for direct `SYS_kexec_load` boot on
/// `aarch64`: sets `bootargs`, `linux,initrd-start` / `linux,initrd-end` (64-bit
/// big-endian), `linux,booted-from-kexec`, fresh `kaslr-seed` (8-byte BE) and
/// `rng-seed` (128 bytes) from OS randomness, preserves complete/valid UEFI &
/// SMBIOS pointers, and strips partial/malformed `linux,uefi-*` properties.
pub fn patch_chosen_for_kexec(
    dtb_bytes: &[u8],
    cmdline: &str,
    initrd_range: Option<(u64, u64)>,
) -> Result<Vec<u8>, FdtError> {
    let seeds = read_os_kexec_seeds();
    let (kaslr_seed, rng_seed) = match &seeds {
        Some((k, r)) => (Some(*k), Some(r.as_slice())),
        None => (None, None),
    };
    patch_chosen_for_kexec_with_seeds(dtb_bytes, cmdline, initrd_range, kaslr_seed, rng_seed)
}

/// Deterministic core of [`patch_chosen_for_kexec`] accepting caller-supplied
/// `kaslr-seed` and `rng-seed` values (used for unit tests and reproducible
/// verification).
pub fn patch_chosen_for_kexec_with_seeds(
    dtb_bytes: &[u8],
    cmdline: &str,
    initrd_range: Option<(u64, u64)>,
    kaslr_seed: Option<u64>,
    rng_seed: Option<&[u8]>,
) -> Result<Vec<u8>, FdtError> {
    let mut blob = FdtBlob::parse(dtb_bytes)?;
    let chosen = blob.root.ensure_child_mut("chosen");

    let valid_uefi = extract_valid_uefi_chosen(chosen);
    strip_uefi_and_smbios_props(chosen);
    if let Some(uefi) = valid_uefi {
        write_valid_uefi_chosen(chosen, &uefi);
    }

    chosen.remove_prop("kaslr-seed");
    chosen.remove_prop("rng-seed");
    if let Some(seed) = kaslr_seed.filter(|&s| s != 0) {
        chosen.set_prop("kaslr-seed", seed.to_be_bytes().to_vec());
    }
    if let Some(seed) = rng_seed.filter(|s| !s.is_empty()) {
        chosen.set_prop("rng-seed", seed.to_vec());
    }
    chosen.set_prop("linux,booted-from-kexec", Vec::new());

    if cmdline.is_empty() {
        chosen.remove_prop("bootargs");
    } else {
        let mut val = cmdline.as_bytes().to_vec();
        val.push(0);
        chosen.set_prop("bootargs", val);
    }

    match initrd_range {
        Some((start, end)) => {
            chosen.set_prop("linux,initrd-start", start.to_be_bytes().to_vec());
            chosen.set_prop("linux,initrd-end", end.to_be_bytes().to_vec());
        }
        None => {
            chosen.remove_prop("linux,initrd-start");
            chosen.remove_prop("linux,initrd-end");
        }
    }

    Ok(blob.to_bytes())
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
        root.set_prop("#address-cells", 2u32.to_be_bytes().to_vec());
        root.set_prop("#size-cells", 2u32.to_be_bytes().to_vec());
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
        cma.set_prop("size", 0x0400_0000u32.to_be_bytes().to_vec());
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
        uart.set_prop(
            "compatible",
            b"arm,pl011-axi\0arm,pl011\0arm,primecell\0".to_vec(),
        );
        uart.set_prop(
            "arm,primecell-periphid",
            0x0034_1011u32.to_be_bytes().to_vec(),
        );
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
        // Mirrors real downstream rpi-6.12.y live FDT: #address-cells=<2>, #size-cells=<1>
        let mut root = FdtNode::new("");
        root.set_prop("#address-cells", 2u32.to_be_bytes().to_vec());
        root.set_prop("#size-cells", 1u32.to_be_bytes().to_vec());
        root.set_prop("model", b"Raspberry Pi 5 Model B Rev 1.1\0".to_vec());
        root.set_prop("serial-number", b"deadbeef01234567\0".to_vec());

        let mut mem = FdtNode::new("memory@0");
        mem.set_prop("device_type", b"memory\0".to_vec());
        // Two (2-cell addr, 1-cell size) entries: (0x0, 0x3fc00000) and (0x1_0000_0000, 0x80000000)
        let mut live_mem_reg = Vec::new();
        live_mem_reg.extend_from_slice(&0u64.to_be_bytes());
        live_mem_reg.extend_from_slice(&0x3fc0_0000u32.to_be_bytes());
        live_mem_reg.extend_from_slice(&0x1_0000_0000u64.to_be_bytes());
        live_mem_reg.extend_from_slice(&0x8000_0000u32.to_be_bytes());
        mem.set_prop("reg", live_mem_reg);
        root.children.push(mem);

        let mut rsv = FdtNode::new("reserved-memory");
        rsv.set_prop("#address-cells", 2u32.to_be_bytes().to_vec());
        rsv.set_prop("#size-cells", 1u32.to_be_bytes().to_vec());
        rsv.set_prop("ranges", Vec::new());
        let mut atf = FdtNode::new("atf@0");
        let mut atf_reg = Vec::new();
        atf_reg.extend_from_slice(&0u64.to_be_bytes());
        atf_reg.extend_from_slice(&0x0008_0000u32.to_be_bytes());
        atf.set_prop("reg", atf_reg);
        atf.set_prop("no-map", Vec::new());
        atf.set_prop("phandle", 0x99u32.to_be_bytes().to_vec());
        rsv.children.push(atf);
        let mut cma = FdtNode::new("linux,cma");
        cma.set_prop("phandle", 0x88u32.to_be_bytes().to_vec());
        cma.set_prop("size", 0x0400_0000u32.to_be_bytes().to_vec());
        let mut cma_range = Vec::new();
        cma_range.extend_from_slice(&0u64.to_be_bytes());
        cma_range.extend_from_slice(&0x4000_0000u32.to_be_bytes());
        cma.set_prop("alloc-ranges", cma_range);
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

        // /memory@0 converted from live (2, 1) cells to target (2, 2) cells (2 entries * 16 bytes = 32 bytes)
        let mem = merged.root.child("memory@0").unwrap();
        let mut expected_mem_reg = Vec::new();
        expected_mem_reg.extend_from_slice(&0u64.to_be_bytes());
        expected_mem_reg.extend_from_slice(&0x3fc0_0000u64.to_be_bytes());
        expected_mem_reg.extend_from_slice(&0x1_0000_0000u64.to_be_bytes());
        expected_mem_reg.extend_from_slice(&0x8000_0000u64.to_be_bytes());
        assert_eq!(mem.prop("reg"), Some(expected_mem_reg.as_slice()));

        // /reserved-memory converted from live (2, 1) to target (2, 2), preserving target phandle 0x42
        let rsv = merged.root.child("reserved-memory").unwrap();
        let atf = rsv.child("atf@0").unwrap();
        assert!(atf.prop("no-map").is_some());
        assert!(atf.prop("phandle").is_none());
        let mut expected_atf_reg = Vec::new();
        expected_atf_reg.extend_from_slice(&0u64.to_be_bytes());
        expected_atf_reg.extend_from_slice(&0x0008_0000u64.to_be_bytes());
        assert_eq!(atf.prop("reg"), Some(expected_atf_reg.as_slice()));

        let cma = rsv.child("linux,cma").unwrap();
        assert_eq!(cma.prop("phandle"), Some(0x42u32.to_be_bytes().as_slice()));
        assert_eq!(
            cma.prop("size"),
            Some(0x0400_0000u64.to_be_bytes().as_slice())
        );
        let mut expected_cma_range = Vec::new();
        expected_cma_range.extend_from_slice(&0u64.to_be_bytes());
        expected_cma_range.extend_from_slice(&0x4000_0000u64.to_be_bytes());
        assert_eq!(
            cma.prop("alloc-ranges"),
            Some(expected_cma_range.as_slice())
        );

        // /chosen inherits pure-DT stdout-path, NEVER linux,uefi-*, old bootargs, or initrd
        let chosen = merged.root.child("chosen").unwrap();
        assert_eq!(
            chosen.prop("stdout-path"),
            Some(b"serial10:115200n8\0".as_slice())
        );
        assert!(chosen.prop("linux,uefi-system-table").is_none());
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
        let uart0 = rp1.child("serial@30000").unwrap();
        assert_eq!(uart0.prop("status"), Some(b"okay\0".as_slice()));
        assert_eq!(
            uart0.prop("compatible"),
            Some(b"arm,sbsa-uart\0".as_slice())
        );
        assert_eq!(
            uart0.prop("current-speed"),
            Some(115_200u32.to_be_bytes().as_slice())
        );
        assert!(uart0.prop("arm,primecell-periphid").is_none());
    }

    #[test]
    fn patches_rp1_pl011_axi_only_uart_to_sbsa_under_rp1_nexus() {
        let mut target = sample_target_fdt();
        // Match unpatched Talos/RPi bcm2712-rpi-5-b.dtb: compatible = "arm,pl011-axi" only.
        let uart = target
            .root
            .child_mut("axi")
            .unwrap()
            .child_mut("pcie@1000120000")
            .unwrap()
            .child_mut("rp1_nexus")
            .unwrap()
            .child_mut("rp1")
            .unwrap()
            .child_mut("serial@30000")
            .unwrap();
        uart.set_prop("compatible", b"arm,pl011-axi\0".to_vec());

        let merged_bytes =
            merge_live_board_fdt(&target.to_bytes(), &sample_live_fdt().to_bytes()).unwrap();
        assert!(has_enabled_rp1_sbsa_uart(&merged_bytes));

        let merged = FdtBlob::parse(&merged_bytes).unwrap();
        let uart0 = merged
            .root
            .child("axi")
            .unwrap()
            .child("pcie@1000120000")
            .unwrap()
            .child("rp1_nexus")
            .unwrap()
            .child("rp1")
            .unwrap()
            .child("serial@30000")
            .unwrap();
        assert_eq!(uart0.prop("status"), Some(b"okay\0".as_slice()));
        assert_eq!(
            uart0.prop("compatible"),
            Some(b"arm,sbsa-uart\0".as_slice())
        );
        assert_eq!(
            uart0.prop("current-speed"),
            Some(115_200u32.to_be_bytes().as_slice())
        );
        assert!(uart0.prop("arm,primecell-periphid").is_none());
    }

    #[test]
    fn leaves_downstream_rp1_uart_compatible_untouched_without_rp1_nexus() {
        let mut target = sample_target_fdt();
        // Replace rp1_nexus wrapper with direct rp1 child (downstream rpi-6.12.y layout).
        let pcie2 = target
            .root
            .child_mut("axi")
            .unwrap()
            .child_mut("pcie@1000120000")
            .unwrap();
        let rp1 = pcie2.children.remove(0).children.remove(0);
        pcie2.children.push(rp1);

        let merged_bytes =
            merge_live_board_fdt(&target.to_bytes(), &sample_live_fdt().to_bytes()).unwrap();
        let merged = FdtBlob::parse(&merged_bytes).unwrap();
        let uart0 = merged
            .root
            .child("axi")
            .unwrap()
            .child("pcie@1000120000")
            .unwrap()
            .child("rp1")
            .unwrap()
            .child("serial@30000")
            .unwrap();
        assert_eq!(uart0.prop("status"), Some(b"okay\0".as_slice()));
        assert_eq!(
            uart0.prop("compatible"),
            Some(b"arm,pl011-axi\0arm,pl011\0arm,primecell\0".as_slice())
        );
    }

    #[test]
    fn patches_chosen_for_kexec_cmdline_and_initrd() {
        let target_bytes = sample_target_fdt().to_bytes();
        let patched_bytes = patch_chosen_for_kexec(
            &target_bytes,
            "earlycon=pl011,0x107d001000 console=ttyAMA10,115200",
            Some((0x04a2_0000, 0x09d5_e30d)),
        )
        .unwrap();
        let parsed = FdtBlob::parse(&patched_bytes).unwrap();
        let chosen = parsed.root.child("chosen").unwrap();
        assert_eq!(
            chosen.prop("bootargs"),
            Some(b"earlycon=pl011,0x107d001000 console=ttyAMA10,115200\0".as_slice())
        );
        assert_eq!(
            chosen.prop("linux,initrd-start"),
            Some(0x04a2_0000u64.to_be_bytes().as_slice())
        );
        assert_eq!(
            chosen.prop("linux,initrd-end"),
            Some(0x09d5_e30du64.to_be_bytes().as_slice())
        );

        assert_eq!(chosen.prop("linux,booted-from-kexec"), Some(&[][..]));
        let kaslr1 = chosen.prop("kaslr-seed").expect("kaslr-seed present");
        assert_eq!(kaslr1.len(), 8);
        assert_ne!(kaslr1, &[0u8; 8]);
        let rng1 = chosen.prop("rng-seed").expect("rng-seed present");
        assert_eq!(rng1.len(), RNG_SEED_SIZE);
        assert!(rng1.iter().any(|&b| b != 0));

        let cleared_bytes = patch_chosen_for_kexec(&patched_bytes, "", None).unwrap();
        let cleared = FdtBlob::parse(&cleared_bytes).unwrap();
        let chosen2 = cleared.root.child("chosen").unwrap();
        assert!(chosen2.prop("bootargs").is_none());
        assert!(chosen2.prop("linux,initrd-start").is_none());
        assert!(chosen2.prop("linux,initrd-end").is_none());
        let kaslr2 = chosen2.prop("kaslr-seed").expect("fresh kaslr-seed");
        let rng2 = chosen2.prop("rng-seed").expect("fresh rng-seed");
        assert_ne!(kaslr1, kaslr2, "kaslr-seed must be fresh across calls");
        assert_ne!(rng1, rng2, "rng-seed must be fresh across calls");
    }

    #[test]
    fn preserves_complete_uefi_and_smbios_and_extracts_reserved_ranges() {
        let mut live = sample_live_fdt();
        let live_chosen = live.root.child_mut("chosen").unwrap();
        live_chosen.set_prop(
            "linux,uefi-system-table",
            0x3fb1_7eb0u64.to_be_bytes().to_vec(),
        );
        live_chosen.set_prop(
            "linux,uefi-mmap-start",
            0x3e69_8068u64.to_be_bytes().to_vec(),
        );
        live_chosen.set_prop("linux,uefi-mmap-size", 0x690u32.to_be_bytes().to_vec());
        live_chosen.set_prop("linux,uefi-mmap-desc-size", 0x28u32.to_be_bytes().to_vec());
        live_chosen.set_prop("linux,uefi-mmap-desc-ver", 0x01u32.to_be_bytes().to_vec());
        live_chosen.set_prop("smbios3-entrypoint", 0x3f71_8000u64.to_be_bytes().to_vec());

        let merged_bytes =
            merge_live_board_fdt(&sample_target_fdt().to_bytes(), &live.to_bytes()).unwrap();
        let patched_bytes = patch_chosen_for_kexec_with_seeds(
            &merged_bytes,
            "console=ttyAMA0,115200",
            None,
            Some(0x1122_3344_5566_7788),
            Some(&[0xab; 64]),
        )
        .unwrap();

        let patched = FdtBlob::parse(&patched_bytes).unwrap();
        let chosen = patched.root.child("chosen").unwrap();
        assert_eq!(
            chosen.prop("linux,uefi-system-table"),
            Some(0x3fb1_7eb0u64.to_be_bytes().as_slice())
        );
        assert_eq!(
            chosen.prop("linux,uefi-mmap-start"),
            Some(0x3e69_8068u64.to_be_bytes().as_slice())
        );
        assert_eq!(
            chosen.prop("linux,uefi-mmap-size"),
            Some(0x690u32.to_be_bytes().as_slice())
        );
        assert_eq!(
            chosen.prop("linux,uefi-mmap-desc-size"),
            Some(0x28u32.to_be_bytes().as_slice())
        );
        assert_eq!(
            chosen.prop("linux,uefi-mmap-desc-ver"),
            Some(0x01u32.to_be_bytes().as_slice())
        );
        assert_eq!(
            chosen.prop("smbios3-entrypoint"),
            Some(0x3f71_8000u64.to_be_bytes().as_slice())
        );
        assert_eq!(
            chosen.prop("kaslr-seed"),
            Some(0x1122_3344_5566_7788u64.to_be_bytes().as_slice())
        );
        assert_eq!(chosen.prop("rng-seed"), Some([0xab; 64].as_slice()));

        let reserved = extract_uefi_reserved_ranges(&merged_bytes, 4096);
        assert_eq!(
            reserved,
            vec![
                (0x3e69_8000, 0x3e69_8fff),
                (0x3fb1_7000, 0x3fb2_7fff),
                (0x3f71_8000, 0x3f72_7fff),
            ]
        );
    }

    #[test]
    fn rejects_invalid_or_partial_uefi_chosen_properties() {
        let mut live = sample_live_fdt();
        let live_chosen = live.root.child_mut("chosen").unwrap();
        live_chosen.set_prop(
            "linux,uefi-system-table",
            0x3fb1_7eb0u64.to_be_bytes().to_vec(),
        );
        live_chosen.set_prop(
            "linux,uefi-mmap-start",
            0x3e69_8068u64.to_be_bytes().to_vec(),
        );
        live_chosen.set_prop("linux,uefi-mmap-size", 0x690u32.to_be_bytes().to_vec());
        live_chosen.set_prop("linux,uefi-mmap-desc-size", 0x28u32.to_be_bytes().to_vec());
        // Unsupported descriptor version (must be 1)
        live_chosen.set_prop("linux,uefi-mmap-desc-ver", 0x02u32.to_be_bytes().to_vec());
        live_chosen.set_prop("smbios3-entrypoint", 0x3f71_8000u64.to_be_bytes().to_vec());

        let merged_bytes =
            merge_live_board_fdt(&sample_target_fdt().to_bytes(), &live.to_bytes()).unwrap();
        let merged = FdtBlob::parse(&merged_bytes).unwrap();
        let chosen = merged.root.child("chosen").unwrap();
        assert!(chosen.prop("linux,uefi-system-table").is_none());
        assert!(chosen.prop("smbios3-entrypoint").is_none());
        assert!(extract_uefi_reserved_ranges(&merged_bytes, 4096).is_empty());

        // Also ensure patch_chosen_for_kexec strips an invalid/partial set directly.
        let patched_bytes =
            patch_chosen_for_kexec(&live.to_bytes(), "console=ttyAMA0", None).unwrap();
        let patched = FdtBlob::parse(&patched_bytes).unwrap();
        let chosen2 = patched.root.child("chosen").unwrap();
        assert!(chosen2.prop("linux,uefi-system-table").is_none());
        assert!(chosen2.prop("smbios3-entrypoint").is_none());
    }

    #[test]
    fn rejects_invalid_fdt_magic() {
        let err = FdtBlob::parse(&[0u8; 64]).unwrap_err();
        assert!(matches!(err, FdtError::InvalidHeader(_)));
    }

    #[test]
    fn rejects_truncated_fdt_headers_and_converts_cell_widths() {
        // Header shorter than 40 bytes
        assert!(matches!(
            FdtBlob::parse(&[0xd0, 0x0d, 0xfe, 0xed]).unwrap_err(),
            FdtError::InvalidHeader(_)
        ));
        // Valid magic but totalsize > actual bytes
        let mut bad_size = vec![0u8; 40];
        bad_size[0..4].copy_from_slice(&0xd00d_feedu32.to_be_bytes());
        bad_size[4..8].copy_from_slice(&4096u32.to_be_bytes());
        assert!(matches!(
            FdtBlob::parse(&bad_size).unwrap_err(),
            FdtError::InvalidHeader(_)
        ));

        // Cell conversion helpers: 1-cell -> 2-cell and 2-cell -> 1-cell
        let reg_1_1 = [0x1000_0000u32.to_be_bytes(), 0x2000_0000u32.to_be_bytes()].concat();
        let reg_2_2 = convert_reg_tuples(&reg_1_1, 1, 1, 2, 2).expect("1/1 -> 2/2");
        assert_eq!(reg_2_2.len(), 16);
        assert_eq!(
            u64::from_be_bytes(reg_2_2[0..8].try_into().unwrap()),
            0x1000_0000
        );
        assert_eq!(
            u64::from_be_bytes(reg_2_2[8..16].try_into().unwrap()),
            0x2000_0000
        );
        let back_1_1 = convert_reg_tuples(&reg_2_2, 2, 2, 1, 1).expect("2/2 -> 1/1");
        assert_eq!(back_1_1, reg_1_1);

        // Overflow (> u32::MAX) refuses narrowing to 1 cell
        let reg_high = [0x2_0000_0000u64.to_be_bytes(), 0x1000u64.to_be_bytes()].concat();
        assert!(convert_reg_tuples(&reg_high, 2, 2, 1, 1).is_none());

        // Size cells conversion 1 -> 2 and overflow check
        let sz_1 = 0x0040_0000u32.to_be_bytes();
        let sz_2 = convert_size_cells(&sz_1, 1, 2).expect("1 -> 2 size");
        assert_eq!(sz_2, 0x0040_0000u64.to_be_bytes());
        assert!(convert_size_cells(&0x1_0000_0000u64.to_be_bytes(), 2, 1).is_none());

        // has_enabled_rp1_sbsa_uart returns false on corrupt DTB
        assert!(!has_enabled_rp1_sbsa_uart(&[0u8; 8]));
    }
}
