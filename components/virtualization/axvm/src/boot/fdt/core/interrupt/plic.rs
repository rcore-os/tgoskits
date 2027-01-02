//! RISC-V PLIC firmware parsing and guest register installation.

use fdt_edit::{Fdt, NodeId};
use fdt_raw::RegInfo;

use super::{super::tree::FdtTree, phandle, phandle::prop_u32};
use crate::{AxVmResult, ax_err_type, machine::GuestPlicProfile};

/// Reads the host PLIC register window and firmware identity.
pub(crate) fn host_plic_profile(fdt: &Fdt) -> AxVmResult<Option<GuestPlicProfile>> {
    // Virtual firmware can reuse a host register window without assigning
    // a physical line. Passthrough additionally requires a unique controller.
    let Some(controller) = controllers(fdt).next() else {
        return Ok(None);
    };
    let view = fdt
        .view_typed(controller)
        .ok_or_else(|| ax_err_type!(InvalidData, "host PLIC node is missing"))?;
    let reg = view
        .regs()
        .into_iter()
        .next()
        .ok_or_else(|| ax_err_type!(InvalidData, "host PLIC node has no register range"))?;
    let (base, length) = checked_reg(&reg)?;
    let node = view.as_node();

    Ok(Some(GuestPlicProfile {
        node_path: fdt.path_of(controller),
        node_phandle: super::super::tree::checked_node_phandle(node)?,
        base,
        length,
    }))
}

pub(super) fn install_registers(tree: &mut FdtTree, profile: &GuestPlicProfile) -> AxVmResult {
    let controller = guest_controller(tree.inner())?;
    tree.inner_mut()
        .view_typed_mut(controller)
        .ok_or_else(|| ax_err_type!(InvalidData, "guest PLIC node is missing"))?
        .set_regs(&[RegInfo::new(
            profile.base as u64,
            Some(profile.length as u64),
        )]);
    tree.set_property(controller, prop_u32("#interrupt-cells", 1))?;
    phandle::install(tree, controller, profile.node_phandle)?;
    Ok(())
}

fn checked_reg(reg: &fdt_edit::RegFixed) -> AxVmResult<(usize, usize)> {
    let base = usize::try_from(reg.address)
        .map_err(|_| ax_err_type!(InvalidData, "host PLIC address does not fit usize"))?;
    let length = reg
        .size
        .ok_or_else(|| ax_err_type!(InvalidData, "host PLIC range has no size"))
        .and_then(|length| {
            usize::try_from(length)
                .map_err(|_| ax_err_type!(InvalidData, "host PLIC range size does not fit usize"))
        })?;
    if length == 0 {
        return Err(ax_err_type!(InvalidData, "host PLIC range is empty"));
    }
    Ok((base, length))
}

fn controllers(fdt: &Fdt) -> impl Iterator<Item = NodeId> + '_ {
    fdt.iter_node_ids().filter(|&id| {
        super::super::device::node_enabled(fdt, id)
            && fdt.node(id).is_some_and(|node| {
                node.get_property("interrupt-controller").is_some()
                    && node.compatibles().any(is_supported)
            })
    })
}

pub(crate) fn guest_controller(fdt: &Fdt) -> AxVmResult<NodeId> {
    let mut candidates = controllers(fdt);
    let id = candidates
        .next()
        .ok_or_else(|| ax_err_type!(InvalidData, "guest FDT has no enabled PLIC controller"))?;
    if candidates.next().is_some() {
        return Err(ax_err_type!(
            Unsupported,
            "multiple guest PLICs cannot share one passthrough domain"
        ));
    }
    Ok(id)
}

pub(super) fn is_supported(compatible: &str) -> bool {
    matches!(
        compatible,
        "riscv,plic0" | "sifive,plic-1.0.0" | "starfive,jh7110-plic"
    )
}
