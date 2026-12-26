//! Host synchronization for the IRQ registry and cross-CPU transport tests.

use core::{
    panic::Location,
    sync::atomic::{AtomicBool, Ordering},
};

use ax_sync::interface::{
    AcquireResult, CONTEXT_IRQSAVE, CONTEXT_PREEMPT_IRQSAVE, ContextOps, ContextState, LockMetadata,
};

std::thread_local! {
    pub(crate) static IRQS_ENABLED: core::cell::Cell<bool> = const { core::cell::Cell::new(true) };
}

struct TestContextOps;

#[ax_crate_interface::impl_interface]
impl ContextOps for TestContextOps {
    fn enter(context: u8) -> ContextState {
        let irqs_enabled = matches!(context, CONTEXT_IRQSAVE | CONTEXT_PREEMPT_IRQSAVE)
            && IRQS_ENABLED.replace(false);
        ContextState::new(0, usize::from(irqs_enabled))
    }

    fn exit(context: u8, state: ContextState) {
        if matches!(context, CONTEXT_IRQSAVE | CONTEXT_PREEMPT_IRQSAVE) {
            IRQS_ENABLED.set(state.irq() != 0);
        }
    }

    fn irq_return_preempt_enter() -> usize {
        0
    }

    fn irq_return_preempt_exit(_state: usize) {}

    fn hardirq_enter() {}

    fn hardirq_exit() {}
}

#[ax_crate_interface::impl_interface]
impl ax_sync::interface::SpinOps for TestContextOps {
    fn acquire(
        locked: &AtomicBool,
        _metadata: &LockMetadata,
        _addr: usize,
        context: u8,
        _subclass: u32,
        _caller: &'static Location<'static>,
    ) -> ContextState {
        let state = Self::enter(context);
        while locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        state
    }

    fn try_acquire(
        locked: &AtomicBool,
        _metadata: &LockMetadata,
        _addr: usize,
        context: u8,
        _subclass: u32,
        _caller: &'static Location<'static>,
    ) -> AcquireResult {
        let state = Self::enter(context);
        let acquired = locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok();
        if !acquired {
            Self::exit(context, state);
        }
        AcquireResult::new(acquired, state)
    }

    fn release(locked: &AtomicBool, _addr: usize, context: u8, state: ContextState) {
        locked.store(false, Ordering::Release);
        Self::exit(context, state);
    }

    fn force_release(locked: &AtomicBool, _addr: usize, _context: u8) {
        locked.store(false, Ordering::Release);
    }

    fn is_locked(locked: &AtomicBool) -> bool {
        locked.load(Ordering::Acquire)
    }
}
