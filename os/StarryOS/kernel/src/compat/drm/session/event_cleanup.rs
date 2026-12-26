//! Ownership detached from a pending event before it becomes readable.

use alloc::boxed::Box;
use core::ptr;

use super::file_types::DrmPendingEvent;
use crate::compat::drm::{
    runtime::{
        config::ENOMEM,
        memory::kfree,
        types::DmaFence,
        workqueue::{WorkItem, queue_work},
    },
    sync::{completion::Completion, dma_fence::dma_fence_put},
};

/// Only release responsibilities live here; publication and notification stay
/// synchronous under the original event lock. This allocation is independent
/// of the event, which a reader may free as soon as that lock is released.
#[must_use = "release after all enclosing raw/RT guards, or transfer to defer"]
#[repr(C)]
pub(crate) struct EventCleanup {
    work: WorkItem,
    pub(super) completion: *mut Completion,
    pub(super) completion_release: Option<unsafe extern "C" fn(*mut Completion)>,
    pub(super) fence: *mut DmaFence,
    pub(super) orphan: *mut DrmPendingEvent,
}

impl EventCleanup {
    fn new() -> Self {
        Self {
            work: WorkItem::new(cleanup_work),
            completion: ptr::null_mut(),
            completion_release: None,
            fence: ptr::null_mut(),
            orphan: ptr::null_mut(),
        }
    }

    /// Queue only disposal, never event/fence state changes or notification.
    /// The existing executor may start immediately: no published event storage
    /// or device lock is referenced by this independent owner.
    ///
    /// # Safety
    /// Captured references must own thread-independent cleanup and remain live
    /// until this one-shot invocation. The existing executor must be ready.
    /// Like queue_work, this runs in task/deferred-IRQ context (raw guards are
    /// permitted); hardware top halves use the existing IRQ handoff instead.
    pub(crate) unsafe fn defer(self: Box<Self>) {
        let owner = Box::into_raw(self);
        // SAFETY: The prepared box is stationary, has never been queued, and
        // transfers its sole ownership to cleanup_work. No access follows enqueue.
        unsafe { assert!(queue_work(ptr::addr_of_mut!((*owner).work))) };
    }
}

impl Drop for EventCleanup {
    fn drop(&mut self) {
        // SAFETY: Delivery transferred the event's independent completion
        // reference, fence reference and (only if orphaned) allocation here.
        // No raw/RT guard is held by this task. Completion signalling already
        // returned before transfer. The event helper also returned from
        // dma_fence_signal, including its inner fence guard, before handing
        // this owner out; no fence-lock synchronization or device borrow is
        // needed here. Enclosing event/vblank guards protect different storage.
        unsafe {
            if !self.completion.is_null()
                && let Some(release) = self.completion_release
            {
                release(self.completion);
            }
            if !self.fence.is_null() {
                dma_fence_put(self.fence);
            }
            if !self.orphan.is_null() {
                kfree(self.orphan);
            }
        }
    }
}

/// # Safety
/// The queue owns the unique prepared EventCleanup containing this item.
unsafe fn cleanup_work(work: *mut WorkItem) {
    // SAFETY: work is the first repr(C) field; the executor allows its callback
    // to consume its own storage and never dereferences it after dispatch.
    unsafe { drop(Box::from_raw(work.cast::<EventCleanup>())) };
}

/// Prepare stable cleanup storage in task context, before locking or publishing.
///
/// # Safety
/// `event` is initialized private event storage, or a retained event not yet
/// published for delivery. The DRM executor is initialized before publication.
pub(crate) unsafe fn prepare(event: *mut DrmPendingEvent) -> Result<(), i32> {
    // Standalone host fixtures have no device boot to start the same executor.
    #[cfg(all(test, not(axtest)))]
    crate::compat::drm::runtime::workqueue::init_workqueue_executor()
        .expect("host event cleanup executor");
    // SAFETY: The caller exclusively owns this unpublished event field.
    let slot = unsafe { &mut (*event).cleanup };
    if slot.is_none() {
        *slot = Some(Box::try_new(EventCleanup::new()).map_err(|_| -ENOMEM)?);
    }
    Ok(())
}

/// Free an event which has not transferred to a reader or delivery cleanup.
///
/// # Safety
/// The caller exclusively owns this allocation and has disposed of any
/// completion/fence references separately. No raw/RT guard may be held.
pub(crate) unsafe fn free(event: *mut DrmPendingEvent) {
    if event.is_null() {
        return;
    }
    // SAFETY: An unused prepared owner contains no release responsibilities.
    unsafe {
        drop((*event).cleanup.take());
        kfree(event);
    }
}

#[cfg(all(test, axtest))]
mod tests {
    use alloc::{boxed::Box, sync::Arc, vec::Vec};
    use core::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicUsize, Ordering};

    use ax_task::{sync::WaitQueue, thread::current::validate_blocking_context};
    use linux_drm_uapi::uapi_drm_types::DrmEvent;

    use super::*;
    use crate::compat::drm::{
        display::vblank_types::DrmPendingVblankEvent,
        runtime::{
            config::{EINVAL, ENOENT, ENOMEM, GFP_KERNEL},
            memory::kzalloc,
            types::{DmaFenceCb, DmaFenceOps, ListHead},
        },
        session::{
            device_types::DrmDevice,
            drv::{drm_dev_alloc, drm_dev_put},
            drv_types::DrmDriver,
            file::{
                drm_event_cancel_free, drm_event_reserve_init, drm_file_alloc, drm_file_free,
                drm_read_kernel_to, drm_send_event_timestamp_locked,
            },
            file_types::DrmFile,
        },
        sync::{
            dma_fence::{
                dma_fence_add_callback, dma_fence_context_alloc, dma_fence_enable_sw_signaling,
                dma_fence_get, dma_fence_get_status, dma_fence_init, dma_fence_remove_callback,
                dma_fence_set_deadline, dma_fence_set_error, dma_fence_signal,
                dma_fence_signal_timestamp, dma_fence_timestamp,
            },
            dma_fence_array::dma_fence_array_create_owned,
            dma_fence_chain::{dma_fence_chain_alloc, dma_fence_chain_init},
        },
    };

    #[derive(Default)]
    struct Released {
        completion: AtomicUsize,
        fence: AtomicUsize,
        changed: WaitQueue,
    }

    impl Released {
        fn wait(&self, completion: usize) {
            self.changed.wait_until(|| {
                self.completion.load(Ordering::Acquire) == completion
                    && self.fence.load(Ordering::Acquire) == 1
            });
        }
    }

    #[repr(C)]
    struct CompletionOwner {
        completion: Completion,
        released: Arc<Released>,
    }

    unsafe extern "C" fn release_completion(completion: *mut Completion) {
        assert_eq!(
            validate_blocking_context(),
            Ok(()),
            "completion disposal under a guard"
        );
        // SAFETY: The event transferred this box's one owning reference.
        let owner = unsafe { Box::from_raw(completion.cast::<CompletionOwner>()) };
        assert!(owner.completion.is_done());
        assert_eq!(owner.released.completion.fetch_add(1, Ordering::AcqRel), 0);
        owner.released.changed.notify_all();
    }

    #[repr(C)]
    struct FenceOwner {
        fence: DmaFence,
        released: Arc<Released>,
        arms: AtomicUsize,
        entered: AtomicBool,
        pause: AtomicBool,
        complete_in_arm: AtomicBool,
        deadline: AtomicI64,
        prune_head: core::sync::atomic::AtomicPtr<DmaFence>,
        armed: WaitQueue,
    }

    unsafe extern "C" fn arm_leaf(fence: *mut DmaFence) -> bool {
        // Ordinary hooks must retain their original raw-locked contract.
        assert!(validate_blocking_context().is_err());
        let owner = unsafe { &*fence.cast::<FenceOwner>() };
        assert_eq!(owner.arms.fetch_add(1, Ordering::AcqRel), 0);
        owner.entered.store(true, Ordering::Release);
        owner.armed.notify_all();
        let end = crate::compat::drm::runtime::clock::now_ns() + 5_000_000_000;
        while owner.pause.load(Ordering::Acquire) {
            assert!(crate::compat::drm::runtime::clock::now_ns() < end);
            core::hint::spin_loop();
        }
        !owner.complete_in_arm.load(Ordering::Acquire)
    }

    unsafe extern "C" fn deadline_leaf(fence: *mut DmaFence, deadline: i64) {
        // SAFETY: The caller pins this fixture for the entire hook.
        let owner = unsafe { &*fence.cast::<FenceOwner>() };
        owner.deadline.store(deadline, Ordering::Release);
        let head = owner.prune_head.load(Ordering::Acquire);
        if head.is_null() {
            assert_eq!(validate_blocking_context(), Ok(()));
        } else {
            assert_eq!(deadline, 43210);
            assert!(validate_blocking_context().is_err());
            // SAFETY: The outer array retains head. Model a second traversal
            // unlinking this cursor before the deadline walk resumes.
            unsafe {
                dma_fence_signal(fence);
                assert_eq!(dma_fence_get_status(head), 1);
            }
        }
    }

    unsafe extern "C" fn release_fence(fence: *mut DmaFence) {
        assert_eq!(
            validate_blocking_context(),
            Ok(()),
            "fence disposal under a guard"
        );
        // SAFETY: This is the unique final reference to this Rust allocation.
        let owner = unsafe { Box::from_raw(fence.cast::<FenceOwner>()) };
        assert_eq!(owner.released.fence.fetch_add(1, Ordering::AcqRel), 0);
        owner.released.changed.notify_all();
    }

    fn fence(released: &Arc<Released>) -> *mut DmaFence {
        static OPS: DmaFenceOps = DmaFenceOps {
            get_driver_name: None,
            get_timeline_name: None,
            enable_signaling: Some(arm_leaf),
            signaled: None,
            wait: None,
            release: Some(release_fence),
            set_deadline: Some(deadline_leaf),
        };
        // SAFETY: DMA-fence records are zero-valid before their explicit init.
        let owner = Box::new(FenceOwner {
            fence: unsafe { core::mem::zeroed() },
            released: released.clone(),
            arms: AtomicUsize::new(0),
            entered: AtomicBool::new(false),
            pause: AtomicBool::new(false),
            complete_in_arm: AtomicBool::new(false),
            deadline: AtomicI64::new(0),
            prune_head: Default::default(),
            armed: WaitQueue::new(),
        });
        let owner = Box::into_raw(owner);
        // SAFETY: The owner remains stationary until its release callback.
        unsafe {
            dma_fence_init(
                owner.cast(),
                &OPS,
                ptr::null_mut(),
                dma_fence_context_alloc(1),
                1,
            );
        }
        owner.cast()
    }

    struct Files {
        dev: *mut DrmDevice,
        file: *mut DrmFile,
        _driver: Box<DrmDriver>,
    }

    impl Files {
        fn new() -> Self {
            crate::compat::drm::runtime::init().unwrap();
            // SAFETY: The driver is primitive flags and optional pointers.
            let driver = Box::new(unsafe { core::mem::zeroed::<DrmDriver>() });
            // SAFETY: Retain the driver through the device's final release.
            unsafe {
                let dev = drm_dev_alloc(&*driver, ptr::null_mut());
                assert!(!dev.is_null());
                let file = drm_file_alloc((*dev).primary);
                assert!(!file.is_null());
                Self {
                    dev,
                    file,
                    _driver: driver,
                }
            }
        }

        unsafe fn event(
            &self,
            tag: u32,
            completion: bool,
            state: &Arc<Released>,
        ) -> *mut DrmPendingEvent {
            let event = kzalloc(core::mem::size_of::<DrmPendingVblankEvent>(), GFP_KERNEL)
                .cast::<DrmPendingVblankEvent>();
            assert!(!event.is_null());
            // SAFETY: The zeroed allocation is private until reservation.
            unsafe {
                let base = ptr::addr_of_mut!((*event).base);
                let payload = ptr::addr_of_mut!((*event).event.base).cast::<DrmEvent>();
                (*payload).r#type = tag;
                (*payload).length = core::mem::size_of::<DrmEvent>() as u32;
                if completion {
                    (*base).completion = Box::into_raw(Box::new(CompletionOwner {
                        completion: Completion::new(),
                        released: state.clone(),
                    }))
                    .cast();
                    (*base).completion_release = Some(release_completion);
                }
                (*base).fence = fence(state);
                assert_eq!(
                    drm_event_reserve_init(self.dev, self.file, base, payload),
                    0
                );
                base
            }
        }
    }

    impl Drop for Files {
        fn drop(&mut self) {
            // SAFETY: All events have transferred away or been cancelled and
            // no native lock or registration remains owned by this fixture.
            unsafe {
                if !self.file.is_null() {
                    drm_file_free(self.file);
                }
                drm_dev_put(self.dev);
            }
        }
    }

    #[axtest::axtest]
    fn event_cleanup_survives_read_cancel_and_orphan_delivery() {
        let mut files = Files::new();
        let single = Arc::new(Released::default());
        // SAFETY: The fixture retains each object and transfers one event owner
        // to delivery. No release is allowed until the outer guard has dropped.
        unsafe {
            let event = files.event(41, true, &single);
            let guard = (*files.dev).event_lock.lock_irqsave();
            let cleanup = drm_send_event_timestamp_locked(files.dev, event, 123);
            assert_eq!(single.completion.load(Ordering::Acquire), 0);
            drop(guard);
            assert_eq!(drm_read_kernel_to(files.file, 8, |_| 8), 8);
            // The reader already freed event. Only the independent owner lives.
            drop(cleanup);
        }
        single.wait(1);

        let batch = [Arc::new(Released::default()), Arc::new(Released::default())];
        // SAFETY: Both independent cleanup boxes were prepared before the same
        // original event guard; publication order/timestamp are not rebased.
        unsafe {
            let first = files.event(42, true, &batch[0]);
            let second = files.event(43, true, &batch[1]);
            let guard = (*files.dev).event_lock.lock_irqsave();
            drm_send_event_timestamp_locked(files.dev, first, 456).defer();
            drm_send_event_timestamp_locked(files.dev, second, 456).defer();
            drop(guard);
            let mut tags = Vec::new();
            assert_eq!(
                drm_read_kernel_to(files.file, 16, |bytes| {
                    tags.push(u32::from_ne_bytes(bytes[..4].try_into().unwrap()));
                    bytes.len() as isize
                }),
                16
            );
            assert_eq!(tags, [42, 43]);
        }
        for state in batch {
            state.wait(1);
        }

        let cancelled = Arc::new(Released::default());
        // SAFETY: Cancellation consumes the still-pending event, without any
        // completion callback or asynchronous owner having been published.
        unsafe {
            let event = files.event(44, false, &cancelled);
            drm_event_cancel_free(files.dev, event);
        }
        cancelled.wait(0);

        let orphan = Arc::new(Released::default());
        // SAFETY: File close removes its pending link and disowns the event.
        // The driver's retained event owner is then transferred to disposal.
        unsafe {
            let event = files.event(45, true, &orphan);
            drm_file_free(files.file);
            files.file = ptr::null_mut();
            let guard = (*files.dev).event_lock.lock_irqsave();
            drm_send_event_timestamp_locked(files.dev, event, 789).defer();
            drop(guard);
        }
        orphan.wait(1);
    }

    #[axtest::axtest]
    fn composite_callbacks_and_raw_status_retire_last_references() {
        crate::compat::drm::runtime::init().unwrap();
        let first = Arc::new(Released::default());
        let second = Arc::new(Released::default());
        // SAFETY: Each container takes its children, and the head reference
        // remains live through the raw-locked status query.
        unsafe {
            let one = fence(&first);
            let two = fence(&second);
            dma_fence_signal(one);
            dma_fence_signal(two);
            let prev = dma_fence_chain_alloc();
            let head = dma_fence_chain_alloc();
            assert!(!prev.is_null() && !head.is_null());
            dma_fence_chain_init(prev, ptr::null_mut(), one, 1);
            dma_fence_chain_init(head, prev.cast(), two, 2);
            // This prunes prev inside head's raw status hook. Its child has no
            // other reference: an inline put would fail release_fence's check.
            assert_eq!(dma_fence_get_status(head.cast()), 1);
            dma_fence_put(head.cast());
        }
        first.wait(0);
        second.wait(0);

        let members = [Arc::new(Released::default()), Arc::new(Released::default())];
        // SAFETY: Callback references keep the array and members alive after
        // dropping the head. Each simulated producer owns an independent child
        // reference until its signal call and guard have completely returned.
        unsafe {
            let one = fence(&members[0]);
            let two = fence(&members[1]);
            let producer_one = dma_fence_get(one);
            let producer_two = dma_fence_get(two);
            let array =
                dma_fence_array_create_owned(alloc::vec![one, two], dma_fence_context_alloc(1), 1);
            assert!(!array.is_null());
            dma_fence_enable_sw_signaling(array.cast());
            dma_fence_put(array.cast());
            dma_fence_signal(producer_one);
            dma_fence_put(producer_one);
            dma_fence_signal(producer_two);
            dma_fence_put(producer_two);
        }
        for state in members {
            state.wait(0);
        }
    }
    #[repr(C)]
    struct Callback {
        node: DmaFenceCb,
        count: AtomicUsize,
        notified: WaitQueue,
    }

    impl Callback {
        fn new() -> Box<Self> {
            Box::new(Self {
                node: DmaFenceCb {
                    node: ListHead {
                        next: ptr::null_mut(),
                        prev: ptr::null_mut(),
                    },
                    func: None,
                },
                count: AtomicUsize::new(0),
                notified: WaitQueue::new(),
            })
        }

        fn wait(&self) {
            self.notified
                .wait_timeout_until(core::time::Duration::from_secs(5), || {
                    self.count.load(Ordering::Acquire) == 1
                });
            assert_eq!(self.count.load(Ordering::Acquire), 1);
        }
    }

    unsafe extern "C" fn notified(_: *mut DmaFence, callback: *mut DmaFenceCb) {
        // SAFETY: Tests retain this first-field record until callback retirement.
        let callback = unsafe { &*callback.cast::<Callback>() };
        assert_eq!(callback.count.fetch_add(1, Ordering::AcqRel), 0);
        callback.notified.notify_all();
    }

    #[axtest::axtest]
    fn composite_arrays_preserve_slots_errors_and_deadlines() {
        crate::compat::drm::runtime::init().unwrap();
        let released = [
            Arc::new(Released::default()),
            Arc::new(Released::default()),
            Arc::new(Released::default()),
        ];
        let mut delivered = Callback::new();
        // SAFETY: Producers and the composite own separate leaf references.
        // Every callback record is retained through synchronous cancellation or notification.
        unsafe {
            let leaves = released.each_ref().map(fence);
            let mut parent = dma_fence_array_create_owned(
                alloc::vec![
                    dma_fence_get(leaves[0]),
                    dma_fence_get(leaves[0]),
                    dma_fence_get(leaves[1]),
                    dma_fence_get(leaves[2])
                ],
                dma_fence_context_alloc(1),
                1,
            )
            .cast::<DmaFence>();
            assert!(!parent.is_null());
            // Exercise legal nesting deeper than a fixed native subclass range.
            for _ in 0..12 {
                parent = dma_fence_array_create_owned(
                    alloc::vec![parent],
                    dma_fence_context_alloc(1),
                    1,
                )
                .cast();
                assert!(!parent.is_null());
            }
            dma_fence_set_deadline(parent, 987654321);
            for leaf in leaves {
                assert_eq!(
                    (*leaf.cast::<FenceOwner>())
                        .deadline
                        .load(Ordering::Acquire),
                    987654321
                );
            }
            assert_eq!(dma_fence_get_status(parent), 0);
            assert_eq!(
                dma_fence_add_callback(parent, &raw mut delivered.node, notified),
                0
            );
            dma_fence_set_error(leaves[0], -EINVAL);
            dma_fence_signal_timestamp(leaves[0], 100);
            // Duplicate slots may both retire, but cannot retire a different member.
            for _ in 0..3 {
                assert_eq!(dma_fence_get_status(parent), 0);
            }
            dma_fence_signal(leaves[1]);
            assert_eq!(dma_fence_get_status(parent), 0);
            dma_fence_set_error(leaves[2], -ENOMEM);
            dma_fence_signal(leaves[2]);
            delivered.wait();
            assert_eq!(dma_fence_get_status(parent), -EINVAL);
            let timestamp = dma_fence_timestamp(parent);
            dma_fence_set_error(parent, -ENOMEM);
            dma_fence_signal_timestamp(parent, timestamp + 10);
            assert_eq!(dma_fence_get_status(parent), -EINVAL);
            assert_eq!(dma_fence_timestamp(parent), timestamp);
            let mut late = Callback::new();
            assert_eq!(
                dma_fence_add_callback(parent, &raw mut late.node, notified),
                -ENOENT
            );
            assert_eq!(late.count.load(Ordering::Acquire), 0);
            dma_fence_put(parent);
            for leaf in leaves {
                dma_fence_put(leaf);
            }
        }
        for owner in released {
            owner.wait(0);
        }

        // All children are terminal before either parent is claimed. Query
        // completion and first-arm completion must both preserve errors and
        // reject the caller's private callback without invoking it.
        let completed = [Arc::new(Released::default()), Arc::new(Released::default())];
        unsafe {
            let leaves = completed.each_ref().map(fence);
            dma_fence_set_error(leaves[0], -EINVAL);
            for leaf in leaves {
                dma_fence_signal(leaf);
            }
            let queried = dma_fence_array_create_owned(
                leaves.iter().map(|&leaf| dma_fence_get(leaf)).collect(),
                dma_fence_context_alloc(1),
                1,
            )
            .cast::<DmaFence>();
            assert!(!queried.is_null());
            assert_eq!(dma_fence_get_status(queried), -EINVAL);
            dma_fence_put(queried);
            let armed = dma_fence_array_create_owned(
                leaves.iter().map(|&leaf| dma_fence_get(leaf)).collect(),
                dma_fence_context_alloc(1),
                1,
            )
            .cast::<DmaFence>();
            assert!(!armed.is_null());
            let mut rejected = Callback::new();
            assert_eq!(
                dma_fence_add_callback(armed, &raw mut rejected.node, notified),
                -ENOENT
            );
            assert_eq!(rejected.count.load(Ordering::Acquire), 0);
            assert_eq!(dma_fence_get_status(armed), -EINVAL);
            dma_fence_put(armed);
            for leaf in leaves {
                dma_fence_put(leaf);
            }
        }
        for owner in completed {
            owner.wait(0);
        }

        // axtest has no runtime skip result. Keep the portable assertions
        // above on UP and report the two-CPU subcase independently.
        let cpus = ax_task::sched::cpu_topology_len().unwrap();
        if cpus >= 2 {
            composite_claim_does_not_delay_other_registrants_or_cancellation(cpus);
            axtest::axtest_println!("DRM composite concurrent claim: PASS");
        } else {
            axtest::axtest_println!("DRM composite concurrent claim: SKIP (requires two CPUs)");
        }
    }

    #[axtest::axtest]
    fn composite_deadline_retires_pruned_cursor_outside_raw_guard() {
        crate::compat::drm::runtime::init().unwrap();
        let first = Arc::new(Released::default());
        let outer = ax_task::sync::RawSpinLock::new(());
        // SAFETY: The array takes the head and both links own their leaves.
        // Only the deadline cursor retains the predecessor after pruning.
        unsafe {
            let one = fence(&first);
            let two = crate::compat::drm::sync::dma_fence::dma_fence_allocate_private_stub(0);
            assert!(!two.is_null());
            let prev = dma_fence_chain_alloc();
            let head = dma_fence_chain_alloc();
            assert!(!prev.is_null() && !head.is_null());
            dma_fence_chain_init(prev, ptr::null_mut(), one, 1);
            dma_fence_chain_init(head, prev.cast(), two, 2);
            (*one.cast::<FenceOwner>())
                .prune_head
                .store(head.cast(), Ordering::Release);
            let parent = dma_fence_array_create_owned(
                alloc::vec![head.cast()],
                dma_fence_context_alloc(1),
                1,
            );
            assert!(!parent.is_null());
            {
                let _guard = outer.lock_irqsave();
                dma_fence_set_deadline(parent.cast(), 43210);
            }
            first.wait(0);
            dma_fence_put(parent.cast());
        }
    }

    #[axtest::axtest]
    fn composite_chain_rearms_mixed_deep_members() {
        crate::compat::drm::runtime::init().unwrap();
        let owners: Vec<_> = (0..24).map(|_| Arc::new(Released::default())).collect();
        let mut delivered = Callback::new();
        // SAFETY: Each chain link takes its predecessor and an array member.
        // Producer refs retain leaf fixtures until every real rearm has run.
        unsafe {
            let leaves: Vec<_> = owners.iter().map(fence).collect();
            let mut head = ptr::null_mut();
            for (index, &leaf) in leaves.iter().enumerate() {
                let member: *mut DmaFence = dma_fence_array_create_owned(
                    alloc::vec![dma_fence_get(leaf)],
                    dma_fence_context_alloc(1),
                    1,
                )
                .cast();
                let chain = dma_fence_chain_alloc();
                assert!(!chain.is_null() && !member.is_null());
                dma_fence_chain_init(chain, head, member, index as u64 + 1);
                head = chain.cast();
            }
            let parent: *mut DmaFence =
                dma_fence_array_create_owned(alloc::vec![head], dma_fence_context_alloc(1), 1)
                    .cast();
            assert!(!parent.is_null());
            dma_fence_set_deadline(parent, 43210);
            assert_eq!(
                dma_fence_add_callback(parent, &raw mut delivered.node, notified),
                0
            );
            for &leaf in leaves.iter().rev() {
                let owner = &*leaf.cast::<FenceOwner>();
                owner
                    .armed
                    .wait_timeout_until(core::time::Duration::from_secs(5), || {
                        owner.entered.load(Ordering::Acquire)
                    });
                assert_eq!(
                    owner.arms.load(Ordering::Acquire),
                    1,
                    "chain must rearm the next member"
                );
                assert_eq!(owner.deadline.load(Ordering::Acquire), 43210);
                dma_fence_signal(leaf);
            }
            delivered.wait();
            assert_eq!(dma_fence_get_status(parent), 1);
            dma_fence_put(parent);
            for leaf in leaves {
                dma_fence_put(leaf);
            }
        }
        for owner in owners {
            owner.wait(0);
        }
    }

    fn composite_claim_does_not_delay_other_registrants_or_cancellation(cpu_count: usize) {
        use ax_task::{
            sched::{CpuId, CpuSet},
            thread::ThreadBuilder,
        };
        assert!(cpu_count >= 2, "this native protocol test requires SMP");
        let affinity = |cpu| {
            let mut set = CpuSet::empty(cpu_count);
            assert!(set.insert(CpuId::new(cpu)));
            set
        };
        let first_cpu = affinity(1);
        // The coordinator and first claimant use real kernel tasks on distinct CPUs.
        let coordinator = ThreadBuilder::new("drm-composite-register".into())
            .affinity(affinity(0))
            .spawn(move || {
                crate::compat::drm::runtime::init().unwrap();
                let released = [Arc::new(Released::default()), Arc::new(Released::default())];
                let mut first = Callback::new();
                let mut canceled = Callback::new();
                let mut delivered = Callback::new();
                unsafe {
                    let one = fence(&released[0]);
                    let two = fence(&released[1]);
                    let owner = &*one.cast::<FenceOwner>();
                    owner.pause.store(true, Ordering::Release);
                    owner.complete_in_arm.store(true, Ordering::Release);
                    let parent = dma_fence_array_create_owned(
                        alloc::vec![dma_fence_get(one), dma_fence_get(two)],
                        dma_fence_context_alloc(1),
                        1,
                    )
                    .cast::<DmaFence>();
                    assert!(!parent.is_null());
                    let parent_address = dma_fence_get(parent) as usize;
                    let callback_address = (&raw mut first.node) as usize;
                    let result = Arc::new(AtomicI32::new(123));
                    let claimant = ThreadBuilder::new("drm-composite-claim".into())
                        .affinity(first_cpu)
                        .spawn({
                            let result = result.clone();
                            move || {
                                let parent = parent_address as *mut DmaFence;
                                let callback = callback_address as *mut DmaFenceCb;
                                result.store(
                                    dma_fence_add_callback(parent, callback, notified),
                                    Ordering::Release,
                                );
                                dma_fence_put(parent);
                            }
                        })
                        .unwrap();
                    owner
                        .armed
                        .wait_timeout_until(core::time::Duration::from_secs(5), || {
                            owner.entered.load(Ordering::Acquire)
                        });
                    assert!(owner.entered.load(Ordering::Acquire));
                    // The parent's claim is in progress while the first ordinary
                    // member is locked on CPU 1. None of these operations may wait on it.
                    assert!(!dma_fence_remove_callback(parent, &raw mut first.node));
                    assert_eq!(
                        dma_fence_add_callback(parent, &raw mut canceled.node, notified),
                        0
                    );
                    assert!(dma_fence_remove_callback(parent, &raw mut canceled.node));
                    assert_eq!(
                        dma_fence_add_callback(parent, &raw mut delivered.node, notified),
                        0
                    );
                    dma_fence_enable_sw_signaling(parent);
                    assert_eq!(dma_fence_get_status(parent), 0);
                    dma_fence_set_error(parent, -EINVAL);
                    dma_fence_signal_timestamp(parent, 13579);
                    delivered.wait();
                    assert!(!dma_fence_remove_callback(parent, &raw mut delivered.node));
                    owner.pause.store(false, Ordering::Release);
                    claimant.join().unwrap();
                    assert_eq!(result.load(Ordering::Acquire), -ENOENT);
                    assert_eq!(first.count.load(Ordering::Acquire), 0);
                    assert_eq!(canceled.count.load(Ordering::Acquire), 0);
                    dma_fence_set_error(two, -ENOMEM);
                    dma_fence_signal(two);
                    assert_eq!(dma_fence_get_status(parent), -EINVAL);
                    assert_eq!(dma_fence_timestamp(parent), 13579);
                    assert_eq!(delivered.count.load(Ordering::Acquire), 1);
                    dma_fence_put(parent);
                    dma_fence_put(one);
                    dma_fence_put(two);
                }
                for owner in released {
                    owner.wait(0);
                }
                assert_eq!(validate_blocking_context(), Ok(()));
            })
            .unwrap();
        coordinator.join().unwrap();
    }
}
