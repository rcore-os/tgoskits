//! Device admission for the direct-FDT, single-CPU QEMU virt machines.
//!
//! The PCI evidence comes from the actual boot walk, not a scan of a guessed
//! ECAM window. A root port is itself a second bus and is not part of this
//! profile. Neither machine supports device hotplug across this transaction.

use rdrive::{
    DeviceId, Fdt,
    probe::{fdt::NodeType, pci::sole_direct_endpoint},
};

use super::direct_dma::{empty_virtio_bus, is_enabled};

pub(crate) fn root_device(fdt: &Fdt) -> Option<DeviceId> {
    let mut host = None;
    let mut cpu = false;
    let mut interrupt_controller = false;
    let mut platform_bus = false;
    for node in fdt.all_nodes() {
        let raw = node.as_node();
        if raw.get_property("linux,uefi-system-table").is_some() {
            return None;
        }
        let Some(parent) = node.parent() else {
            // The machine identity is checked with the built-in slot layout.
            continue;
        };
        let mut compatibles = raw.compatibles();
        let Some(first) = compatibles.next() else {
            // Structural nodes (including CPU maps) are not devices. Only RAM
            // and firmware reservations may describe an untyped register range.
            if raw.get_property("compatible").is_some()
                || raw.get_property("interrupts").is_some()
                || raw.get_property("interrupts-extended").is_some()
                || (raw.get_property("reg").is_some()
                    && raw.device_type() != Some("memory")
                    && parent.name() != "reserved-memory")
            {
                return None;
            }
            continue;
        };
        if !known_binding(first) || !compatibles.all(known_binding) {
            return None;
        }
        if raw.device_type() == Some("cpu") {
            if cpu || !is_enabled(node) {
                return None;
            }
            cpu = true;
        } else if first == "pci-host-ecam-generic" {
            let NodeType::Pci(pci) = node else {
                return None;
            };
            let buses = pci.bus_range()?;
            if host.replace(node.id()).is_some()
                || !is_enabled(node)
                || buses.start != 0
                || buses.end > u32::from(u8::MAX)
                || pci.regs().len() != 1
                || raw.get_property("iommu-map").is_some()
            {
                return None;
            }
        } else if matches!(node, NodeType::Pci(_)) {
            return None;
        } else if first == "qemu,platform" {
            if platform_bus || parent.parent().is_some() {
                return None;
            }
            platform_bus = true;
        } else if first == "simple-bus" {
            // Only RISC-V virt has a SoC bus in addition to the platform bus.
            if !cfg!(target_arch = "riscv64") || node.name() != "soc" || parent.parent().is_some() {
                return None;
            }
        } else if raw.compatibles().any(|kind| kind == INTERRUPT_CONTROLLER) {
            if interrupt_controller || !is_enabled(node) {
                return None;
            }
            interrupt_controller = true;
        }
    }
    if !cpu || !interrupt_controller {
        return None;
    }
    let pci = sole_direct_endpoint(host?)?;
    // QEMU's GPEX host and emulated NVM Express controller. PCI class alone
    // does not identify the emulation whose shutdown behavior is supported.
    if pci.host.id != (0x1b36, 0x0008)
        || pci.endpoint.id != (0x1b36, 0x0010)
        || pci.endpoint.class != [0x01, 0x08, 0x02]
        || !empty_virtio_bus(fdt)
    {
        return None;
    }
    Some(pci.device)
}

// Fixed facilities emitted by QEMU's hw/{arm,riscv}/virt.c. Unknown bindings
// may own DMA even if no driver matched. GICv2 has no LPIs; GICv3, ITS, AIA
// and IOMMUs are deliberately not admitted.
fn known_binding(kind: &str) -> bool {
    matches!(
        kind,
        "pci-host-ecam-generic"
            | "virtio,mmio"
            | "qemu,fw-cfg-mmio"
            | "qemu,platform"
            | "simple-bus"
            | "cfi-flash"
    ) || ARCH_BINDINGS.contains(&kind)
}

cfg_select! {
    target_arch = "aarch64" => {
        const INTERRUPT_CONTROLLER: &str = "arm,cortex-a15-gic";
        const ARCH_BINDINGS: &[&str] = &[
            INTERRUPT_CONTROLLER,
            "arm,gic-v2m-frame",
            "arm,cortex-a53",
            "arm,psci-1.0",
            "arm,psci-0.2",
            "arm,psci",
            "arm,armv8-timer",
            "arm,armv7-timer",
            "arm,armv8-pmuv3",
            "arm,pl011",
            "arm,pl031",
            "arm,pl061",
            "arm,primecell",
            "gpio-keys",
            "fixed-clock",
            "cache",
        ];
    }
    target_arch = "riscv64" => {
        const INTERRUPT_CONTROLLER: &str = "riscv,plic0";
        const ARCH_BINDINGS: &[&str] = &[
            INTERRUPT_CONTROLLER,
            "sifive,plic-1.0.0",
            "riscv",
            "riscv,cpu-intc",
            "riscv,pmu",
            "sifive,clint0",
            "riscv,clint0",
            "sifive,test1",
            "sifive,test0",
            "syscon",
            "syscon-reboot",
            "syscon-poweroff",
            "google,goldfish-rtc",
            "ns16550a",
        ];
    }
}
