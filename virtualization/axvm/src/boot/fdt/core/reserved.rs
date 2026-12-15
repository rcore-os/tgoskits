//! Reservations describe guest memory; they never authorize host mappings.

use std::vec::Vec;

use fdt_edit::Fdt;

use super::{
    device::{node_enabled, selector_includes_path},
    disabled,
    tree::FdtTree,
};
use crate::{AxVmResult, VMMemoryRegion, ax_err_type};

/// Validate syntax before allocation. Identity placement has no GPA yet.
pub(super) fn validate(fdt: &Fdt) -> AxVmResult {
    visit_static_ranges(fdt, |_, _, _| {})
}

/// Guest drivers can access a reservation by its firmware address directly.
/// Keep a static node only if all its ranges belong to granted guest RAM.
/// Dynamic reservations have no fixed address and are placed by the guest.
pub(super) fn retain_backed(tree: &mut FdtTree, memory: &[VMMemoryRegion]) -> AxVmResult {
    let mut regions = memory
        .iter()
        .map(|region| checked_range(region.gpa.as_usize() as u64, region.size() as u64))
        .collect::<AxVmResult<Vec<_>>>()?;
    regions.sort_unstable();
    let mut excluded = Vec::new();
    let fdt = tree.inner();
    visit_static_ranges(fdt, |id, start, end| {
        let mut covered = start;
        for &(base, limit) in &regions {
            if base <= covered && covered < limit {
                covered = limit;
            }
        }
        if covered < end {
            let path = fdt.path_of(id);
            info!("omitting {path}: [{start:#x}, {end:#x}) is outside guest RAM");
            excluded.push(path);
        }
    })?;
    if excluded.is_empty() {
        return Ok(());
    }
    disabled::remove_matching(tree, |path| {
        excluded
            .iter()
            .any(|root| selector_includes_path(root, path))
    })
}

fn checked_range(base: u64, size: u64) -> AxVmResult<(u64, u64)> {
    base.checked_add(size)
        .map(|end| (base, end))
        .ok_or_else(|| ax_err_type!(InvalidData, "firmware memory range overflows"))
}

fn visit_static_ranges(fdt: &Fdt, mut visit: impl FnMut(fdt_edit::NodeId, u64, u64)) -> AxVmResult {
    let Some(reserved) = fdt.get_by_path_id("/reserved-memory") else {
        return Ok(());
    };
    if !node_enabled(fdt, reserved) {
        return Ok(());
    }
    let parent = fdt.node(reserved).unwrap();
    if parent
        .get_property("ranges")
        .is_some_and(|p| !p.data.is_empty())
    {
        return Err(ax_err_type!(
            Unsupported,
            "reserved-memory address translation is unsupported"
        ));
    }
    let count = |name| -> AxVmResult<usize> {
        parent
            .get_property(name)
            .filter(|p| p.data.len() == 4)
            .and_then(|p| p.get_u32())
            .filter(|n| matches!(n, 1 | 2))
            .map(|n| n as usize)
            .ok_or_else(|| {
                ax_err_type!(
                    InvalidData,
                    "reserved-memory requires valid address/size cells"
                )
            })
    };
    let address_cells = count("#address-cells")?;
    let size_cells = count("#size-cells")?;
    for &id in parent.children() {
        if !node_enabled(fdt, id) {
            continue;
        }
        let node = fdt.node(id).unwrap();
        let Some(reg) = node.get_property("reg") else {
            // Dynamic reservations are allocated by the guest from its own RAM.
            continue;
        };
        let stride = (address_cells + size_cells) * 4;
        if reg.data.is_empty() || !reg.data.len().is_multiple_of(stride) {
            return Err(ax_err_type!(
                InvalidData,
                std::format!("malformed reserved-memory reg at {}", fdt.path_of(id))
            ));
        }
        let cells = reg.get_u32_iter().collect::<Vec<_>>();
        for tuple in cells.chunks_exact(address_cells + size_cells) {
            let number =
                |cells: &[u32]| cells.iter().fold(0u64, |n, &cell| (n << 32) | cell as u64);
            let (start, end) = checked_range(
                number(&tuple[..address_cells]),
                number(&tuple[address_cells..]),
            )?;
            visit(id, start, end);
        }
    }
    Ok(())
}
