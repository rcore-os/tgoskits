#![no_std]
#![no_main]
#![feature(core_io, core_io_borrowed_buf)]
#![feature(likely_unlikely)]
#![feature(allocator_ext, maybe_uninit_as_bytes)]
#![allow(missing_docs)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use ax_std as _;
use axplat_arch as _;

extern crate alloc;

mod signal;
pub mod user_abi;
include!("root.rs");

axplat_dyn::default_platform!(Machine);

#[axplat_dyn::primary_cpu]
fn start_kernel_tests(boot: ax_plat::boot::PrimaryBoot) -> ! {
    ax_runtime::start(boot, ax_runtime::RootPolicy::Automatic, main)
}

#[axplat_dyn::secondary_cpu]
fn start_secondary(boot: ax_plat::boot::SecondaryBoot) -> ! {
    ax_runtime::start_secondary(boot)
}

fn init_kernel_test_services() {
    record_kernel_test_page_table_root();
    cgroup::init();
    stop_machine::init();
    trap::init_handlers();
}

static KERNEL_TEST_PAGE_TABLE_ROOT: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

fn record_kernel_test_page_table_root() {
    use core::sync::atomic::Ordering;

    // Capture the permanent kernel root before any user-capable test thread can
    // leave a borrowed user root active under lazy MM.
    let root = ax_cpu::mmu::read_kernel_page_table().as_usize();
    assert_ne!(root, 0, "kernel test page-table root must be initialized");
    let previous = KERNEL_TEST_PAGE_TABLE_ROOT.swap(root, Ordering::Release);
    assert!(
        previous == 0 || previous == root,
        "kernel test page-table root changed during setup: {previous:#x} -> {root:#x}"
    );
}

/// Returns the permanent kernel page-table root recorded before KTest runs.
///
/// Only test contexts that never enter user mode may pass this root to
/// `TaskAddressSpace::new`.
#[cfg(axtest)]
pub(crate) fn kernel_test_page_table_root() -> ax_cpu::PhysAddr {
    use core::sync::atomic::Ordering;

    let root = KERNEL_TEST_PAGE_TABLE_ROOT.load(Ordering::Acquire);
    assert_ne!(
        root, 0,
        "kernel test page-table root was not recorded during KTest setup"
    );
    ax_cpu::PhysAddr::from(root)
}

#[axtest::tests(setup = init_kernel_test_services)]
mod tests {}

#[cfg(target_arch = "x86_64")]
#[axtest::axtest]
fn ioapic_masking_does_not_wait_for_task_registries() {
    use somehal::irq::{HwIrq, IrqDomainKind, IrqError, IrqId, intc_by_domain, unique_domain};

    let domain = unique_domain(IrqDomainKind::X86IoApic)
        .expect("the x86 test platform must register exactly one IOAPIC")
        .expect("the x86 test platform must register an IOAPIC");
    // Keep the controller busy so the call cannot modify a live IRQ line.
    let controller = intc_by_domain(domain.id).unwrap().try_lock().unwrap();
    let result = rdrive::with_registry_locked_for_test(|| {
        somehal::irq::with_irq_domains_locked_for_test(|| {
            somehal::irq::irq_set_enable(IrqId::new(domain.id, HwIrq(0)), false)
        })
    });
    drop(controller);

    assert_eq!(result, Err(IrqError::Busy));
}

#[cfg(target_arch = "loongarch64")]
#[axtest::axtest]
fn pch_route_lookup_ignores_unrelated_controller_borrows() {
    use somehal::irq::{
        AcpiGsiController, AcpiGsiRoute, AcpiIrqPolarity, AcpiIrqTrigger, IrqDomainKind, IrqError,
        IrqSource, intc_by_domain, resolve_irq_source, unique_domain,
    };

    let pch = unique_domain(IrqDomainKind::LoongArchPchPic)
        .expect("the LoongArch test platform must register exactly one PCH-PIC")
        .expect("the LoongArch test platform must register PCH-PIC");
    // An unmatched identity exercises controller selection without changing
    // a live interrupt input's trigger or polarity.
    let route = IrqSource::AcpiGsiRoute(AcpiGsiRoute {
        gsi: 0,
        vector: 0,
        controller: AcpiGsiController::PchPic,
        controller_id: 0,
        controller_address: 0,
        controller_input: 0,
        trigger: AcpiIrqTrigger::Level,
        polarity: AcpiIrqPolarity::ActiveHigh,
    });
    let unrelated = unique_domain(IrqDomainKind::LoongArchEioIntc)
        .expect("the LoongArch test platform must register exactly one EIOINTC")
        .expect("the LoongArch test platform must register EIOINTC");
    let unrelated_guard = intc_by_domain(unrelated.id).unwrap().try_lock().unwrap();
    assert_eq!(resolve_irq_source(route), Err(IrqError::Unsupported));

    let target_guard = intc_by_domain(pch.id).unwrap().try_lock().unwrap();
    assert_eq!(resolve_irq_source(route), Err(IrqError::Busy));
    drop(target_guard);
    assert_eq!(resolve_irq_source(route), Err(IrqError::Unsupported));
    drop(unrelated_guard);
}
