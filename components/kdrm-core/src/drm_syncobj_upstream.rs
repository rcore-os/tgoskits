// SPDX-License-Identifier: MIT
// Copyright 2026 TheKernel contributors. See ../LICENSE-MIT.
//! Linux DRM syncobj core used by render drivers.
//!
//! Syncobjs own ordinary Linux `dma_fence` references and timeline payloads
//! are Linux `dma_fence_chain` nodes. VirtGPU and other drivers therefore use
//! the same fence/sync-file representation as the rest of the DRM core.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    cell::UnsafeCell,
    ffi::{c_int, c_long, c_void},
    mem::{MaybeUninit, size_of},
    ptr,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

use drm_kapi::{
    anon_file::fput,
    config::{EINVAL, ENOENT, ENOMEM, EOPNOTSUPP, ERESTARTSYS, ETIME, GFP_KERNEL},
    dma_fence::{
        dma_fence_add_callback, dma_fence_context_alloc, dma_fence_default_wait, dma_fence_free,
        dma_fence_get, dma_fence_init, dma_fence_is_signaled, dma_fence_put,
        dma_fence_set_deadline, dma_fence_set_error, dma_fence_signal, dma_fence_wait,
    },
    dma_fence_array::dma_fence_array_create_owned,
    dma_fence_chain::{dma_fence_chain_find_seqno, dma_fence_chain_ops, dma_fence_chain_walk},
    kernel_services::reserve_fd,
    memory::{kfree, kmalloc},
    sync_file::{sync_file_create, sync_file_get_fence},
    types::{DmaFence, DmaFenceCb, DmaFenceChain, ListHead, WaitQueueEntry, WaitQueueHead},
    wait::{add_wait_queue, init_waitqueue_head, remove_wait_queue, wake_up_all},
};

use crate::{
    drm_crtc_upstream::DmaFenceOps,
    drm_file_types::DrmFile,
    uapi_drm_consts::{
        DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL, DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE,
        DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE, DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT,
    },
};
const WAIT_FOR_SUBMIT_TIMEOUT_JIFFIES: u64 = 5000;
const O_CLOEXEC: c_int = 0x80000;

/// An owned reference to the Linux `dma_fence` ABI.
struct FenceRef(*mut DmaFence);

// SAFETY: FenceRef owns a strong reference count on a `DmaFence`. In the Linux/drm-kapi model,
// `DmaFence` is thread-safe and protected by an internal spinlock and atomic reference counts,
// allowing owned references to be transferred across threads.
unsafe impl Send for FenceRef {}
// SAFETY: Concurrent operations on `DmaFence` (such as signaling, waiting, and reference acquisition)
// are serialized by the fence's internal lock and atomics, making shared references safe across threads.
unsafe impl Sync for FenceRef {}

impl FenceRef {
    fn get(fence: *mut DmaFence) -> Option<Self> {
        if fence.is_null() {
            None
        } else {
            // SAFETY: `fence` is verified non-null and points to a live `DmaFence`;
            // dma_fence_get increments its reference count for the new FenceRef owner.
            Some(Self(unsafe { dma_fence_get(fence) }))
        }
    }

    fn into_raw(self) -> *mut DmaFence {
        let fence = self.0;
        core::mem::forget(self);
        fence
    }
}

impl Clone for FenceRef {
    fn clone(&self) -> Self {
        // SAFETY: `self.0` is an owned, valid `DmaFence` pointer; dma_fence_get increments its reference count.
        Self(unsafe { dma_fence_get(self.0) })
    }
}

impl Drop for FenceRef {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an owned, valid `DmaFence` pointer; dma_fence_put decrements its reference count and frees it if zero.
        unsafe { dma_fence_put(self.0) };
    }
}

/// A retained notification target independent of the original descriptor.
pub trait EventSignal: Send + Sync {
    /// Deliver one notification. This may run in a fence callback.
    fn signal(&self);
}

struct SyncobjState {
    fence: Option<FenceRef>,
    pending_eventfds: Option<Box<EventWaiter>>,
}

// A registration owns one allocation from ioctl until notification or
// cancellation. Only the pending list or the fence can own it at a time.
#[repr(C)]
struct EventWaiter {
    callback: DmaFenceCb,
    target: Arc<dyn EventSignal>,
    point: u64,
    available: bool,
    next: Option<Box<EventWaiter>>,
    fence: Option<FenceRef>,
}

impl SyncobjState {
    // Bind every reached point while publishing the new fence. A concurrent
    // reset must not change which submission a pending notification observes.
    fn take_ready(&mut self) -> Option<Box<EventWaiter>> {
        let mut ready = None;
        let mut link = &mut self.pending_eventfds;
        while let Some(mut waiter) = link.take() {
            if waiter.bind(self.fence.clone()) {
                *link = waiter.next.take();
                waiter.next = ready;
                ready = Some(waiter);
            } else {
                link = &mut link.insert(waiter).next;
            }
        }
        ready
    }
}

impl Drop for SyncobjState {
    fn drop(&mut self) {
        // A user-controlled number of pending notifications must not recurse.
        while let Some(mut waiter) = self.pending_eventfds.take() {
            self.pending_eventfds = waiter.next.take();
        }
    }
}

enum EventfdReady {
    Fence(FenceRef),
    AlreadySignaled,
}

struct SyncobjWaitQueueRegistration {
    head: *mut WaitQueueHead,
    entry: UnsafeCell<WaitQueueEntry>,
    notifier: SyncobjWaitNotifier,
}

struct SyncobjWaitQueueRegistrations(Vec<SyncobjWaitQueueRegistration>);

struct SyncobjWaitNotifier {
    woken: AtomicBool,
    task: usize,
}

impl SyncobjWaitQueueRegistrations {
    fn new(objects: &[Arc<DrmSyncobj>], task: usize) -> Result<Self, i32> {
        let mut registrations = Vec::new();
        registrations
            .try_reserve_exact(objects.len())
            .map_err(|_| -ENOMEM)?;
        for object in objects {
            let entry = WaitQueueEntry {
                flags: 0,
                private: ptr::null_mut(),
                func: Some(syncobj_submit_waiter_callback),
                entry: ListHead {
                    next: ptr::null_mut(),
                    prev: ptr::null_mut(),
                },
            };
            let head = object.wait.get();
            registrations.push(SyncobjWaitQueueRegistration {
                head,
                entry: UnsafeCell::new(entry),
                notifier: SyncobjWaitNotifier {
                    woken: AtomicBool::new(false),
                    task,
                },
            });
        }
        // Finish allocation and initialization before exposing any callback.
        // Interior-mutability storage keeps shared notifier reads from freezing
        // the linked entry while another task wakes this queue.
        for registration in &registrations {
            let entry = registration.entry.get();
            // SAFETY: Stable Vec storage, retained objects and notifier; removal
            // in Drop synchronizes with callbacks before any allocation dies.
            unsafe {
                (*entry).private = ptr::addr_of!(registration.notifier).cast_mut().cast();
                drm_kapi::list::init_list_head(ptr::addr_of_mut!((*entry).entry));
                add_wait_queue(registration.head, entry);
            }
        }
        Ok(Self(registrations))
    }

    fn woken(&self) -> bool {
        self.0
            .iter()
            .any(|registration| registration.notifier.woken.load(Ordering::Acquire))
    }
}

impl Drop for SyncobjWaitQueueRegistrations {
    fn drop(&mut self) {
        for registration in &self.0 {
            // SAFETY: `registration.head` points to the `WaitQueueHead` where `registration.entry` was added.
            // remove_wait_queue unlinks the entry under the wait-queue spinlock before the entry is dropped.
            unsafe { remove_wait_queue(registration.head, registration.entry.get()) };
        }
    }
}

/// Wait-queue wake callback invoked when a syncobj replaces its fence or adds a timeline point.
///
/// # Safety
/// `entry` must be null or point to a live `WaitQueueEntry` whose `private` field
/// points to an initialized `SyncobjWaitNotifier` that outlives this callback.
unsafe extern "C" fn syncobj_submit_waiter_callback(
    entry: *mut WaitQueueEntry,
    _mode: u32,
    _sync: i32,
    _key: *mut c_void,
) -> i32 {
    if entry.is_null() {
        return 0;
    }
    // SAFETY: `entry` is checked non-null and points to the `WaitQueueEntry` passed to `add_wait_queue`,
    // whose `private` field was set to `registration.notifier`.
    let notifier = unsafe { (*entry).private.cast::<SyncobjWaitNotifier>() };
    if notifier.is_null() {
        return 0;
    }
    // SAFETY: `notifier` is confirmed non-null and points to the live `SyncobjWaitNotifier` in the registration.
    unsafe {
        (*notifier).woken.store(true, Ordering::Release);
        drm_kapi::wait::wake_up_task((*notifier).task);
    }
    1
}

#[repr(C)]
struct SyncobjFenceWaiter {
    callback: UnsafeCell<DmaFenceCb>,
    woken: AtomicBool,
    task: usize,
}

// SAFETY: the callback list is protected by the owning fence lock; the wake
// flag is atomic and the task identity is immutable after registration.
unsafe impl Send for SyncobjFenceWaiter {}
// SAFETY: concurrent access is limited to the fence-locked callback record,
// the atomic wake flag, and the immutable task identity.
unsafe impl Sync for SyncobjFenceWaiter {}

struct FenceCallbackRegistration {
    fence: FenceRef,
    waiter: Arc<SyncobjFenceWaiter>,
    callback_owner: *const SyncobjFenceWaiter,
}

struct FenceCallbackRegistrations(Vec<FenceCallbackRegistration>);

impl FenceCallbackRegistrations {
    fn new(fences: &[(usize, FenceRef)], task: usize) -> Result<Self, i32> {
        let mut registrations = Self(Vec::new());
        registrations
            .0
            .try_reserve_exact(fences.len())
            .map_err(|_| -ENOMEM)?;
        for (_, fence) in fences {
            // SAFETY: `fence.0` is an owned, valid `DmaFence` reference held by `fence`.
            if unsafe { drm_kapi::dma_fence::dma_fence_is_signaled(fence.0) } {
                continue;
            }
            let waiter = Arc::try_new(SyncobjFenceWaiter {
                callback: UnsafeCell::new(DmaFenceCb {
                    node: ListHead {
                        next: ptr::null_mut(),
                        prev: ptr::null_mut(),
                    },
                    func: None,
                }),
                woken: AtomicBool::new(false),
                task,
            })
            .map_err(|_| -ENOMEM)?;
            let callback_owner = Arc::into_raw(Arc::clone(&waiter));
            let callback = waiter.callback.get();
            // SAFETY: `fence.0` is a valid DmaFence; `callback` is a valid pointer to waiter.callback;
            // `syncobj_fence_waiter_callback` is an extern C callback expecting a SyncobjFenceWaiter.
            let result = unsafe {
                drm_kapi::dma_fence::dma_fence_add_callback(
                    fence.0,
                    callback,
                    syncobj_fence_waiter_callback,
                )
            };
            if result == 0 {
                registrations.0.push(FenceCallbackRegistration {
                    fence: fence.clone(),
                    waiter,
                    callback_owner,
                });
            } else {
                // SAFETY: a failed add did not publish the callback record.
                unsafe { drop(Arc::from_raw(callback_owner)) };
                if result != -ENOENT {
                    return Err(result);
                }
            }
        }
        Ok(registrations)
    }

    fn woken(&self) -> bool {
        self.0
            .iter()
            .any(|registration| registration.waiter.woken.load(Ordering::Acquire))
    }
}

impl Drop for FenceCallbackRegistrations {
    fn drop(&mut self) {
        for registration in &self.0 {
            let callback = registration.waiter.callback.get();
            // SAFETY: `registration.fence.0` is a valid DmaFence; `callback` is the registered callback record.
            if unsafe {
                drm_kapi::dma_fence::dma_fence_remove_callback(registration.fence.0, callback)
            } {
                // SAFETY: successful removal guarantees the callback will not
                // consume this Arc reference.
                unsafe { drop(Arc::from_raw(registration.callback_owner)) };
            }
        }
    }
}

/// Fence signaling callback invoked by the Linux dma-fence subsystem when a fence signals.
///
/// # Safety
/// `callback` must point to the `DmaFenceCb` embedded as the first field of a live `SyncobjFenceWaiter`,
/// for which one retained `Arc` reference was given to `dma_fence_add_callback`.
unsafe extern "C" fn syncobj_fence_waiter_callback(
    _fence: *mut DmaFence,
    callback: *mut DmaFenceCb,
) {
    // SAFETY: callback records are the first repr(C) field and dma_fence_add_callback
    // retains exactly one Arc reference for this callback invocation.
    let waiter = unsafe { Arc::from_raw(callback.cast::<SyncobjFenceWaiter>()) };
    waiter.woken.store(true, Ordering::Release);
    drm_kapi::wait::wake_up_task(waiter.task);
}

struct SyncobjWaitSnapshot {
    ready: Option<u32>,
    missing: bool,
    fences: Vec<(usize, FenceRef)>,
}

/// Internal syncobj. Each published handle and each driver lookup holds its own reference.
pub struct DrmSyncobj {
    state: spin::Mutex<SyncobjState>,
    wait: UnsafeCell<WaitQueueHead>,
}

// SAFETY: `state` is guarded by spin::Mutex. Operations on `wait` synchronize internally
// via the wait-queue head spinlock, allowing DrmSyncobj to be transferred across threads.
unsafe impl Send for DrmSyncobj {}
// SAFETY: Concurrent access to `state` is serialized by spin::Mutex, and wait queue operations
// synchronize via internal locks, making shared access across threads safe.
unsafe impl Sync for DrmSyncobj {}

impl DrmSyncobj {
    fn new() -> Result<Arc<Self>, i32> {
        let mut object = Arc::new(Self {
            state: spin::Mutex::new(SyncobjState {
                fence: None,
                pending_eventfds: None,
            }),
            // SAFETY: Zeroed MaybeUninit satisfies WaitQueueHead layout, and is immediately initialized by init_waitqueue_head below.
            wait: UnsafeCell::new(unsafe { MaybeUninit::zeroed().assume_init() }),
        });
        // SAFETY: We have unique access to `object` via Arc::get_mut; wait is properly aligned and allocated.
        init_waitqueue_head(unsafe { &mut *Arc::get_mut(&mut object).unwrap().wait.get() });
        Ok(object)
    }

    fn fence(&self) -> Option<FenceRef> {
        self.state.lock().fence.clone()
    }

    fn replace_fence(&self, fence: Option<FenceRef>) {
        let (retired, ready) = {
            let mut state = self.state.lock();
            let retired = core::mem::replace(&mut state.fence, fence);
            (retired, state.take_ready())
        };
        self.notify(ready);
        drop(retired);
    }

    fn notify(&self, mut ready: Option<Box<EventWaiter>>) {
        // SAFETY: The queue remains initialized for the object's lifetime.
        unsafe { wake_up_all(self.wait.get()) };
        // Notifications can immediately reenter the object. Run them unlocked.
        while let Some(mut waiter) = ready {
            ready = waiter.next.take();
            waiter.schedule();
        }
    }

    fn point_available(&self, point: u64) -> bool {
        let Some(head) = self.fence() else {
            return false;
        };
        if point == 0 {
            return true;
        }
        let mut raw = head.into_raw();
        // SAFETY: `raw` is an owned `DmaFence` reference from `head.into_raw()`.
        // `dma_fence_chain_find_seqno` walks the chain and updates `raw` with an owned reference to the matched point.
        let result = unsafe { dma_fence_chain_find_seqno(&mut raw, point) };
        if !raw.is_null() {
            // SAFETY: `raw` is an owned reference returned by `dma_fence_chain_find_seqno` and must be released.
            unsafe { dma_fence_put(raw) };
        }
        result == 0
    }

    fn find_point(&self, point: u64) -> Result<Option<FenceRef>, i32> {
        let Some(head) = self.fence() else {
            return Ok(None);
        };
        if point == 0 {
            return Ok(Some(head));
        }
        let mut raw = head.into_raw();
        // SAFETY: `raw` is an owned `DmaFence` pointer from `head.into_raw()`.
        // `dma_fence_chain_find_seqno` searches for `point` and updates `raw` to an owned reference.
        let result = unsafe { dma_fence_chain_find_seqno(&mut raw, point) };
        if result != 0 {
            if !raw.is_null() {
                // SAFETY: `raw` was updated by `dma_fence_chain_find_seqno` and must be released on failure.
                unsafe { dma_fence_put(raw) };
            }
            return Ok(None);
        }
        if raw.is_null() {
            return create_software_fence(true)
                .map(|fence| Some(FenceRef(fence)))
                .ok_or(-ENOMEM);
        }
        Ok(Some(FenceRef(raw)))
    }

    /// Notify once when the point is submitted (available) or completed.
    pub fn register_eventfd(
        &self,
        target: Arc<dyn EventSignal>,
        point: u64,
        available: bool,
    ) -> Result<(), i32> {
        let mut waiter = EventWaiter::new(target, point, available)?;
        let mut state = self.state.lock();
        if waiter.bind(state.fence.clone()) {
            drop(state);
            waiter.schedule();
        } else {
            waiter.next = state.pending_eventfds.take();
            state.pending_eventfds = Some(waiter);
        }
        Ok(())
    }

    fn add_point(&self, chain: *mut DmaFenceChain, fence: *mut DmaFence, point: u64) -> i32 {
        if chain.is_null() || fence.is_null() {
            return -EINVAL;
        }
        let (retired, ready) = {
            let mut state = self.state.lock();
            let previous = state.fence.as_ref().map(|old| old.0);
            // SAFETY: `chain` is non-null and allocated for `DmaFenceChain`; `fence` is checked non-null and valid;
            // `previous` is either null or a valid fence pointer from `state.fence`.
            if unsafe { init_chain(chain, previous, fence, point) } != 0 {
                return -EINVAL;
            }
            // SAFETY: `chain` was initialized as a valid `DmaFenceChain` by `init_chain`.
            let base = unsafe { ptr::addr_of_mut!((*chain).base) };
            let retired = state.fence.replace(FenceRef(base));
            (retired, state.take_ready())
        };
        self.notify(ready);
        drop(retired);
        0
    }
}

fn eventfd_point(head: Option<FenceRef>, point: u64) -> Option<EventfdReady> {
    let head = head?;
    if point == 0 {
        return Some(EventfdReady::Fence(head));
    }
    let mut raw = head.into_raw();
    // SAFETY: `raw` is an owned `DmaFence` reference from `head.into_raw()`.
    // `dma_fence_chain_find_seqno` walks the chain and assigns `raw` to the matching point fence.
    let result = unsafe { dma_fence_chain_find_seqno(&mut raw, point) };
    if result != 0 {
        if !raw.is_null() {
            // SAFETY: `raw` was returned by `dma_fence_chain_find_seqno` and must be released on failure.
            unsafe { dma_fence_put(raw) };
        }
        None
    } else if raw.is_null() {
        Some(EventfdReady::AlreadySignaled)
    } else {
        Some(EventfdReady::Fence(FenceRef(raw)))
    }
}

impl EventWaiter {
    fn new(target: Arc<dyn EventSignal>, point: u64, available: bool) -> Result<Box<Self>, i32> {
        Box::try_new(Self {
            callback: DmaFenceCb {
                node: ListHead {
                    next: ptr::null_mut(),
                    prev: ptr::null_mut(),
                },
                func: None,
            },
            target,
            point,
            available,
            next: None,
            fence: None,
        })
        .map_err(|_| -ENOMEM)
    }

    fn bind(&mut self, head: Option<FenceRef>) -> bool {
        match eventfd_point(head, self.point) {
            None => return false,
            Some(EventfdReady::AlreadySignaled) => {}
            Some(EventfdReady::Fence(fence)) => self.fence = Some(fence),
        }
        true
    }

    fn schedule(self: Box<Self>) {
        let Some(fence) = self.fence.as_ref() else {
            return self.target.signal();
        };
        if self.available {
            return self.target.signal();
        }
        let raw = fence.0;
        let completion = Box::into_raw(self);
        // SAFETY: The box retains the fence and has an unlinked callback as
        // its first field. Success transfers sole ownership to the callback.
        let ret = unsafe { dma_fence_add_callback(raw, completion.cast(), eventfd_fence_callback) };
        if ret != 0 {
            // SAFETY: A completed fence rejects registration without linking
            // the callback, leaving us the unique owner of the allocation.
            let completion = unsafe { Box::from_raw(completion) };
            completion.target.signal();
        }
    }
}

/// # Safety
/// The fence must invoke this once after unlinking the callback registered
/// by `EventWaiter::schedule`.
unsafe extern "C" fn eventfd_fence_callback(_fence: *mut DmaFence, callback: *mut DmaFenceCb) {
    // SAFETY: The first repr(C) field shares the allocation address. Successful
    // registration transferred the box to this one-shot callback.
    let completion = unsafe { Box::from_raw(callback.cast::<EventWaiter>()) };
    completion.target.signal();
}

pub(crate) type SyncobjHandles = crate::handles::Handles<Arc<DrmSyncobj>>;

fn create_software_fence(signaled: bool) -> Option<*mut DmaFence> {
    let fence = kmalloc(size_of::<DmaFence>(), GFP_KERNEL).cast::<DmaFence>();
    if fence.is_null() {
        return None;
    }
    // SAFETY: `fence` was allocated via kmalloc with `size_of::<DmaFence>()` and checked non-null.
    // `write_bytes` zero-initializes the fence structure; `dma_fence_init` initializes its ops,
    // inline lock, context, and sequence number; `dma_fence_signal` transitions it to signaled if requested.
    unsafe {
        ptr::write_bytes(fence.cast::<u8>(), 0, size_of::<DmaFence>());
        dma_fence_init(
            fence,
            &SOFTWARE_FENCE_OPS,
            ptr::null_mut(),
            dma_fence_context_alloc(1),
            NEXT_FENCE_SEQNO.fetch_add(1, Ordering::Relaxed) as u64,
        );
        if signaled {
            dma_fence_signal(fence);
        }
    }
    Some(fence)
}

static NEXT_FENCE_SEQNO: AtomicU32 = AtomicU32::new(1);

/// # Safety
/// Callable from C ABI for DmaFenceOps; `_` must be null or point to a valid `DmaFence`.
unsafe extern "C" fn software_fence_driver_name(_: *mut DmaFence) -> *const core::ffi::c_char {
    c"drm-syncobj".as_ptr()
}

/// # Safety
/// Callable from C ABI for DmaFenceOps; `_` must be null or point to a valid `DmaFence`.
unsafe extern "C" fn software_fence_timeline_name(_: *mut DmaFence) -> *const core::ffi::c_char {
    c"software".as_ptr()
}

/// # Safety
/// Callable from C ABI for DmaFenceOps; `_` must be null or point to a valid `DmaFence`.
unsafe extern "C" fn software_fence_enable_signaling(_: *mut DmaFence) -> bool {
    true
}

/// # Safety
/// `fence` must be a valid, live pointer to a `DmaFence` whose reference count reached zero.
unsafe extern "C" fn software_fence_release(fence: *mut DmaFence) {
    // Fence readers may still be inside dma_fence_get_rcu() after the final
    // reference is dropped. Use the Linux dma-fence RCU free path.
    // SAFETY: `fence` is a valid `DmaFence` being released through the `DmaFenceOps` callback.
    unsafe { dma_fence_free(fence) };
}

static SOFTWARE_FENCE_OPS: DmaFenceOps = DmaFenceOps {
    get_driver_name: Some(software_fence_driver_name),
    get_timeline_name: Some(software_fence_timeline_name),
    enable_signaling: Some(software_fence_enable_signaling),
    signaled: None,
    wait: Some(dma_fence_default_wait),
    release: Some(software_fence_release),
    set_deadline: None,
};

/// Allocate a single timeline chain node over the previous head and new
/// completion fence. The caller serializes `syncobj` replacement.
///
/// # Safety
/// - `chain` must be a valid, aligned, non-null pointer to uninitialized or zeroed `DmaFenceChain` storage of at least `size_of::<DmaFenceChain>()` bytes.
/// - `fence` must be a valid, non-null pointer to an initialized `DmaFence`.
/// - `previous` must be null or point to a valid, initialized `DmaFence`.
unsafe fn init_chain(
    chain: *mut DmaFenceChain,
    previous: Option<*mut DmaFence>,
    fence: *mut DmaFence,
    point: u64,
) -> i32 {
    if chain.is_null() || fence.is_null() {
        return -EINVAL;
    }
    // SAFETY: `chain` is non-null and satisfies DmaFenceChain size and alignment from caller's precondition.
    unsafe { ptr::write_bytes(chain.cast::<u8>(), 0, size_of::<DmaFenceChain>()) };
    let previous = previous.unwrap_or_default();
    let mut previous_point = 0;
    let (context, seqno) = if previous.is_null() {
        (dma_fence_context_alloc(1), point)
    // SAFETY: `previous` is verified non-null; inspecting ops to check if it is a chain node.
    } else if unsafe { (*previous).ops == ptr::addr_of!(dma_fence_chain_ops).cast() } {
        // SAFETY: `previous` is non-null and has ops matching `dma_fence_chain_ops`.
        previous_point = unsafe { (*previous).seqno };
        if point > previous_point {
            // SAFETY: `previous` is non-null and valid.
            (unsafe { (*previous).context }, point)
        } else {
            (dma_fence_context_alloc(1), point.max(previous_point))
        }
    } else {
        (dma_fence_context_alloc(1), point)
    };
    // SAFETY: `chain` is valid, `context`/`seqno` are valid; `dma_fence_init` initializes the base fence;
    // `dma_fence_get` increments reference counts for `previous` (if non-null) and `fence`.
    unsafe {
        dma_fence_init(
            ptr::addr_of_mut!((*chain).base),
            &dma_fence_chain_ops,
            ptr::null_mut(),
            context,
            seqno,
        );
        (*chain).prev = if previous.is_null() {
            ptr::null_mut()
        } else {
            dma_fence_get(previous)
        };
        (*chain).prev_seqno = previous_point;
        (*chain).fence = dma_fence_get(fence);
    }
    0
}

/// Allocate a timeline node on behalf of driver submit paths.
fn drm_syncobj_chain_alloc() -> *mut DmaFenceChain {
    kmalloc(size_of::<DmaFenceChain>(), GFP_KERNEL).cast()
}

/// Drop an uninitialized timeline chain allocation.
///
/// # Safety
/// `chain` must be null or point to an uninitialized/unlinked `DmaFenceChain` previously allocated via `drm_syncobj_chain_alloc()`.
unsafe fn drm_syncobj_chain_free(chain: *mut DmaFenceChain) {
    if !chain.is_null() {
        // SAFETY: `chain` is confirmed non-null and was allocated via kmalloc in drm_syncobj_chain_alloc.
        unsafe { kfree(chain.cast::<c_void>()) };
    }
}

/// Create an owned Linux dma-fence for asynchronous driver work.
pub fn drm_syncobj_fence_create() -> *mut DmaFence {
    create_software_fence(false).unwrap_or_default()
}

/// Publish a terminal result to a driver-created software fence.
///
/// # Safety
/// `fence` must be null or point to a live, initialized `DmaFence`.
pub unsafe fn drm_syncobj_fence_signal(fence: *mut DmaFence, error: i32) {
    if fence.is_null() {
        return;
    }
    // SAFETY: `fence` is non-null and points to a live `DmaFence`.
    // If error is non-zero, dma_fence_set_error records the status before dma_fence_signal completes it.
    unsafe {
        if error != 0 {
            dma_fence_set_error(fence, error);
        }
        dma_fence_signal(fence);
    }
}

/// Release one Linux dma-fence reference.
///
/// # Safety
/// `fence` must be null or point to a live `DmaFence` holding an acquired reference.
pub unsafe fn drm_syncobj_fence_put(fence: *mut DmaFence) {
    // SAFETY: `fence` is either null or a valid DmaFence reference to be decremented.
    unsafe { dma_fence_put(fence) };
}

/// Wait on an owned dma-fence dependency from a render submit.
///
/// # Safety
/// `fence` must be null or point to a live, initialized `DmaFence`.
pub unsafe fn drm_syncobj_wait_fence(fence: *mut DmaFence, interruptible: bool) -> i32 {
    if fence.is_null() {
        return -EINVAL;
    }
    // SAFETY: `fence` is verified non-null and points to a valid DmaFence.
    unsafe { dma_fence_wait(fence, interruptible) }
}

/// Resolve an input sync-file descriptor to an owned dma-fence reference.
///
/// # Safety
/// `fd` is a file descriptor passed by value.
pub unsafe fn drm_syncobj_sync_file_get_fence(fd: c_int) -> *mut DmaFence {
    // SAFETY: sync_file_get_fence looks up `fd` in the process file table safely and returns a fence reference or null.
    unsafe { sync_file_get_fence(fd) }
}

/// Create a sync-file wrapper retaining the supplied dma-fence.
///
/// # Safety
/// `fence` must be null or point to a live, initialized `DmaFence`.
pub unsafe fn drm_syncobj_sync_file_create(fence: *mut DmaFence) -> *mut c_void {
    // SAFETY: Caller guarantees `fence` is null or a valid DmaFence reference; sync_file_create wraps it in a sync_file.
    unsafe { sync_file_create(fence) }.cast()
}

/// Return the Linux file pointer at the head of an upstream sync-file wrapper.
///
/// # Safety
/// `sync_file` must be null or point to a live sync_file structure whose first pointer field is `*mut File`.
pub unsafe fn drm_syncobj_sync_file_file(sync_file: *mut c_void) -> *mut c_void {
    if sync_file.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: `sync_file` is confirmed non-null; sync_file struct layout begins with the `*mut File` pointer.
    unsafe { *sync_file.cast::<*mut c_void>() }
}

/// Release an unpublished sync-file wrapper.
///
/// # Safety
/// `file` must be null or point to a live `File` object whose reference should be dropped.
pub unsafe fn drm_syncobj_sync_file_fput(file: *mut c_void) {
    // SAFETY: `file` is passed to fput to release one file reference count.
    unsafe { fput(file) };
}

/// Retain the object independently of subsequent handle removal.
///
/// # Safety
/// The session must be null or remain live throughout lookup.
pub unsafe fn lookup_syncobj(file: *mut DrmFile, handle: u32) -> Result<Arc<DrmSyncobj>, i32> {
    if file.is_null() {
        return Err(-ENOENT);
    }
    // SAFETY: The caller holds the session while its handle table is borrowed.
    unsafe { (*file).syncobj_handles.as_ref() }
        .and_then(|table| table.get(handle))
        .ok_or(-ENOENT)
}

/// # Safety
/// `file` must be a live open session retained throughout the insertion.
pub unsafe fn insert_syncobj(file: *mut DrmFile, object: Arc<DrmSyncobj>) -> Result<u32, i32> {
    // SAFETY: The caller pins the session; the table retains the published object.
    unsafe { (*file).syncobj_handles.as_ref() }
        .ok_or(-EOPNOTSUPP)?
        .insert(object)
}

/// Allocate and publish a syncobj in the open session's handle table.
///
/// # Safety
/// `file` must be a live open session retained throughout this operation.
pub unsafe fn create_syncobj_handle(file: *mut DrmFile, signaled: bool) -> Result<u32, i32> {
    let object = create_syncobj(signaled)?;
    // SAFETY: The caller retains the live session through this operation.
    unsafe { insert_syncobj(file, object) }
}

/// Remove a session's handle without invalidating references held by other users.
///
/// # Safety
/// `file` must be a live open session retained throughout this operation.
pub unsafe fn destroy_syncobj_handle(file: *mut DrmFile, handle: u32) -> Result<(), i32> {
    // SAFETY: The caller retains the live session. Removal transfers the
    // table's reference and releases the lock before the reference is dropped.
    let object =
        unsafe { (*file).syncobj_handles.as_ref() }.and_then(|handles| handles.remove(handle));
    object.map(drop).ok_or(-EINVAL)
}

impl DrmSyncobj {
    fn submitted_fence(&self, point: u64, wait_for_submit: bool) -> Result<FenceRef, i32> {
        loop {
            if let Some(fence) = self.find_point(point)? {
                return Ok(fence);
            }
            if !wait_for_submit {
                return Err(-EINVAL);
            }
            let timeout = drm_kapi::primitives::msecs_to_jiffies(WAIT_FOR_SUBMIT_TIMEOUT_JIFFIES);
            let wait = drm_kapi::wait_event_interruptible_timeout!(
                self.wait.get(),
                self.point_available(point),
                timeout,
            );
            if wait == 0 {
                return Err(-ETIME);
            }
            if wait < 0 {
                return Err(-ERESTARTSYS);
            }
        }
    }

    /// Wait interruptibly for a submitted point and optionally clear this
    /// same object, even if its original handle was recycled during the wait.
    pub fn wait_input(&self, point: u64, reset: bool) -> Result<(), i32> {
        let fence = self.submitted_fence(point, false)?;
        // SAFETY: The reference pins the fence across the interruptible wait.
        let status = unsafe { dma_fence_wait(fence.0, true) };
        if status != 0 {
            return Err(status);
        }
        if reset {
            self.replace_fence(None);
        }
        Ok(())
    }

    /// Replace the binary payload or append a timeline point.
    ///
    /// # Safety
    /// The caller must retain a live, initialized fence until return.
    pub unsafe fn submit_point(&self, fence: *mut DmaFence, point: u64) -> i32 {
        let Some(fence) = FenceRef::get(fence) else {
            return -EINVAL;
        };
        self.submit(fence, point).map_or_else(|error| error, |()| 0)
    }

    fn submit(&self, fence: FenceRef, point: u64) -> Result<(), i32> {
        if point == 0 {
            self.replace_fence(Some(fence));
            return Ok(());
        }
        PendingChain::new()?.publish(self, &fence, point)
    }
}

/// Create a new signaled Linux fence for DRM's signaled-stub semantics.
fn signaled_stub() -> Result<FenceRef, i32> {
    create_software_fence(true).map(FenceRef).ok_or(-ENOMEM)
}

/// Linux `dma_fence_unwrap_merge()` for the transfer-to-timeline path. Chain
/// nodes may not themselves be contained in a new chain node, so flatten the
/// pending contained fences and join them with the Linux fence-array provider.
fn unwrap_merge_fence(fence: *mut DmaFence) -> Result<FenceRef, i32> {
    if fence.is_null() {
        return Err(-EINVAL);
    }
    // SAFETY: `fence` is confirmed non-null; inspecting ops to check if it is a chain node.
    if unsafe { (*fence).ops != ptr::addr_of!(dma_fence_chain_ops).cast() } {
        return FenceRef::get(fence).ok_or(-EINVAL);
    }

    let mut pending = Vec::<*mut DmaFence>::new();
    // SAFETY: `fence` is a valid DmaFence; dma_fence_get acquires an owned reference.
    let mut current = unsafe { dma_fence_get(fence) };
    while !current.is_null() {
        // SAFETY: `current` is non-null; inspecting ops.
        let chain = unsafe { (*current).ops == ptr::addr_of!(dma_fence_chain_ops).cast() };
        if chain {
            // SAFETY: `current` is verified as a DmaFenceChain node; accessing its child fence pointer.
            let child = unsafe { (*current.cast::<DmaFenceChain>()).fence };
            // SAFETY: `child` is null or a valid DmaFence; checking signaled status.
            if !child.is_null() && !unsafe { dma_fence_is_signaled(child) } {
                if pending.try_reserve(1).is_err() {
                    // SAFETY: clean up `current` and all pending fence references on allocation failure.
                    unsafe { dma_fence_put(current) };
                    for child in pending.drain(..) {
                        // SAFETY: `child` is an owned reference in `pending`.
                        unsafe { dma_fence_put(child) };
                    }
                    return Err(-ENOMEM);
                }
                // SAFETY: `child` is confirmed non-null and valid; acquiring a reference for `pending`.
                pending.push(unsafe { dma_fence_get(child) });
            }
            // SAFETY: `current` is a valid chain node; dma_fence_chain_walk consumes current and returns previous.
            current = unsafe { dma_fence_chain_walk(current) };
        } else {
            // SAFETY: `current` is non-null and not a chain node; checking signaled status.
            if !unsafe { dma_fence_is_signaled(current) } {
                if pending.try_reserve(1).is_err() {
                    // SAFETY: `current` and pending references must be released on failure.
                    unsafe { dma_fence_put(current) };
                    for child in pending.drain(..) {
                        // SAFETY: `child` is an owned reference in `pending`.
                        unsafe { dma_fence_put(child) };
                    }
                    return Err(-ENOMEM);
                }
                pending.push(current);
            } else {
                // SAFETY: `current` is signaled and not needed; release reference.
                unsafe { dma_fence_put(current) };
            }
            current = ptr::null_mut();
        }
    }

    match pending.len() {
        0 => signaled_stub(),
        1 => Ok(FenceRef(pending.pop().unwrap())),
        _ => {
            // SAFETY: Each pending entry owns one fence reference. The array
            // constructor consumes all of them on both success and failure.
            let array = unsafe {
                dma_fence_array_create_owned(
                    pending,
                    dma_fence_context_alloc(1),
                    NEXT_FENCE_SEQNO.fetch_add(1, Ordering::Relaxed),
                )
            };
            if array.is_null() {
                return Err(-ENOMEM);
            }
            // SAFETY: The constructor returned an owned array with a live base.
            Ok(FenceRef(unsafe { &raw mut (*array).base }))
        }
    }
}

fn create_syncobj(signaled: bool) -> Result<Arc<DrmSyncobj>, i32> {
    let object = DrmSyncobj::new()?;
    if signaled {
        object.replace_fence(Some(signaled_stub()?));
    }
    Ok(object)
}

fn wait_timeout_jiffies(timeout_nsec: i64) -> u64 {
    let now = drm_kapi::primitives::ktime_get().max(0) as u64;
    if timeout_nsec <= 0 || timeout_nsec as u64 <= now {
        return 0;
    }
    let remaining_ms = (timeout_nsec as u64 - now).saturating_add(999_999) / 1_000_000;
    drm_kapi::primitives::msecs_to_jiffies(remaining_ms).max(1)
}

fn chain_query_point(fence: Option<FenceRef>, last_submitted: bool) -> u64 {
    let Some(head) = fence else {
        return 0;
    };
    // SAFETY: `head.0` is a valid DmaFence from FenceRef; inspecting ops to check if it is a chain node.
    if unsafe { (*head.0).ops != ptr::addr_of!(dma_fence_chain_ops).cast() } {
        return 0;
    }
    if last_submitted {
        // SAFETY: `head.0` is a valid chain node; reading seqno.
        return unsafe { (*head.0).seqno };
    }
    // SAFETY: `head.0` is a valid chain node; reading context.
    let context = unsafe { (*head.0).context };
    let mut last = head.clone();
    // SAFETY: `head.0` is a valid DmaFence; dma_fence_get acquires an owned reference for current.
    let mut current = FenceRef(unsafe { dma_fence_get(head.0) });
    loop {
        // SAFETY: `current.0` is a valid DmaFence; comparing context.
        if unsafe { (*current.0).context != context } {
            break;
        }
        last = current.clone();
        // SAFETY: `current.into_raw()` is an owned chain node consumed by dma_fence_chain_walk.
        let previous = unsafe { dma_fence_chain_walk(current.into_raw()) };
        if previous.is_null() {
            break;
        }
        current = FenceRef(previous);
    }
    // SAFETY: `last.0` is a valid DmaFence; checking signaled status.
    if unsafe { dma_fence_is_signaled(last.0) } {
        // SAFETY: `last.0` is valid; reading seqno.
        unsafe { (*last.0).seqno }
    // SAFETY: `last.0` is valid; checking ops.
    } else if unsafe { (*last.0).ops == ptr::addr_of!(dma_fence_chain_ops).cast() } {
        // SAFETY: `last.0` is a valid DmaFenceChain node; reading prev_seqno.
        unsafe { (*last.0.cast::<DmaFenceChain>()).prev_seqno }
    } else {
        0
    }
}

/// Wait for a snapshot of already resolved objects without borrowing the
/// handle table or the calling process address space across a sleep.
pub fn wait_syncobjs(
    objects: &[Arc<DrmSyncobj>],
    points: &[u64],
    flags: u32,
    timeout_nsec: i64,
    deadline_nsec: u64,
) -> Result<u32, i32> {
    if objects.is_empty() || points.len() != objects.len() {
        return Err(-EINVAL);
    }
    let wait_all = flags & DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL != 0;
    let relaxed = flags
        & (DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE)
        != 0;
    let wait_available = flags & DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE != 0;
    let timeout_jiffies = wait_timeout_jiffies(timeout_nsec);
    let expiry = drm_kapi::primitives::ktime_get()
        .saturating_add(drm_kapi::primitives::jiffies_to_nsecs(timeout_jiffies) as i64);
    let mut deadline_set = false;
    loop {
        let mut snapshot =
            syncobj_wait_snapshot(objects, points, wait_all, relaxed, wait_available)?;
        if let Some(first) = snapshot.ready {
            return Ok(first);
        }
        if drm_kapi::signal::signal_pending_current() {
            return Err(-ERESTARTSYS);
        }
        let now = drm_kapi::primitives::ktime_get();
        if timeout_jiffies == 0 || now >= expiry {
            return Err(-ETIME);
        }
        let task = drm_kapi::task_runtime::current_task_id()
            .and_then(|task| usize::try_from(task).ok())
            .filter(|task| *task != 0)
            .ok_or(-EOPNOTSUPP)?;
        // Register submit/replacement notifications before taking the fence
        // snapshot. Its notifier flag closes the missed-wakeup window between
        // a replacement and the interruptible wait's first predicate check.
        let object_waiters = SyncobjWaitQueueRegistrations::new(objects, task)?;
        snapshot = syncobj_wait_snapshot(objects, points, wait_all, relaxed, wait_available)?;
        if let Some(first) = snapshot.ready {
            drop(object_waiters);
            return Ok(first);
        }
        if drm_kapi::signal::signal_pending_current() {
            return Err(-ERESTARTSYS);
        }
        let now = drm_kapi::primitives::ktime_get();
        if now >= expiry {
            return Err(-ETIME);
        }
        if !deadline_set && flags & DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE != 0 && deadline_nsec != 0
        {
            for (_, fence) in &snapshot.fences {
                // SAFETY: `fence.0` is a valid `DmaFence` reference from `snapshot.fences`.
                unsafe { dma_fence_set_deadline(fence.0, deadline_nsec as i64) };
            }
            deadline_set = true;
        }
        let remaining_ns = expiry.saturating_sub(now).max(0) as u64;
        let fence_waiters = FenceCallbackRegistrations::new(&snapshot.fences, task)?;
        // SAFETY: Zeroed MaybeUninit satisfies WaitQueueHead layout, initialized by init_waitqueue_head below.
        let mut queue = unsafe { MaybeUninit::<WaitQueueHead>::zeroed().assume_init() };
        init_waitqueue_head(&mut queue);
        let remaining_jiffies = remaining_ns
            .saturating_mul(u64::from(drm_kapi::config::CONFIG_HZ))
            .div_ceil(1_000_000_000)
            .max(1)
            .min(c_long::MAX as u64) as c_long;
        let wait = drm_kapi::wait_event_interruptible_timeout!(
            queue,
            drm_kapi::signal::signal_pending_current()
                || object_waiters.woken()
                || fence_waiters.woken()
                || matches!(
                    syncobj_wait_ready(objects, points, wait_all, relaxed, wait_available),
                    Ok(true) | Err(_)
                ),
            remaining_jiffies,
        );
        drop(fence_waiters);
        drop(object_waiters);
        if wait < 0 {
            return Err(wait as i32);
        }
    }
}

/// Snapshot the requested points before registering waiters, so the wait loop
/// can safely retain every fence while its completion callback is installed.
fn syncobj_wait_snapshot(
    objects: &[Arc<DrmSyncobj>],
    points: &[u64],
    wait_all: bool,
    relaxed: bool,
    wait_available: bool,
) -> Result<SyncobjWaitSnapshot, i32> {
    let mut snapshot = SyncobjWaitSnapshot {
        ready: None,
        missing: false,
        fences: Vec::new(),
    };
    snapshot
        .fences
        .try_reserve_exact(objects.len())
        .map_err(|_| -ENOMEM)?;
    let mut ready_count = 0usize;
    let mut first = u32::MAX;
    for (index, (object, point)) in objects.iter().zip(points).enumerate() {
        let Some(fence) = object.find_point(*point)? else {
            snapshot.missing = true;
            continue;
        };
        // SAFETY: `fence.0` is an owned, valid `DmaFence` pointer returned by find_point.
        if wait_available || unsafe { dma_fence_is_signaled(fence.0) } {
            ready_count += 1;
            if first == u32::MAX {
                first = index as u32;
            }
        }
        snapshot.fences.push((index, fence));
    }
    if if wait_all {
        !snapshot.missing && ready_count == objects.len()
    } else {
        ready_count != 0
    } {
        snapshot.ready = Some(if wait_all { u32::MAX } else { first });
    } else if snapshot.missing && !relaxed {
        return Err(-EINVAL);
    }
    Ok(snapshot)
}

/// Inspect requested points without sleeping. Each loop also checks this from
/// its interruptible wait predicate after fencing callbacks or submit waiters
/// wake the task.
fn syncobj_wait_ready(
    objects: &[Arc<DrmSyncobj>],
    points: &[u64],
    wait_all: bool,
    relaxed: bool,
    wait_available: bool,
) -> Result<bool, i32> {
    let mut ready_count = 0usize;
    let mut missing = false;
    for (object, point) in objects.iter().zip(points) {
        let Some(fence) = object.find_point(*point)? else {
            missing = true;
            continue;
        };
        // SAFETY: `fence.0` is an owned, valid `DmaFence` pointer returned by find_point.
        if wait_available || unsafe { dma_fence_is_signaled(fence.0) } {
            ready_count += 1;
        }
    }
    if if wait_all {
        !missing && ready_count == objects.len()
    } else {
        ready_count != 0
    } {
        return Ok(true);
    }
    if missing && !relaxed {
        return Err(-EINVAL);
    }
    Ok(false)
}

/// Export the submitted fence, reserving the fd before looking up the handle.
///
/// # Safety
/// The caller retains the open DRM session throughout the lookup.
pub unsafe fn export_sync_file(file: *mut DrmFile, handle: u32, point: u64) -> Result<c_int, i32> {
    let slot = reserve_fd(O_CLOEXEC)?;
    // SAFETY: The session remains live while acquiring an owned fence.
    let fence = unsafe { lookup_syncobj(file, handle) }?.submitted_fence(point, false)?;
    // SAFETY: The local reference pins the fence through creation.
    let sync_file = unsafe { sync_file_create(fence.0) };
    if sync_file.is_null() {
        return Err(-EINVAL);
    }
    let fd = slot.fd();
    // SAFETY: Installation consumes the newly created file reference.
    unsafe { slot.install((*sync_file).file) };
    Ok(fd)
}

/// Import a sync-file fence into an existing object.
///
/// # Safety
/// The caller retains the open DRM session throughout the lookup.
pub unsafe fn import_sync_file(
    file: *mut DrmFile,
    handle: u32,
    fd: c_int,
    point: u64,
) -> Result<(), i32> {
    // SAFETY: The provider validates the descriptor and returns an owned fence.
    let fence = unsafe { sync_file_get_fence(fd) };
    if fence.is_null() {
        return Err(-EINVAL);
    }
    let fence = FenceRef(fence);
    // SAFETY: The session remains live while acquiring the object.
    unsafe { lookup_syncobj(file, handle) }?.submit(fence, point)
}

impl DrmSyncobj {
    /// Return the latest submitted or completed timeline point.
    pub fn query_point(&self, last_submitted: bool) -> u64 {
        chain_query_point(self.fence(), last_submitted)
    }

    /// Copy a submitted fence, flattening chains before appending to a timeline.
    pub fn transfer_from(
        &self,
        source: &Self,
        source_point: u64,
        destination_point: u64,
        wait_for_submit: bool,
    ) -> Result<(), i32> {
        let mut fence = source.submitted_fence(source_point, wait_for_submit)?;
        if destination_point != 0 {
            fence = unwrap_merge_fence(fence.0)?;
        }
        self.submit(fence, destination_point)
    }
}

/// Replace all binary payloads only after allocating the shared signaled fence.
pub fn set_binary_state(objects: &[Arc<DrmSyncobj>], signaled: bool) -> Result<(), i32> {
    let fence = signaled.then(signaled_stub).transpose()?;
    for object in objects {
        object.replace_fence(fence.clone());
    }
    Ok(())
}

/// Owns an unpublished chain allocation until the timeline takes it.
struct PendingChain(*mut DmaFenceChain);

impl PendingChain {
    fn new() -> Result<Self, i32> {
        let chain = drm_syncobj_chain_alloc();
        if chain.is_null() {
            Err(-ENOMEM)
        } else {
            Ok(Self(chain))
        }
    }

    fn publish(self, object: &DrmSyncobj, fence: &FenceRef, point: u64) -> Result<(), i32> {
        let status = object.add_point(self.0, fence.0, point);
        if status != 0 {
            return Err(status);
        }
        // The timeline now owns the initialized chain, including its base fence.
        core::mem::forget(self);
        Ok(())
    }
}

impl Drop for PendingChain {
    fn drop(&mut self) {
        // SAFETY: successful publication consumes this owner without running Drop.
        unsafe { drm_syncobj_chain_free(self.0) };
    }
}

/// Prepare every node before publishing the first point, so an allocation
/// failure cannot leave only a prefix of the timelines signaled.
pub fn signal_points(objects: &[Arc<DrmSyncobj>], points: &[u64]) -> Result<(), i32> {
    if points.len() != objects.len() {
        return Err(-EINVAL);
    }
    let mut pending = Vec::new();
    pending
        .try_reserve_exact(objects.len())
        .map_err(|_| -ENOMEM)?;
    for _ in objects {
        pending.push((signaled_stub()?, PendingChain::new()?));
    }
    for ((object, &point), (fence, chain)) in objects.iter().zip(points).zip(pending) {
        chain.publish(object, &fence, point)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_native_inline_fence_lock(fence: *mut DmaFence) {
        // SAFETY: `fence` is a valid, live software or chain fence initialized with inline lock storage.
        unsafe {
            assert_ne!(
                (*fence).flags & (1 << drm_kapi::dma_fence::DMA_FENCE_FLAG_INLINE_LOCK_BIT),
                0,
                "fence must select its inline lock"
            );
            let inline_lock = ptr::addr_of_mut!((*fence).lock.inline_lock);
            let selected_lock = drm_kapi::dma_fence::dma_fence_spinlock(fence);
            assert_eq!(selected_lock, inline_lock);
            let lock_word = core::sync::atomic::AtomicU32::from_ptr(selected_lock.cast::<u32>());
            assert_eq!(
                lock_word.load(Ordering::Acquire),
                0,
                "inline lock storage must contain the native unlocked value"
            );
        }
    }

    #[test]
    fn syncobj_software_and_chain_fences_initialize_native_inline_locks() {
        crate::test_support::init_runtime();

        let software = create_software_fence(false).expect("software fence allocation");
        assert_native_inline_fence_lock(software);
        // SAFETY: `software` is an allocated, live software fence.
        unsafe {
            drm_kapi::dma_fence::dma_fence_signal(software);
            assert!(drm_kapi::dma_fence::dma_fence_is_signaled(software));
            drm_kapi::dma_fence::dma_fence_put(software);
        }

        let child = create_software_fence(false).expect("chain child allocation");
        let chain = drm_syncobj_chain_alloc();
        assert!(!chain.is_null());
        // SAFETY: `chain` is allocated via drm_syncobj_chain_alloc; `child` is a live software fence.
        unsafe {
            assert_eq!(init_chain(chain, None, child, 1), 0);
            let base = ptr::addr_of_mut!((*chain).base);
            assert_native_inline_fence_lock(base);
            drm_kapi::dma_fence::dma_fence_signal(base);
            assert!(drm_kapi::dma_fence::dma_fence_is_signaled(base));
            drm_kapi::dma_fence::dma_fence_put(base);
            drm_kapi::dma_fence::dma_fence_put(child);
        }
    }

    #[test]
    fn reset_after_first_wakeup_preserves_all_notifications_for_the_submission() {
        struct Reader {
            object: alloc::sync::Weak<DrmSyncobj>,
            count: AtomicU32,
        }
        impl EventSignal for Reader {
            fn signal(&self) {
                if self.count.fetch_add(1, Ordering::Relaxed) == 0 {
                    self.object.upgrade().unwrap().replace_fence(None);
                }
            }
        }

        crate::test_support::init_runtime();
        let object = DrmSyncobj::new().unwrap();
        let reader = Arc::new(Reader {
            object: Arc::downgrade(&object),
            count: AtomicU32::new(0),
        });
        for _ in 0..2 {
            object.register_eventfd(reader.clone(), 0, false).unwrap();
        }
        object.replace_fence(Some(FenceRef(create_software_fence(true).unwrap())));
        assert_eq!(reader.count.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn timeline_signaled_point_is_waitable_and_query_returns_its_point() {
        crate::test_support::init_runtime();
        let objects = [create_syncobj(false).unwrap()];
        let points = [17];
        assert_eq!(wait_syncobjs(&objects, &points, 0, 0, 0), Err(-EINVAL));
        signal_points(&objects, &points).unwrap();
        assert_eq!(wait_syncobjs(&objects, &points, 0, 0, 0), Ok(0));
        assert_eq!(objects[0].query_point(false), points[0]);
    }
}
