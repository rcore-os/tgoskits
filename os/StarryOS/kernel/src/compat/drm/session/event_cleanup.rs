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
    use core::sync::atomic::{AtomicUsize, Ordering};

    use ax_task::{sync::WaitQueue, thread::current::validate_blocking_context};
    use linux_drm_uapi::uapi_drm_types::DrmEvent;

    use super::*;
    use crate::compat::drm::{
        display::vblank_types::DrmPendingVblankEvent,
        runtime::{config::GFP_KERNEL, memory::kzalloc, types::DmaFenceOps},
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
                dma_fence_context_alloc, dma_fence_enable_sw_signaling, dma_fence_get,
                dma_fence_get_status, dma_fence_init, dma_fence_signal,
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
            enable_signaling: None,
            signaled: None,
            wait: None,
            release: Some(release_fence),
            set_deadline: None,
        };
        // SAFETY: DMA-fence records are zero-valid before their explicit init.
        let owner = Box::new(FenceOwner {
            fence: unsafe { core::mem::zeroed() },
            released: released.clone(),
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
}
