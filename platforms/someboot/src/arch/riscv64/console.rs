use ranges_ext::RangeOp;
use some_serial::ns16550::{MmioLayout, UartVariant};

use crate::mem::{MemoryDescriptor, MemoryType};

pub struct Console;

struct SbiConsole;

impl crate::console::Con for SbiConsole {
    fn write_bytes(&self, bytes: &[u8]) -> usize {
        for &byte in bytes {
            #[allow(deprecated)]
            {
                sbi_rt::legacy::console_putchar(byte as usize);
            }
        }
        bytes.len()
    }
}

static SBI_CONSOLE: SbiConsole = SbiConsole;

impl crate::console::ArchConsoleOps for Console {
    fn init() -> bool {
        unsafe {
            crate::console::set_out(&SBI_CONSOLE);
        }
        true
    }

    fn read_byte() -> Option<u8> {
        #[allow(deprecated)]
        let ch = sbi_rt::legacy::console_getchar();
        if ch == usize::MAX {
            None
        } else {
            Some(ch as u8)
        }
    }
}

/// SBI remains installed until the boot CPU has established memory ownership.
pub(crate) fn select_uart() {
    if let Some(config) = crate::cmdline::earlycon()
        && (config.uart_type == "xscale"
            || (config.uart_type == "ns16550" && config.io_type.is_some()))
        && let Err(reason) = crate::console::set_earlycon_by_cmdline()
    {
        println!("Using SBI console: {reason}");
    }
}

pub(crate) fn reserve_uart_window(
    region: MemoryDescriptor,
    address: usize,
    layout: MmioLayout,
    variant: UartVariant,
) -> Result<(), &'static str> {
    let pages = region.range();
    let overlaps_memory = crate::mem::memory_map().iter().any(|entry| {
        matches!(entry.memory_type, MemoryType::Free | MemoryType::Reserved)
            && entry.range().start < pages.end
            && pages.start < entry.range().end
    });
    if overlaps_memory
        && !crate::fdt::fdt_base()
            .is_some_and(|fdt| crate::fdt::confirms_uart(&fdt, address, layout, variant))
    {
        return Err("UART address overlaps memory without a matching device");
    }
    match crate::mem::reserve_console_mmio(region, address..address + layout.required_len()) {
        Ok(MemoryType::Mmio) => Ok(()),
        _ => Err("UART pages unavailable for direct MMIO"),
    }
}
