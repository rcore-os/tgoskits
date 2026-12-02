use some_serial::ns16550;

pub(crate) fn setup_earlycon() {
    let _ = super::set_cmdline();
    if !<<crate::arch::Arch as crate::ArchTrait>::Console as crate::console::ArchConsoleOps>::init()
        && crate::console::set_earlycon_by_cmdline().is_err()
    {
        let _ = set_by_stdout();
    }
}

fn stdout_registers<'a>(fdt: &fdt_raw::Fdt<'a>) -> Option<(fdt_raw::Node<'a>, StdoutUart)> {
    let stdout = split_stdout_options(fdt.chosen()?.stdout_path()?);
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
        Some((node.clone(), translated_uart(node, buses, true)?))
    })
}

fn set_by_stdout() -> Option<()> {
    let fdt = crate::fdt::fdt_base()?;
    let (node, uart) = stdout_registers(&fdt)?;

    let clock = node
        .find_property("clock-frequency")
        .and_then(|prop| prop.as_u32())
        .unwrap_or(0);
    match uart {
        StdoutUart::Pl011 { address } => {
            crate::console::bind_earlycon_pl011(address, clock).ok()?;
            // SAFETY: discovery runs on the boot CPU before SMP setup.
            unsafe {
                crate::console::DEBUG_BASE = address;
                crate::console::DEBUG_IS_MMIO = true;
            }
        }
        StdoutUart::Ns16550 {
            address,
            size,
            layout,
            variant,
        } => {
            // SAFETY: the firmware stdout node supplies the UART range
            // and the compatible register layout for this boot stage.
            unsafe {
                crate::console::bind_earlycon_ns16550(address, Some(size), clock, layout, variant)
            }
            .ok()?;
        }
    }
    Some(())
}

enum StdoutUart {
    Pl011 {
        address: usize,
    },
    Ns16550 {
        address: usize,
        size: usize,
        layout: ns16550::MmioLayout,
        variant: ns16550::UartVariant,
    },
}

fn stdout_uart(node: &fdt_raw::Node<'_>, address: usize, size: Option<u64>) -> Option<StdoutUart> {
    for com in node.compatibles() {
        match com {
            "arm,pl011" | "arm,primecell" => return Some(StdoutUart::Pl011 { address }),
            "snps,dw-apb-uart" | "spacemit,k1-uart" | "spacemit,k3-uart" | "intel,xscale-uart"
            | "ns16550a" | "ns16550" => {
                // A generic fallback compatible may precede the XScale one.
                let xscale = node.compatibles().any(|compatible| {
                    matches!(
                        compatible,
                        "spacemit,k1-uart" | "spacemit,k3-uart" | "intel,xscale-uart"
                    )
                });
                let variant = if xscale {
                    ns16550::UartVariant::XScale
                } else {
                    ns16550::UartVariant::Standard
                };
                let layout = ns16550_register_layout(node, variant)?;
                let (address, size) =
                    ns16550_register_range(node, address, size, layout.required_len())?;
                return Some(StdoutUart::Ns16550 {
                    address,
                    size,
                    layout,
                    variant,
                });
            }
            _ => {}
        }
    }
    None
}

/// A command-line address inside RAM needs independent firmware confirmation.
#[cfg(any(target_arch = "riscv64", test))]
pub(crate) fn confirms_uart(
    fdt: &fdt_raw::Fdt<'_>,
    address: usize,
    layout: ns16550::MmioLayout,
    variant: ns16550::UartVariant,
) -> bool {
    find_enabled_node(fdt, |node, buses| {
        match translated_uart(node, buses, false)? {
            StdoutUart::Ns16550 {
                address: base,
                layout: declared,
                variant: kind,
                ..
            } if base == address && declared == layout && kind == variant => Some(()),
            _ => None,
        }
    })
    .is_some()
}

fn translated_uart(
    node: &fdt_raw::Node<'_>,
    buses: &[UartBus<'_>],
    stdout: bool,
) -> Option<StdoutUart> {
    let parent = buses.last()?;
    let reg = node.reg()?.next()?;
    if reg.size.is_none() && parent.size_cells != 0 {
        return None;
    }
    let mut uart = stdout_uart(node, usize::try_from(reg.address).ok()?, reg.size)?;
    let (address, length) = match &mut uart {
        StdoutUart::Pl011 { address } => (address, 1),
        StdoutUart::Ns16550 {
            address, layout, ..
        } => (address, layout.required_len() as u64),
    };
    let mut base = *address as u64;
    for bus in buses.iter().skip(1).rev() {
        // Preserve legacy stdout lookup on buses with no ranges property.
        // Such a bus cannot independently confirm a command-line RAM address.
        if stdout && bus.ranges.is_none() {
            break;
        }
        base = bus.translate(base, length)?;
    }
    *address =
        <crate::arch::Arch as crate::ArchTrait>::canonicalize_paddr(usize::try_from(base).ok()?);
    Some(uart)
}

fn find_enabled_node<'a, T>(
    fdt: &fdt_raw::Fdt<'a>,
    mut select: impl FnMut(&fdt_raw::Node<'a>, &[UartBus<'a>]) -> Option<T>,
) -> Option<T> {
    let mut buses = heapless::Vec::<UartBus<'a>, 16>::new();
    for node in fdt.all_nodes() {
        let depth = node.level();
        buses.truncate(depth);
        if buses.len() != depth
            || node
                .find_property("status")
                .is_some_and(|p| !matches!(p.as_str(), Some("ok" | "okay")))
        {
            continue;
        }
        if let Some(value) = select(&node, &buses) {
            return Some(value);
        }
        let parent_cells = buses.last().map_or(0, |parent| parent.address_cells);
        let _ = buses.push(UartBus {
            name: node.name(),
            ranges: node.find_property("ranges").map(|p| p.data()),
            address_cells: node.address_cells,
            size_cells: node.size_cells,
            parent_cells,
        });
    }
    None
}

struct UartBus<'a> {
    name: &'a str,
    ranges: Option<fdt_raw::data::Bytes<'a>>,
    address_cells: u8,
    size_cells: u8,
    parent_cells: u8,
}

impl UartBus<'_> {
    fn translate(&self, address: u64, length: u64) -> Option<u64> {
        let ranges = self.ranges.as_ref()?;
        if ranges.is_empty() {
            return Some(address);
        }
        if ![self.address_cells, self.size_cells, self.parent_cells]
            .into_iter()
            .all(|n| (1..=2).contains(&n))
        {
            return None;
        }
        let mut reader = ranges.reader();
        while !reader.remain().is_empty() {
            let child = reader.read_cells(self.address_cells.into())?;
            let parent = reader.read_cells(self.parent_cells.into())?;
            let size = reader.read_cells(self.size_cells.into())?;
            if let Some(offset) = address.checked_sub(child)
                && offset.checked_add(length)? <= size
            {
                return parent.checked_add(offset);
            }
        }
        None
    }
}

fn ns16550_register_range(
    node: &fdt_raw::Node<'_>,
    address: usize,
    size: Option<u64>,
    required_len: usize,
) -> Option<(usize, usize)> {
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
    Some((address.checked_add(offset)?, size))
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
        let register_range = |fdt: &Fdt| {
            let bytes = fdt.encode();
            let fdt = fdt_raw::Fdt::from_bytes(bytes.as_ref()).unwrap();
            let node = fdt.find_by_path("/serial@1000").unwrap();
            match stdout_uart(&node, 0x1000, Some(0x100))? {
                StdoutUart::Ns16550 { address, size, .. } => Some((address, size)),
                StdoutUart::Pl011 { .. } => panic!("expected 8250-compatible stdout"),
            }
        };

        assert_eq!(register_range(&fdt), Some((0x1000, 0x100)));

        fdt.node_mut(serial)
            .unwrap()
            .set_property(Property::new("reg-offset", 0x40_u32.to_be_bytes().to_vec()));
        assert_eq!(register_range(&fdt), Some((0x1040, 0xc0)));

        fdt.node_mut(serial)
            .unwrap()
            .set_property(Property::new("reg-offset", vec![0, 0, 0, 0x40, 0]));
        assert_eq!(register_range(&fdt), None);

        fdt.node_mut(serial).unwrap().set_property(Property::new(
            "reg-offset",
            0x100_u32.to_be_bytes().to_vec(),
        ));
        assert_eq!(register_range(&fdt), None);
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
            let (_, uart) = stdout_registers(&fdt)?;
            match uart {
                StdoutUart::Ns16550 { address, size, .. } => Some((address, size)),
                StdoutUart::Pl011 { .. } => None,
            }
        };
        // The last register (MSR, index 6) is one byte at offset 24.
        assert_eq!(window(&fdt), Some((0x1000, 25)));
        fdt.node_mut(serial)
            .unwrap()
            .set_property(Property::new("reg-offset", 4u32.to_be_bytes().to_vec()));
        assert_eq!(window(&fdt), None);
        fdt.node_mut(serial).unwrap().remove_property("reg-offset");
        fdt.node_mut(bus)
            .unwrap()
            .set_property(Property::new("#size-cells", 1u32.to_be_bytes().to_vec()));
        assert_eq!(window(&fdt), None);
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
            let (_, uart) = stdout_registers(&fdt)?;
            match uart {
                StdoutUart::Ns16550 { address, .. } => Some(address),
                _ => None,
            }
        };
        uart.set_property(Property::new("reg-offset", cells(&[0x10])));
        assert_eq!(resolve(&tree), Some(0x9000));
        tree.node_mut(serial)
            .unwrap()
            .set_property(Property::new("reg-offset", cells(&[0x0e])));
        assert_eq!(resolve(&tree), None);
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
        soc.set_property(Property::new("ranges", cells(&[0, 0, 0x8000, 0x100])));
        let uart = tree.node_mut(serial).unwrap();
        uart.set_property(Property::new("reg", cells(&[0x10, 0x20])));
        uart.set_property(Property::new("compatible", b"ns16550a\0".to_vec()));
        uart.set_property(Property::new("reg-shift", cells(&[2])));
        uart.set_property(Property::new("reg-io-width", cells(&[4])));
        let confirms = |tree: &Fdt, address| {
            let bytes = tree.encode();
            let fdt = fdt_raw::Fdt::from_bytes(bytes.as_ref()).unwrap();
            let variant = ns16550::UartVariant::Standard;
            confirms_uart(
                &fdt,
                address,
                variant.mmio_layout(Some(2), Some(4)).unwrap(),
                variant,
            )
        };
        assert!(confirms(&tree, 0x8010));
        assert!(!confirms(&tree, 0x10));
        tree.node_mut(serial)
            .unwrap()
            .set_property(Property::new("big-endian", vec![]));
        assert!(!confirms(&tree, 0x8010));
        tree.node_mut(serial).unwrap().remove_property("big-endian");
        tree.node_mut(bus)
            .unwrap()
            .set_property(Property::new("status", b"disabled\0".to_vec()));
        assert!(!confirms(&tree, 0x8010));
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
