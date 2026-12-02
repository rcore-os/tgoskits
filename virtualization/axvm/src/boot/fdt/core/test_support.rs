//! Target-matched interrupt bindings for shared FDT function tests.

use std::{vec, vec::Vec};

use fdt_edit::{Node, Property};
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
use fdt_raw::RegInfo;

#[derive(Clone, Copy)]
pub(super) enum InterruptBinding {
    GicSpi,
    Plic,
}

// Non-FDT test targets use the direct-source fallback in guest_fdt_policy().
pub(super) const TEST_INTERRUPTS: InterruptBinding = if cfg!(target_arch = "aarch64") {
    InterruptBinding::GicSpi
} else {
    InterruptBinding::Plic
};

impl InterruptBinding {
    pub(super) fn controller_node(self, name: &str, phandle: u32) -> Node {
        let (compatible, cells) = match self {
            Self::GicSpi => ("arm,gic-v3", 3),
            Self::Plic => ("riscv,plic0", 1),
        };
        let mut node = Node::new(name);
        node.set_property(Property::new("interrupt-controller", Vec::new()));
        node.set_property(super::tree::prop_string("compatible", compatible));
        for (name, value) in [("#interrupt-cells", cells), ("phandle", phandle)] {
            let mut property = Property::new(name, Vec::new());
            property.set_u32_ls(&[value]);
            node.set_property(property);
        }
        node
    }

    pub(super) fn specifier(self, source: u32) -> Vec<u32> {
        match self {
            Self::GicSpi => vec![0, source, 4],
            Self::Plic => vec![source],
        }
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    pub(super) fn controller_registers(self) -> Vec<RegInfo> {
        match self {
            Self::GicSpi => vec![
                RegInfo::new(0x0800_0000, Some(0x1_0000)),
                RegInfo::new(0x080a_0000, Some(0xf6_0000)),
            ],
            Self::Plic => vec![RegInfo::new(0x0c00_0000, Some(0x0400_0000))],
        }
    }
}
