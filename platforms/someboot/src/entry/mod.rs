use page_table_generic::{PhysAddr, VirtAddr};
use ranges_ext::RangeOp;

#[cfg(all(efi, target_arch = "loongarch64"))]
use crate::mem::{MemoryType, covers_range};
use crate::{
    ArchTrait,
    console::{ArchConsoleOps, ConsoleSpec, EarlyUartInitError, MmioUart},
    mem::{EarlyMmioAuthorization, MemoryMap, overlaps},
    smp::PerCpuMeta,
};

type ArchConsole = <crate::arch::Arch as ArchTrait>::Console;

enum ConsoleSource {
    CommandLine,
    #[cfg(not(target_arch = "riscv64"))]
    Spcr,
    #[cfg(not(target_arch = "riscv64"))]
    DeviceTree,
}

struct ConsoleCandidate {
    spec: Result<ConsoleSpec, EarlyUartInitError>,
    source: ConsoleSource,
}

/// Finalizes boot metadata after platform CPU area and console initialization.
///
/// # Safety
/// Call once from the primary CPU on its final mapped stack, after constructing
/// all typed CPU-local data and transferring the boot console, with local
/// IRQs masked and before starting SMP.
#[doc(hidden)]
pub unsafe fn initialize_primary_runtime() {
    // SAFETY: the caller owns the boot metadata and initialized the typed areas.
    unsafe { crate::smp::publish_percpu_layout() };
}

pub(crate) struct PrimaryCpuInitInfo {
    pub kernel_start: PhysAddr,
    pub kernel_end: PhysAddr,
    pub kernel_start_link: VirtAddr,
}

pub(crate) fn prepare_primary(params: PrimaryCpuInitInfo, uefi_seed: Option<[u8; 32]>) {
    crate::mem::setup_entry(
        params.kernel_start,
        params.kernel_end,
        params.kernel_start_link,
    );

    let _ = crate::fdt::set_cmdline();
    crate::entropy::capture(uefi_seed);
}

pub(crate) fn finish_primary() {
    crate::mem::establish_boot_memory_map();
    if let Err(reason) = select_boot_console() {
        crate::console::report_initialization_failure(reason);
    }
    if let Some(cmdline) = crate::cmdline::cmdline() {
        println!("{cmdline}");
    }
    println!("VM Load @PA:{:#x}", crate::mem::kimage_range().start);
    println!("VM Load Offset: {:#x}", crate::mem::vm_load_offset());

    crate::mem::start_boot_allocation();
}

fn select_boot_console() -> Result<(), EarlyUartInitError> {
    let cmdline = crate::console::cmdline_console().map(|spec| ConsoleCandidate {
        spec,
        source: ConsoleSource::CommandLine,
    });
    #[cfg(not(target_arch = "riscv64"))]
    let candidate = cmdline.or_else(|| {
        discover_firmware_console(crate::fdt::fdt_base(), crate::acpi::earlycon::discover)
    });
    #[cfg(target_arch = "riscv64")]
    let candidate = cmdline;

    apply_console_selection(
        candidate,
        |spec, source| match spec {
            ConsoleSpec::Mmio(uart) => {
                // SAFETY: the boot CPU owns the map and allocation has not
                // started. The callback uses the supplied map exclusively.
                unsafe {
                    crate::mem::update_boot_memory_map(|map| activate_boot_mmio(map, uart, source))
                }
            }
            #[cfg(target_arch = "x86_64")]
            ConsoleSpec::Port { base, clock } => {
                crate::console::activate_port(base, clock);
                Ok(())
            }
        },
        || {
            ArchConsole::init();
        },
    )
}

#[cfg(not(target_arch = "riscv64"))]
fn discover_firmware_console(
    fdt: Option<fdt_raw::Fdt<'_>>,
    read_spcr: impl FnOnce() -> Option<Result<ConsoleSpec, EarlyUartInitError>>,
) -> Option<ConsoleCandidate> {
    // rdrive probes DTB devices whenever the firmware supplies a device tree.
    if let Some(fdt) = fdt {
        crate::fdt::stdout_console(&fdt).map(|spec| ConsoleCandidate {
            spec: spec.map(ConsoleSpec::Mmio),
            source: ConsoleSource::DeviceTree,
        })
    } else {
        read_spcr().map(|spec| ConsoleCandidate {
            spec,
            source: ConsoleSource::Spcr,
        })
    }
}

fn apply_console_selection(
    candidate: Option<ConsoleCandidate>,
    activate: impl FnOnce(ConsoleSpec, ConsoleSource) -> Result<(), EarlyUartInitError>,
    fallback: impl FnOnce(),
) -> Result<(), EarlyUartInitError> {
    let Some(ConsoleCandidate { spec, source }) = candidate else {
        fallback();
        return Ok(());
    };

    // The fixed x86 COM1 remains available as a fallback for firmware discovery.
    let firmware_fallback =
        cfg!(target_arch = "x86_64") && !matches!(source, ConsoleSource::CommandLine);
    let result = spec.and_then(|spec| activate(spec, source));
    if firmware_fallback && result.is_err() {
        fallback();
    }
    result
}

fn activate_boot_mmio(
    map: &mut MemoryMap,
    uart: MmioUart,
    source: ConsoleSource,
) -> Result<(), EarlyUartInitError> {
    let registers = uart.registers();
    let region = crate::console::early_mmio_region(registers.start, registers.len())
        .ok_or(EarlyUartInitError::InvalidMmioPageRange)?;
    let pages = region.range();
    if overlaps(&pages, &crate::mem::kimage_mapping_range()) {
        return Err(EarlyUartInitError::KernelImageConflict);
    }
    #[cfg(target_arch = "x86_64")]
    if pages.contains(&crate::arch::power::AP_TRAMPOLINE_PADDR) {
        return Err(EarlyUartInitError::ApTrampolineConflict);
    }
    let fdt = crate::fdt::fdt_base();
    let fdt = fdt.as_ref();
    if fdt
        .zip(crate::fdt::fdt_addr_phys())
        .is_some_and(|(fdt, address)| {
            crate::fdt::console_shares_reserved_page(fdt, address, &pages)
        })
        || crate::boot_payload::boot_range()
            .is_some_and(|archive| overlaps(&pages, &(archive.start..archive.end)))
    {
        return Err(EarlyUartInitError::BootDataConflict);
    }
    if crate::acpi::console_shares_table_page(&pages) {
        return Err(EarlyUartInitError::AcpiTableConflict);
    }
    #[cfg(efi)]
    let efi_memory = crate::efi_stub::memmap::console_memory(&pages);
    #[cfg(efi)]
    if efi_memory == Some(crate::efi_stub::memmap::ConsoleMemory::Protected) {
        return Err(EarlyUartInitError::FirmwareMemoryConflict);
    }
    let fdt_confirms_uart = fdt.is_some_and(|fdt| crate::fdt::confirms_uart(fdt, uart));
    let overlaps_fdt_ram = fdt.is_some_and(|fdt| crate::fdt::console_overlaps_ram(fdt, &pages));
    if overlaps_fdt_ram && !fdt_confirms_uart {
        return Err(EarlyUartInitError::RamConflict);
    }
    #[cfg(all(efi, target_arch = "loongarch64"))]
    let uart_identified = match source {
        ConsoleSource::CommandLine => true,
        ConsoleSource::Spcr => true,
        ConsoleSource::DeviceTree => fdt_confirms_uart,
    };
    #[cfg(not(all(efi, target_arch = "loongarch64")))]
    let _ = source;
    #[cfg(all(efi, target_arch = "loongarch64"))]
    if uart_identified
        && !overlaps_fdt_ram
        && loongson_uart0_window(uart, &pages)
        && covers_range(map, &pages, MemoryType::Reserved)
        && (efi_memory == Some(crate::efi_stub::memmap::ConsoleMemory::Reserved)
            || efi_memory.is_none() && crate::efi_stub::loongarch64::inherited_handoff())
    {
        // SAFETY: the chip register window identifies the UART. Its checked
        // reservation remains intact and the uncached DMW reaches it.
        return unsafe { crate::console::activate_mmio(uart) };
    }
    let authorization = if fdt_confirms_uart {
        EarlyMmioAuthorization::ConfirmedDevice
    } else {
        EarlyMmioAuthorization::OutsideRam
    };
    let reservation = crate::mem::prepare_boot_mmio(map, region, authorization)
        .map_err(|_| EarlyUartInitError::MemoryMapConflict)?;
    // SAFETY: the boot CPU owns the checked resource and has access through
    // the boot identity mapping (or the LoongArch uncached direct window).
    unsafe { crate::console::activate_mmio(uart) }?;
    if let Some(reservation) = reservation {
        reservation.commit();
    }
    Ok(())
}

#[cfg(any(all(efi, target_arch = "loongarch64"), test))]
pub(crate) const LOONGSON_UART0_PAGE: core::ops::Range<usize> = 0x1fe0_0000..0x1fe0_1000;

#[cfg(any(all(efi, target_arch = "loongarch64"), test))]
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
        && uart.registers().end <= 0x1fe0_01e8
        && pages == &LOONGSON_UART0_PAGE
}

#[cfg(target_arch = "riscv64")]
pub(crate) fn primary_init_early(params: PrimaryCpuInitInfo) {
    prepare_primary(params, None);
    finish_primary();
}

/// Retires an unmapped optional device and makes the console silent before
/// replacing the boot address space.
///
/// # Safety
/// Only the boot CPU may enter this phase, with interrupts masked and all
/// earlier console calls finished.
pub(crate) unsafe fn begin_mmu_switch(mapping: crate::mem::mmu::PagingResult) {
    // SAFETY: the caller owns the early console and is switching mappings.
    unsafe { crate::console::begin_relocation(mapping) };
}

/// Reports a terminal failure on the boot CPU when the early console is available.
#[cold]
pub(crate) fn abort_boot(message: core::fmt::Arguments<'_>) -> ! {
    ax_cpu::interrupt::disable_irqs();
    println!("someboot: {message}");
    halt_boot_cpu()
}

#[cold]
pub(crate) fn fatal_boot_exception(message: core::fmt::Arguments<'_>) -> ! {
    // Boot vectors can remain installed after the platform has taken over.
    if crate::console::boot_console_transferred() {
        panic!("{message}");
    }
    abort_boot(message)
}

pub(crate) fn halt_boot_cpu() -> ! {
    loop {
        ax_cpu::interrupt::halt();
    }
}

/// Enters the platform and parks the CPU if its secondary callback returns.
///
/// # Safety
/// Enter once on the target secondary after it has enabled paging and
/// switched to its mapped boot stack with local IRQs masked. `cpu_meta_paddr`
/// must name this CPU's finalized, immutable boot record in the current
/// physical map.
pub(crate) unsafe extern "C" fn secondary_entry(cpu_meta_paddr: usize) -> ! {
    crate::arch::Arch::per_cpu_trap_init(false);
    let virt = crate::mem::phys_to_virt(cpu_meta_paddr);
    // SAFETY: the trampoline supplies this CPU's live immutable boot record.
    let cpu_meta = unsafe { &*virt.cast::<PerCpuMeta>() };
    unsafe extern "C" {
        fn __someboot_secondary(cpu_meta: &PerCpuMeta);
    }
    // SAFETY: the trampoline enters once on this CPU with its stack and
    // translation established, IRQs masked, and its finalized record.
    unsafe { __someboot_secondary(cpu_meta) };
    ax_cpu::interrupt::disable_irqs();
    halt_boot_cpu()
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

    #[cfg(not(target_arch = "riscv64"))]
    #[test]
    fn firmware_console_follows_the_device_tree_when_both_tables_exist() {
        use fdt_edit::{Fdt, Node, Property};

        let mut tree = Fdt::new();
        let root = tree.root_id();
        let chosen = tree.add_node(root, Node::new("chosen"));
        tree.node_mut(chosen)
            .unwrap()
            .set_property(Property::new("stdout-path", b"/serial@1000\0".to_vec()));
        let uart = tree.add_node(root, Node::new("serial@1000"));
        let uart = tree.node_mut(uart).unwrap();
        uart.set_property(Property::new("compatible", b"arm,pl011\0".to_vec()));
        let reg = [0u32, 0x1000, 0x1000]
            .into_iter()
            .flat_map(u32::to_be_bytes)
            .collect::<alloc::vec::Vec<_>>();
        uart.set_property(Property::new("reg", reg));

        let bytes = tree.encode();
        let fdt = fdt_raw::Fdt::from_bytes(bytes.as_ref()).unwrap();
        let spcr = || {
            Some(Ok(ConsoleSpec::Mmio(MmioUart {
                paddr: 0x2000,
                clock: 0,
                kind: crate::console::UartKind::Pl011,
            })))
        };
        assert!(matches!(
            discover_firmware_console(Some(fdt), spcr),
            Some(ConsoleCandidate { spec: Ok(ConsoleSpec::Mmio(uart)), source: ConsoleSource::DeviceTree })
                if uart.paddr == 0x1000
        ));
        assert!(matches!(
            discover_firmware_console(None, spcr),
            Some(ConsoleCandidate { spec: Ok(ConsoleSpec::Mmio(uart)), source: ConsoleSource::Spcr })
                if uart.paddr == 0x2000
        ));
    }

    #[test]
    fn hardware_fallback_follows_console_source_and_architecture() {
        let fallback_count = core::cell::Cell::new(0);
        let fallback = || fallback_count.set(fallback_count.get() + 1);
        let selected = || {
            ConsoleSpec::Mmio(MmioUart {
                paddr: 0x1000,
                clock: 0,
                kind: crate::console::UartKind::Pl011,
            })
        };

        assert_eq!(
            apply_console_selection(
                Some(ConsoleCandidate {
                    spec: Err(EarlyUartInitError::InvalidNs16550Layout),
                    source: ConsoleSource::CommandLine,
                }),
                |_, _| unreachable!(),
                fallback
            ),
            Err(EarlyUartInitError::InvalidNs16550Layout)
        );
        assert_eq!(fallback_count.replace(0), 0);
        assert_eq!(
            apply_console_selection(
                Some(ConsoleCandidate {
                    spec: Ok(selected()),
                    source: ConsoleSource::CommandLine,
                }),
                |_, _| Err(EarlyUartInitError::MemoryMapConflict),
                fallback,
            ),
            Err(EarlyUartInitError::MemoryMapConflict)
        );
        assert_eq!(fallback_count.replace(0), 0);
        apply_console_selection(None, |_, _| unreachable!(), fallback).unwrap();
        assert_eq!(fallback_count.replace(0), 1);

        #[cfg(not(target_arch = "riscv64"))]
        {
            let firmware_fallbacks = usize::from(cfg!(target_arch = "x86_64"));
            assert_eq!(
                apply_console_selection(
                    discover_firmware_console(None, || {
                        Some(Err(EarlyUartInitError::UnsupportedSpcrUart))
                    }),
                    |_, _| unreachable!(),
                    fallback,
                ),
                Err(EarlyUartInitError::UnsupportedSpcrUart)
            );
            assert_eq!(fallback_count.replace(0), firmware_fallbacks);
            assert_eq!(
                apply_console_selection(
                    Some(ConsoleCandidate {
                        spec: Ok(selected()),
                        source: ConsoleSource::DeviceTree,
                    }),
                    |_, _| Err(EarlyUartInitError::MemoryMapConflict),
                    fallback,
                ),
                Err(EarlyUartInitError::MemoryMapConflict)
            );
            assert_eq!(fallback_count.replace(0), firmware_fallbacks);
            apply_console_selection(
                Some(ConsoleCandidate {
                    spec: Ok(selected()),
                    source: ConsoleSource::Spcr,
                }),
                |_, _| Ok(()),
                fallback,
            )
            .unwrap();
            assert_eq!(fallback_count.get(), 0);
        }
    }
}
