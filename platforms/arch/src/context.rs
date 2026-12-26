//! Compile-time binding of official processor register layouts.

pub use ax_cpu::context::{KernelTlsBase, TaskAnchor};
use ax_plat::arch::context::ExecutionContext;

/// Official register state for the architecture selected by the target triple.
pub struct NativeContext;

impl ExecutionContext for NativeContext {
    type Task = ax_cpu::context::TaskContext;
    type UserRegisters = ax_cpu::context::UserRegisters;
    type KernelTrapFrame<'trap> = ax_cpu::context::KernelTrapFrame<'trap>;
}

/// Saved kernel task context.
pub type TaskContext = <NativeContext as ExecutionContext>::Task;
/// Register image owned by an interrupted user context.
pub type UserRegisters = <NativeContext as ExecutionContext>::UserRegisters;
/// View of a live kernel trap frame.
pub type KernelTrapFrame<'trap> = <NativeContext as ExecutionContext>::KernelTrapFrame<'trap>;

use ax_plat::arch::context;

type NativeTaskContext = ax_cpu::context::TaskContext;

ax_plat::arch::bind_native_backend! {
    use core::{alloc::Layout, ptr::NonNull};

    use ax_cpu::VirtAddr;
    use ax_plat::arch::context::TaskContextStorage;

    // SAFETY: one concrete native register image backs this binding. The context
    // allocation has its exact layout, and the raw switch transfers ownership only
    // after the scheduler completes publication with local interrupts disabled.
    ax_plat::arch::context::task_context_backend::impl_trait! {
        unsafe impl TaskContextBackend for NativeContext {
            fn layout() -> Layout {
                Layout::new::<NativeTaskContext>()
            }

            fn initial_stack_size() -> usize {
                NativeTaskContext::INITIAL_STACK_SIZE
            }

            unsafe fn initialize(storage: NonNull<TaskContextStorage>) {
                unsafe { storage.cast::<NativeTaskContext>().write(NativeTaskContext::new()) };
            }

            unsafe fn destroy(storage: NonNull<TaskContextStorage>) {
                unsafe { storage.cast::<NativeTaskContext>().drop_in_place() };
            }

            unsafe fn init(
                storage: NonNull<TaskContextStorage>,
                entry: unsafe extern "C" fn() -> !,
                stack_top: VirtAddr,
                tls: context::KernelTlsBase,
            ) {
                unsafe {
                    storage.cast::<NativeTaskContext>().as_mut().init(
                        entry as usize,
                        stack_top,
                        KernelTlsBase::new(tls.as_usize()),
                    );
                }
            }

            unsafe fn set_task_anchor(storage: NonNull<TaskContextStorage>, anchor: context::TaskAnchor) {
                let pointer = NonNull::new(anchor.as_ptr()).expect("task anchor must be non-null");
                unsafe { storage.cast::<NativeTaskContext>().as_mut() }
                    .set_task_anchor(TaskAnchor::new(pointer));
            }

            unsafe fn task_anchor(storage: NonNull<TaskContextStorage>) -> Option<context::TaskAnchor> {
                unsafe { storage.cast::<NativeTaskContext>().as_ref() }
                    .task_anchor()
                    .map(|anchor| {
                        context::TaskAnchor::new(
                            NonNull::new(anchor.as_ptr()).expect("task anchor must be non-null"),
                        )
                    })
            }

            unsafe fn prepare_switch(
                previous: NonNull<TaskContextStorage>,
                next: NonNull<TaskContextStorage>,
            ) {
                unsafe {
                    previous.cast::<NativeTaskContext>().as_mut()
                        .prepare_switch_to(next.cast::<NativeTaskContext>().as_ref());
                }
            }

            unsafe fn switch(previous: NonNull<TaskContextStorage>, next: NonNull<TaskContextStorage>) {
                unsafe {
                    NativeTaskContext::switch_raw(previous.cast().as_ptr(), next.cast().as_ptr());
                }
            }
        }
    }
}

/// Borrows a native context for an architecture-specific kernel operation.
///
/// # Safety
/// The caller must link the official backend and exclude context mutation
/// for the duration of the borrow.
pub unsafe fn native_task_context(context: &context::TaskContext) -> &TaskContext {
    assert!(
        !ax_plat::arch::HOST_TEST,
        "native registers are unavailable in a hosted task context"
    );
    // SAFETY: the caller guarantees that the selected backend owns this storage.
    unsafe { context.storage().cast::<NativeTaskContext>().as_ref() }
}

/// Mutably borrows a native context for an architecture-specific operation.
///
/// # Safety
/// The caller must link the official backend and exclusively own the context.
pub unsafe fn native_task_context_mut(context: &mut context::TaskContext) -> &mut TaskContext {
    assert!(
        !ax_plat::arch::HOST_TEST,
        "native registers are unavailable in a hosted task context"
    );
    // SAFETY: the caller guarantees exclusive access to this native allocation.
    unsafe { context.storage().cast::<NativeTaskContext>().as_mut() }
}
