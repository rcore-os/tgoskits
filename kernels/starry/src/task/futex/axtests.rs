use alloc::{borrow::Cow, sync::Arc};
use core::{
    sync::atomic::{AtomicUsize, Ordering as AtomicOrdering},
    time::Duration,
};

use ax_memory_addr::{MemoryAddr, PAGE_SIZE_4K, VirtAddr};
use ax_mm::paging::MappingFlags;
use ax_std::os::arceos::{
    task as scheduler,
    task::thread::current::{CurrentParkDisposition, PreparedCurrentPark},
};

use super::*;
use crate::mm::{MappingOperation, SharedMemoryObject};

mod fixture;
mod repark;
mod wake_retry;

struct PublicationObserver {
    hits: usize,
    blocking_forbidden: bool,
}

impl PublicationObserver {
    const fn new() -> Self {
        Self {
            hits: 0,
            blocking_forbidden: false,
        }
    }
}

impl WaitObserver for PublicationObserver {
    fn before_publish(&mut self, park: &PreparedCurrentPark) {
        self.hits += 1;
        self.blocking_forbidden = scheduler::thread::current::validate_blocking_context().is_err();
        // Inject the wake before the domain waiter is linked; the scheduler
        // retains it as a sticky park notification without needing a second task.
        let _ = park.wake_handle().wake();
    }
}

#[axtest::axtest]
fn coalesced_scheduler_wake_still_counts_each_selected_wait() {
    let prepared = ax_runtime::thread::builder("futex-wake-coalescing".into())
        .prepare(|| panic!("a wake batch must not activate a new thread"))
        .unwrap();
    let handle = prepared.thread_handle();
    let mut first = WakeBatch::new();
    let mut second = WakeBatch::new();
    // A task may observe WAIT_WOKEN and begin another generation before
    // the first selector drains its task-level wake_q node.
    first.push(handle.wake_handle());
    second.push(handle.wake_handle());
    let second_count = wake_batch(second);
    let first_count = wake_batch(first);
    drop(prepared);
    handle.join().unwrap();
    assert_eq!(first_count, 1);
    assert_eq!(
        second_count, 1,
        "coalescing scheduler delivery must not erase a selected futex wait"
    );
}

#[axtest::axtest]
fn empty_wake_op_leaves_fixed_buckets_empty() {
    let domain = Arc::new(FutexDomain::new_private());
    let source = ResolvedFutex {
        key: FutexKey::Private {
            mm_generation: domain.generation(),
            address: 0x1000,
        },
        domain: FutexDomainAccess::Private(Cow::Owned(domain.clone())),
    };
    let target = ResolvedFutex {
        key: FutexKey::Private {
            mm_generation: domain.generation(),
            address: 0x2000,
        },
        domain: FutexDomainAccess::Private(Cow::Owned(domain.clone())),
    };
    assert_eq!(source.wake_op(0, &target, 0, || Ok(false)), Ok(0));
    assert!(
        domain
            .buckets
            .iter()
            .all(|bucket| bucket.waiters.lock().is_empty())
    );
}

#[axtest::axtest]
fn nofault_failure_is_transactional() {
    let wait_queue = WaitQueue::new();
    let wait_result = wait_queue.wait_if_with_cleanup_nofault_with_task(
        || panic!("a failed nofault condition must not clone a user task"),
        u32::MAX,
        None,
        None,
        || Err(FutexAccessError::UserFault),
    );
    assert_eq!(
        wait_result,
        Err(FutexWaitError::Access(FutexAccessError::UserFault))
    );
    assert!(wait_queue.inner.lock().queue.is_empty());

    let domain = Arc::new(FutexDomain::new_private());
    let source = ResolvedFutex {
        key: FutexKey::Private {
            mm_generation: domain.generation(),
            address: 0x1000,
        },
        domain: FutexDomainAccess::Private(Cow::Owned(domain.clone())),
    };
    let target = ResolvedFutex {
        key: FutexKey::Private {
            mm_generation: domain.generation(),
            address: 0x2000,
        },
        domain: FutexDomainAccess::Private(Cow::Owned(domain.clone())),
    };

    assert_eq!(
        source.wake_op(1, &target, 1, || Err(FutexAccessError::UserFault)),
        Err(FutexAccessError::UserFault)
    );
    assert_eq!(
        source.requeue_to(&target, 1, u32::MAX, 1, || Err(FutexAccessError::Retry)),
        Err(FutexAccessError::Retry)
    );
    assert!(domain.buckets.iter().all(|bucket| {
        bucket
            .waiters
            .try_lock()
            .is_some_and(|waiters| waiters.is_empty())
    }));
}

#[axtest::axtest]
fn keys_follow_mm_and_backing_identity() {
    let first_mm = FutexDomain::new_private();
    let second_mm = FutexDomain::new_private();
    let first = FutexKey::Private {
        mm_generation: first_mm.generation(),
        address: 0x1000,
    };
    let same_mm = FutexKey::Private {
        mm_generation: first_mm.generation(),
        address: 0x1000,
    };
    let other_mm = FutexKey::Private {
        mm_generation: second_mm.generation(),
        address: 0x1000,
    };
    let make_shared = || {
        let start = VirtAddr::from(0x1000);
        let object = Arc::new(SharedMemoryObject::allocate(0x1000, 0x1000).unwrap());
        let operation = MappingOperation::new_shared(start, object);
        FutexKey::Shared {
            identity: operation.shared_futex_identity(start + 0x20).unwrap(),
        }
    };
    let same_file = make_shared();
    let alias = same_file.clone();
    let different_file = make_shared();

    assert!(first.same(&same_mm));
    assert!(!first.same(&other_mm));
    assert!(same_file.same(&alias));
    assert!(!same_file.same(&different_file));
}

#[axtest::axtest]
fn false_wait_condition_short_circuits() {
    let queue = WaitQueue::new();
    assert_eq!(
        queue.wait_if_with_cleanup_nofault_with_task(
            || panic!("false futex condition attempted to clone a user task"),
            u32::MAX,
            None,
            None,
            || Ok(false),
        ),
        Ok(false)
    );
}

#[axtest::axtest]
fn park_prepare_error_cleans_waiter() {
    let linked = AtomicUsize::new(1);
    let result = WaitQueue::begin_repark_with(
        || Err(scheduler::thread::TaskError::RuntimeFailure(0x4655_5458)),
        || {
            linked.store(0, AtomicOrdering::Release);
            WaiterCancellation::Cancelled
        },
    );
    assert!(result.is_err());
    assert_eq!(linked.load(AtomicOrdering::Acquire), 0);
}

#[axtest::axtest]
fn waiter_reservation_failure_is_transactional() {
    let bucket = FutexBucket::new();
    let reservation = bucket.reserve_waiter();
    let mut waiters = bucket.waiters.lock();
    let result = reserve_waiter_slot(&mut waiters, usize::MAX);
    let queue_is_empty = waiters.is_empty();
    drop(waiters);
    drop(reservation);
    assert_eq!(
        result,
        Err(FutexAccessError::Operation(crate::Errno::ENOMEM))
    );
    assert!(queue_is_empty);
    assert!(!bucket.has_pending_waiters());
}

#[axtest::axtest]
fn futex_publication_guard_is_transactional() {
    let (wait_result, queue_empty, clean, wait_state_clean, blocking_forbidden, hits) =
        fixture::run_user_task_bounded(
            "futex-publication-guard",
            Duration::from_millis(500),
            |task, _| {
                let context = FutexContext::new(&task);
                let resolved = context.resolve(0x1000, FutexKeyMode::Private);
                let mut observer = PublicationObserver::new();
                let wait_result = resolved.wait_nofault_until_impl(
                    &task,
                    u32::MAX,
                    None,
                    || Ok(true),
                    &mut observer,
                );
                let (_, bucket) = resolved.domain.domain().bucket(&resolved.key);
                let queue_empty = bucket.waiters.lock().is_empty();
                let clean = !bucket.has_pending_waiters();
                let wait_state_clean = fixture::wait_state_is_clean_and_reusable(&task);
                (
                    wait_result,
                    queue_empty,
                    clean,
                    wait_state_clean,
                    observer.blocking_forbidden,
                    observer.hits,
                )
            },
        );
    assert!(matches!(
        wait_result,
        Err(FutexWaitError::SchedulerNotification)
    ));
    assert!(queue_empty);
    assert!(clean);
    assert!(wait_state_clean);
    assert!(blocking_forbidden);
    assert_eq!(hits, 1);
}

#[axtest::axtest]
fn park_notification_rechecks_condition() {
    assert!(matches!(
        classify_park_notification(false, false),
        Ok(ParkNotificationAction::RecheckCondition)
    ));
    assert_eq!(
        classify_park_notification(true, false),
        Err(FutexAccessError::Operation(crate::Errno::EINTR))
    );
    assert_eq!(
        classify_park_notification(false, true),
        Err(FutexAccessError::Operation(crate::Errno::ETIMEDOUT))
    );
    assert!(matches!(
        finish_infallible_wait(Err(FutexWaitError::SchedulerNotification)),
        Ok(false)
    ));
    assert!(park_disposition_requires_condition_recheck(
        CurrentParkDisposition::NotifiedBeforeBlock
    ));
    assert!(!park_disposition_requires_condition_recheck(
        CurrentParkDisposition::BlockedAndResumed
    ));
}

fn shared_offset(key: FutexKey) -> usize {
    match key {
        FutexKey::Shared { identity } => identity.offset(),
        FutexKey::Private { .. } => panic!("shared mapping produced a private futex key"),
    }
}

#[axtest::axtest]
fn shared_futex_key_survives_vma_split() {
    let start = VirtAddr::from_usize(0x7100_0000);
    let second_page = start.checked_add(PAGE_SIZE_4K).unwrap();
    let flags = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
    let pages = Arc::new(SharedMemoryObject::allocate(PAGE_SIZE_4K * 2, PAGE_SIZE_4K).unwrap());
    let mut aspace = AddrSpace::new_empty(start, PAGE_SIZE_4K * 2).unwrap();
    aspace
        .map(
            start,
            PAGE_SIZE_4K * 2,
            flags,
            false,
            MappingOperation::new_shared(start, pages),
        )
        .unwrap();

    let before = shared_offset(FutexKey::new(
        &aspace,
        0,
        second_page.as_usize(),
        FutexKeyMode::Auto,
    ));
    aspace
        .protect(
            second_page,
            PAGE_SIZE_4K,
            MappingFlags::READ | MappingFlags::USER,
        )
        .unwrap();
    let after = shared_offset(FutexKey::new(
        &aspace,
        0,
        second_page.as_usize(),
        FutexKeyMode::Auto,
    ));

    aspace.reset_uninstalled_for_loader().unwrap();
    assert_eq!(before, after, "VMA split changed shared futex identity");
}
