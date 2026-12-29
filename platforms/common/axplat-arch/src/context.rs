//! Binding of the official processor's task context storage and switching.

pub use ax_cpu::context::{KernelTlsBase, KernelTrapFrame, TaskAnchor, TaskContext, UserRegisters};
use ax_plat::arch::context;

ax_plat::arch::bind_native_backend! {
    use core::{alloc::Layout, ptr::NonNull};

    use ax_cpu::VirtAddr;
    use ax_plat::arch::context::TaskContextStorage;

    struct NativeTaskContextBackend;

    // SAFETY: one concrete native register image backs this binding. The context
    // allocation has its exact layout, and the raw switch transfers ownership only
    // after the scheduler completes publication with local interrupts disabled.
    ax_plat::arch::context::task_context_backend::impl_trait! {
        unsafe impl TaskContextBackend for NativeTaskContextBackend {
            fn layout() -> Layout {
                Layout::new::<TaskContext>()
            }

            fn initial_stack_size() -> usize {
                TaskContext::INITIAL_STACK_SIZE
            }

            unsafe fn initialize(storage: NonNull<TaskContextStorage>) {
                unsafe { storage.cast::<TaskContext>().write(TaskContext::new()) };
            }

            unsafe fn destroy(storage: NonNull<TaskContextStorage>) {
                unsafe { storage.cast::<TaskContext>().drop_in_place() };
            }

            unsafe fn init(
                storage: NonNull<TaskContextStorage>,
                entry: unsafe extern "C" fn() -> !,
                stack_top: VirtAddr,
                tls: context::KernelTlsBase,
            ) {
                unsafe {
                    storage.cast::<TaskContext>().as_mut().init(
                        entry as usize,
                        stack_top,
                        KernelTlsBase::new(tls.as_usize()),
                    );
                }
            }

            unsafe fn set_task_anchor(storage: NonNull<TaskContextStorage>, anchor: context::TaskAnchor) {
                unsafe { storage.cast::<TaskContext>().as_mut() }
                    .set_task_anchor(TaskAnchor::new(anchor.as_non_null()));
            }

            unsafe fn task_anchor(storage: NonNull<TaskContextStorage>) -> Option<context::TaskAnchor> {
                unsafe { storage.cast::<TaskContext>().as_ref() }
                    .task_anchor()
                    .map(|anchor| context::TaskAnchor::new(anchor.as_non_null()))
            }

            unsafe fn prepare_switch(
                previous: NonNull<TaskContextStorage>,
                next: NonNull<TaskContextStorage>,
            ) {
                unsafe {
                    previous.cast::<TaskContext>().as_mut()
                        .prepare_switch_to(next.cast::<TaskContext>().as_ref());
                }
            }

            unsafe fn switch(previous: NonNull<TaskContextStorage>, next: NonNull<TaskContextStorage>) {
                unsafe {
                    TaskContext::switch_raw(previous.cast().as_ptr(), next.cast().as_ptr());
                }
            }
        }
    }
}

fn native_storage(context: &context::TaskContext) -> core::ptr::NonNull<TaskContext> {
    if ax_plat::arch::HOST_TEST {
        panic!("native registers are unavailable in a hosted task context")
    } else {
        context.storage().cast()
    }
}

/// Borrows a native context for an architecture-specific kernel operation.
///
/// # Safety
/// The caller must link the official backend and exclude context mutation
/// for the duration of the borrow.
pub unsafe fn native_task_context(context: &context::TaskContext) -> &TaskContext {
    // SAFETY: the caller guarantees that the selected backend owns this storage.
    unsafe { native_storage(context).as_ref() }
}

/// Mutably borrows a native context for an architecture-specific operation.
///
/// # Safety
/// The caller must link the official backend and exclusively own the context.
pub unsafe fn native_task_context_mut(context: &mut context::TaskContext) -> &mut TaskContext {
    // SAFETY: the caller guarantees exclusive access to this native allocation.
    unsafe { native_storage(context).as_mut() }
}
