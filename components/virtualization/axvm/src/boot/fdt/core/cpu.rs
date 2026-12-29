//! CPU execution identity projected into an independent AArch64 guest tree.

use std::vec::Vec;

use fdt_edit::Fdt;

use super::tree::{cpu_node_ids, cpu_nodes};
use crate::{AxVmResult, ax_err_type};

pub(crate) fn project_cpus(
    fdt: &Fdt,
    host_fdt: &Fdt,
    crate_config: &axvmconfig::GuestConfig,
) -> AxVmResult<Vec<u8>> {
    let phys_cpu_ids = crate_config
        .base
        .phys_cpu_ids
        .as_deref()
        .ok_or_else(|| ax_err_type!(InvalidInput, "phys_cpu_ids is missing"))?;
    let mut tree = super::tree::FdtTree::from_fdt(fdt.clone());
    tree.validate_phandles()?;
    tree.inner_mut().remove_by_path("/cpus");

    // Project CPU execution identity only. Host DVFS, supplies, idle states
    // and cache providers are not guest resource assignments.
    let selected = cpu_nodes(host_fdt)
        .filter(|(_, address)| usize::try_from(*address).is_ok_and(|id| phys_cpu_ids.contains(&id)))
        .map(|(id, _)| id)
        .collect::<std::collections::BTreeSet<_>>();
    let mut source = super::tree::FdtTree::clone_filtered(host_fdt, |id, path, _| {
        path == "/cpus" || selected.contains(&id)
    })?;
    let guest_cpu_execution_property =
        super::selected_guest_fdt_policy().guest_cpu_execution_property;
    let mut nodes = cpu_node_ids(source.inner()).collect::<Vec<_>>();
    nodes.extend(source.inner().get_by_path_id("/cpus"));
    for id in nodes {
        let node = source.inner_mut().node_mut(id).unwrap();
        let removed = node
            .properties()
            .iter()
            .filter(|property| !guest_cpu_execution_property(property.name()))
            .map(|property| std::string::String::from(property.name()))
            .collect::<Vec<_>>();
        for name in removed {
            node.remove_property(&name);
        }
    }
    let source_cpus = cpu_nodes(source.inner()).collect::<Vec<_>>();
    if let Some(cpus) = source.inner().get_by_path_id("/cpus") {
        for name in ["phandle", "linux,phandle"] {
            source
                .inner_mut()
                .node_mut(cpus)
                .unwrap()
                .remove_property(name);
        }
    }
    let guest_cpus = cpu_nodes(fdt).collect::<Vec<_>>();
    let mut used = super::references::phandle_index(fdt)?
        .into_keys()
        .collect::<std::collections::BTreeSet<_>>();
    for &(id, address) in &source_cpus {
        let existing = guest_cpus
            .iter()
            .find(|(_, guest_address)| *guest_address == address)
            .or_else(|| (source_cpus.len() == 1 && guest_cpus.len() == 1).then(|| &guest_cpus[0]));
        if existing.is_none() && !guest_cpus.is_empty() {
            return Err(ax_err_type!(
                InvalidData,
                std::format!(
                    "cannot bind host CPU {address:#x} to an explicit guest CPU; matching \
                     hardware identity or a unique single-CPU role is required"
                )
            ));
        }
        let existing_handle = existing
            .map(|(id, _)| super::tree::checked_node_phandle(fdt.node(*id).unwrap()))
            .transpose()?
            .flatten();
        let handle = match existing_handle {
            Some(handle) => handle,
            None => {
                let mut handle = 1_u32;
                while used.contains(&handle) {
                    handle = handle
                        .checked_add(1)
                        .ok_or_else(|| ax_err_type!(InvalidData, "CPU phandle space exhausted"))?;
                }
                if handle == u32::MAX {
                    return Err(ax_err_type!(InvalidData, "CPU phandle space exhausted"));
                }
                used.insert(handle);
                handle
            }
        };
        for name in ["phandle", "linux,phandle"] {
            let mut property = fdt_edit::Property::new(name, Vec::new());
            property.set_u32_ls(&[handle]);
            source.set_property(id, property)?;
        }
    }
    // The source root is not imported and must not share a guest-assigned CPU identity.
    let root = source.inner().root_id();
    for name in ["phandle", "linux,phandle"] {
        source
            .inner_mut()
            .node_mut(root)
            .unwrap()
            .remove_property(name);
    }
    if let Some(host_cpus_id) = source.inner().get_by_path_id("/cpus") {
        tree.copy_subtree_from(source.inner(), host_cpus_id, tree.inner().root_id(), true)?;
    }
    super::create::prune_cpu_references(fdt, &mut tree)?;

    Ok(tree.finish())
}

#[cfg(test)]
mod tests {
    use fdt_edit::Property;
    use fdt_raw::RegInfo;

    use super::{super::tree::FdtTree, *};

    fn property(name: &str, value: u32) -> Property {
        let mut property = Property::new(name, Vec::new());
        property.set_u32_ls(&[value]);
        property
    }

    #[test]
    fn projected_cpu_preserves_guest_identity_without_host_power_dependencies() {
        let host = Fdt::from_bytes(include_bytes!(
            "../../../../../../../platforms/axplat-dyn/boards/orangepi-5-plus/hardware/\
             orangepi-5-plus.dtb"
        ))
        .unwrap();
        let mut guest = FdtTree::new();
        let cpus = guest.ensure_path("/cpus").unwrap();
        guest
            .set_property(cpus, property("#address-cells", 2))
            .unwrap();
        guest
            .set_property(cpus, property("#size-cells", 0))
            .unwrap();
        let cpu = guest.ensure_path("/cpus/cpu@0").unwrap();
        guest.set_property(cpu, property("phandle", 7)).unwrap();
        guest
            .set_property(cpu, property("#cooling-cells", 2))
            .unwrap();
        guest
            .inner_mut()
            .view_typed_mut(cpu)
            .unwrap()
            .set_regs(&[RegInfo::new(0, None)]);
        let consumer = guest.ensure_path("/consumer").unwrap();
        guest.set_property(consumer, property("cpu", 7)).unwrap();
        let unrelated = guest.ensure_path("/unrelated").unwrap();
        guest
            .set_property(unrelated, property("phandle", 1))
            .unwrap();
        let fan = guest.ensure_path("/fan").unwrap();
        guest.set_property(fan, property("phandle", 8)).unwrap();
        guest
            .set_property(fan, property("#cooling-cells", 2))
            .unwrap();
        for (path, cells) in [
            ("/thermal-zones/zone/cooling-maps/cpu", &[7, 0, 10][..]),
            (
                "/thermal-zones/zone/cooling-maps/mixed",
                &[7, 0, 10, 8, 7, 10][..],
            ),
        ] {
            let map = guest.ensure_path(path).unwrap();
            let mut cooling = Property::new("cooling-device", Vec::new());
            cooling.set_u32_ls(cells);
            guest.set_property(map, cooling).unwrap();
        }
        let mut config = axvmconfig::GuestConfig::default();
        config.base.phys_cpu_ids = Some(std::vec![0x400]);
        config.base.cpu_num = 1;
        let bytes = project_cpus(guest.inner(), &host, &config).unwrap();
        let projected = Fdt::from_bytes(&bytes).unwrap();
        let cpu = projected.get_by_phandle(7.into()).unwrap();
        assert_eq!(cpu.path(), "/cpus/cpu@400");
        assert!(cpu.as_node().get_property("cpu-supply").is_none());
        assert!(cpu.as_node().get_property("operating-points-v2").is_none());
        assert_eq!(
            projected.get_by_phandle(1.into()).unwrap().path(),
            "/unrelated"
        );
        assert!(projected.get_by_path_id("/cpus/cpu-map").is_none());
        assert!(
            projected
                .get_by_path_id("/thermal-zones/zone/cooling-maps/cpu")
                .is_none()
        );
        let mixed = projected
            .get_by_path("/thermal-zones/zone/cooling-maps/mixed")
            .unwrap();
        assert_eq!(
            mixed
                .as_node()
                .get_property("cooling-device")
                .unwrap()
                .get_u32_iter()
                .collect::<Vec<_>>(),
            [8, 7, 10]
        );
        // Consumers must still be accepted by resource discovery after CPU projection.
        super::super::device::find_all_passthrough_devices_from_paths(
            &["/".into()],
            &[],
            &projected,
        )
        .unwrap();
    }
}
