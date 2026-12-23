//! Internal host capability traits used by the AxVM runtime.

use core::num::NonZeroUsize;
use std::time::Duration;

use ax_memory_addr::{PAGE_SIZE_4K, PhysAddrRange};
use axvm_types::{HostPhysAddr, HostVirtAddr};

use crate::AxVmResult;

/// Action returned by a restartable task-context host timer.
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostTimerAction {
    Complete,
    Rearm(Duration),
}

/// Action returned by an explicitly hard-IRQ-safe host timer.
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostHardTimerAction {
    Complete,
    #[cfg(target_arch = "aarch64")]
    Disarm,
    Rearm(Duration),
}

/// Placement constraints for one ordinary guest RAM allocation.
///
/// The request carries only what the host provider must satisfy: the page count
/// the guest will see, the byte alignment of the physical and virtual starts,
/// and an optional half-open physical range the whole allocation must fit in.
/// Allocator rounding stays inside the provider and is never published.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HostRamRequest {
    pages: NonZeroUsize,
    physical_alignment: usize,
    virtual_alignment: usize,
    physical_range: Option<PhysAddrRange>,
}

impl HostRamRequest {
    /// Validates one RAM placement request.
    ///
    /// Both alignments must be powers of two of at least one base page, and an
    /// explicit physical range must be non-empty. The provider receives the
    /// bounds unchanged: it neither widens the range nor rounds its ends.
    pub(crate) fn new(
        pages: NonZeroUsize,
        physical_alignment: usize,
        virtual_alignment: usize,
        physical_range: Option<PhysAddrRange>,
    ) -> AxVmResult<Self> {
        if !is_page_alignment(physical_alignment) || !is_page_alignment(virtual_alignment) {
            return Err(crate::AxVmError::invalid_config(
                "host RAM alignment must be a power of two of at least one base page",
            ));
        }
        if physical_range.is_some_and(|range| range.start >= range.end) {
            return Err(crate::AxVmError::invalid_config(
                "host RAM physical range is empty",
            ));
        }
        if pages.get().checked_mul(PAGE_SIZE_4K).is_none() {
            return Err(crate::AxVmError::invalid_config(
                "host RAM request length overflows",
            ));
        }
        Ok(Self {
            pages,
            physical_alignment,
            virtual_alignment,
            physical_range,
        })
    }

    /// Pages published to the guest; rounding of the last block is not included.
    pub(crate) const fn pages(&self) -> NonZeroUsize {
        self.pages
    }

    /// Required byte alignment of the allocation's physical start.
    pub(crate) const fn physical_alignment(&self) -> usize {
        self.physical_alignment
    }

    /// Required byte alignment of the allocation's virtual start.
    pub(crate) const fn virtual_alignment(&self) -> usize {
        self.virtual_alignment
    }

    /// Half-open physical range the whole allocation must fit in.
    pub(crate) const fn physical_range(&self) -> Option<PhysAddrRange> {
        self.physical_range
    }
}

fn is_page_alignment(alignment: usize) -> bool {
    alignment >= PAGE_SIZE_4K && alignment.is_power_of_two()
}

/// The provider retains every block until it is safe to release. Ordinary
/// owners expose no direct-map transition capability.
pub(crate) trait RamOwner: Send + Sync {
    fn host_accessible(&self) -> bool {
        true
    }

    /// # Safety
    /// Exclude all host access and aliases until a confirmed restore.
    unsafe fn withdraw(&self) -> AxVmResult {
        Err(crate::AxVmError::unsupported(
            "withdraw guest RAM",
            "host cannot retire direct mappings",
        ))
    }

    /// # Safety
    /// Retire all external users, translations and incompatible cache state.
    unsafe fn restore(&self) -> AxVmResult {
        Err(crate::AxVmError::unsupported(
            "restore guest RAM",
            "host cannot restore direct mappings",
        ))
    }
}

/// Ordinary guest RAM served by the host provider together with its real owner.
///
/// The provider publishes exactly the requested pages: the physical and virtual
/// starts the host allocator returned for one block, the published byte length,
/// and an owner that releases those bytes. Allocation rounding is retained inside
/// the owner instead of being exposed as guest RAM.
pub(crate) struct HostRam {
    physical_start: HostPhysAddr,
    virtual_start: HostVirtAddr,
    length: usize,
    owner: Box<dyn RamOwner>,
}

impl HostRam {
    /// Builds the value a provider returns for one served [`HostRamRequest`].
    ///
    /// This is the boundary where a provider hands raw host addresses and a
    /// retained owner to the safe copies above it, so the caller carries the
    /// proof that keeps those copies sound.
    ///
    /// # Safety
    ///
    /// The caller must own a zeroed host RAM allocation served for exactly one
    /// request, and `owner` must stay its only owner, releasing nothing else,
    /// for as long as this value lives. `physical_start` and `virtual_start`
    /// must be the starts the host allocator returned for that same block, never
    /// a translation or an arithmetic guess, and both the physical and the
    /// virtual range of `length` bytes from them must be valid host RAM that the
    /// allocation really covers. `length` must be exactly the bytes of the
    /// requested pages: allocator rounding of the last block is not part of it.
    pub(crate) unsafe fn new(
        physical_start: HostPhysAddr,
        virtual_start: HostVirtAddr,
        length: usize,
        owner: Box<dyn RamOwner>,
    ) -> Self {
        Self {
            physical_start,
            virtual_start,
            length,
            owner,
        }
    }

    pub(crate) fn owner(&self) -> &dyn RamOwner {
        self.owner.as_ref()
    }

    /// Physical start the host allocator served for these pages.
    pub(crate) const fn physical_start(&self) -> HostPhysAddr {
        self.physical_start
    }

    /// Virtual start the host allocator served for the same bytes.
    pub(crate) const fn virtual_start(&self) -> HostVirtAddr {
        self.virtual_start
    }

    /// Published byte length; allocator rounding is not included.
    pub(crate) const fn length(&self) -> usize {
        self.length
    }
}

/// Host memory allocation and address translation.
pub(crate) trait HostMemory {
    /// Allocate ordinary guest RAM and keep the host's real owner alive.
    ///
    /// The provider serves exactly the requested pages from ordinary (non-DMA)
    /// memory, publishes them zeroed, and reports the physical and virtual starts
    /// the host allocator gave for that same block. It returns `None` when the
    /// placement cannot be satisfied instead of widening the request.
    fn allocate_ram(
        &self,
        request: HostRamRequest,
        access: axvm_types::GuestRamAccess,
    ) -> Option<HostRam>;

    /// Allocate one 4 KiB host frame.
    fn alloc_frame(&self) -> Option<HostPhysAddr>;

    /// Free one frame returned by [`HostMemory::alloc_frame`].
    fn dealloc_frame(&self, paddr: HostPhysAddr);

    /// Allocate contiguous host frames.
    fn alloc_contiguous_frames(
        &self,
        num_frames: usize,
        frame_align: usize,
    ) -> Option<HostPhysAddr>;

    /// Free contiguous host frames.
    fn dealloc_contiguous_frames(&self, paddr: HostPhysAddr, num_frames: usize);

    /// Convert a host physical address to a host virtual address.
    fn phys_to_virt(&self, paddr: HostPhysAddr) -> HostVirtAddr;

    /// Convert a host virtual address to a host physical address.
    ///
    /// Only the x86 machine model still asks for this conversion; guest RAM
    /// records its served host physical start instead of translating the
    /// virtual view back.
    #[cfg(any(
        target_arch = "x86_64",
        target_arch = "loongarch64",
        target_arch = "riscv64"
    ))]
    fn virt_to_phys(&self, vaddr: HostVirtAddr) -> HostPhysAddr;
}

/// Host monotonic time source.
pub trait HostTime {
    /// Read monotonic host time.
    fn monotonic_time(&self) -> Duration;
}

/// Completion state of non-blocking host timer cancellation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostTimerCancelOutcome {
    /// Registration removed and payload reclaimed.
    Cancelled,
    /// Accepted, but callback execution or reclamation is still in flight.
    CancellationDeferred,
    /// No live registration remains.
    AlreadyCompleted,
}

/// Typed host deadline capability used by AxVM architectural and device timers.
pub trait HostTimer {
    type TimerHandle: Copy + Send + Sync + 'static;
    type HardTimerHandle: Copy + Send + Sync + Into<Self::TimerHandle> + 'static;

    fn register_timer(
        &self,
        deadline: Duration,
        callback: Box<dyn FnOnce(Duration) + Send + 'static>,
    ) -> AxVmResult<Self::TimerHandle>;

    #[cfg(target_arch = "x86_64")]
    fn register_restartable_timer(
        &self,
        deadline: Duration,
        callback: Box<dyn FnMut(Duration) -> HostTimerAction + Send + 'static>,
    ) -> AxVmResult<Self::TimerHandle>;

    /// Registers one stable callback that may run in hard IRQ context.
    ///
    /// # Safety
    ///
    /// The callback must be bounded, allocation-free, non-sleeping, and use
    /// only IRQ-safe pre-bound capabilities. It may not perform destruction or
    /// registry lookup.
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    unsafe fn register_hard_restartable_timer(
        &self,
        deadline: Duration,
        callback: Box<dyn FnMut(Duration) -> HostHardTimerAction + Send + 'static>,
    ) -> AxVmResult<Self::HardTimerHandle>;

    #[cfg(target_arch = "aarch64")]
    fn arm_hard_timer(&self, handle: Self::HardTimerHandle, deadline: Duration) -> AxVmResult;

    #[cfg(target_arch = "aarch64")]
    fn disarm_hard_timer(&self, handle: Self::HardTimerHandle) -> AxVmResult;

    fn cancel_timer(&self, handle: Self::TimerHandle) -> AxVmResult<HostTimerCancelOutcome>;

    /// Cancels and waits for callback execution and queue retirement.
    ///
    /// Task context only, outside locks needed by the callback. A deferred
    /// cancellation closes restart admission but is not a completion barrier;
    /// the same stable registration identity is retained until the host reports
    /// retirement. Retirement means the registration left the timer queue; the
    /// host's timer service may still be destroying the dequeued payload.
    /// Timer callbacks must not synchronously wait for this owner.
    #[cfg(any(target_arch = "x86_64", target_arch = "loongarch64"))]
    fn cancel_timer_and_wait(&self, handle: Self::TimerHandle) -> AxVmResult<()> {
        loop {
            match self.cancel_timer(handle)? {
                HostTimerCancelOutcome::Cancelled | HostTimerCancelOutcome::AlreadyCompleted => {
                    return Ok(());
                }
                HostTimerCancelOutcome::CancellationDeferred => crate::host::task::yield_now(),
            }
        }
    }
}

/// Host CPU topology and affinity operations.
pub trait HostCpu {
    /// CPU affinity mask type.
    type CpuMask: Send + Sync + 'static;

    /// Number of usable host CPUs.
    fn cpu_count(&self) -> usize;

    /// Current host CPU ID.
    fn this_cpu_id(&self) -> usize;
}

/// Host platform lifecycle and virtualization controls.
pub trait HostPlatform {
    /// Check whether hardware virtualization is available.
    fn has_hardware_support(&self) -> bool;

    /// Enable virtualization on the current host CPU.
    fn enable_virtualization_on_current_cpu(&self) -> AxVmResult;

    /// Attempts to enable virtualization on every host CPU. Unsupported
    /// secondary CPUs stay available to the host, but cannot execute vCPUs.
    /// Failed or incomplete initialization is reported to the caller.
    fn enable_virtualization_on_all_cpus(&self) -> AxVmResult;
}
