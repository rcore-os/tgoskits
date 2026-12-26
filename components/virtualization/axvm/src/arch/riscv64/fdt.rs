//! RISC-V-specific guest device-tree policy.

use std::{collections::BTreeSet, vec::Vec};

use crate::{AxVmResult, boot::fdt::core};

pub(crate) fn guest_fdt_policy() -> core::GuestFdtPolicy {
    core::GuestFdtPolicy {
        require_host_resources: true,
        patch_runtime: super::capabilities::patch_runtime_fdt,
        patch_provided: super::capabilities::patch_provided_fdt,
        decode_interrupt: super::capabilities::decode_external_source,
        resolve_cpu_index: super::capabilities::resolve_cpu_index,
        host_cpu_count: super::capabilities::host_cpu_count,
        guest_cpu_execution_property,
    }
}

fn guest_cpu_execution_property(name: &str) -> bool {
    core::tree::is_guest_cpu_execution_property(name)
        || matches!(
            name,
            "riscv,isa" | "riscv,isa-base" | "riscv,isa-extensions" | "mmu-type"
        )
}

pub(crate) fn host_fdt_bootarg() -> Option<usize> {
    super::capabilities::host_fdt_bootarg()
}

pub(crate) fn host_phys_to_virt(paddr: ax_memory_addr::PhysAddr) -> ax_memory_addr::VirtAddr {
    super::capabilities::host_phys_to_virt(paddr)
}

pub(super) fn ensure_chosen_from_host(
    guest_dtb: Vec<u8>,
    host_fdt: Option<&fdt_edit::Fdt>,
) -> AxVmResult<Vec<u8>> {
    let Some(host_fdt) = host_fdt else {
        return Ok(guest_dtb);
    };
    let mut guest = core::tree::FdtTree::from_bytes(&guest_dtb)?;
    if guest.inner().get_by_path_id("/chosen").is_some() {
        return Ok(guest.finish());
    }
    let Some(host_chosen) = host_fdt.get_by_path_id("/chosen") else {
        return Ok(guest.finish());
    };
    guest.copy_subtree_from(host_fdt, host_chosen, guest.inner().root_id(), false)?;
    Ok(guest.finish())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GuestVectorProfile {
    Disabled,
    Enabled { register_bytes: usize },
}

impl GuestVectorProfile {
    pub(super) fn select<'host>(
        guest: Option<&[u8]>,
        affinities: impl IntoIterator<Item = usize>,
        mut host_capability: impl FnMut(usize) -> Option<(usize, VectorIsa<'host>)>,
    ) -> AxVmResult<Self> {
        // With no CPU description there is no vector capability to expose.
        let Some(guest) = guest else {
            return Ok(Self::Disabled);
        };
        let tree = core::tree::FdtTree::from_bytes(guest)?;
        let guest = tree.inner();
        let mut required = VectorIsa::default();
        for id in core::tree::cpu_node_ids(guest) {
            if core::node_enabled(guest, id)
                && let Some(node) = guest.node(id)
            {
                let isa = VectorIsa::from_cpu(node);
                required.minimum_bits = required.minimum_bits.max(isa.minimum_bits);
                required.extensions.extend(isa.extensions);
            }
        }
        if required.minimum_bits == 0 && required.extensions.is_empty() {
            return Ok(Self::Disabled);
        }
        let mut register_bytes = None;
        for affinity in affinities {
            if !affinity.is_power_of_two() {
                return Err(crate::AxVmError::invalid_config(
                    "vector vCPUs require fixed single-CPU affinity",
                ));
            }
            let cpu = affinity.trailing_zeros() as usize;
            let Some((bytes, isa)) = host_capability(cpu) else {
                return Err(crate::AxVmError::invalid_config(std::format!(
                    "host CPU {cpu} has no recorded vector capability"
                )));
            };
            if !isa.has_register_isa() {
                return Err(crate::AxVmError::invalid_config(std::format!(
                    "host CPU {cpu} does not advertise a supported vector register ISA"
                )));
            }
            let bits = bytes * u8::BITS as usize;
            if bytes == 0 || bits < required.minimum_bits {
                return Err(crate::AxVmError::invalid_config(std::format!(
                    "guest requires VLEN of at least {} bits; host CPU {cpu} provides {bits} bits",
                    required.minimum_bits,
                )));
            }
            if let Some(name) = required.extensions.iter().find(|name| !isa.supports(name)) {
                return Err(crate::AxVmError::invalid_config(std::format!(
                    "host CPU {cpu} does not advertise guest vector extension {name}"
                )));
            }
            if register_bytes.is_some_and(|selected| selected != bytes) {
                return Err(crate::AxVmError::invalid_config(
                    "RISC-V VM target CPUs have incompatible vector lengths",
                ));
            }
            register_bytes = Some(bytes);
        }
        let register_bytes = register_bytes
            .ok_or_else(|| crate::AxVmError::invalid_config("vector guest has no target CPU"))?;
        Ok(Self::Enabled { register_bytes })
    }
}

#[derive(Default)]
pub(super) struct VectorIsa<'a> {
    minimum_bits: usize,
    extensions: BTreeSet<&'a str>,
}

impl<'a> VectorIsa<'a> {
    pub(super) fn from_cpu(cpu: &'a fdt_edit::Node) -> Self {
        let mut legacy = cpu
            .get_property("riscv,isa")
            .and_then(|p| p.as_str())
            .unwrap_or_default()
            .split('_');
        let base = legacy
            .next()
            .and_then(|isa| {
                isa.strip_prefix("rv64")
                    .or_else(|| isa.strip_prefix("rv32"))
            })
            .unwrap_or_default();
        // The first multi-letter extension may be adjacent to the base.
        let (letters, first_extension) =
            base.split_at(base.find(['s', 'x', 'z']).unwrap_or(base.len()));
        let vector = letters.find('v').map(|index| {
            let suffix = &letters[index + 1..];
            let major = suffix.bytes().take_while(u8::is_ascii_digit).count();
            let minor = if major != 0 {
                suffix[major..].strip_prefix('p').map_or(0, |minor| {
                    1 + minor.bytes().take_while(u8::is_ascii_digit).count()
                })
            } else {
                0
            };
            &letters[index..index + 1 + major + minor]
        });
        let extensions = cpu
            .get_property("riscv,isa-extensions")
            .into_iter()
            .flat_map(|p| p.as_str_iter());

        let mut isa = Self::default();
        for extension in vector
            .into_iter()
            .chain([first_extension])
            .chain(legacy)
            .chain(extensions)
        {
            if let Some(bits) = minimum_vector_bits(extension) {
                isa.minimum_bits = isa.minimum_bits.max(bits);
            } else if vector_extension(extension) {
                isa.extensions.insert(extension);
                if matches!(extension, "v" | "v1" | "v1p0") {
                    isa.minimum_bits = isa.minimum_bits.max(128);
                }
            }
        }
        isa
    }

    fn has_register_isa(&self) -> bool {
        self.extensions
            .iter()
            .any(|name| ratified_vector_base(name).is_some())
    }

    fn supports(&self, extension: &str) -> bool {
        if let Some(required) = ratified_vector_base(extension) {
            return self.extensions.iter().any(|name| {
                ratified_vector_base(name).is_some_and(|provided| {
                    provided == required || implied_vector_bases(provided).contains(&required)
                })
            });
        }

        // Older variants of V do not implement the register-save ABI.
        !extension.starts_with('v') && self.extensions.contains(extension)
    }
}

fn ratified_vector_base(extension: &str) -> Option<&str> {
    let name = extension
        .strip_suffix("1p0")
        .or_else(|| extension.strip_suffix('1'))
        .unwrap_or(extension);
    match name {
        "v" | "zve32x" | "zve32f" | "zve64x" | "zve64f" | "zve64d" => Some(name),
        _ => None,
    }
}

// These are the base vector dependencies in the ratified V specification.
fn implied_vector_bases(extension: &str) -> &[&'static str] {
    match extension {
        "v" => &["zve64d", "zve64f", "zve64x", "zve32f", "zve32x"],
        "zve64d" => &["zve64f", "zve64x", "zve32f", "zve32x"],
        "zve64f" => &["zve64x", "zve32f", "zve32x"],
        "zve64x" | "zve32f" => &["zve32x"],
        _ => &[],
    }
}

fn vector_extension(name: &str) -> bool {
    name.starts_with("zv") || name.starts_with('v')
}

fn minimum_vector_bits(extension: &str) -> Option<usize> {
    let (bits, version) = extension.strip_prefix("zvl")?.split_once('b')?;
    if !version.is_empty()
        && !version
            .splitn(2, 'p')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    bits.parse().ok()
}

/// Validated VS file on the pinned host hart.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GuestImsic {
    pub cpu: usize,
    pub max_id: u32,
}

impl GuestImsic {
    pub(super) fn banks(self) -> usize {
        (self.max_id as usize + 1) / 64
    }
}

pub(crate) fn validate_imsic_host(cpu: usize, bytes: &[u8]) -> AxVmResult<GuestImsic> {
    let error = || {
        crate::AxVmError::invalid_config(
            "virtual AIA requires a supervisor IMSIC with 1 to 4 RV64 guest register banks",
        )
    };
    let host = core::tree::FdtTree::from_bytes(bytes)?;
    let cpu_node = core::tree::cpu_nodes(host.inner())
        .find(|&(id, hart)| {
            core::node_enabled(host.inner(), id)
                && super::capabilities::resolve_cpu_index(hart as usize) == Some(cpu)
        })
        .ok_or_else(error)?
        .0;
    let intc = host
        .inner()
        .node(cpu_node)
        .ok_or_else(error)?
        .children()
        .iter()
        .find(|id| {
            host.inner()
                .node(**id)
                .is_some_and(|n| n.compatibles().any(|c| c == "riscv,cpu-intc"))
        })
        .ok_or_else(error)?;
    let phandle = host.node_phandle(*intc)?.ok_or_else(error)?;
    let id = host
        .inner()
        .iter_node_ids()
        .find(|&id| {
            let Some(node) = host.inner().node(id) else {
                return false;
            };
            core::node_enabled(host.inner(), id)
                && node
                    .compatibles()
                    .any(|c| matches!(c, "riscv,imsics" | "qemu,imsics"))
                && node.get_property("interrupts-extended").is_some_and(|p| {
                    let (pairs, tail) = p.data.as_chunks::<8>();
                    tail.is_empty()
                        && pairs.iter().any(|pair| pair[..4] == phandle.to_be_bytes())
                        && pairs.iter().all(|pair| pair[4..] == 9u32.to_be_bytes())
                })
        })
        .ok_or_else(error)?;
    let node = host.inner().node(id).ok_or_else(error)?;
    let cell = |name: &str| -> AxVmResult<u32> {
        let prop = node.get_property(name).ok_or_else(error)?;
        Ok(u32::from_be_bytes(
            prop.data.as_slice().try_into().map_err(|_| error())?,
        ))
    };
    let supervisor = cell("riscv,num-ids")?;
    // K3 has smaller VS files than its supervisor file. Only an absent
    // override implies the same capacity for both privilege levels.
    let max_id = if node.get_property("riscv,num-guest-ids").is_some() {
        cell("riscv,num-guest-ids")?
    } else {
        supervisor
    };
    if !(1..=7).contains(&cell("riscv,guest-index-bits")?)
        || supervisor > 2047
        || supervisor % 64 != 63
        || max_id > supervisor
        || max_id > 255
        || max_id % 64 != 63
    {
        return Err(error());
    }
    Ok(GuestImsic { cpu, max_id })
}

/// Project the template's single interrupt domain onto a supervisor APLIC
/// and its MSI parent, preserving all assigned source IDs and phandles.
pub(super) fn install_aia(
    max_id: u32,
    bytes: &[u8],
    profile: &crate::machine::GuestPlicProfile,
    config: &axvmconfig::GuestConfig,
    devices: &[crate::boot::fdt::device::ResolvedFdtDevice],
) -> AxVmResult<Vec<u8>> {
    use core::tree::{FdtTree, prop_string};

    use fdt_edit::Property;
    use fdt_raw::RegInfo;
    fn cells(name: &str, values: &[u32]) -> Property {
        let mut prop = Property::new(name, std::vec![]);
        prop.set_u32_ls(values);
        prop
    }
    let bad =
        || crate::AxVmError::invalid_config("invalid single-hart virtual AIA firmware template");
    let mut tree = FdtTree::from_bytes(bytes)?;
    let root = tree.inner().root_id();
    tree.inner_mut()
        .node_mut(root)
        .ok_or_else(bad)?
        .remove_property("axvisor,virtual-aia");
    let aplic = tree
        .inner()
        .get_by_path_id(&profile.node_path)
        .ok_or_else(bad)?;
    tree.node_phandle(aplic)?.ok_or_else(bad)?;
    core::expand_plic_interrupts(&mut tree, aplic, |source| {
        if !(1..=1023).contains(&source) {
            return Err(bad());
        }
        // The template UART uses an active-high level. Configured devices
        // retain the trigger assigned by the device graph.
        Ok(
            match devices
                .iter()
                .flat_map(|device| &device.interrupts)
                .find(|irq| irq.input == source)
                .map(|irq| irq.trigger)
            {
                Some(axdevice_base::InterruptTrigger::EdgeTriggered) => 1,
                _ => 4,
            },
        )
    })?;
    let cpu_intc = {
        let mut cpus = core::tree::cpu_nodes(tree.inner())
            .filter(|&(id, _)| core::node_enabled(tree.inner(), id));
        let (id, _) = cpus.next().ok_or_else(bad)?;
        if cpus.next().is_some() {
            return Err(bad());
        }
        let cpu = tree.inner().node(id).ok_or_else(bad)?;
        // Linux prefers the extension list. A legacy string must not
        // override an explicit list that omits Ssaia.
        let ssaia = if let Some(list) = cpu.get_property("riscv,isa-extensions") {
            list.as_str_iter().any(|ext| ext == "ssaia")
        } else {
            cpu.get_property("riscv,isa")
                .and_then(|p| p.as_str())
                .is_some_and(|isa| {
                    isa.split('_')
                        .any(|ext| matches!(ext, "ssaia" | "ssaia1" | "ssaia1p0"))
                })
        };
        if !ssaia {
            return Err(crate::AxVmError::invalid_config(
                "virtual AIA requires the guest CPU to advertise ssaia",
            ));
        }
        let mut cpu_intcs = tree.inner().iter_node_ids().filter(|id| {
            tree.inner()
                .node(*id)
                .is_some_and(|n| n.compatibles().any(|c| c == "riscv,cpu-intc"))
        });
        let cpu_intc = cpu_intcs.next().ok_or_else(bad)?;
        if cpu_intcs.next().is_some() || !cpu.children().contains(&cpu_intc) {
            return Err(bad());
        }
        cpu_intc
    };
    let intc = tree.node_phandle(cpu_intc)?.ok_or_else(bad)?;
    let msi = tree.allocate_phandle()?;
    let base = profile.base as u64;
    let path = std::format!("/soc/imsics@{:x}", base + 0x4000);
    if tree.inner().get_by_path_id(&path).is_some() {
        return Err(bad());
    }
    let imsic = tree.ensure_path(&path)?;
    for prop in [
        prop_string("compatible", "riscv,imsics"),
        Property::new("interrupt-controller", std::vec![]),
        Property::new("msi-controller", std::vec![]),
        cells("#interrupt-cells", &[0]),
        cells("phandle", &[msi]),
        cells("riscv,num-ids", &[max_id]),
        cells("interrupts-extended", &[intc, 9]),
    ] {
        tree.set_property(imsic, prop)?;
    }
    tree.inner_mut()
        .view_typed_mut(imsic)
        .ok_or_else(bad)?
        .set_regs(&[RegInfo::new(base + 0x4000, Some(4096))]);
    let node = tree.inner_mut().node_mut(aplic).ok_or_else(bad)?;
    node.remove_property("interrupts-extended");
    node.remove_property("riscv,ndev");
    for prop in [
        prop_string("compatible", "riscv,aplic"),
        cells("#interrupt-cells", &[2]),
        cells("riscv,num-sources", &[1023]),
        cells("msi-parent", &[msi]),
    ] {
        tree.set_property(aplic, prop)?;
    }
    tree.inner_mut()
        .view_typed_mut(aplic)
        .ok_or_else(bad)?
        .set_regs(&[RegInfo::new(base, Some(0x4000))]);
    // Rename last: fdt-edit caches child names until serialization.
    let name = std::format!("aplic@{base:x}");
    let parent = tree.inner().parent_of(aplic).ok_or_else(bad)?;
    if tree
        .inner()
        .node(parent)
        .ok_or_else(bad)?
        .get_child(&name)
        .is_some_and(|id| id != aplic)
    {
        return Err(bad());
    }
    let old = tree.inner().path_of(aplic);
    tree.inner_mut().node_mut(aplic).ok_or_else(bad)?.name = name;
    let new = tree.inner().path_of(aplic);
    rewrite_controller_paths(&mut tree, &old, &new)?;
    core::validate_runtime(tree.inner(), config)?;
    tree.validate_phandles()?;
    Ok(tree.finish())
}

// Aliases and overlay symbols store absolute paths instead of phandles.
fn rewrite_controller_paths(tree: &mut core::tree::FdtTree, old: &str, new: &str) -> AxVmResult {
    for path in ["/aliases", "/__symbols__"] {
        let Some(node) = tree.inner().get_by_path(path) else {
            continue;
        };
        let id = node.id();
        let updates = node
            .as_node()
            .properties()
            .iter()
            .filter_map(|property| {
                let suffix = property.as_str()?.strip_prefix(old)?;
                if !suffix.is_empty() && !suffix.starts_with('/') {
                    return None;
                }
                Some(core::tree::prop_string(
                    property.name(),
                    &std::format!("{new}{suffix}"),
                ))
            })
            .collect::<Vec<_>>();
        for property in updates {
            tree.set_property(id, property)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cpu_tree(property: &str, value: &str) -> Vec<u8> {
        let mut tree = core::tree::FdtTree::new();
        let cpu = tree.ensure_path("/cpus/cpu@8").unwrap();
        tree.set_property(cpu, core::tree::prop_string(property, value))
            .unwrap();
        tree.finish()
    }

    #[test]
    fn guest_vector_profile_follows_guest_isa_then_validates_target_cpus() {
        for (property, value) in [
            ("riscv,isa", "rv64imafdc_svpbmt"),
            ("riscv,isa-extensions", "i\0m\0svpbmt"),
        ] {
            let guest = cpu_tree(property, value);
            assert_eq!(
                GuestVectorProfile::select(Some(&guest), [3, 4], |_| panic!("queried host ISA"))
                    .unwrap(),
                GuestVectorProfile::Disabled
            );
        }
        assert_eq!(
            GuestVectorProfile::select(None, [3], |_| panic!("queried host ISA")).unwrap(),
            GuestVectorProfile::Disabled
        );
        let host_bytes = cpu_tree("riscv,isa-extensions", "i\0m\0v");
        let host = core::tree::FdtTree::from_bytes(&host_bytes).unwrap();
        let host_cpu = host.inner().get_by_path_id("/cpus/cpu@8").unwrap();
        let capability = |bytes| {
            Some((
                bytes,
                VectorIsa::from_cpu(host.inner().node(host_cpu).unwrap()),
            ))
        };

        for (property, value, vlenb) in [
            ("riscv,isa", "rv64imafdcv_zicsr", 16),
            ("riscv,isa", "rv64imafdc_v_zicsr", 16),
            ("riscv,isa", "rv64imafdcv_zvl256b", 32),
            ("riscv,isa", "rv64imafdcv1p0zvl256b1p0", 32),
            ("riscv,isa-extensions", "i\0m\0v", 16),
            ("riscv,isa-extensions", "i\0zve32x", 16),
            ("riscv,isa-extensions", "i\0v\0zvl128b", 16),
            ("riscv,isa-extensions", "i\0v\0zvl128b\0zvl512b", 64),
        ] {
            let guest = cpu_tree(property, value);
            let select = |masks, lengths: [usize; 2]| {
                GuestVectorProfile::select(Some(&guest), masks, |cpu| capability(lengths[cpu]))
            };
            assert_eq!(
                select([1, 2], [vlenb, vlenb]).unwrap(),
                GuestVectorProfile::Enabled {
                    register_bytes: vlenb
                }
            );
            assert!(select([1, 2], [vlenb, 0]).is_err());
            assert!(select([1, 2], [vlenb, vlenb * 2]).is_err());
            assert!(select([1, 3], [vlenb, vlenb]).is_err());
            if vlenb > 16 {
                assert!(select([1, 2], [vlenb / 2; 2]).is_err());
            }
        }
        let embedded_bytes = cpu_tree("riscv,isa-extensions", "i\0zve64d");
        let embedded = core::tree::FdtTree::from_bytes(&embedded_bytes).unwrap();
        let embedded_cpu = embedded.inner().get_by_path_id("/cpus/cpu@8").unwrap();
        let guest = cpu_tree("riscv,isa-extensions", "i\0zve32x");
        assert_eq!(
            GuestVectorProfile::select(Some(&guest), [1], |_| {
                Some((
                    16,
                    VectorIsa::from_cpu(embedded.inner().node(embedded_cpu).unwrap()),
                ))
            })
            .unwrap(),
            GuestVectorProfile::Enabled { register_bytes: 16 }
        );

        let legacy_bytes = cpu_tree("riscv,isa", "rv64imafdcv0p7");
        let legacy = core::tree::FdtTree::from_bytes(&legacy_bytes).unwrap();
        let legacy_cpu = legacy.inner().get_by_path_id("/cpus/cpu@8").unwrap();
        let guest = cpu_tree("riscv,isa-extensions", "i\0zvl128b");
        assert!(
            GuestVectorProfile::select(Some(&guest), [1], |_| {
                Some((
                    16,
                    VectorIsa::from_cpu(legacy.inner().node(legacy_cpu).unwrap()),
                ))
            })
            .is_err()
        );

        let guest = cpu_tree("riscv,isa-extensions", "i\0v\0zvkn");
        // Equal widths cannot substitute for a missing named extension.
        assert!(GuestVectorProfile::select(Some(&guest), [1, 2], |_| capability(16)).is_err());
    }
}
