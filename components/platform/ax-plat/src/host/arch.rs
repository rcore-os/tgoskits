//! Host-owned processor state for unit and integration tests.

use core::{
    alloc::Layout,
    cell::Cell,
    ptr::NonNull,
    sync::atomic::{Ordering, fence},
};

use crate::{
    arch::context::{KernelTlsBase, TaskAnchor, TaskContextStorage},
    mem::VirtAddr,
};

std::thread_local! {
    static IRQS_ENABLED: Cell<bool> = const { Cell::new(true) };
}

struct HostCpu;

crate::arch::interrupt::local_interrupts::impl_trait! {
    impl LocalInterrupts for HostCpu {
        fn enable_irqs() {
            IRQS_ENABLED.set(true);
        }

        fn disable_irqs() {
            IRQS_ENABLED.set(false);
        }

        fn irqs_enabled() -> bool {
            IRQS_ENABLED.get()
        }

        fn wait_for_irqs() {
            panic!("host test entered the hardware interrupt wait");
        }

        fn wait_for_irqs_disabled() {
            panic!("host test entered the hardware interrupt wait");
        }

        fn halt() {
            panic!("host test tried to halt the processor");
        }
    }
}

crate::arch::barrier::processor_barriers::impl_trait! {
    impl ProcessorBarriers for HostCpu {
        fn synchronize_page_table_writes() {
            fence(Ordering::SeqCst);
        }

        fn data_fence() {
            fence(Ordering::SeqCst);
        }
    }
}

struct HostTaskContext {
    anchor: Option<TaskAnchor>,
}

// SAFETY: this backend exclusively owns its exact layout, records a pinned
// header, and rejects hardware context transfer in the host process.
crate::arch::context::task_context_backend::impl_trait! {
    unsafe impl TaskContextBackend for HostCpu {
        fn layout() -> Layout {
            Layout::new::<HostTaskContext>()
        }

        fn initial_stack_size() -> usize {
            // No hardware register frame is constructed on a host stack.
            0
        }

        unsafe fn initialize(storage: NonNull<TaskContextStorage>) {
            // SAFETY: the caller supplies uninitialized storage with this layout.
            unsafe { storage.cast::<HostTaskContext>().write(HostTaskContext { anchor: None }) };
        }

        unsafe fn destroy(storage: NonNull<TaskContextStorage>) {
            // SAFETY: the caller uniquely owns the initialized allocation.
            unsafe { storage.cast::<HostTaskContext>().drop_in_place() };
        }

        unsafe fn init(
            _storage: NonNull<TaskContextStorage>,
            _entry: unsafe extern "C" fn() -> !,
            stack_top: VirtAddr,
            _tls: KernelTlsBase,
        ) {
            assert_ne!(stack_top.as_usize(), 0, "host task must own a stack");
            assert!(stack_top.as_usize().is_multiple_of(16), "host task stack must be aligned");
        }

        unsafe fn set_task_anchor(storage: NonNull<TaskContextStorage>, anchor: TaskAnchor) {
            // SAFETY: the caller exclusively owns the initialized context.
            unsafe { storage.cast::<HostTaskContext>().as_mut().anchor = Some(anchor) };
        }

        unsafe fn task_anchor(storage: NonNull<TaskContextStorage>) -> Option<TaskAnchor> {
            // SAFETY: the caller keeps the initialized allocation live.
            unsafe { storage.cast::<HostTaskContext>().as_ref().anchor }
        }

        unsafe fn prepare_switch(
            previous: NonNull<TaskContextStorage>,
            next: NonNull<TaskContextStorage>,
        ) {
            assert_ne!(previous, next, "host switch must identify distinct contexts");
        }

        unsafe fn switch(_previous: NonNull<TaskContextStorage>, _next: NonNull<TaskContextStorage>) {
            panic!("host test entered the hardware context switch");
        }
    }
}
