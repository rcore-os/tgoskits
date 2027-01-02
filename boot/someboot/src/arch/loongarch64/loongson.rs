//! Loongson MISC registers and the reserved UART0 alias used during EFI boot.

use uefi::boot::MemoryDescriptor;

use crate::console::MmioUart;

/// Some 3A6000 firmware describes this uncached device window as runtime data.
pub(crate) fn is_misc_aperture(entry: &MemoryDescriptor) -> bool {
    use uefi::boot::{MemoryAttribute as Attr, MemoryType};

    // GetMemoryMap can also advertise support for access protection. The
    // complete window and uncached runtime attributes identify this hardware.
    let access_capabilities = Attr::READ_ONLY | Attr::READ_PROTECT | Attr::EXECUTE_PROTECT;
    entry.ty == MemoryType::RUNTIME_SERVICES_DATA
        && entry.att.difference(access_capabilities) == (Attr::UNCACHEABLE | Attr::RUNTIME)
        && entry.phys_start == 0x1000_0000
        && entry.page_count == 0x1_0000
}

pub(crate) const UART0_PAGE: core::ops::Range<usize> = 0x1fe0_0000..0x1fe0_1000;

fn loongson_uart0_window(uart: MmioUart, pages: &core::ops::Range<usize>) -> bool {
    use some_serial::ns16550::{MmioLayout, UartVariant};

    use crate::console::UartKind;

    // Loongson 3A5000/3B5000 and 3A6000 manuals place UART0 at 0x1fe001e0
    // in the chip configuration register page starting at 0x1fe00000.
    let standard = UartKind::Ns16550 {
        layout: MmioLayout::new(1, 1).expect("byte-spaced NS16550 registers"),
        variant: UartVariant::Standard,
    };
    uart.kind == standard
        && uart.paddr == 0x1fe0_01e0
        && uart
            .registers()
            .is_ok_and(|registers| registers.end <= 0x1fe0_01e8)
        && pages == &UART0_PAGE
}

pub(crate) fn is_uart_runtime_aperture(
    memory: &MemoryDescriptor,
    pages: &core::ops::Range<usize>,
) -> bool {
    pages == &UART0_PAGE && is_misc_aperture(memory)
}

#[cfg(target_arch = "loongarch64")]
pub(crate) fn can_use_uart0(
    map: &crate::mem::MemoryMap,
    uart: MmioUart,
    pages: &core::ops::Range<usize>,
    firmware: Option<crate::entry::ConsoleMemory>,
) -> bool {
    use crate::{
        entry::ConsoleMemory,
        mem::{MemoryMapping, MemoryType, covers_range},
    };
    loongson_uart0_window(uart, pages)
        && (firmware == Some(ConsoleMemory::Reserved)
            || firmware.is_none() && crate::arch::efi::inherited_handoff())
        && [
            MemoryType::Reserved,
            MemoryType::FirmwareRuntime,
            MemoryType::Mmio,
        ]
        .into_iter()
        .any(|kind| covers_range(map, pages, kind))
        && !map.iter().any(|region| {
            region.mapping == MemoryMapping::NoMap
                && crate::mem::overlaps(&ranges_ext::RangeOp::range(region), pages)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loongson_reserved_dmw_is_limited_to_uart0_registers() {
        let variant = some_serial::ns16550::UartVariant::Standard;
        let mut uart = MmioUart {
            paddr: 0x1fe0_01e0,
            clock: 0,
            kind: crate::console::UartKind::Ns16550 {
                layout: variant.mmio_layout(None, None).unwrap(),
                variant,
            },
        };
        let pages = 0x1fe0_0000..0x1fe0_1000;
        assert!(loongson_uart0_window(uart, &pages));
        assert!(!loongson_uart0_window(uart, &(0x1fe0_0000..0x1fe0_2000)));
        uart.paddr = 0x1fe0_01e8;
        assert!(!loongson_uart0_window(uart, &pages));
    }
}
