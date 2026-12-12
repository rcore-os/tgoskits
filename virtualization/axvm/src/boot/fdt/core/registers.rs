//! Checked translation of register windows into the root address space.

use core::ops::Range;

use fdt_edit::{Fdt, Node, NodeId, Property};

use crate::{AxVmError, AxVmResult};

/// Returns CPU-addressable register windows, not bus-local identifiers.
/// A missing `ranges` property means that a non-root bus has no CPU mapping;
/// an empty property is an identity mapping. A physical device assignment
/// requires every declared MMIO span to have a CPU mapping.
pub(super) fn cpu_registers(
    fdt: &Fdt,
    node_id: NodeId,
    require_mapping: bool,
) -> AxVmResult<Vec<Range<u64>>> {
    let node = fdt.node(node_id).expect("node originates from this FDT");
    let Some(reg) = node.get_property("reg") else {
        return Ok(Vec::new());
    };
    let Some(parent_id) = fdt.parent_of(node_id) else {
        return Ok(Vec::new());
    };
    let parent = fdt.node(parent_id).expect("FDT parent exists");
    let size_cells = parent.size_cells().unwrap_or(1);
    if size_cells == 0 {
        // CPU, I2C, and similar bus-local identifiers are not MMIO windows.
        return Ok(Vec::new());
    }
    let cells = [parent.address_cells().unwrap_or(2), size_cells];
    let mut registers = Vec::new();
    for [address, size] in entries(reg, cells)? {
        if size == 0 {
            continue;
        }
        if let Some(range) = cpu_window(fdt, node_id, address, size, require_mapping)? {
            registers.push(range);
        }
    }
    Ok(registers)
}

/// Translates a window expressed in the parent bus address space.
pub(super) fn cpu_window(
    fdt: &Fdt,
    node_id: NodeId,
    address: u64,
    size: u64,
    require_mapping: bool,
) -> AxVmResult<Option<Range<u64>>> {
    let range = checked_range(address, size)?;
    let translated = match fdt.parent_of(node_id) {
        Some(bus_id) => translate(fdt, bus_id, range)?,
        None => Some(range),
    };
    if require_mapping && translated.is_none() {
        return Err(AxVmError::invalid_config(format!(
            "FDT window {address:#x} length {size:#x} for {} has no CPU mapping",
            fdt.path_of(node_id)
        )));
    }
    Ok(translated)
}

fn translate(
    fdt: &Fdt,
    mut bus_id: NodeId,
    mut range: Range<u64>,
) -> AxVmResult<Option<Range<u64>>> {
    while let Some(parent_id) = fdt.parent_of(bus_id) {
        let bus = fdt.node(bus_id).expect("FDT bus exists");
        let parent = fdt.node(parent_id).expect("FDT parent exists");
        let Some(ranges) = bus.get_property("ranges") else {
            return Ok(None);
        };
        if !ranges.data.is_empty() {
            range = translate_bus(bus, parent, ranges, range)?;
        }
        bus_id = parent_id;
    }
    Ok(Some(range))
}

fn translate_bus(
    bus: &Node,
    parent: &Node,
    ranges: &Property,
    range: Range<u64>,
) -> AxVmResult<Range<u64>> {
    let cells = [
        bus.address_cells().unwrap_or(2),
        parent.address_cells().unwrap_or(2),
        bus.size_cells().unwrap_or(1),
    ];
    let mut translated = None;
    for [child, parent, length] in entries(ranges, cells)? {
        let window = checked_range(child, length)?;
        checked_range(parent, length)?;
        if window.is_empty() || window.end <= range.start || range.end <= window.start {
            continue;
        }
        // Every byte must resolve through the same unique bus window.
        if translated.is_some() || window.start > range.start || window.end < range.end {
            return Err(AxVmError::invalid_config("ambiguous FDT ranges mapping"));
        }
        let start = parent.checked_add(range.start - child).ok_or_else(|| {
            AxVmError::invalid_config("FDT translated register address overflows")
        })?;
        translated = Some(checked_range(start, range.end - range.start)?);
    }
    translated.ok_or_else(|| {
        AxVmError::invalid_config("FDT register window is not contained in one ranges mapping")
    })
}

fn checked_range(start: u64, size: u64) -> AxVmResult<Range<u64>> {
    let end = start
        .checked_add(size)
        .ok_or_else(|| AxVmError::invalid_config("FDT register or ranges window overflows"))?;
    Ok(start..end)
}

/// Validate geometry and complete tuples before reading so malformed properties
/// cannot silently truncate the conflict check or overflow a cell accumulator.
fn entries<const N: usize>(property: &Property, cells: [u32; N]) -> AxVmResult<Vec<[u64; N]>> {
    if cells.iter().any(|count| !matches!(count, 1 | 2)) {
        return Err(AxVmError::invalid_config(format!(
            "unsupported FDT cell geometry for {}",
            property.name()
        )));
    }
    let stride = cells.iter().map(|count| *count as usize * 4).sum::<usize>();
    if !property.data.len().is_multiple_of(stride) {
        return Err(AxVmError::invalid_config(format!(
            "incomplete FDT {} tuple",
            property.name()
        )));
    }
    let mut reader = property.as_reader();
    let mut result = Vec::new();
    for _ in 0..property.data.len() / stride {
        result.push(cells.map(|count| {
            reader
                .read_cells(count as usize)
                .expect("complete validated tuple")
        }));
    }
    Ok(result)
}
