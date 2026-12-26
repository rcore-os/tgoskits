use core::sync::atomic::{AtomicBool, Ordering};

pub(super) struct NativeFixtureProvider;

// SAFETY: The provider stores one AtomicBool in each mutex's private inline
// storage, uses Acquire/Release ordering, and returns a paired state token.
// The bare-metal fixture is single-hart and never calls rsext4 in an IRQ.
#[rsext4::sync::impl_extern_trait]
unsafe impl rsext4::sync::mutex::MutexOps for NativeFixtureProvider {
    fn init(storage: &mut rsext4::sync::mutex::MutexStorage) {
        // SAFETY: This provider owns the erased backend type for these storages.
        unsafe { storage.init_backend(|| AtomicBool::new(false)) };
    }

    fn lock(req: rsext4::sync::mutex::MutexRequest<'_>) -> rsext4::sync::mutex::MutexState {
        loop {
            if let Some(state) = Self::try_lock_fixture(req.storage()) {
                return state;
            }
            core::hint::spin_loop();
        }
    }

    fn try_lock(
        req: rsext4::sync::mutex::MutexRequest<'_>,
    ) -> Option<rsext4::sync::mutex::MutexState> {
        Self::try_lock_fixture(req.storage())
    }

    unsafe fn unlock(
        storage: &rsext4::sync::mutex::MutexStorage,
        state: rsext4::sync::mutex::MutexState,
    ) {
        // SAFETY: This state belongs to the successful acquisition being released.
        let _ = unsafe { state.take::<()>() };
        // SAFETY: init installed this exact backend type before publication.
        let raw = unsafe { storage.backend::<AtomicBool>() }
            .expect("fixture mutex storage must be initialized");
        raw.store(false, Ordering::Release);
    }

    fn is_locked(storage: &rsext4::sync::mutex::MutexStorage) -> bool {
        // SAFETY: This provider exclusively owns the AtomicBool representation.
        unsafe { storage.backend::<AtomicBool>() }.is_some_and(|raw| raw.load(Ordering::Relaxed))
    }

    fn destroy(storage: &mut rsext4::sync::mutex::MutexStorage) {
        // SAFETY: This provider initialized the erased object as AtomicBool.
        unsafe { storage.destroy_backend::<AtomicBool>() };
    }
}

impl NativeFixtureProvider {
    fn try_lock_fixture(
        storage: &rsext4::sync::mutex::MutexStorage,
    ) -> Option<rsext4::sync::mutex::MutexState> {
        // SAFETY: This provider uses the same AtomicBool type initialized above.
        let raw = unsafe { storage.backend::<AtomicBool>() }?;
        raw.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(rsext4::sync::mutex::MutexState::new)
    }
}
