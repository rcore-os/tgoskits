use some_serial::ns16550;

use super::resource::{Bus, find_enabled_node, translate_resource};
#[cfg(any(not(any(target_arch = "riscv32", target_arch = "riscv64")), test))]
use crate::console::EarlyUartInitError;
use crate::console::{MmioUart, UartKind};

#[cfg(any(not(any(target_arch = "riscv32", target_arch = "riscv64")), test))]
pub(crate) fn stdout_registers(
    fdt: &fdt_raw::Fdt<'_>,
) -> Option<Result<MmioUart, EarlyUartInitError>> {
    let chosen = fdt.chosen()?;
    let property = chosen
        .find_property("stdout-path")
        .or_else(|| chosen.find_property("linux,stdout-path"))?;
    Some(
        property
            .as_str()
            .and_then(|path| resolve_stdout_uart(fdt, split_stdout_options(path)))
            .ok_or(EarlyUartInitError::InvalidDtbStdout),
    )
}

#[cfg(any(not(any(target_arch = "riscv32", target_arch = "riscv64")), test))]
fn resolve_stdout_uart(fdt: &fdt_raw::Fdt<'_>, stdout: &str) -> Option<MmioUart> {
    let stdout = if stdout.starts_with('/') {
        stdout
    } else {
        fdt.find_by_path("/aliases")?.find_property_str(stdout)?
    };
    let components = stdout.strip_prefix('/')?.split('/');
    find_enabled_node(fdt, |node, buses| {
        if !buses
            .iter()
            .skip(1)
            .map(|bus| bus.name)
            .chain(core::iter::once(node.name()))
            .eq(components.clone())
        {
            return None;
        }
        translated_uart(node, buses)
    })
}

fn uart_kind(node: &fdt_raw::Node<'_>) -> Option<UartKind> {
    let compatible = node.compatibles().find(|compatible| {
        matches!(
            *compatible,
            "arm,pl011"
                | "snps,dw-apb-uart"
                | "spacemit,k1-uart"
                | "spacemit,k3-uart"
                | "intel,xscale-uart"
                | "ns16550a"
                | "ns16550"
        )
    })?;
    if compatible == "arm,pl011" {
        return Some(UartKind::Pl011);
    }
    // A generic fallback compatible may precede the XScale one.
    let variant = if node.compatibles().any(|compatible| {
        matches!(
            compatible,
            "spacemit,k1-uart" | "spacemit,k3-uart" | "intel,xscale-uart"
        )
    }) {
        ns16550::UartVariant::XScale
    } else {
        ns16550::UartVariant::Standard
    };
    let layout = ns16550_register_layout(node, variant)?;
    Some(UartKind::Ns16550 { layout, variant })
}

/// A command-line address inside RAM needs independent firmware confirmation.
pub(crate) fn confirms_uart(fdt: &fdt_raw::Fdt<'_>, candidate: MmioUart) -> bool {
    find_enabled_node(fdt, |node, buses| {
        let uart = translated_uart(node, buses)?;
        // Reclassifying Free memory requires a complete firmware resource.
        // Console discovery itself also accepts address-only bindings.
        let reg = node.reg()?.next()?;
        let base = translate_resource(buses, reg.address, usize::try_from(reg.size?).ok()?)?;
        let register_start = register_range(
            node,
            usize::try_from(base).ok()?,
            reg.size,
            candidate.kind.register_len(),
        )?;
        let translated =
            <crate::arch::Arch as crate::ArchTrait>::canonicalize_paddr(register_start);
        (uart.paddr == translated && translated == candidate.paddr && uart.kind == candidate.kind)
            .then_some(())
    })
    .is_some()
}

fn translated_uart(node: &fdt_raw::Node<'_>, buses: &[Bus<'_>]) -> Option<MmioUart> {
    let parent = buses.last()?;
    let reg = node.reg()?.next()?;
    if reg.size.is_none() && parent.size_cells != 0 {
        return None;
    }
    let kind = uart_kind(node)?;
    let length = kind.register_len();
    let address = register_range(node, usize::try_from(reg.address).ok()?, reg.size, length)?;
    let base = translate_resource(buses, address as u64, length)?;
    let paddr =
        <crate::arch::Arch as crate::ArchTrait>::canonicalize_paddr(usize::try_from(base).ok()?);
    kind.validate_window(paddr, length).ok()?;
    let clock = node
        .find_property("clock-frequency")
        .and_then(|prop| prop.as_u32())
        .unwrap_or(0);
    Some(MmioUart { paddr, kind, clock })
}

fn register_range(
    node: &fdt_raw::Node<'_>,
    address: usize,
    size: Option<u64>,
    required_len: usize,
) -> Option<usize> {
    let offset = match node.find_property("reg-offset") {
        Some(prop) => {
            let bytes = prop.as_slice().try_into().ok()?;
            usize::try_from(u32::from_be_bytes(bytes)).ok()?
        }
        None => 0,
    };
    let size = match size {
        Some(size) => usize::try_from(size).ok()?.checked_sub(offset)?,
        None if offset == 0 => required_len,
        None => return None,
    };
    if size < required_len {
        return None;
    }
    address.checked_add(offset)
}

fn ns16550_register_layout(
    node: &fdt_raw::Node<'_>,
    variant: ns16550::UartVariant,
) -> Option<ns16550::MmioLayout> {
    let read_property = |name| match node.find_property(name) {
        Some(prop) => {
            let bytes = prop.as_slice().try_into().ok()?;
            Some(Some(u32::from_be_bytes(bytes)))
        }
        None => Some(None),
    };
    let width = read_property("reg-io-width")?;
    // Wide MMIO accesses use native byte order. Byte accesses need no conversion.
    if width.unwrap_or(1) > 1
        && node.find_property("big-endian").is_some()
        && cfg!(target_endian = "little")
    {
        return None;
    }
    variant.mmio_layout(read_property("reg-shift")?, width).ok()
}

#[cfg(any(not(any(target_arch = "riscv32", target_arch = "riscv64")), test))]
fn split_stdout_options(path: &str) -> &str {
    path.split_once(':').map_or(path, |(path, _)| path)
}

#[cfg(test)]
mod tests {
    use fdt_edit::{Fdt, Node, Property};

    use super::*;

    #[test]
    fn fdt_uart_register_range_applies_offset_within_resource() {
        let mut fdt = Fdt::new();
        let serial = fdt.add_node(fdt.root_id(), Node::new("serial@1000"));
        fdt.node_mut(serial).unwrap().set_property(Property::new(
            "compatible",
            b"snps,dw-apb-uart\0ns16550a\0".to_vec(),
        ));
        let resolve = |fdt: &Fdt| {
            let bytes = fdt.encode();
            let fdt = fdt_raw::Fdt::from_bytes(bytes.as_ref()).unwrap();
            let node = fdt.find_by_path("/serial@1000").unwrap();
            register_range(&node, 0x1000, Some(0x100), uart_kind(&node)?.register_len())
        };

        assert_eq!(resolve(&fdt), Some(0x1000));

        fdt.node_mut(serial)
            .unwrap()
            .set_property(Property::new("reg-offset", 0x40_u32.to_be_bytes().to_vec()));
        assert_eq!(resolve(&fdt), Some(0x1040));

        fdt.node_mut(serial)
            .unwrap()
            .set_property(Property::new("reg-offset", vec![0, 0, 0, 0x40, 0]));
        assert_eq!(resolve(&fdt), None);

        fdt.node_mut(serial).unwrap().set_property(Property::new(
            "reg-offset",
            0x100_u32.to_be_bytes().to_vec(),
        ));
        assert_eq!(resolve(&fdt), None);
    }

    #[test]
    fn stdout_uart_accepts_an_address_only_when_the_bus_omits_sizes() {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        let chosen = fdt.add_node(root, Node::new("chosen"));
        fdt.node_mut(chosen)
            .unwrap()
            .set_property(Property::new("stdout-path", b"serial0:115200n8\0".to_vec()));
        let aliases = fdt.add_node(root, Node::new("aliases"));
        fdt.node_mut(aliases)
            .unwrap()
            .set_property(Property::new("serial0", b"/soc/serial@1000\0".to_vec()));
        let bus = fdt.add_node(root, Node::new("soc"));
        let serial = fdt.add_node(bus, Node::new("serial@1000"));
        let bus_node = fdt.node_mut(bus).unwrap();
        bus_node.set_property(Property::new("#address-cells", 1u32.to_be_bytes().to_vec()));
        bus_node.set_property(Property::new("#size-cells", 0u32.to_be_bytes().to_vec()));
        let uart = fdt.node_mut(serial).unwrap();
        uart.set_property(Property::new("compatible", b"ns16550a\0".to_vec()));
        uart.set_property(Property::new("reg", 0x1000u32.to_be_bytes().to_vec()));
        uart.set_property(Property::new("reg-shift", 2u32.to_be_bytes().to_vec()));

        let window = |tree: &Fdt| {
            let bytes = tree.encode();
            let fdt = fdt_raw::Fdt::from_bytes(bytes.as_ref()).unwrap();
            stdout_registers(&fdt)
                .map(|spec| spec.map(|uart| (uart.paddr, uart.kind.register_len())))
        };
        // A missing mapping cannot translate the child bus address.
        assert!(matches!(window(&fdt), Some(Err(_))));
        fdt.node_mut(bus)
            .unwrap()
            .set_property(Property::new("ranges", vec![]));
        // An explicit identity mapping reaches MSR, one byte at offset 24.
        assert_eq!(window(&fdt), Some(Ok((0x1000, 25))));
        let chosen_node = fdt.node_mut(chosen).unwrap();
        chosen_node.remove_property("stdout-path");
        chosen_node.set_property(Property::new(
            "linux,stdout-path",
            b"serial0:115200n8\0".to_vec(),
        ));
        assert_eq!(window(&fdt), Some(Ok((0x1000, 25))));

        // Keep the standard firmware selection even when only the runtime
        // driver can use that device. The legacy path names a different UART.
        let fiq = fdt.add_node(root, Node::new("fiq-debugger"));
        fdt.node_mut(fiq).unwrap().set_property(Property::new(
            "compatible",
            b"rockchip,fiq-debugger\0".to_vec(),
        ));
        fdt.node_mut(chosen)
            .unwrap()
            .set_property(Property::new("stdout-path", b"/fiq-debugger\0".to_vec()));
        assert!(matches!(window(&fdt), Some(Err(_))));
        fdt.node_mut(chosen).unwrap().remove_property("stdout-path");

        fdt.node_mut(serial)
            .unwrap()
            .set_property(Property::new("reg-offset", 4u32.to_be_bytes().to_vec()));
        assert!(matches!(window(&fdt), Some(Err(_))));
        fdt.node_mut(serial).unwrap().remove_property("reg-offset");
        fdt.node_mut(bus)
            .unwrap()
            .set_property(Property::new("#size-cells", 1u32.to_be_bytes().to_vec()));
        assert!(matches!(window(&fdt), Some(Err(_))));
    }

    #[test]
    fn stdout_translates_the_register_window_after_applying_offset() {
        let mut tree = Fdt::new();
        let root = tree.root_id();
        let chosen = tree.add_node(root, Node::new("chosen"));
        tree.node_mut(chosen)
            .unwrap()
            .set_property(Property::new("stdout-path", b"/soc/serial@0\0".to_vec()));
        let bus = tree.add_node(root, Node::new("soc"));
        let serial = tree.add_node(bus, Node::new("serial@0"));
        let cells = |values: &[u32]| values.iter().flat_map(|v| v.to_be_bytes()).collect();
        let soc = tree.node_mut(bus).unwrap();
        soc.set_property(Property::new("#address-cells", cells(&[1])));
        soc.set_property(Property::new("#size-cells", cells(&[1])));
        soc.set_property(Property::new(
            "ranges",
            cells(&[0, 0, 0x1000, 0x10, 0x10, 0, 0x9000, 0x10]),
        ));
        let uart = tree.node_mut(serial).unwrap();
        uart.set_property(Property::new("compatible", b"ns16550a\0".to_vec()));
        uart.set_property(Property::new("reg", cells(&[0, 0x20])));
        let resolve = |tree: &Fdt| {
            let blob = tree.encode();
            let fdt = fdt_raw::Fdt::from_bytes(blob.as_ref()).unwrap();
            stdout_registers(&fdt).map(|spec| spec.map(|uart| uart.paddr))
        };
        uart.set_property(Property::new("reg-offset", cells(&[0x10])));
        assert_eq!(resolve(&tree), Some(Ok(0x9000)));
        tree.node_mut(serial)
            .unwrap()
            .set_property(Property::new("reg-offset", cells(&[0x0e])));
        assert!(matches!(resolve(&tree), Some(Err(_))));
    }

    #[test]
    fn only_an_enabled_uart_in_a_translated_window_confirms_an_address() {
        let mut tree = Fdt::new();
        let root = tree.root_id();
        let bus = tree.add_node(root, Node::new("soc"));
        let serial = tree.add_node(bus, Node::new("serial@10"));
        let cells = |values: &[u32]| values.iter().flat_map(|v| v.to_be_bytes()).collect();
        let soc = tree.node_mut(bus).unwrap();
        soc.set_property(Property::new("#address-cells", cells(&[1])));
        soc.set_property(Property::new("#size-cells", cells(&[1])));
        soc.set_property(Property::new("ranges", cells(&[0, 0, 0x8000, 0x2000])));
        let uart = tree.node_mut(serial).unwrap();
        uart.set_property(Property::new("reg", cells(&[0x10, 0x1000])));
        uart.set_property(Property::new("compatible", b"ns16550a\0".to_vec()));
        uart.set_property(Property::new("reg-shift", cells(&[2])));
        uart.set_property(Property::new("reg-io-width", cells(&[4])));
        let confirms = |tree: &Fdt, address, kind| {
            let bytes = tree.encode();
            let fdt = fdt_raw::Fdt::from_bytes(bytes.as_ref()).unwrap();
            confirms_uart(
                &fdt,
                MmioUart {
                    paddr: address,
                    clock: 0,
                    kind,
                },
            )
        };
        let variant = ns16550::UartVariant::Standard;
        let ns16550 = UartKind::Ns16550 {
            layout: variant.mmio_layout(Some(2), Some(4)).unwrap(),
            variant,
        };
        assert!(confirms(&tree, 0x8010, ns16550));
        assert!(!confirms(&tree, 0x10, ns16550));
        tree.node_mut(bus)
            .unwrap()
            .set_property(Property::new("ranges", cells(&[0, 0, 0x8000, 0x100])));
        assert!(!confirms(&tree, 0x8010, ns16550));
        tree.node_mut(bus).unwrap().set_property(Property::new(
            "ranges",
            cells(&[0, 0, 0x8000, 0x100, 0, 0, 0x9000, 0x2000]),
        ));
        assert!(!confirms(&tree, 0x8010, ns16550));
        tree.node_mut(bus)
            .unwrap()
            .set_property(Property::new("ranges", cells(&[0, 0, 0x8000, 0x2000])));
        tree.node_mut(serial)
            .unwrap()
            .set_property(Property::new("big-endian", vec![]));
        assert!(!confirms(&tree, 0x8010, ns16550));
        tree.node_mut(serial).unwrap().remove_property("big-endian");
        tree.node_mut(bus)
            .unwrap()
            .set_property(Property::new("status", b"disabled\0".to_vec()));
        assert!(!confirms(&tree, 0x8010, ns16550));

        tree.node_mut(bus).unwrap().remove_property("status");
        let mut check_primecell = |compatible: &[u8]| {
            tree.node_mut(serial)
                .unwrap()
                .set_property(Property::new("compatible", compatible.to_vec()));
            confirms(&tree, 0x8010, UartKind::Pl011)
        };
        assert!(check_primecell(b"arm,pl011\0arm,primecell\0"));
        assert!(!check_primecell(b"arm,pl061\0arm,primecell\0"));
    }

    #[test]
    fn fdt_uart_register_layout_resolves_spacing_independently_of_access_width() {
        let mut fdt = Fdt::new();
        let serial = fdt.add_node(fdt.root_id(), Node::new("serial@1000"));
        fdt.node_mut(serial)
            .unwrap()
            .set_property(Property::new("reg-io-width", 4_u32.to_be_bytes().to_vec()));
        let layout = |fdt: &Fdt| {
            let bytes = fdt.encode();
            let fdt = fdt_raw::Fdt::from_bytes(bytes.as_ref()).unwrap();
            let node = fdt.find_by_path("/serial@1000").unwrap();
            ns16550_register_layout(&node, ns16550::UartVariant::Standard)
        };

        assert_eq!(layout(&fdt), None);

        fdt.node_mut(serial)
            .unwrap()
            .set_property(Property::new("reg-shift", 3_u32.to_be_bytes().to_vec()));
        assert_eq!(layout(&fdt), Some(ns16550::MmioLayout::new(8, 4).unwrap()));

        fdt.node_mut(serial)
            .unwrap()
            .set_property(Property::new("reg-shift", vec![2]));
        assert_eq!(layout(&fdt), None);
    }
}
