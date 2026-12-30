use page_table_generic::{PhysAddr, VirtAddr};
use ranges_ext::RangeOp;

use crate::{
    ArchTrait,
    console::{ArchConsoleOps, ConsoleSpec, EarlyUartInitError, MmioUart},
    mem::{EarlyMmioAuthorization, MemoryMap, overlaps},
    smp::PerCpuMeta,
};

type ArchConsole = <crate::arch::Arch as ArchTrait>::Console;

enum ConsoleSource {
    CommandLine,
    #[cfg(not(any(target_arch = "riscv32", target_arch = "riscv64")))]
    Spcr,
    #[cfg(not(any(target_arch = "riscv32", target_arch = "riscv64")))]
    DeviceTree,
}

impl ConsoleSource {
    fn fallback_on_error(&self) -> bool {
        // The fixed COM1 can recover from a failed firmware selection on x86.
        cfg!(target_arch = "x86_64") && !matches!(self, Self::CommandLine)
    }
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

pub(crate) fn direct_plan() -> PrimaryBootPlan {
    if let Some(record) = crate::kexec::record() {
        // The inherited map already owns the RAM and archive. Passing no FDT
        // inventory skips stale /chosen data but still enforces DTB no-map pages.
        crate::kexec::init_memory_map(record);
        return plan_from_inventory(crate::source::BootSource::Direct, None);
    }
    crate::fdt::append_fdt_ram();
    plan_from_inventory(crate::source::BootSource::Direct, crate::fdt::fdt_base())
}

pub(crate) fn plan_from_inventory(
    source: crate::source::BootSource,
    fdt: Option<fdt_raw::Fdt<'_>>,
) -> PrimaryBootPlan {
    let archive = fdt
        .as_ref()
        .filter(|_| crate::boot_payload::pending_archive().is_none())
        .map(crate::fdt::direct_boot_initramfs)
        .transpose()
        .unwrap_or_else(|error| abort_boot(format_args!("invalid direct boot initramfs: {error}")))
        .flatten();
    let cpus = crate::smp::boot_cpu_layout()
        .unwrap_or_else(|error| abort_boot(format_args!("invalid boot CPU layout: {error}")));
    let platform = crate::mem::BootPlatform::capture(source, cpus)
        .unwrap_or_else(|error| abort_boot(format_args!("invalid platform resources: {error}")));
    // SAFETY: the boot CPU owns the map until memory publication.
    unsafe {
        crate::mem::update_boot_memory_map(|map| {
            plan_primary_memory(map, fdt.as_ref(), [], |_| None, archive, &platform)
        })
    }
    .unwrap_or_else(|error| abort_boot(format_args!("failed to prepare boot memory: {error}")))
}

pub(crate) struct PrimaryBootPlan {
    pub(crate) memory: crate::mem::PreparedBootMemory,
    console: Result<ConsolePlan, EarlyUartInitError>,
}

pub(crate) fn plan_primary_memory(
    map: &mut MemoryMap,
    fdt: Option<&fdt_raw::Fdt<'_>>,
    reservations: impl IntoIterator<Item = crate::mem::MemoryDescriptor>,
    mut firmware_memory: impl FnMut(&core::ops::Range<usize>) -> Option<ConsoleMemory>,
    archive: Option<crate::boot_payload::InitramfsRange>,
    platform: &crate::mem::BootPlatform,
) -> Result<PrimaryBootPlan, crate::mem::NoMapError> {
    let fdt_layout = crate::fdt::fdt_bytes()
        .map(|bytes| core::alloc::Layout::from_size_align(bytes.len(), 8))
        .transpose()
        .map_err(|_| crate::mem::NoMapError::InvalidFdt)?;

    let mut console = Ok(ConsolePlan::Default { diagnostic: None });
    let memory = crate::mem::prepare_boot_memory(
        map,
        fdt,
        crate::mem::kimage_range(),
        reservations,
        archive,
        platform,
        |map, exclusions, kernel, mappings| {
            let selection = plan_console_memory(
                map,
                console_candidate(),
                archive.or_else(crate::boot_payload::pending_archive),
                &mut firmware_memory,
                |candidate, uart| {
                    mappings.select(
                        candidate,
                        exclusions,
                        &kernel,
                        fdt_layout,
                        platform,
                        uart.as_ref(),
                    )
                },
            )?;
            console = selection.1;
            Ok(selection.0)
        },
    )?;
    Ok(PrimaryBootPlan { memory, console })
}

pub(crate) fn execute_primary(plan: PrimaryBootPlan) -> crate::mem::BootMappingMemory {
    let PrimaryBootPlan { memory, console } = plan;
    if let Some(archive) = memory.archive {
        crate::boot_payload::publish(archive);
    }
    #[cfg(any(
        target_arch = "aarch64",
        target_arch = "riscv32",
        target_arch = "riscv64"
    ))]
    let uart = match &console {
        Ok(ConsolePlan::Device { mmio, .. }) => mmio.clone(),
        _ => None,
    };
    if let Err(reason) = console.and_then(activate_console) {
        crate::console::report_initialization_failure(reason);
    }
    print_boot_location();
    let mappings = memory.activate_allocations();
    #[cfg(any(
        target_arch = "aarch64",
        target_arch = "riscv32",
        target_arch = "riscv64"
    ))]
    let mappings = crate::mem::BootMappingMemory { uart, ..mappings };
    mappings
}

/// Whether the boot source allows an early console in a physical window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConsoleMemory {
    #[cfg(any(efi, test))]
    Available,
    #[cfg(any(efi, test))]
    Reserved,
    Protected,
}

pub(crate) enum ConsolePlan {
    Default {
        diagnostic: Option<EarlyUartInitError>,
    },
    Device {
        spec: ConsoleSpec,
        fallback_on_error: bool,
        #[cfg(any(
            target_arch = "aarch64",
            target_arch = "riscv32",
            target_arch = "riscv64"
        ))]
        mmio: Option<crate::mem::MemoryDescriptor>,
    },
}

/// Plans resources against a prospective console reservation. A rejected
/// candidate leaves the original inventory available to the fallback.
fn plan_console_memory(
    map: &mut MemoryMap,
    candidate: Option<ConsoleCandidate>,
    archive: Option<crate::boot_payload::InitramfsRange>,
    firmware_memory: impl FnOnce(&core::ops::Range<usize>) -> Option<ConsoleMemory>,
    mut select: impl FnMut(
        crate::mem::BootMapView<'_>,
        Option<crate::mem::MemoryDescriptor>,
    ) -> Result<crate::mem::ram::BootAllocations, crate::mem::NoMapError>,
) -> Result<
    (
        crate::mem::ram::BootAllocations,
        Result<ConsolePlan, EarlyUartInitError>,
    ),
    crate::mem::NoMapError,
> {
    use crate::mem::BootMapView;

    let Some(ConsoleCandidate { spec, source }) = candidate else {
        let allocations = select(BootMapView::new(map), None)?;
        return Ok((allocations, Ok(ConsolePlan::Default { diagnostic: None })));
    };

    let fallback_on_error = source.fallback_on_error();
    let prepared = spec.and_then(|spec| {
        let reservation = match spec {
            ConsoleSpec::Mmio(uart) => {
                prepare_boot_mmio(map, uart, source, archive, firmware_memory)?
            }
            #[cfg(target_arch = "x86_64")]
            ConsoleSpec::Port { .. } => None,
        };
        let plan = ConsolePlan::Device {
            spec,
            fallback_on_error,
            #[cfg(any(
                target_arch = "aarch64",
                target_arch = "riscv32",
                target_arch = "riscv64"
            ))]
            mmio: reservation.as_ref().map(|(region, _)| region.clone()),
        };
        let Some((region, authorization)) = reservation else {
            return Ok((plan, None));
        };
        let edit = reserve_console_mmio(map, region.clone(), authorization)?;
        let allocations = select(edit.candidate(), Some(region))
            .map_err(|_| EarlyUartInitError::MemoryMapConflict)?;
        edit.commit();
        Ok((plan, Some(allocations)))
    });
    let plan = match prepared {
        Ok((plan, Some(allocations))) => return Ok((allocations, Ok(plan))),
        Ok((plan, None)) => Ok(plan),
        Err(reason) if fallback_on_error => Ok(ConsolePlan::Default {
            diagnostic: Some(reason),
        }),
        Err(reason) => Err(reason),
    };
    Ok((select(BootMapView::new(map), None)?, plan))
}

fn activate_console(plan: ConsolePlan) -> Result<(), EarlyUartInitError> {
    match plan {
        ConsolePlan::Default { diagnostic } => {
            ArchConsole::init();
            diagnostic.map_or(Ok(()), Err)
        }
        ConsolePlan::Device {
            spec: ConsoleSpec::Mmio(uart),
            fallback_on_error,
            ..
        } => {
            // SAFETY: planning validated the device access and the boot CPU
            // has exclusive ownership in the current address space.
            let result = unsafe { crate::console::activate_mmio(uart) };
            if fallback_on_error && result.is_err() {
                ArchConsole::init();
            }
            result
        }
        #[cfg(target_arch = "x86_64")]
        ConsolePlan::Device {
            spec: ConsoleSpec::Port { base, clock },
            ..
        } => {
            crate::console::activate_port(base, clock);
            Ok(())
        }
    }
}

fn print_boot_location() {
    if let Some(cmdline) = crate::cmdline::cmdline() {
        println!("{cmdline}");
    }
    println!("VM Load @PA:{:#x}", crate::mem::kimage_range().start);
    println!("VM Load Offset: {:#x}", crate::mem::vm_load_offset());
}

fn console_candidate() -> Option<ConsoleCandidate> {
    let cmdline = crate::console::cmdline_console().map(|spec| ConsoleCandidate {
        spec,
        source: ConsoleSource::CommandLine,
    });
    #[cfg(not(any(target_arch = "riscv32", target_arch = "riscv64")))]
    let cmdline = cmdline.or_else(|| {
        #[cfg(target_has_atomic = "64")]
        let read_spcr = crate::acpi::earlycon::discover;
        #[cfg(not(target_has_atomic = "64"))]
        let read_spcr = || None;
        discover_firmware_console(crate::fdt::fdt_base(), read_spcr)
    });
    cmdline
}

#[cfg(not(any(target_arch = "riscv32", target_arch = "riscv64")))]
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

fn prepare_boot_mmio(
    map: &MemoryMap,
    uart: MmioUart,
    source: ConsoleSource,
    archive: Option<crate::boot_payload::InitramfsRange>,
    firmware_memory: impl FnOnce(&core::ops::Range<usize>) -> Option<ConsoleMemory>,
) -> Result<Option<(crate::mem::MemoryDescriptor, EarlyMmioAuthorization)>, EarlyUartInitError> {
    #[cfg(not(all(efi, target_arch = "loongarch64")))]
    let _ = map;
    let (region, fdt_confirms_uart, _overlaps_fdt_ram) = check_boot_mmio(uart, archive)?;
    let pages = region.range();
    let efi_memory = firmware_memory(&pages);
    if efi_memory == Some(ConsoleMemory::Protected) {
        return Err(EarlyUartInitError::FirmwareMemoryConflict);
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
        && !_overlaps_fdt_ram
        && crate::loongson::can_use_uart0(map, uart, &pages, efi_memory)
    {
        return Ok(None);
    }
    let authorization = if fdt_confirms_uart {
        EarlyMmioAuthorization::ConfirmedDevice
    } else {
        EarlyMmioAuthorization::OutsideRam
    };
    Ok(Some((region, authorization)))
}

fn check_boot_mmio(
    uart: MmioUart,
    archive: Option<crate::boot_payload::InitramfsRange>,
) -> Result<(crate::mem::MemoryDescriptor, bool, bool), EarlyUartInitError> {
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
        || archive.is_some_and(|archive| overlaps(&pages, &(archive.start..archive.end)))
    {
        return Err(EarlyUartInitError::BootDataConflict);
    }
    if crate::acpi::console_shares_table_page(&pages) {
        return Err(EarlyUartInitError::AcpiTableConflict);
    }
    let fdt_confirms_uart = fdt.is_some_and(|fdt| crate::fdt::confirms_uart(fdt, uart));
    let overlaps_fdt_ram = fdt.is_some_and(|fdt| crate::fdt::console_overlaps_ram(fdt, &pages));
    if overlaps_fdt_ram && !fdt_confirms_uart {
        return Err(EarlyUartInitError::RamConflict);
    }
    Ok((region, fdt_confirms_uart, overlaps_fdt_ram))
}

fn reserve_console_mmio(
    map: &mut MemoryMap,
    region: crate::mem::MemoryDescriptor,
    authorization: EarlyMmioAuthorization,
) -> Result<crate::mem::BootMmioReservation<'_>, EarlyUartInitError> {
    crate::mem::prepare_boot_mmio(map, region, authorization)
        .map_err(|_| EarlyUartInitError::MemoryMapConflict)
}

#[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) fn primary_init_early(params: PrimaryCpuInitInfo) -> crate::mem::BootMappingMemory {
    prepare_primary(params, None);
    execute_primary(direct_plan())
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

    #[cfg(not(any(target_arch = "riscv32", target_arch = "riscv64")))]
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
            Some(ConsoleCandidate {
                spec: Ok(ConsoleSpec::Mmio(uart)),
                source: ConsoleSource::DeviceTree,
            }) if uart.paddr == 0x1000
        ));
        assert!(matches!(
            discover_firmware_console(None, spcr),
            Some(ConsoleCandidate {
                spec: Ok(ConsoleSpec::Mmio(uart)),
                source: ConsoleSource::Spcr,
            }) if uart.paddr == 0x2000
        ));
    }

    #[test]
    fn console_fallback_is_limited_to_x86_firmware_candidates() {
        assert!(!ConsoleSource::CommandLine.fallback_on_error());
        #[cfg(not(any(target_arch = "riscv32", target_arch = "riscv64")))]
        for source in [ConsoleSource::DeviceTree, ConsoleSource::Spcr] {
            assert_eq!(source.fallback_on_error(), cfg!(target_arch = "x86_64"));
        }
    }
}
