//! Host synchronization for the IRQ registry and cross-CPU transport tests.

#[cfg(feature = "ipi")]
use core::sync::atomic::{AtomicBool, Ordering};

use ax_sync::context::{
    CONTEXT_IRQSAVE, CONTEXT_PREEMPT_IRQSAVE, ContextOps, ContextState, HardIrqOps, IrqReturnOps,
};
#[cfg(feature = "ipi")]
use ax_sync::spin::{SpinOps, SpinRequest, SpinState, SpinStorage};

std::thread_local! {
    pub(crate) static IRQS_ENABLED: core::cell::Cell<bool> = const { core::cell::Cell::new(true) };
}

struct TestSyncOps;

// SAFETY: the simulated IRQ state is thread-local and each exit restores the
// saved state on the originating thread. The fixture has no kernel scheduler.
#[ax_sync::impl_extern_trait]
unsafe impl ContextOps for TestSyncOps {
    fn enter(context: u8) -> ContextState {
        let irqs_enabled = matches!(context, CONTEXT_IRQSAVE | CONTEXT_PREEMPT_IRQSAVE)
            && IRQS_ENABLED.replace(false);
        ContextState::new(0, usize::from(irqs_enabled))
    }

    unsafe fn exit(context: u8, state: ContextState) {
        if matches!(context, CONTEXT_IRQSAVE | CONTEXT_PREEMPT_IRQSAVE) {
            IRQS_ENABLED.set(state.irq() != 0);
        }
    }
}

// SAFETY: the host fixture holds its IRQ-save scope through the paired
// IRQ-return hooks and has no kernel preemption state to restore.
#[ax_sync::impl_extern_trait]
unsafe impl IrqReturnOps for TestSyncOps {
    fn irq_return_preempt_enter() -> usize {
        0
    }

    unsafe fn irq_return_preempt_exit(_state: usize) {}
}

// SAFETY: this fixture has no scheduler accounting to update. These hooks
// leave the IRQ state managed by ContextOps untouched.
#[ax_sync::impl_extern_trait]
unsafe impl HardIrqOps for TestSyncOps {
    fn hardirq_enter() {}

    fn hardirq_exit() {}
}

// SAFETY: the atomic grants exclusive access with Acquire/Release ordering.
// There is no kernel scheduling state. The IRQ-save wrapper owns IRQ masking
// and outlives the lock acquisition. No token retains the address of storage.
#[cfg(feature = "ipi")]
#[ax_sync::impl_extern_trait]
unsafe impl SpinOps for TestSyncOps {
    fn init(_storage: &mut SpinStorage) {}

    fn lock(req: SpinRequest<'_>) -> SpinState {
        let locked = spin_word(req.storage());
        while locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        SpinState::new(())
    }

    fn try_lock(req: SpinRequest<'_>) -> Option<SpinState> {
        spin_word(req.storage())
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| SpinState::new(()))
    }

    unsafe fn unlock(storage: &SpinStorage, state: SpinState) {
        // SAFETY: both successful acquisition paths return a unit token.
        unsafe { state.take::<()>() };
        spin_word(storage).store(false, Ordering::Release);
    }

    fn is_locked(storage: &SpinStorage) -> bool {
        spin_word(storage).load(Ordering::Acquire)
    }

    fn destroy(_storage: &mut SpinStorage) {}
}

#[cfg(feature = "ipi")]
fn spin_word(storage: &SpinStorage) -> &AtomicBool {
    // SAFETY: the binding always uses the const-ready atomic representation.
    unsafe { storage.native() }
}
