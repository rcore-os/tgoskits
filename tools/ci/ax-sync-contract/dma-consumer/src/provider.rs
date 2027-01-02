//! Simulate one CPU with no real IRQs. Only use the DMA re-exports.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use dma_api::sync::{
    context::{CONTEXT_PREEMPT_IRQSAVE, ContextOps, ContextState},
    impl_extern_trait,
    spin::{SpinOps, SpinPolicy, SpinRequest, SpinState, SpinStorage},
};

static DEPTH: AtomicUsize = AtomicUsize::new(0);
static RELEASES: AtomicUsize = AtomicUsize::new(0);

pub fn assert_balanced() {
    assert!(releases() > 0);
    assert_eq!(DEPTH.load(Ordering::Relaxed), 0);
}

pub fn releases() -> usize {
    RELEASES.load(Ordering::Relaxed)
}

struct Provider;

// SAFETY: The single-threaded image has no scheduler or IRQs. Each scope
// restores the exact simulated nesting depth saved on entry.
#[impl_extern_trait]
unsafe impl ContextOps for Provider {
    fn enter(context: u8) -> ContextState {
        assert_eq!(context, CONTEXT_PREEMPT_IRQSAVE);
        ContextState::new(DEPTH.fetch_add(1, Ordering::Relaxed), context.into())
    }

    unsafe fn exit(context: u8, state: ContextState) {
        assert_eq!(state.irq(), usize::from(context));
        assert_eq!(DEPTH.fetch_sub(1, Ordering::Relaxed), state.preempt() + 1);
    }
}

// SAFETY: Each successful acquire has one release using the same storage.
// This image has no preemption outside the simulated context above.
#[impl_extern_trait]
unsafe impl SpinOps for Provider {
    fn init(_: &mut SpinStorage) {}

    fn lock(req: SpinRequest<'_>) -> SpinState {
        Self::try_lock(req).expect("recursive lock in single-CPU fixture")
    }

    fn try_lock(req: SpinRequest<'_>) -> Option<SpinState> {
        assert_eq!(req.policy(), SpinPolicy::IrqSave);
        let depth = DEPTH.load(Ordering::Relaxed);
        assert_ne!(depth, 0);
        word(req.storage())
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| SpinState::new(depth))
    }

    unsafe fn unlock(storage: &SpinStorage, state: SpinState) {
        // SAFETY: Successful acquisitions always store a usize depth.
        let depth = unsafe { state.take::<usize>() };
        assert_eq!(DEPTH.load(Ordering::Relaxed), depth);
        assert!(word(storage).swap(false, Ordering::Release));
        RELEASES.fetch_add(1, Ordering::Relaxed);
    }

    fn is_locked(storage: &SpinStorage) -> bool {
        word(storage).load(Ordering::Acquire)
    }

    fn destroy(storage: &mut SpinStorage) {
        assert!(!Self::is_locked(storage));
    }
}

fn word(storage: &SpinStorage) -> &AtomicBool {
    // SAFETY: No provider replaces the const-initialized native atomic.
    unsafe { storage.native() }
}

#[cfg(feature = "duplicate-context")]
mod duplicate {
    use super::*;

    struct Second;

    // SAFETY: The same simulated CPU contract applies to both definitions.
    #[impl_extern_trait]
    unsafe impl ContextOps for Second {
        fn enter(context: u8) -> ContextState {
            Provider::enter(context)
        }

        unsafe fn exit(context: u8, state: ContextState) {
            // SAFETY: Both implementations use the same restore token.
            unsafe { Provider::exit(context, state) };
        }
    }
}
