//! Raw FDT parsing, structural validation, and metadata extraction helpers.

use alloc::{string::String, vec::Vec};
use core::ffi::CStr;

use axloader::arm64_image;
use fdt_raw::{Fdt as RawFdt, Node as RawNode, Property as RawProperty};
use httpboot_protocol::DeviceOperationError;

use super::super::{prepare_error, prepare_image_error};

/// Validated devicetree `#address-cells` and `#size-cells` widths (`1` or `2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CellWidths {
    pub(super) address: u8,
    pub(super) size: u8,
}

/// Parsed `/reserved-memory` cell widths and direct child descriptors.
pub(super) struct ReservedMemoryTable {
    pub(super) cells: CellWidths,
    pub(super) children: Vec<ReservedMemoryChild>,
}

/// Parsed descriptor for one direct child of `/reserved-memory`.
pub(super) struct ReservedMemoryChild {
    pub(super) name: String,
    pub(super) enabled: bool,
    pub(super) reg_ranges: Option<Vec<(u64, u64)>>,
    pub(super) no_map: bool,
    pub(super) reusable: bool,
    pub(super) size_val: Option<u64>,
    pub(super) properties: Vec<(String, Vec<u8>)>,
}

impl ReservedMemoryTable {
    /// Appends all non-zero `reg` ranges from enabled children.
    pub(super) fn extend_enabled_reg_ranges(&self, out: &mut Vec<(u64, u64)>) {
        for child in &self.children {
            if !child.enabled {
                continue;
            }
            if let Some(regs) = child.reg_ranges.as_deref() {
                out.extend_from_slice(regs);
            }
        }
    }
}

/// Validates uniqueness of top-level nodes, `/reserved-memory` children, and
/// critical properties in a single traversal before `fdt-edit` builds its arena.
pub(super) fn validate_target_tree(raw: &RawFdt<'_>) -> Result<(), DeviceOperationError> {
    let mut seen_top_level: Vec<&str> = Vec::new();
    let mut seen_reserved_children: Vec<&str> = Vec::new();
    let mut in_reserved_memory = false;

    for node in raw.all_nodes() {
        match node.level() {
            0 => {
                in_reserved_memory = false;
                unique_raw_property(&node, "#address-cells")?;
                unique_raw_property(&node, "#size-cells")?;
                unique_raw_property(&node, "compatible")?;
            }
            1 => {
                let name = node.name();
                if seen_top_level.contains(&name) {
                    return Err(prepare_error(alloc::format!(
                        "FDT contains duplicate child node '{name}'"
                    )));
                }
                seen_top_level.push(name);
                in_reserved_memory = name == "reserved-memory";

                if name == "chosen" {
                    for prop_name in [
                        "bootargs",
                        "linux,initrd-start",
                        "linux,initrd-end",
                        "rng-seed",
                        "kaslr-seed",
                        "stdout-path",
                    ] {
                        unique_raw_property(&node, prop_name)?;
                    }
                } else if name == "psci" {
                    unique_raw_property(&node, "compatible")?;
                    unique_raw_property(&node, "method")?;
                    unique_raw_property(&node, "status")?;
                } else if unique_cstr_property(&node, "device_type")? == Some("memory")
                    || name == "memory"
                    || name.starts_with("memory@")
                {
                    unique_raw_property(&node, "reg")?;
                    unique_raw_property(&node, "status")?;
                }
            }
            2 if in_reserved_memory => {
                let name = node.name();
                if seen_reserved_children.contains(&name) {
                    return Err(prepare_error(alloc::format!(
                        "FDT contains duplicate child node '{name}'"
                    )));
                }
                seen_reserved_children.push(name);
            }
            _ => {}
        }
    }
    Ok(())
}

/// Extracts non-zero header `memreserve` ranges and checks for overflow.
pub(super) fn collect_memreserve_entries(
    raw: &RawFdt<'_>,
) -> Result<Vec<(u64, u64)>, DeviceOperationError> {
    let mut entries = Vec::new();
    for entry in raw.memory_reservations() {
        if entry.size == 0 {
            continue;
        }
        entry
            .address
            .checked_add(entry.size)
            .ok_or_else(|| prepare_error("FDT memreserve range overflows"))?;
        entries.push((entry.address, entry.size));
    }
    Ok(entries)
}

/// Extracts non-zero RAM ranges from enabled top-level `memory` nodes.
pub(super) fn collect_memory_ranges(
    raw: &RawFdt<'_>,
    cells: CellWidths,
) -> Result<Vec<(u64, u64)>, DeviceOperationError> {
    let mut ranges = Vec::new();
    for node in raw.all_nodes().filter(|node| node.level() == 1) {
        if unique_cstr_property(&node, "device_type")? != Some("memory") {
            continue;
        }
        if !node_is_enabled(&node)? {
            continue;
        }
        let Some(reg) = unique_raw_property(&node, "reg")? else {
            return Err(prepare_error("FDT memory node is missing reg property"));
        };
        let tuples =
            arm64_image::decode_reg_tuples(reg.data().as_slice(), cells.address, cells.size)
                .map_err(prepare_image_error)?;
        for (addr, size) in tuples {
            if size != 0 {
                ranges.push((addr, size));
            }
        }
    }
    Ok(ranges)
}

/// Parses `/reserved-memory` cell widths and all direct child nodes.
///
/// Zero-sized `reg` tuples are stripped so empty firmware placeholders resolve
/// to `reg_ranges: None` instead of reserving or importing bogus regions.
pub(super) fn collect_reserved_memory_table(
    raw: &RawFdt<'_>,
) -> Result<Option<ReservedMemoryTable>, DeviceOperationError> {
    let mut nodes = raw.all_nodes();
    let Some(parent) = nodes.find(|node| node.level() == 1 && node.name() == "reserved-memory")
    else {
        return Ok(None);
    };
    let addr_cells = read_u32_cell_property(&parent, "#address-cells", true)?
        .ok_or_else(|| prepare_error("FDT /reserved-memory missing #address-cells"))?;
    let size_cells = read_u32_cell_property(&parent, "#size-cells", true)?
        .ok_or_else(|| prepare_error("FDT /reserved-memory missing #size-cells"))?;
    let Some(ranges_prop) = unique_raw_property(&parent, "ranges")? else {
        return Err(prepare_error("FDT /reserved-memory missing ranges"));
    };
    if !ranges_prop.data().as_slice().is_empty() {
        return Err(prepare_error("FDT /reserved-memory ranges must be empty"));
    }

    let mut children = Vec::new();
    for node in nodes
        .take_while(|node| node.level() > 1)
        .filter(|node| node.level() == 2)
    {
        let enabled = node_is_enabled(&node)?;
        let no_map = unique_raw_property(&node, "no-map")?.is_some();
        let reusable = unique_raw_property(&node, "reusable")?.is_some();
        let reg_ranges = if let Some(reg) = unique_raw_property(&node, "reg")? {
            let tuples =
                arm64_image::decode_reg_tuples(reg.data().as_slice(), addr_cells, size_cells)
                    .map_err(prepare_image_error)?;
            let non_zero: Vec<(u64, u64)> = tuples
                .into_iter()
                .filter(|&(_addr, size)| size != 0)
                .collect();
            (!non_zero.is_empty()).then_some(non_zero)
        } else {
            None
        };
        let size_val = unique_raw_property(&node, "size")?
            .map(|prop| arm64_image::decode_cells_be(prop.data().as_slice(), size_cells))
            .transpose()
            .map_err(prepare_image_error)?;
        let properties = node
            .properties()
            .map(|prop| (String::from(prop.name()), prop.data().as_slice().to_vec()))
            .collect();
        children.push(ReservedMemoryChild {
            name: String::from(node.name()),
            enabled,
            reg_ranges,
            no_map,
            reusable,
            size_val,
            properties,
        });
    }
    Ok(Some(ReservedMemoryTable {
        cells: CellWidths {
            address: addr_cells,
            size: size_cells,
        },
        children,
    }))
}

/// Returns whether two `/reserved-memory` child nodes with the same name agree
/// on mapping flags and effective address ranges or requested size.
pub(super) fn reserved_memory_specs_match(
    live: &ReservedMemoryChild,
    target: &ReservedMemoryChild,
) -> bool {
    if live.no_map != target.no_map || live.reusable != target.reusable {
        return false;
    }
    match (live.reg_ranges.as_deref(), target.reg_ranges.as_deref()) {
        (Some(a), Some(b)) => {
            let mut a_sorted = a.to_vec();
            let mut b_sorted = b.to_vec();
            a_sorted.sort_unstable();
            b_sorted.sort_unstable();
            a_sorted == b_sorted
        }
        (None, None) => live.size_val == target.size_val,
        _ => false,
    }
}

/// Reads root `#address-cells` and `#size-cells`, applying spec defaults only
/// when `require_explicit` is false.
pub(super) fn read_root_cells(
    raw: &RawFdt<'_>,
    require_explicit: bool,
) -> Result<CellWidths, DeviceOperationError> {
    let root = raw
        .all_nodes()
        .find(|node| node.level() == 0)
        .ok_or_else(|| prepare_error("FDT root node is missing"))?;
    let address = read_u32_cell_property(&root, "#address-cells", require_explicit)?
        .unwrap_or(arm64_image::DEFAULT_ROOT_ADDRESS_CELLS);
    let size = read_u32_cell_property(&root, "#size-cells", require_explicit)?
        .unwrap_or(arm64_image::DEFAULT_ROOT_SIZE_CELLS);
    Ok(CellWidths { address, size })
}

/// Reads the root node's `compatible` string list.
pub(super) fn read_root_compatibles<'a>(
    raw: &RawFdt<'a>,
) -> Result<Vec<&'a str>, DeviceOperationError> {
    let root = raw
        .all_nodes()
        .find(|node| node.level() == 0)
        .ok_or_else(|| prepare_error("FDT root node is missing"))?;
    unique_string_list_property(&root, "compatible")
}

/// Returns the first direct child of the root node with the given name.
pub(super) fn find_top_level_node<'a>(raw: &RawFdt<'a>, name: &str) -> Option<RawNode<'a>> {
    raw.all_nodes()
        .find(|node| node.level() == 1 && node.name() == name)
}

/// Returns whether a node's `status` property is absent, `"ok"`, or `"okay"`.
pub(super) fn node_is_enabled(node: &RawNode<'_>) -> Result<bool, DeviceOperationError> {
    Ok(match unique_cstr_property(node, "status")? {
        None | Some("ok") | Some("okay") => true,
        Some(_) => false,
    })
}

/// Reads a unique NUL-terminated UTF-8 string property from `node`.
pub(super) fn unique_cstr_property<'a>(
    node: &RawNode<'a>,
    name: &str,
) -> Result<Option<&'a str>, DeviceOperationError> {
    let Some(prop) = unique_raw_property(node, name)? else {
        return Ok(None);
    };
    let text = CStr::from_bytes_with_nul(prop.data().as_slice())
        .map_err(|_| prepare_error(alloc::format!("FDT '{name}' is not NUL-terminated")))?
        .to_str()
        .map_err(|_| prepare_error(alloc::format!("FDT '{name}' is not valid UTF-8")))?;
    Ok(Some(text))
}

/// Reads a unique NUL-separated UTF-8 string list property from `node`.
pub(super) fn unique_string_list_property<'a>(
    node: &RawNode<'a>,
    name: &str,
) -> Result<Vec<&'a str>, DeviceOperationError> {
    let Some(prop) = unique_raw_property(node, name)? else {
        return Ok(Vec::new());
    };
    let bytes = prop.data().as_slice();
    let Some(body) = bytes.strip_suffix(&[0]) else {
        return Err(prepare_error(alloc::format!(
            "FDT '{name}' string list is not NUL-terminated"
        )));
    };
    let mut values = Vec::new();
    for segment in body.split(|&byte| byte == 0) {
        let text = core::str::from_utf8(segment)
            .map_err(|_| prepare_error(alloc::format!("FDT '{name}' contains invalid UTF-8")))?;
        if text.is_empty() {
            return Err(prepare_error(alloc::format!(
                "FDT '{name}' contains an empty string entry"
            )));
        }
        values.push(text);
    }
    Ok(values)
}

fn read_u32_cell_property(
    node: &RawNode<'_>,
    name: &str,
    require_explicit: bool,
) -> Result<Option<u8>, DeviceOperationError> {
    let Some(prop) = unique_raw_property(node, name)? else {
        if require_explicit {
            return Err(prepare_error(alloc::format!(
                "FDT node '{}' is missing '{name}'",
                node.name()
            )));
        }
        return Ok(None);
    };
    let bytes: [u8; 4] = prop
        .data()
        .as_slice()
        .try_into()
        .map_err(|_| prepare_error(alloc::format!("FDT '{name}' property must be 4 bytes")))?;
    let value =
        arm64_image::validate_cell_count(u32::from_be_bytes(bytes)).map_err(prepare_image_error)?;
    Ok(Some(value))
}

fn unique_raw_property<'a>(
    node: &RawNode<'a>,
    name: &str,
) -> Result<Option<RawProperty<'a>>, DeviceOperationError> {
    let mut matches = node.properties().filter(|prop| prop.name() == name);
    let first = matches.next();
    if matches.next().is_some() {
        return Err(prepare_error(alloc::format!(
            "FDT node '{}' has duplicate '{name}' property",
            node.name()
        )));
    }
    Ok(first)
}
