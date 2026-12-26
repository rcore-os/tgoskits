//! Types for compile-time selection of the processor's execution state.

use alloc::alloc::{alloc, dealloc};
use core::{alloc::Layout, ptr::NonNull};

use ax_memory_addr::VirtAddr;

/// Architecture-specific execution state used by a kernel build.
///
/// Concrete register layouts are selected by the platform adapter at compile
/// time. The common contract never erases context storage or assumes its size.
pub trait ExecutionContext {
    /// Saved state used when switching kernel tasks.
    type Task;
    /// Register image owned by the interrupted user context.
    type UserRegisters;
    /// Callback view of an active kernel trap frame.
    type KernelTrapFrame<'trap>;
}

/// Thread-local storage base owned by the executing kernel context.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct KernelTlsBase(usize);

impl KernelTlsBase {
    /// Wraps the virtual address of a kernel TLS base.
    pub const fn new(address: usize) -> Self {
        Self(address)
    }

    /// Returns the virtual address.
    pub const fn as_usize(self) -> usize {
        self.0
    }
}

/// Opaque address of a task-owned kernel execution-context header.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TaskAnchor(NonNull<()>);

impl TaskAnchor {
    /// Retains the identity of a pinned runtime header without dereferencing it.
    pub const fn new<T>(pointer: NonNull<T>) -> Self {
        Self(pointer.cast())
    }

    /// Returns the erased header address.
    pub const fn as_ptr(self) -> *mut () {
        self.0.as_ptr()
    }
}

/// Opaque allocation holding one architecture's initialized task register state.
///
/// Only the backend may form references to the concrete register image. The
/// generic scheduler keeps a unique allocation owner and passes raw addresses
/// across the context switch.
pub struct TaskContextStorage {
    _private: [u8; 0],
}

/// The unique owner of a stable, initialized processor context allocation.
///
/// Allocation can fail during task construction. Neither preparing nor
/// performing a switch allocates or moves the hardware register image.
pub struct TaskContext {
    storage: NonNull<TaskContextStorage>,
    layout: Layout,
}

impl TaskContext {
    /// Allocates a saved context that can receive the current execution state.
    pub fn try_new() -> Option<Self> {
        let layout = task_context_backend::layout();
        assert_ne!(layout.size(), 0, "task context layout must be nonempty");
        // SAFETY: the backend supplies a valid, nonempty allocation layout.
        let storage = NonNull::new(unsafe { alloc(layout) })?.cast();
        // SAFETY: this fresh allocation uniquely holds the backend's layout.
        unsafe { task_context_backend::initialize(storage) };
        Some(Self { storage, layout })
    }

    /// Returns the stack bytes consumed by initializing a fresh task.
    pub fn initial_stack_size() -> usize {
        task_context_backend::initial_stack_size()
    }

    /// Prepares the first execution of a task.
    ///
    /// # Safety
    ///
    /// The caller must retain an exclusively owned, writable, 16-byte-aligned
    /// stack with room for the initial frame and the entry function. The TLS
    /// base must remain valid for every execution of this context.
    pub unsafe fn init(
        &mut self,
        entry: unsafe extern "C" fn() -> !,
        stack_top: VirtAddr,
        tls: KernelTlsBase,
    ) {
        // SAFETY: the allocation is initialized and the caller owns the stack.
        unsafe { task_context_backend::init(self.storage, entry, stack_top, tls) };
    }

    /// Records the header this context will publish when it becomes current.
    pub fn set_task_anchor(&mut self, anchor: TaskAnchor) {
        // SAFETY: this owner exclusively accesses the initialized context.
        unsafe { task_context_backend::set_task_anchor(self.storage, anchor) }
    }

    /// Returns the header bound to this saved context.
    pub fn task_anchor(&self) -> Option<TaskAnchor> {
        // SAFETY: this owner keeps the backend's initialized allocation live.
        unsafe { task_context_backend::task_anchor(self.storage) }
    }

    /// Completes hardware preparation before publishing the new task.
    ///
    /// # Safety
    ///
    /// The caller must own an IRQ-masked scheduler switch and keep both
    /// contexts and their task anchors live until the switch tail completes.
    pub unsafe fn prepare_switch_to(&mut self, next: &Self) -> PreparedTaskContext {
        // SAFETY: the caller retains both contexts through the switch.
        unsafe { task_context_backend::prepare_switch(self.storage, next.storage) };
        PreparedTaskContext {
            previous: self.storage,
            next: next.storage,
        }
    }

    /// Returns the storage address for backend-specific register operations.
    #[doc(hidden)]
    pub fn storage(&self) -> NonNull<TaskContextStorage> {
        self.storage
    }
}

/// One prepared switch between task-owned register images.
#[must_use = "the scheduler must consume the prepared register transfer"]
pub struct PreparedTaskContext {
    previous: NonNull<TaskContextStorage>,
    next: NonNull<TaskContextStorage>,
}

impl PreparedTaskContext {
    /// Saves the outgoing register image and enters the prepared next task.
    ///
    /// # Safety
    ///
    /// The caller must own the final IRQ-masked scheduler switch. Both
    /// contexts, task anchors, and stacks must stay live through the machine
    /// transfer, and the scheduler must have committed current publication.
    pub unsafe fn switch(self) {
        // SAFETY: both addresses are retained after preparation with no Rust
        // borrow of either register image across the actual transfer.
        unsafe { task_context_backend::switch(self.previous, self.next) }
    }
}

impl Drop for TaskContext {
    fn drop(&mut self) {
        // SAFETY: this owner destroys the initialized register image and
        // releases its allocation exactly once while it is not runnable.
        unsafe {
            task_context_backend::destroy(self.storage);
            dealloc(self.storage.cast().as_ptr(), self.layout);
        }
    }
}

/// Static provider of processor execution state.
///
/// # Safety
///
/// Every method must interpret its storage using the same concrete layout.
/// Initialization must fully construct the register image and destruction
/// must release any resources it owns. The actual switch must neither allocate
/// nor introduce references that survive the machine context transfer.
#[trait_ffi::def_extern_trait(mod_path = "arch::context")]
pub unsafe trait TaskContextBackend {
    /// Returns the nonempty storage layout for one concrete context.
    fn layout() -> Layout;

    /// Returns the byte size of the initial frame on the kernel stack.
    fn initial_stack_size() -> usize;

    /// Constructs a context that can receive the current execution state.
    ///
    /// # Safety
    /// The storage must be uninitialized, uniquely owned, and match `layout()`.
    unsafe fn initialize(storage: NonNull<TaskContextStorage>);

    /// Destroys the initialized context in place.
    ///
    /// # Safety
    /// The storage must be live and initialized, with no active execution.
    unsafe fn destroy(storage: NonNull<TaskContextStorage>);

    /// Initializes a previously constructed context for its first execution.
    ///
    /// # Safety
    /// The caller must keep the stack and TLS live throughout the task's life.
    unsafe fn init(
        storage: NonNull<TaskContextStorage>,
        entry: unsafe extern "C" fn() -> !,
        stack_top: VirtAddr,
        tls: KernelTlsBase,
    );

    /// Binds a current-task header to an initialized context.
    ///
    /// # Safety
    /// The caller must have exclusive access to a live initialized context.
    unsafe fn set_task_anchor(storage: NonNull<TaskContextStorage>, anchor: TaskAnchor);

    /// Reads the context's bound header.
    ///
    /// # Safety
    /// The storage must contain a live initialized context.
    unsafe fn task_anchor(storage: NonNull<TaskContextStorage>) -> Option<TaskAnchor>;

    /// Prepares the outgoing and incoming state before current publication.
    ///
    /// # Safety
    /// The caller must own a valid scheduler switch with local interrupts masked.
    unsafe fn prepare_switch(
        previous: NonNull<TaskContextStorage>,
        next: NonNull<TaskContextStorage>,
    );

    /// Performs the final processor transfer with both contexts fully prepared.
    ///
    /// # Safety
    /// The caller must own both contexts through the IRQ-masked switch.
    unsafe fn switch(previous: NonNull<TaskContextStorage>, next: NonNull<TaskContextStorage>);
}
