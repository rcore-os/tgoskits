//! Default private ArceOS host adapter for AxVM.

use core::num::NonZeroUsize;
use std::{
    sync::{Arc, OnceLock},
    thread,
    time::Duration,
    vec::Vec,
};

use ax_memory_addr::PAGE_SIZE_4K;
#[cfg(all(feature = "host-test", not(target_os = "none")))]
use ax_memory_addr::PhysAddrRange;
use ax_std::os::arceos::{api, modules, task as runtime_task};
use axvm_types::{GuestRamAccess, HostPhysAddr, HostVirtAddr};

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
use crate::host::HostHardTimerAction;
#[cfg(target_arch = "x86_64")]
use crate::host::HostTimerAction;
use crate::{
    AxVmError, AxVmResult,
    arch::current::CurrentArch,
    architecture::ArchOps,
    host::{
        HostCpu, HostMemory, HostPlatform, HostTime, HostTimer,
        traits::{HostRam, HostRamRequest, RamOwner},
    },
};

/// Private default host adapter used by [`crate::AxvmRuntime`].
pub(crate) struct ArceOsHost;

const CPU_ENABLE_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const AXVM_KERNEL_STACK_SIZE: usize = 0x40000;

static ARCEOS_HOST: ArceOsHost = ArceOsHost;

pub(crate) fn arceos_host() -> &'static ArceOsHost {
    &ARCEOS_HOST
}

/// Direct device and firmware mappings must never claim pages that can
/// enter the allocator, including the boot archive after reclamation.
pub(crate) fn exclude_allocator_ram(base: usize, size: usize) -> AxVmResult<()> {
    #[cfg(all(feature = "host-test", not(target_os = "none")))]
    let mut ranges = core::iter::empty::<(usize, usize)>();
    #[cfg(not(all(feature = "host-test", not(target_os = "none"))))]
    let mut ranges = modules::ax_hal::mem::phys_ram_ranges();
    let end = base
        .checked_add(size)
        .ok_or_else(|| AxVmError::invalid_config("host range wraps"))?;
    if ranges.any(|(start, length)| start < end && base < start.saturating_add(length)) {
        return Err(AxVmError::resource_conflict(
            "host RAM",
            "device or reserved mapping intersects allocator memory",
        ));
    }
    Ok(())
}

impl HostMemory for ArceOsHost {
    fn allocate_ram(&self, request: HostRamRequest, access: GuestRamAccess) -> Option<HostRam> {
        // Desktop component tests own real std allocations in an identity
        // address domain; every other build serves guest RAM from the kernel
        // page allocator. There is no production fallback.
        #[cfg(all(feature = "host-test", not(target_os = "none")))]
        {
            let _ = access;
            allocate_host_test_ram(request)
        }
        #[cfg(not(all(feature = "host-test", not(target_os = "none"))))]
        {
            allocate_arceos_ram(request, access)
        }
    }

    fn alloc_frame(&self) -> Option<HostPhysAddr> {
        let request = modules::ax_alloc::PageRequest::contiguous(
            NonZeroUsize::MIN,
            modules::ax_alloc::UsageKind::PageTable,
        );
        let pages = modules::ax_alloc::global_allocator()
            .allocate_pages(request)
            .ok()?;
        // One page is one real block, and the host interface can only carry
        // its address, so the block moves into the segment it was served from.
        let Ok(segment) = pages.into_raw_contiguous() else {
            return None;
        };
        Some(segment.physical_start)
    }

    fn dealloc_frame(&self, paddr: HostPhysAddr) {
        let segment = modules::ax_alloc::PageSegment {
            physical_start: paddr,
            virtual_start: self.phys_to_virt(paddr),
            page_count: NonZeroUsize::MIN,
        };
        // SAFETY: `paddr` is the physical start of the one-page segment that
        // `alloc_frame` transferred, and `phys_to_virt` restores that
        // segment's permanent host virtual start. Host and nested page-table
        // callers reach this only through `Frame::deallocate_recursive` or
        // detached-frame reclaim, whose callers must already have cleared the
        // parent entry and completed invalidation, so no translation can still
        // reference the frame. The requested page count stays one.
        unsafe {
            modules::ax_alloc::global_allocator()
                .release_raw_contiguous(segment, modules::ax_alloc::UsageKind::PageTable);
        }
    }

    fn alloc_contiguous_frames(
        &self,
        num_frames: usize,
        frame_align: usize,
    ) -> Option<HostPhysAddr> {
        let count = NonZeroUsize::new(num_frames)?;
        // Guest memory and host page-table ranges must stay physically
        // aligned to the requested size, and the direct map is page-aligned,
        // so the same byte alignment keeps the virtual view faithful.
        let alignment = frame_align.max(PAGE_SIZE_4K);
        let mut request =
            modules::ax_alloc::PageRequest::contiguous(count, modules::ax_alloc::UsageKind::Dma);
        request.physical_alignment = alignment;
        request.virtual_alignment = alignment;
        let pages = modules::ax_alloc::global_allocator()
            .allocate_pages(request)
            .ok()?;
        // A contiguous request is one real block; the host interface carries
        // its address only, so the block moves into its segment.
        let Ok(segment) = pages.into_raw_contiguous() else {
            return None;
        };
        Some(segment.physical_start)
    }

    fn dealloc_contiguous_frames(&self, paddr: HostPhysAddr, num_frames: usize) {
        let Some(page_count) = NonZeroUsize::new(num_frames) else {
            return;
        };
        let segment = modules::ax_alloc::PageSegment {
            physical_start: paddr,
            virtual_start: self.phys_to_virt(paddr),
            page_count,
        };
        // SAFETY: `paddr` and `num_frames` describe exactly the contiguous
        // block that `alloc_contiguous_frames` transferred: guest control
        // pages, shared link backing and host page-table frame ranges are
        // released as one range by their sole owner, and that owner reaches
        // this point only after the CPU and device accesses it granted have
        // ceased. The requested page count is the one recorded by the owner,
        // so the original block and its accounting are restored.
        unsafe {
            modules::ax_alloc::global_allocator()
                .release_raw_contiguous(segment, modules::ax_alloc::UsageKind::Dma);
        }
    }

    fn phys_to_virt(&self, paddr: HostPhysAddr) -> HostVirtAddr {
        #[cfg(all(feature = "host-test", not(target_os = "none")))]
        {
            // Host component tests own real std allocations in an identity
            // address domain, without native paging or a dummy zero mapping.
            HostVirtAddr::from_usize(paddr.as_usize())
        }
        #[cfg(not(all(feature = "host-test", not(target_os = "none"))))]
        modules::ax_hal::mem::phys_to_virt(paddr)
    }

    #[cfg(any(
        target_arch = "x86_64",
        target_arch = "loongarch64",
        target_arch = "riscv64"
    ))]
    fn virt_to_phys(&self, vaddr: HostVirtAddr) -> HostPhysAddr {
        #[cfg(all(feature = "host-test", not(target_os = "none")))]
        {
            HostPhysAddr::from_usize(vaddr.as_usize())
        }
        #[cfg(not(all(feature = "host-test", not(target_os = "none"))))]
        modules::ax_hal::mem::virt_to_phys(vaddr)
    }
}

impl RamOwner for modules::ax_alloc::OwnedPages {}

#[cfg(all(feature = "host-test", not(target_os = "none")))]
impl RamOwner for StdRamOwner {}

#[cfg(target_arch = "aarch64")]
impl RamOwner for std::sync::Mutex<modules::ax_mm::LoanablePages> {
    fn host_accessible(&self) -> bool {
        use crate::sync::MutexExt;
        self.lock_unpoisoned().host_accessible()
    }

    unsafe fn withdraw(&self) -> AxVmResult {
        use crate::sync::MutexExt;
        // SAFETY: the lifecycle owner has closed every host access path.
        unsafe { self.lock_unpoisoned().withdraw() }
            .map_err(|error| AxVmError::unsupported("withdraw guest RAM", error))
    }

    unsafe fn restore(&self) -> AxVmResult {
        use crate::sync::MutexExt;
        // SAFETY: the caller has retired all external translations and users.
        unsafe { self.lock_unpoisoned().restore() }
            .map_err(|error| AxVmError::unsupported("restore guest RAM", error))
    }
}

/// Serves ordinary guest RAM from the kernel page allocator.
///
/// A window exactly as large as the request fixes every physical page.
/// Buddy orders are relative to the section's metadata-adjusted start, so
/// even an aligned window can span several blocks. Keep them under one
/// owner and verify both address sequences before publishing one extent.
#[cfg(not(all(feature = "host-test", not(target_os = "none"))))]
fn allocate_arceos_ram(request: HostRamRequest, access: GuestRamAccess) -> Option<HostRam> {
    let mut page_request = modules::ax_alloc::PageRequest::contiguous(
        request.pages(),
        // Guest RAM is ordinary memory owned by a guest, not a DMA buffer.
        modules::ax_alloc::UsageKind::VirtMem,
    );
    page_request.physical_alignment = request.physical_alignment();
    page_request.virtual_alignment = request.virtual_alignment();
    let length = request.pages().get().checked_mul(PAGE_SIZE_4K)?;
    if let Some(range) = request.physical_range() {
        page_request.placement = modules::ax_alloc::Placement::Within(range);
        if range.size() == length {
            page_request.layout = modules::ax_alloc::PageLayout::Scatter;
            // Alignment constrains the start of the extent, not each block.
            page_request.physical_alignment = PAGE_SIZE_4K;
            page_request.virtual_alignment = PAGE_SIZE_4K;
        }
    }
    let mut pages = modules::ax_alloc::global_allocator()
        .allocate_pages(page_request)
        .ok()?;
    let segment = pages.linear_extent()?;
    if !segment
        .physical_start
        .as_usize()
        .is_multiple_of(request.physical_alignment())
        || !segment
            .virtual_start
            .as_usize()
            .is_multiple_of(request.virtual_alignment())
        || segment.page_count != request.pages()
    {
        return None;
    }
    pages.zero();
    let owner: Box<dyn RamOwner> = match access {
        GuestRamAccess::HostShared => Box::new(pages),
        #[cfg(target_arch = "aarch64")]
        GuestRamAccess::GuestExclusive => Box::new(std::sync::Mutex::new(
            modules::ax_mm::LoanablePages::new(pages).ok()?,
        )),
        #[cfg(not(target_arch = "aarch64"))]
        GuestRamAccess::GuestExclusive => return None,
    };
    // SAFETY: the owned segments cover exactly the checked linear physical
    // and virtual extents. Zeroing precedes publication and the owner keeps
    // all blocks, including any unpublished rounding, until retirement.
    Some(unsafe { HostRam::new(segment.physical_start, segment.virtual_start, length, owner) })
}

/// Serves guest RAM from a real desktop allocation for host component tests.
///
/// This exists only for the `host-test` desktop boundary, where no kernel page
/// allocator is present and `phys_to_virt` is the identity used by the tests. A
/// bare-metal build never reaches it.
#[cfg(all(feature = "host-test", not(target_os = "none")))]
fn allocate_host_test_ram(request: HostRamRequest) -> Option<HostRam> {
    use std::alloc::{Layout, alloc_zeroed};

    let length = request.pages().get().checked_mul(PAGE_SIZE_4K)?;
    let alignment = request
        .physical_alignment()
        .max(request.virtual_alignment());
    let layout = Layout::from_size_align(length, alignment).ok()?;
    // SAFETY: the layout is non-zero and valid; the returned pointer is the only
    // owner of this allocation and is either handed to `StdRamOwner` below or
    // released immediately, never published.
    let address = unsafe { alloc_zeroed(layout) };
    if address.is_null() {
        return None;
    }
    let start = HostPhysAddr::from_usize(address as usize);
    if request.physical_range().is_some_and(|range| {
        // A desktop allocation cannot move to a requested physical window; the
        // test domain publishes the address it really owns.
        !range.contains_range(PhysAddrRange::from_start_size(start, length))
    }) {
        // SAFETY: this allocation was never published and is released with the
        // layout that served it.
        unsafe { std::alloc::dealloc(address, layout) };
        return None;
    }
    // SAFETY: `start` is the address of the allocation `alloc_zeroed` just
    // served, and the test domain maps virtual to physical identically, so both
    // starts cover the same `length` bytes that allocation really holds.
    // `length` is the requested pages only, and `StdRamOwner` is the sole owner
    // of the allocation and releases nothing else.
    Some(unsafe {
        HostRam::new(
            start,
            HostVirtAddr::from_usize(address as usize),
            length,
            Box::new(StdRamOwner {
                address: address as usize,
                layout,
            }),
        )
    })
}

/// Releases one desktop test allocation with the layout that served it.
#[cfg(all(feature = "host-test", not(target_os = "none")))]
struct StdRamOwner {
    address: usize,
    layout: std::alloc::Layout,
}

#[cfg(all(feature = "host-test", not(target_os = "none")))]
impl Drop for StdRamOwner {
    fn drop(&mut self) {
        // SAFETY: this owner is the only owner of the allocation
        // `allocate_host_test_ram` made with exactly this address and layout.
        unsafe { std::alloc::dealloc(self.address as *mut u8, self.layout) };
    }
}

impl HostTime for ArceOsHost {
    fn monotonic_time(&self) -> Duration {
        modules::ax_hal::time::monotonic_time()
    }
}

impl HostTimer for ArceOsHost {
    type TimerHandle = runtime_task::time::timer::KernelTimerHandle;
    type HardTimerHandle = runtime_task::time::hard_timer::HardKernelTimerHandle;

    fn register_timer(
        &self,
        deadline: Duration,
        callback: Box<dyn FnOnce(Duration) + Send + 'static>,
    ) -> AxVmResult<Self::TimerHandle> {
        let deadline = runtime_task::time::MonotonicDeadline::from_duration(deadline);
        runtime_task::time::timer::register_kernel_timer(
            deadline,
            Box::new(move |now| callback(Duration::from_nanos(now.as_nanos()))),
        )
        .map_err(|error| crate::AxVmError::host("register host timer", error))
    }

    #[cfg(target_arch = "x86_64")]
    fn register_restartable_timer(
        &self,
        deadline: Duration,
        mut callback: Box<dyn FnMut(Duration) -> HostTimerAction + Send + 'static>,
    ) -> AxVmResult<Self::TimerHandle> {
        let deadline = runtime_task::time::MonotonicDeadline::from_duration(deadline);
        runtime_task::time::timer::register_restartable_kernel_timer(
            deadline,
            Box::new(
                move |now| match callback(Duration::from_nanos(now.as_nanos())) {
                    HostTimerAction::Complete => {
                        runtime_task::time::timer::KernelTimerAction::Complete
                    }
                    HostTimerAction::Rearm(deadline) => {
                        runtime_task::time::timer::KernelTimerAction::Rearm(
                            runtime_task::time::MonotonicDeadline::from_duration(deadline),
                        )
                    }
                },
            ),
        )
        .map_err(|error| crate::AxVmError::host("register restartable host timer", error))
    }

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    unsafe fn register_hard_restartable_timer(
        &self,
        deadline: Duration,
        mut callback: Box<dyn FnMut(Duration) -> HostHardTimerAction + Send + 'static>,
    ) -> AxVmResult<Self::HardTimerHandle> {
        let deadline = runtime_task::time::MonotonicDeadline::from_duration(deadline);
        let callback = unsafe {
            // SAFETY: the caller owns the callback's hard-IRQ proof. This
            // adapter changes only timestamp and action representations.
            runtime_task::time::hard_timer::HardKernelTimerCallback::new(Box::new(move |now| {
                match callback(Duration::from_nanos(now.as_nanos())) {
                    HostHardTimerAction::Complete => {
                        runtime_task::time::hard_timer::HardKernelTimerAction::Complete
                    }
                    #[cfg(target_arch = "aarch64")]
                    HostHardTimerAction::Disarm => {
                        runtime_task::time::hard_timer::HardKernelTimerAction::Disarm
                    }
                    HostHardTimerAction::Rearm(deadline) => {
                        runtime_task::time::hard_timer::HardKernelTimerAction::Rearm(
                            runtime_task::time::MonotonicDeadline::from_duration(deadline),
                        )
                    }
                }
            }))
        };
        runtime_task::time::hard_timer::register_hard_restartable_kernel_timer(deadline, callback)
            .map_err(|error| crate::AxVmError::host("register hard host timer", error))
    }

    #[cfg(target_arch = "aarch64")]
    fn arm_hard_timer(&self, handle: Self::HardTimerHandle, deadline: Duration) -> AxVmResult {
        let deadline = runtime_task::time::MonotonicDeadline::from_duration(deadline);
        runtime_task::time::hard_timer::arm_hard_kernel_timer(handle, deadline)
            .map_err(|error| crate::AxVmError::host("arm hard host timer", error))
    }

    #[cfg(target_arch = "aarch64")]
    fn disarm_hard_timer(&self, handle: Self::HardTimerHandle) -> AxVmResult {
        runtime_task::time::hard_timer::disarm_hard_kernel_timer(handle)
            .map_err(|error| crate::AxVmError::host("disarm hard host timer", error))
    }

    fn cancel_timer(&self, handle: Self::TimerHandle) -> AxVmResult<super::HostTimerCancelOutcome> {
        runtime_task::time::timer::cancel_kernel_timer(handle)
            .map(|outcome| match outcome {
                runtime_task::time::timer::KernelTimerCancelOutcome::Cancelled => {
                    super::HostTimerCancelOutcome::Cancelled
                }
                runtime_task::time::timer::KernelTimerCancelOutcome::CancellationDeferred => {
                    super::HostTimerCancelOutcome::CancellationDeferred
                }
                runtime_task::time::timer::KernelTimerCancelOutcome::AlreadyCompleted => {
                    super::HostTimerCancelOutcome::AlreadyCompleted
                }
            })
            .map_err(|error| crate::AxVmError::host("cancel host timer", error))
    }
}

/// Returns the platform IRQ reserved for the physical host console.
#[cfg(target_arch = "x86_64")]
pub(crate) fn host_console_irq() -> Option<modules::ax_hal::irq::IrqId> {
    modules::ax_hal::console::irq_num()
}

#[cfg(target_arch = "x86_64")]
pub(crate) fn dispatch_host_irq(vector: usize) {
    modules::ax_hal::irq::handle_irq(vector, modules::ax_hal::irq::TrapOrigin::Kernel);
}

impl HostCpu for ArceOsHost {
    type CpuMask = api::task::AxCpuMask;

    fn cpu_count(&self) -> usize {
        modules::ax_hal::cpu_num()
    }

    fn this_cpu_id(&self) -> usize {
        modules::ax_hal::percpu::this_cpu_id()
    }
}

pub(crate) type ArceOsThreadHandle = runtime_task::thread::ThreadHandle;
pub(crate) type ArceOsThreadWakeHandle = runtime_task::thread::ThreadWakeHandle;
pub(crate) type ArceOsIrqError = modules::ax_hal::irq::IrqError;
pub(crate) type ArceOsWaitQueueHandle = api::task::AxWaitQueueHandle;
use runtime_task::time::MonotonicDeadline as ArceOsMonotonicDeadline;
pub(crate) use runtime_task::{
    sched::{CpuId as ArceOsCpuId, CpuSet as ArceOsCpuSet, SchedulePolicy as ArceOsSchedulePolicy},
    thread::{
        SwitchReason as ArceOsSwitchReason, ThreadExtension as ArceOsThreadExtension,
        ThreadExtensionOps as ArceOsThreadExtensionOps, ThreadId as ArceOsThreadId,
    },
};

/// Hard-IRQ-safe event consumed by one fixed ArceOS service thread.
pub(crate) struct ArceOsIrqNotification {
    event: runtime_task::sync::irq::IrqWaitCell,
    waiter: OnceLock<ArceOsIrqWaiter>,
}

struct ArceOsIrqWaiter {
    owner: ArceOsThreadId,
    registration: runtime_task::sync::irq::IrqWaitRegistration,
    park: runtime_task::sync::WaitQueue,
}

impl ArceOsIrqNotification {
    pub(crate) const fn new() -> Self {
        Self {
            event: runtime_task::sync::irq::IrqWaitCell::new(),
            waiter: OnceLock::new(),
        }
    }

    pub(crate) fn notify(&self) {
        let _result = self.event.notify();
    }

    pub(crate) fn wait(&self) {
        let _timed_out = self.wait_until(None);
    }

    /// Waits for one event or an optional absolute monotonic deadline.
    ///
    /// Returns `true` only when the task deadline won the wake race.
    pub(crate) fn wait_until(&self, deadline: Option<ArceOsMonotonicDeadline>) -> bool {
        let current = current_thread();
        let waiter = self.waiter.get_or_init(|| ArceOsIrqWaiter {
            owner: current.id(),
            registration: runtime_task::sync::irq::IrqWaitRegistration::new(current.wake_handle()),
            park: runtime_task::sync::WaitQueue::new(),
        });
        assert_eq!(
            waiter.owner,
            current.id(),
            "one AxVM IRQ notification must be consumed by one fixed service thread"
        );

        match self.event.register(&waiter.registration) {
            runtime_task::sync::irq::IrqRegisterResult::ConsumedPending => false,
            runtime_task::sync::irq::IrqRegisterResult::Registered(token)
            | runtime_task::sync::irq::IrqRegisterResult::NotificationInFlight(token) => {
                let timed_out = match deadline {
                    Some(deadline) => waiter
                        .park
                        .wait_until_deadline(deadline, || !token.is_attached()),
                    None => {
                        waiter.park.wait_until(|| !token.is_attached());
                        false
                    }
                };
                runtime_task::sync::irq::quiesce_irq_wait(token).unwrap_or_else(|error| {
                    panic!("AxVM IRQ notification could not quiesce: {error}")
                });
                timed_out
            }
            runtime_task::sync::irq::IrqRegisterResult::Occupied => {
                panic!("AxVM IRQ notification waiter was registered concurrently")
            }
        }
    }
}

pub(crate) fn current_thread() -> ArceOsThreadHandle {
    runtime_task::thread::current::current_thread_handle()
        .unwrap_or_else(|error| panic!("AxVM requires a current scheduler thread: {error}"))
}

pub(crate) fn cpu_set_from_raw_bits(bits: usize) -> ArceOsCpuSet {
    let cpu_count = modules::ax_hal::cpu_num();
    let mut affinity = ArceOsCpuSet::empty(cpu_count);
    for cpu_id in 0..cpu_count.min(usize::BITS as usize) {
        if bits & (1usize << cpu_id) != 0 {
            assert!(affinity.insert(ArceOsCpuId::new(cpu_id as u32)));
        }
    }
    affinity
}

pub(crate) fn cpu_set_one(cpu_id: usize) -> ArceOsCpuSet {
    let mut affinity = ArceOsCpuSet::empty(modules::ax_hal::cpu_num());
    assert!(
        affinity.insert(ArceOsCpuId::new(cpu_id as u32)),
        "AxVM task CPU {cpu_id} is outside the runtime topology"
    );
    affinity
}

pub(crate) fn current_cpu_id() -> usize {
    modules::ax_hal::percpu::this_cpu_id()
}

pub(crate) fn yield_now() {
    thread::yield_now();
}

pub(crate) fn wait_queue_wait_until(
    queue: &api::task::AxWaitQueueHandle,
    condition: impl Fn() -> bool,
) {
    api::task::ax_wait_queue_wait_until(queue, condition, None);
}

pub(crate) fn wait_queue_wake(queue: &api::task::AxWaitQueueHandle, count: u32) {
    api::task::ax_wait_queue_wake(queue, count);
}

pub(crate) fn send_ipi(cpu_id: usize) {
    if modules::ax_hal::percpu::this_cpu_id() == cpu_id {
        return;
    }
    ax_std::os::arceos::irq::notify_cpu(cpu_id)
        .unwrap_or_else(|err| panic!("failed to deliver AxVM IPI to CPU {cpu_id}: {err:?}"));
}

pub(crate) fn run_on_cpu_sync(
    cpu_id: usize,
    f: unsafe fn(*mut ()),
    arg: *mut (),
) -> Result<(), ArceOsIrqError> {
    // SAFETY: the caller guarantees that `arg` stays valid until the target CPU
    // has executed `f`; `ax_hal` provides the synchronous completion boundary.
    unsafe { modules::ax_hal::irq::run_on_cpu_sync(modules::ax_hal::irq::CpuId(cpu_id), f, arg) }
}

fn send_ipi_to_all_except_current(cpu_num: usize) {
    if cpu_num <= 1 {
        return;
    }
    let cpu_id = modules::ax_hal::percpu::this_cpu_id();
    for target_cpu in 0..cpu_num {
        if target_cpu == cpu_id {
            continue;
        }
        modules::ax_hal::irq::send_ipi(
            modules::ax_hal::irq::ipi_irq(),
            modules::ax_hal::irq::IpiTarget::Cpu(modules::ax_hal::irq::CpuId(target_cpu)),
        )
        .unwrap_or_else(|err| {
            panic!("failed to deliver AxVM broadcast IPI to CPU {target_cpu}: {err:?}")
        });
    }
}

pub fn shutdown_host_filesystems() -> AxVmResult {
    modules::ax_fs_ng::shutdown_filesystems()
        .map_err(|error| AxVmError::host("shut down host filesystems", error))?;
    let released = ax_block::block::runtime::release_block_irqs_for_passthrough()
        .map_err(|error| AxVmError::host("release host filesystem block IRQs", error))?;
    if released != 0 {
        info!("Released {released} host filesystem block IRQ registration(s) during shutdown");
    }
    Ok(())
}

#[cfg(all(feature = "host-fs", target_arch = "x86_64"))]
pub(crate) fn prepare_qemu_block_passthrough_device() {
    let info = qemu_block_passthrough_pci_info();
    match ax_driver::pci::prepare_intx_passthrough(info) {
        Ok(()) => info!("Prepared x86 QEMU block PCI INTx passthrough device {info:?}"),
        Err(error) => {
            warn!("failed to prepare x86 QEMU block PCI INTx passthrough device: {error:?}");
        }
    }
}

#[cfg(all(feature = "host-fs", target_arch = "x86_64"))]
pub(crate) fn unmask_qemu_block_passthrough_intx() {
    let info = qemu_block_passthrough_pci_info();
    match ax_driver::pci::unmask_intx_passthrough(info) {
        Ok(()) => info!("Unmasked x86 QEMU block PCI INTx passthrough device {info:?}"),
        Err(error) => {
            warn!("failed to unmask x86 QEMU block PCI INTx passthrough device: {error:?}");
        }
    }
}

#[cfg(all(feature = "host-fs", target_arch = "x86_64"))]
pub(crate) fn qemu_block_passthrough_pci_info() -> ax_driver::probe::pci::PciInfo {
    use ax_driver::probe::pci::{PciAddress, PciInfo, PciIntxRoute};

    let (device, function, pin, _) = crate::boot::x86_qemu_passthrough_block_intx();
    PciInfo {
        address: PciAddress::new(0, 0, device, function),
        interrupt_pin: pin,
        interrupt_line: 0,
        dma_coherent: true,
        iommu: None,
        intx_route: Some(PciIntxRoute {
            root_device: device,
            root_function: function,
            root_pin: pin,
        }),
    }
}

#[cfg(all(feature = "host-fs", target_arch = "x86_64"))]
pub(crate) fn resolve_binding_irq(
    binding: ax_driver::BindingIrq,
) -> Result<modules::ax_hal::irq::IrqId, modules::ax_hal::irq::IrqError> {
    use modules::ax_hal::irq;

    if let Some(irq) = binding.irq_id() {
        return Ok(irq);
    }
    let Some(source) = binding.as_irq_source() else {
        return Err(irq::IrqError::Unsupported);
    };
    irq::resolve_irq_source(source)
}

#[cfg(all(feature = "host-fs", target_arch = "x86_64"))]
pub(crate) fn intx_forwarding_trigger(
    binding: &ax_driver::BindingIrq,
) -> crate::InterruptTriggerMode {
    match binding {
        ax_driver::BindingIrq::Source(ax_driver::BindingIrqSource::AcpiGsiRoute(route)) => {
            match route.trigger {
                modules::ax_hal::irq::AcpiIrqTrigger::Edge => {
                    crate::InterruptTriggerMode::EdgeTriggered
                }
                modules::ax_hal::irq::AcpiIrqTrigger::Level => {
                    crate::InterruptTriggerMode::LevelTriggered
                }
            }
        }
        _ => crate::InterruptTriggerMode::LevelTriggered,
    }
}

#[cfg(target_arch = "aarch64")]
fn enable_exclusive_cpu_virtualization(cpu_id: usize) -> AxVmResult {
    unsafe fn enable(argument: *mut ()) {
        // SAFETY: the caller owns this result storage until the synchronous
        // rendezvous ends. The IPI handler is its only writer.
        let result = unsafe { &mut *argument.cast::<Option<AxVmResult>>() };
        let enabled =
            crate::percpu::init_current_cpu().and_then(|()| crate::percpu::enable_current_cpu());
        if enabled.is_ok() {
            crate::percpu::mark_cpu_enabled(arceos_host().this_cpu_id());
        }
        *result = Some(enabled);
    }
    let mut result = None;
    run_on_cpu_sync(
        cpu_id,
        enable,
        (&mut result as *mut Option<AxVmResult>).cast(),
    )
    .map_err(|error| AxVmError::host("initialize exclusive CPU virtualization", error))?;
    result.ok_or_else(|| {
        AxVmError::resource_unavailable("virtualization CPU", "rendezvous returned no result")
    })?
}

impl HostPlatform for ArceOsHost {
    fn has_hardware_support(&self) -> bool {
        CurrentArch::has_hardware_support()
    }

    fn enable_virtualization_on_current_cpu(&self) -> AxVmResult {
        crate::arch::current::prepare_host_virtualization()?;
        crate::percpu::init_current_cpu()?;
        crate::percpu::enable_current_cpu()?;
        crate::percpu::mark_cpu_enabled(self.this_cpu_id());
        Ok(())
    }

    fn enable_virtualization_on_all_cpus(&self) -> AxVmResult {
        crate::arch::current::prepare_host_virtualization()?;
        info!("Enabling hardware virtualization support on all cores...");
        crate::percpu::reset_enabled_cpu_mask();

        let cpu_count = self.cpu_count();
        let current_cpu = self.this_cpu_id();
        info!("Core {current_cpu} is initializing hardware virtualization support...");
        self.enable_virtualization_on_current_cpu()?;
        info!("Hardware virtualization support enabled on core {current_cpu}");
        // Each secondary owns a single publication slot. A timed-out task
        // still retains its Arc until it returns.
        let results: Arc<[OnceLock<AxVmResult>]> = (0..cpu_count)
            .map(|_| OnceLock::new())
            .collect::<Vec<_>>()
            .into();
        let _ = results[current_cpu].set(Ok(()));

        let exclusive_pool = runtime_task::sched::exclusive_cpu_pool()
            .map_err(|error| AxVmError::host("read virtualization CPU resources", error))?;
        for (cpu_id, result) in results.iter().enumerate() {
            if cpu_id == current_cpu {
                continue;
            }
            #[cfg(target_arch = "aarch64")]
            if 1u128
                .checked_shl(cpu_id as u32)
                .is_some_and(|bit| bit & exclusive_pool != 0)
            {
                info!("Core {cpu_id} is initializing hardware virtualization support...");
                let _ = result.set(enable_exclusive_cpu_virtualization(cpu_id));
                continue;
            }
            let _ = exclusive_pool;
            let affinity = cpu_set_one(cpu_id);
            let task_results = Arc::clone(&results);
            // SAFETY: no OS extension is transferred and the affinity is
            // validated against the current runtime topology above.
            match ax_std::os::arceos::thread::builder(std::format!("axvm-hv-init-{cpu_id}"))
                .stack_size(AXVM_KERNEL_STACK_SIZE)
                .affinity(affinity)
                .spawn(move || {
                    info!("Core {cpu_id} is initializing hardware virtualization support...");
                    let _ = task_results[cpu_id]
                        .set(arceos_host().enable_virtualization_on_current_cpu());
                }) {
                Ok(_task) => {
                    if cpu_id != self.this_cpu_id() {
                        send_ipi(cpu_id);
                    }
                }
                Err(error) => {
                    let _ = result.set(Err(AxVmError::host(
                        "spawn virtualization CPU initialization task",
                        error,
                    )));
                }
            }
        }

        info!("Waiting for all cores to complete virtualization discovery...");
        let start = self.monotonic_time();
        let mut wait_rounds = 0usize;
        while results.iter().any(|result| result.get().is_none()) {
            thread::yield_now();
            wait_rounds = wait_rounds.wrapping_add(1);
            if wait_rounds.is_multiple_of(256) {
                send_ipi_to_all_except_current(cpu_count);
            }
            if self.monotonic_time().saturating_sub(start) >= CPU_ENABLE_WAIT_TIMEOUT {
                break;
            }
        }
        for (cpu_id, result) in results.iter().enumerate() {
            if cpu_id == current_cpu {
                continue;
            }
            let result = result.get().ok_or_else(|| {
                AxVmError::resource_unavailable(
                    "virtualization CPU",
                    std::format!("core {cpu_id} did not complete virtualization discovery"),
                )
            })?;
            match result {
                Ok(()) => info!("Hardware virtualization support enabled on core {cpu_id}"),
                Err(
                    error @ AxVmError::Backend {
                        source: axvm_types::VmBackendError::Unsupported,
                        ..
                    },
                ) => warn!("Hardware virtualization unavailable on core {cpu_id}: {error}"),
                Err(error) => {
                    warn!(
                        "Hardware virtualization initialization failed on core {cpu_id}: {error}"
                    );
                    return Err(error.clone());
                }
            }
        }
        crate::arch::current::register_platform_irq_injector();
        let enabled_mask = crate::percpu::enabled_cpu_mask();
        let enabled_count = enabled_mask.count_ones() as usize;
        if enabled_count == cpu_count {
            info!("All cores have enabled hardware virtualization support.");
        } else {
            warn!(
                "Hardware virtualization enabled on {enabled_count}/{cpu_count} cores; available \
                 host CPU mask {enabled_mask:#x}"
            );
        }
        Ok(())
    }
}
