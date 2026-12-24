#![no_std]
#![no_main]
#![feature(core_io, core_io_borrowed_buf)]
#![feature(likely_unlikely)]
#![feature(allocator_ext)]
#![allow(missing_docs)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use ax_hal as _;
use ax_runtime as _;
use ax_std as _;

extern crate alloc;
extern crate ax_runtime;

#[cfg(all(test, not(axtest)))]
extern crate std;

#[macro_use]
extern crate ax_log;

#[macro_use]
pub mod dyn_debug; // Re-export debug macros for use in other modules. It will override the `debug` macro from `log` crate when `dynamic_debug` feature is enabled.

pub mod entry;

#[cfg(all(test, not(axtest)))]
mod host_link_symbols {
    // Host unit tests do not execute the bare-metal boot path, but someboot's
    // linked API refers to linker-script symbols even when those functions are
    // dead code. Provide inert symbols so the standard test harness can link;
    // runtime semantics remain covered only by the target axtest binary.
    #[unsafe(no_mangle)]
    static STACK_SIZE: usize = 0;
    #[unsafe(no_mangle)]
    static PAGE_SIZE: usize = 0;
    #[unsafe(no_mangle)]
    static __PERCPU_TEMPLATE_ALIGN_START: usize = 0;
    #[unsafe(no_mangle)]
    static __PERCPU_TEMPLATE_ALIGN_END: usize = 0;
}

mod cgroup;
mod compat;
mod config;
mod cpu_capabilities;
mod device;
mod ebpf;
mod error;
mod file;
#[cfg(all(test, not(axtest)))]
mod host_alloc;
mod ipc;
mod kmod;
pub mod kprobe;
mod mm;
mod namespace;
mod perf;
mod pseudofs;
mod random;
mod rdrive_osal;
mod stop_machine;
mod sync;
mod syscall;
mod task;
mod time;
mod tracepoint;
mod trap;
mod uprobe;

#[cfg(all(test, axtest))]
mod alloc_audit_axtest;
#[cfg(all(test, axtest))]
mod block_runtime_axtest;
#[cfg(any(test, axtest))]
mod block_scratch_policy;
#[cfg(all(test, axtest))]
mod thread_lifecycle_axtest;
#[cfg(all(test, axtest))]
mod vsock_event_axtest;

pub use error::{DmaOperation, StarryError, StarryResult};
// The staged MM ownership and transaction types are intentionally reachable
// from the kernel boundary so migration call sites do not need a second
// compatibility facade.
pub use mm::{
    ActivationError, ActivationLease, AddressSpaceCpuState, AddressSpaceId, AddressSpaceTag,
    AnonymousSource, AppliedMutation, CloneUserRefError, CpuMask, EvictionError, EvictionLease,
    EvictionResult, ExternalSource, FileSource, FrameLease, InstalledAddressSpace,
    InstalledPageTableRoot, LinearSource, MappingDelta, MappingGroup, MappingId,
    MappingPermissions, MappingRights, MappingSlot, MappingSlotKey, MappingSource, MmHandle, MmPin,
    MmState, MutationError, MutationGate, MutationReceipt, MutationState, PageId, PageObject,
    PageOffset, PageOrder, PageSizePolicy, PageState, PinError, PreparedMutation, PteDelta,
    PublishEvent, PublishedMutation, PublishedPendingTlb, QuarantineError, QuarantineFailure,
    ReclaimError, RepairPermit, ResidentDelta, RetirePermit, RmapSet, SlotState, TagMode,
    TlbQuarantine, TlbRange, TlbRequest, Vma, VmaDelta, VmaId, VmaMap, VmaSnapshot, WritebackError,
    WritebackLease, allocate_vma_id, request_repair_retry, take_repair_candidates,
};
pub use syscalls::Errno;

fn init_kernel_test_services() {
    cgroup::init();
    stop_machine::init();
    trap::init_handlers();
    file::epoll::start_epoll_notify_worker();
}

#[axtest::tests(setup = init_kernel_test_services)]
mod tests {}

#[cfg(target_arch = "x86_64")]
#[axtest::axtest]
fn ioapic_masking_does_not_wait_for_task_registries() {
    use somehal::irq::{HwIrq, IrqDomainKind, IrqError, IrqId, domain_by_kind, intc_by_domain};

    let domain = domain_by_kind(IrqDomainKind::X86IoApic)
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
        IrqSource, domain_by_kind, intc_by_domain, resolve_irq_source,
    };

    let pch = domain_by_kind(IrqDomainKind::LoongArchPchPic)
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
    let unrelated = domain_by_kind(IrqDomainKind::LoongArchEioIntc)
        .expect("the LoongArch test platform must register EIOINTC");
    let unrelated_guard = intc_by_domain(unrelated.id).unwrap().try_lock().unwrap();
    assert_eq!(resolve_irq_source(route), Err(IrqError::Unsupported));

    let target_guard = intc_by_domain(pch.id).unwrap().try_lock().unwrap();
    assert_eq!(resolve_irq_source(route), Err(IrqError::Busy));
    drop(target_guard);
    assert_eq!(resolve_irq_source(route), Err(IrqError::Unsupported));
    drop(unrelated_guard);
}
