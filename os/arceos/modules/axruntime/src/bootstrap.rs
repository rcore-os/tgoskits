//! Primary CPU boot orchestration.

use ax_atomic::Ordering;

const LOGO: &str = r#"
       d8888                            .d88888b.   .d8888b.
      d88888                           d88P" "Y88b d88P  Y88b
     d88P888                           888     888 Y88b.
    d88P 888 888d888  .d8888b  .d88b.  888     888  "Y888b.
   d88P  888 888P"   d88P"    d8P  Y8b 888     888     "Y88b.
  d88P   888 888     888      88888888 888     888       "888
 d8888888888 888     Y88b.    Y8b.     Y88b. .d88P Y88b  d88P
d88P     888 888      "Y8888P  "Y8888   "Y88888P"   "Y8888P"
"#;

#[cfg(feature = "paging")]
fn runtime_page_fault_handler(
    addr: ax_memory_addr::VirtAddr,
    flags: ax_hal::trap::PageFaultFlags,
) -> bool {
    if let Some(fault) = crate::diagnostics::diagnose_current_stack_guard_page_fault(addr) {
        // Keep the guard ranges in the fatal record itself: a separate
        // pre-panic emergency write can be dropped while the UART is busy.
        panic!("{fault}");
    }

    crate::kernel_mapping::handle_kernel_page_fault(addr, flags)
}

/// Establishes scheduler ownership before code that may use task services.
///
/// Linux establishes the boot runqueue/current/idle relationship in
/// `sched_init()` before it starts device initcalls. Keep the same ordering at
/// this boundary: once platform late-init starts, task identity and scheduler
/// CPU-local state must already have one authoritative owner.
pub(super) fn initialize_scheduler_before_platform<E>(
    initialize_scheduler: impl FnOnce() -> Result<(), E>,
    initialize_platform: impl FnOnce(),
) -> Result<(), E> {
    initialize_scheduler()?;
    initialize_platform();
    Ok(())
}

fn initialize_primary_platform(cpu_id: usize, arg: usize) {
    info!("Initialize platform devices...");
    ax_hal::init_later(cpu_id, arg);
    #[cfg(feature = "paging")]
    if ax_hal::boot::initial_wb_root_retired() {
        ax_mm::install_non_cacheable_allocation_provider(|request| {
            // SAFETY: the wide boot root is retired and secondary CPUs use
            // the same final root. User and guest mappings retain their actual
            // allocations until CPU and device retirement. AxVM excludes
            // allocator RAM from direct MMIO and firmware ranges. Thus fresh
            // pages have only the kernel alias, whose complete leaves ax-mm
            // verifies and invalidates before publishing the new owner.
            unsafe { ax_mm::NonCacheableAllocation::allocate(request) }
        })
        .expect("failed to install the non-cacheable page provider");
    }
    if rdrive::is_initialized() {
        crate::registers::append_linker_registers();
        ax_hal::irq::init_boot_irqs(cpu_id)
            .unwrap_or_else(|error| panic!("failed to initialize boot IRQs: {error:?}"));
    } else {
        warn!("rdrive is not initialized; skip pre-kernel driver probe");
    }
}

/// The main entry point of the ArceOS runtime.
///
/// It is called from the bootstrapping code in the specific platform crate
/// (see [`ax_plat::main`]).
///
/// `cpu_id` is the logic ID of the current CPU, and `arg` is passed from the
/// bootloader (typically the device tree blob address).
///
/// In multi-core environment, this function is called on the primary core, and
/// secondary cores call [`crate::rust_main_secondary`].
#[cfg_attr(not(test), ax_plat::main)]
pub fn rust_main(cpu_id: usize, arg: usize) -> ! {
    initialize_primary(cpu_id, arg);
    let archive = ax_hal::boot::take_initramfs_range();
    #[cfg(feature = "boot-splash")]
    let (scene, skip) = crate::splash::start(archive.as_ref());
    #[cfg(not(feature = "boot-splash"))]
    let skip = 0;
    #[cfg(all(feature = "boot-splash", not(feature = "display")))]
    let _ = scene;
    log_boot(cpu_id, arg);
    initialize_memory();
    initialize_kernel_services(cpu_id, arg);
    #[cfg(feature = "local-terminal")]
    crate::local_terminal::load_font(archive.as_ref());
    discover_devices(cpu_id);
    #[cfg(all(feature = "display", feature = "boot-splash"))]
    let animation = crate::splash::activate_display(scene, archive.as_ref());
    #[cfg(all(feature = "display", not(feature = "boot-splash")))]
    {
        drop(crate::devices::init_gpu(None));
        crate::gpu_irq_work::start();
    }
    initialize_system_services(cpu_id, archive, skip);
    #[cfg(all(feature = "display", feature = "boot-splash"))]
    crate::splash::finish(animation);
    enter_system(cpu_id)
}

fn initialize_primary(cpu_id: usize, arg: usize) {
    ax_hal::percpu::init_primary(cpu_id);
    crate::guard::assert_boot_preemption_held();
    // After per-CPU init, before scheduler/IPI/IRQ paths can allocate.
    // This is a no-op for allocator backends that do not need per-CPU state.
    ax_alloc::init_percpu_slab(cpu_id);
    ax_hal::init_early(cpu_id, arg);
}

fn log_boot(cpu_id: usize, arg: usize) {
    let log_level = option_env!("AX_LOG").unwrap_or("info");

    ax_println!("{}", LOGO);
    ax_println!(
        indoc::indoc! {"
            arch = {}
            platform = {}
            target = {}
            build_mode = {}
            log_level = {}
            backtrace = {}
            smp = {}
        "},
        crate::build_info::ARCH,
        crate::hal::platform_name(),
        crate::build_info::TARGET,
        crate::build_info::MODE,
        log_level,
        axbacktrace::is_enabled(),
        ax_hal::cpu_num()
    );

    ax_log::init();
    ax_log::set_max_level(log_level); // no effect if set `log-level-*` features
    info!("Logging is enabled.");
    info!("Primary CPU {cpu_id} started, arg = {arg:#x}.");

    info!("Found physcial memory regions:");
    for region in ax_hal::mem::memory_regions() {
        info!(
            "  [{:x?}, {:x?}) {} ({:?})",
            region.paddr,
            region.paddr + region.size,
            region.name,
            region.flags
        );
    }
}

fn initialize_memory() {
    crate::boot_memory::init_allocator();
    // Fix native CPU DVFS ownership before any rdrive probe can touch power
    // hardware. Allocator initialization above is memory setup only.
    crate::cpufreq::prepare_host_native_power_policy(ax_hal::boot::bootargs())
        .unwrap_or_else(|error| panic!("invalid host native CPU DVFS policy: {error}"));

    #[cfg(all(feature = "std-compat", not(target_os = "none")))]
    crate::panic_output::install_std_hook();

    #[cfg(kernel_tls)]
    crate::thread::initialize_early_bootstrap_tls()
        .expect("failed to initialize primary bootstrap TLS");

    let layout = ax_hal::mem::virtual_address_space()
        .expect("platform virtual-address layout must be supported");
    let kernel_space_start = layout.kernel().start;
    let kernel_space_size = layout.kernel().size();

    {
        use core::ops::Range;

        unsafe extern "C" {
            safe static _stext: [u8; 0];
            safe static _etext: [u8; 0];
        }

        let fp_range_start = kernel_space_start.as_usize();
        let fp_range_end = fp_range_start.saturating_add(kernel_space_size);
        axbacktrace::init(
            Range {
                start: _stext.as_ptr() as usize,
                end: _etext.as_ptr() as usize,
            },
            Range {
                start: fp_range_start,
                end: fp_range_end,
            },
        );
        #[cfg(feature = "fs")]
        {
            // Some architectures keep firmware boot stacks in a direct map,
            // separate from the final page-table-backed kernel window. These
            // reserved per-CPU stacks survive for the complete kernel lifetime.
            let ranges = (0..ax_hal::cpu_num())
                .filter_map(|cpu| {
                    let (start, size) = ax_hal::mem::boot_stack_bounds(cpu);
                    (size != 0).then(|| {
                        let start = start.as_usize();
                        start..start.checked_add(size).expect("boot stack range overflow")
                    })
                })
                .collect::<alloc::vec::Vec<_>>();
            // SAFETY: HAL publishes only reserved, mapped boot stack storage;
            // all ranges remain alive after the owned bounds array is installed.
            unsafe { axbacktrace::init_boot_stack_ranges(ranges.into_boxed_slice()) };
        }
    }

    info!(
        "kernel aspace: [{:#x?}, {:#x?})",
        kernel_space_start,
        kernel_space_start + kernel_space_size,
    );

    #[cfg(feature = "paging")]
    {
        ax_mm::init_memory_management();
        ax_hal::trap::set_page_fault_handler(runtime_page_fault_handler);
    }
}

fn initialize_kernel_services(cpu_id: usize, arg: usize) {
    initialize_scheduler_before_platform(
        || crate::thread::initialize_primary(cpu_id),
        || initialize_primary_platform(cpu_id, arg),
    )
    .expect("failed to initialize primary task scheduler");

    #[cfg(any(feature = "ipi", feature = "wake-ipi"))]
    {
        ax_ipi::init();
        #[cfg(feature = "ipi")]
        ax_hal::irq::set_run_on_cpu_sync(crate::ipi_delivery::run_on_cpu_sync);
    }
    {
        info!("Initialize interrupt handlers...");
        crate::interrupt_bootstrap::init_current_cpu();
    }

    #[cfg(feature = "paging")]
    let tlb_preparation = ax_hal::cache::prepare_current_cpu_tlb()
        .expect("primary CPU failed to prepare TLB capability");

    // Linux enables the local IPI endpoint before publishing the CPU online to
    // the scheduler. Once scheduler work is visible, any safe point may need a
    // physical self-doorbell, including the bootstrap scheduling pass below.
    #[cfg(any(feature = "ipi", feature = "wake-ipi"))]
    ax_ipi::mark_current_cpu_ready();
    let online_cpu = crate::thread::publish_current_cpu_online()
        .expect("failed to publish primary scheduler CPU");
    crate::thread::start_current_ktimer_service().expect("failed to create primary ktimer service");
    crate::clock_event_runtime::enable_irqs_after_scheduler_online(online_cpu);
    #[cfg(feature = "paging")]
    ax_hal::cache::publish_current_cpu_tlb_ready(tlb_preparation)
        .expect("primary CPU failed to publish TLB readiness");
    crate::guard::release_bootstrap_preemption();
    crate::thread::start_deferred_task_work_service()
        .expect("failed to start deferred scheduler task-work service");
}

fn discover_devices(cpu_id: usize) {
    #[cfg(not(any(test, feature = "host-test")))]
    {
        // SAFETY: only the primary CPU has run, the boot artist has returned,
        // and device discovery has not touched the controller yet.
        let inherited = unsafe { ax_hal::boot::take_early_display() };
        #[cfg(feature = "display")]
        if let Some(resource) = inherited {
            ax_driver::display::inherit_display(
                resource.physical..resource.physical + resource.layout.len_bytes(),
            );
            crate::devices::FIRMWARE.call_once(|| resource);
        }
        #[cfg(not(feature = "display"))]
        let _ = inherited;
    }
    crate::devices::probe_all_devices();
    crate::serial::init(cpu_id);
    match crate::console::activate_before_smp() {
        crate::console::ConsoleActivation::Active {
            runtime_index,
            tty_number,
        } => {
            info!("runtime console active: serial{runtime_index}, ttyS{tty_number}");
            #[cfg(not(any(test, feature = "host-test")))]
            if let Some(failure) = ax_hal::boot::deferred_boot_console_failure() {
                warn!("{failure}");
            }
        }
        crate::console::ConsoleActivation::RawHal(reason) => {
            info!("no runtime console selected; keeping the HAL console: {reason:?}")
        }
        crate::console::ConsoleActivation::FailedClosed(reason) => {
            warn!("runtime console unavailable; early console failed closed: {reason:?}")
        }
    }

    #[cfg(feature = "rtc")]
    ax_println!(
        "Boot at {}\n",
        chrono::DateTime::from_timestamp_nanos(ax_hal::time::wall_time_nanos() as _),
    );
}

fn initialize_system_services(
    _cpu_id: usize,
    archive: Option<ax_hal::boot::Initramfs>,
    skip: usize,
) {
    crate::fs::init(ax_hal::boot::bootargs(), archive, skip);

    #[cfg(feature = "input")]
    crate::devices::init_input();

    #[cfg(feature = "net")]
    crate::devices::init_net();

    #[cfg(feature = "vsock")]
    crate::devices::init_vsock();

    #[cfg(feature = "smp")]
    crate::mp::start_secondary_cpus(_cpu_id);
}

fn enter_system(cpu_id: usize) -> ! {
    ax_ctor_bare::call_ctors();

    info!("Primary CPU {cpu_id} init OK.");
    crate::INITED_CPUS.fetch_add(1, Ordering::Release);

    while !crate::is_init_ok() {
        core::hint::spin_loop();
    }

    #[cfg(any(feature = "ipi", feature = "wake-ipi"))]
    ax_ipi::wait_for_all_cpus_ready();

    #[cfg(all(feature = "smp", feature = "ipi"))]
    crate::fs::online_smp();

    crate::cpufreq::start_from_host_bootargs(ax_hal::boot::bootargs());

    crate::ax_app_entry();
    crate::terminate();
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;
    use core::cell::RefCell;

    use super::initialize_scheduler_before_platform;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum BootEvent {
        SchedulerOwnerPublished,
        PlatformLateInit,
    }

    #[test]
    fn scheduler_owner_is_published_before_platform_late_init() {
        let events = RefCell::new(Vec::new());
        initialize_scheduler_before_platform(
            || {
                events.borrow_mut().push(BootEvent::SchedulerOwnerPublished);
                Ok::<(), ()>(())
            },
            || events.borrow_mut().push(BootEvent::PlatformLateInit),
        )
        .unwrap();

        assert_eq!(
            events.into_inner(),
            [
                BootEvent::SchedulerOwnerPublished,
                BootEvent::PlatformLateInit,
            ]
        );
    }
}
