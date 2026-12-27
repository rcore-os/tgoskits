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
