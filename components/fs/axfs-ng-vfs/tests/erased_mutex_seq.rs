//! Verifies `SeqObject` per-open dynamic mutex initialization under an erased
//! `MutexOps` backend that requires `init_backend` before publication.

extern crate alloc;

use alloc::{format, sync::Arc};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ax_sync::mutex::{MutexOps, MutexRequest, MutexState, MutexStorage};
use axfs_ng_vfs::{
    NodeFlags, OpenAccess,
    tree::{DirectRwFsFileOps, SeqObject},
};

static INIT_COUNT: AtomicUsize = AtomicUsize::new(0);
static DESTROY_COUNT: AtomicUsize = AtomicUsize::new(0);
static ACQUIRED: AtomicUsize = AtomicUsize::new(0);
static RELEASED: AtomicUsize = AtomicUsize::new(0);

struct ErasedMutexProvider;

// SAFETY: This single-threaded integration test uses an atomic flag for
// exclusive access, initializes its erased storage in `init`, and pairs every
// lock acquisition with one release.
#[ax_sync::impl_extern_trait]
unsafe impl MutexOps for ErasedMutexProvider {
    fn init(storage: &mut MutexStorage) {
        // SAFETY: This provider exclusively stores `AtomicBool` in erased slots.
        unsafe { storage.init_backend(|| AtomicBool::new(false)) };
        INIT_COUNT.fetch_add(1, Ordering::Relaxed);
    }

    fn lock(req: MutexRequest<'_>) -> MutexState {
        // SAFETY: This provider only initializes storage with `AtomicBool`.
        let flag = unsafe { req.storage().backend::<AtomicBool>() }
            .expect("ax-sync backend is not initialized; call init_backend before publication");
        while flag.swap(true, Ordering::Acquire) {
            core::hint::spin_loop();
        }
        ACQUIRED.fetch_add(1, Ordering::Relaxed);
        MutexState::new(())
    }

    fn try_lock(req: MutexRequest<'_>) -> Option<MutexState> {
        // SAFETY: This provider only initializes storage with `AtomicBool`.
        let flag = unsafe { req.storage().backend::<AtomicBool>() }?;
        flag.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| {
                ACQUIRED.fetch_add(1, Ordering::Relaxed);
                MutexState::new(())
            })
    }

    unsafe fn unlock(storage: &MutexStorage, state: MutexState) {
        // SAFETY: `state` came from this provider's matching acquisition.
        unsafe { state.take::<()>() };
        // SAFETY: The active acquisition borrows its initialized `AtomicBool`.
        unsafe { storage.backend::<AtomicBool>() }
            .expect("ax-sync backend is not initialized; call init_backend before publication")
            .store(false, Ordering::Release);
        RELEASED.fetch_add(1, Ordering::Relaxed);
    }

    fn is_locked(storage: &MutexStorage) -> bool {
        // SAFETY: This provider only initializes storage with `AtomicBool`.
        unsafe { storage.backend::<AtomicBool>() }.is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    fn destroy(storage: &mut MutexStorage) {
        // SAFETY: The `AtomicBool` installed by `init` is uniquely borrowed here.
        if unsafe { storage.backend::<AtomicBool>() }.is_some() {
            // SAFETY: The initialized `AtomicBool` backend is dropped once here.
            unsafe { storage.destroy_backend::<AtomicBool>() };
            DESTROY_COUNT.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[test]
fn seq_object_opens_initialize_erased_mutex_and_isolate_caches() {
    let version = Arc::new(AtomicUsize::new(1));
    let version_for_seq = Arc::clone(&version);

    let init_before = INIT_COUNT.load(Ordering::Relaxed);
    let destroy_before = DESTROY_COUNT.load(Ordering::Relaxed);
    let acquired_before = ACQUIRED.load(Ordering::Relaxed);

    {
        let seq = SeqObject::new(move || {
            let current = version_for_seq.load(Ordering::Relaxed);
            Ok(format!("line-v{current}\n"))
        });
        assert_eq!(
            seq.flags().bits(),
            (NodeFlags::NON_CACHEABLE | NodeFlags::NO_SEEK_END).bits()
        );
        assert!(seq.open(OpenAccess::WRITE).unwrap().is_none());

        let first = seq
            .open(OpenAccess::READ)
            .unwrap()
            .expect("readable SeqObject open must allocate a per-open description");
        let second = seq
            .open(OpenAccess::READ)
            .unwrap()
            .expect("second readable SeqObject open must allocate a per-open description");
        assert_eq!(
            first.flags().bits(),
            (NodeFlags::NON_CACHEABLE | NodeFlags::NO_SEEK_END).bits()
        );
        assert_eq!(
            second.flags().bits(),
            (NodeFlags::NON_CACHEABLE | NodeFlags::NO_SEEK_END).bits()
        );

        let mut buf = [0u8; 32];

        // First read on description 1 exercises its erased mutex backend.
        let n = first.read_at(&mut buf[..5], 0).unwrap();
        assert_eq!(&buf[..n], b"line-");

        // Advance source content and perform the first read on description 2.
        version.store(2, Ordering::Relaxed);
        let n = second.read_at(&mut buf[..], 0).unwrap();
        assert_eq!(&buf[..n], b"line-v2\n");

        // Description 1 still finishes reading its own cached snapshot.
        let n = first.read_at(&mut buf[..], 5).unwrap();
        assert_eq!(&buf[..n], b"v1\n");
    }

    assert_eq!(INIT_COUNT.load(Ordering::Relaxed) - init_before, 3);
    assert_eq!(DESTROY_COUNT.load(Ordering::Relaxed) - destroy_before, 3);
    let acquired_after = ACQUIRED.load(Ordering::Relaxed);
    let released_after = RELEASED.load(Ordering::Relaxed);
    assert!(acquired_after >= acquired_before + 3);
    assert_eq!(acquired_after, released_after);
}
