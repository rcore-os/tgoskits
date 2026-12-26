//! Processor trap delivery to architecture-independent kernel handlers.

use core::{
    fmt,
    sync::atomic::{AtomicUsize, Ordering},
};

use ax_memory_addr::VirtAddr;

/// Installs the live processor's runtime trap vectors.
#[trait_ffi::def_extern_trait(mod_path = "arch::trap", gen_caller)]
pub trait TrapVectors {
    /// Initializes the runtime trap entry on the current processor.
    ///
    /// # Safety
    ///
    /// The boot handoff must have installed a live CPU area and the kernel
    /// mapping. The caller must mask interrupts and own processor bring-up.
    unsafe fn init_cpu_traps();
}

/// Terminal CPU faults are handed directly to the runtime that owns the image.
#[trait_ffi::def_extern_trait(mod_path = "arch::trap")]
pub trait FatalTrap {
    /// Emits a bounded diagnostic and terminates without allocating, sleeping,
    /// dereferencing recorded addresses, or unwinding the interrupted thread.
    fn terminate(record: fmt::Arguments<'_>) -> !;
}

/// Privilege domain that owns a saved register image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrapOrigin {
    /// The trap interrupted kernel execution.
    Kernel,
    /// The trap interrupted a less-privileged user context.
    User,
}

/// IRQ trap hook type.
pub type IrqHandler = fn(usize, TrapOrigin, Option<InterruptedContext>) -> bool;

/// Page-fault trap hook type.
pub type PageFaultHandler = fn(VirtAddr, PageFaultFlags) -> bool;

/// Privilege of an interrupted execution context.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InterruptedPrivilege {
    /// Less-privileged user execution.
    User,
    /// Privileged kernel execution.
    Kernel,
}

/// Value-only IRQ sampling input. It never retains a pointer into a trap stack.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InterruptedContext {
    /// Saved instruction pointer.
    pub pc: usize,
    /// Stack pointer of the interrupted context.
    pub sp: usize,
    /// Saved frame pointer.
    pub fp: usize,
    /// Link register when supplied by the architecture.
    pub lr: Option<usize>,
    /// Privilege of the interrupted context.
    pub privilege: InterruptedPrivilege,
}

bitflags::bitflags! {
    /// Access information reported by a CPU page-fault trap.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PageFaultFlags: usize {
        /// The faulting access was a read.
        const READ = 1 << 0;
        /// The faulting access was a write.
        const WRITE = 1 << 1;
        /// The faulting access was an instruction fetch.
        const EXECUTE = 1 << 2;
        /// The fault came from a less-privileged user context.
        const USER = 1 << 3;
    }
}

fn default_irq_handler(
    irq: usize,
    _origin: TrapOrigin,
    _context: Option<InterruptedContext>,
) -> bool {
    log::trace!("IRQ {irq} triggered");
    false
}

fn default_page_fault_handler(addr: VirtAddr, flags: PageFaultFlags) -> bool {
    log::warn!("Page fault at {addr:#x} with flags {flags:?}");
    false
}

static IRQ_HANDLER: AtomicUsize = AtomicUsize::new(0);
static PAGE_FAULT_HANDLER: AtomicUsize = AtomicUsize::new(0);

/// Installs the global IRQ trap hook and returns the previous one.
pub fn set_irq_handler(handler: IrqHandler) -> IrqHandler {
    let old = IRQ_HANDLER.swap(handler as usize, Ordering::AcqRel);
    if old == 0 {
        default_irq_handler
    } else {
        // SAFETY: the atomic only stores function pointers of type `IrqHandler`.
        unsafe { core::mem::transmute::<usize, IrqHandler>(old) }
    }
}

/// Installs the global page-fault trap hook and returns the previous one.
pub fn set_page_fault_handler(handler: PageFaultHandler) -> PageFaultHandler {
    let old = PAGE_FAULT_HANDLER.swap(handler as usize, Ordering::AcqRel);
    if old == 0 {
        default_page_fault_handler
    } else {
        // SAFETY: the atomic only stores function pointers of type `PageFaultHandler`.
        unsafe { core::mem::transmute::<usize, PageFaultHandler>(old) }
    }
}

/// Dispatches an IRQ through the runtime-registered handler, or the default handler.
pub fn dispatch_irq(irq: usize, origin: TrapOrigin, context: Option<InterruptedContext>) -> bool {
    let handler = IRQ_HANDLER.load(Ordering::Acquire);
    let handler = if handler == 0 {
        default_irq_handler
    } else {
        // SAFETY: the atomic only stores function pointers of type `IrqHandler`.
        unsafe { core::mem::transmute::<usize, IrqHandler>(handler) }
    };
    handler(irq, origin, context)
}

/// Dispatches a page fault through the runtime-registered handler, or the default handler.
pub fn dispatch_page_fault(addr: VirtAddr, flags: PageFaultFlags) -> bool {
    let handler = PAGE_FAULT_HANDLER.load(Ordering::Acquire);
    let handler = if handler == 0 {
        default_page_fault_handler
    } else {
        // SAFETY: the atomic only stores function pointers of type `PageFaultHandler`.
        unsafe { core::mem::transmute::<usize, PageFaultHandler>(handler) }
    };
    handler(addr, flags)
}

/// Dispatches an IRQ to the installed trap hook.
pub fn irq_handler(irq: usize) -> bool {
    dispatch_irq(irq, TrapOrigin::Kernel, None)
}

/// Dispatches a page fault to the installed trap hook.
pub fn page_fault_handler(addr: VirtAddr, flags: PageFaultFlags) -> bool {
    dispatch_page_fault(addr, flags)
}
