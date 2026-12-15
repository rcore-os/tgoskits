//! Task-context FreeRTOS base queues. The C owner must quiesce all users,
//! including blocked senders and receivers, before deleting a queue.

use alloc::boxed::Box;
use core::{cell::RefCell, ffi::c_void, mem::MaybeUninit, ptr, slice};

use ax_runtime::task::sync::{RawSpinLock, WaitQueue};

use super::{BaseType, PD_FAIL, PD_PASS, TickType, UBaseType, tick_deadline};

const QUEUE_TYPE_BASE: u8 = 0;
const QUEUE_SEND_TO_BACK: BaseType = 0;

/// Opaque C handle to a provider-owned queue allocation.
pub type QueueHandle = *mut c_void;

/// Creates a bounded FIFO. Returns null for an unsupported queue type, zero
/// capacity, or an unrepresentable or unallocatable storage size.
#[unsafe(no_mangle)]
pub extern "C" fn xQueueGenericCreate(
    capacity: UBaseType,
    item_size: UBaseType,
    queue_type: u8,
) -> QueueHandle {
    if queue_type != QUEUE_TYPE_BASE || capacity == 0 {
        return ptr::null_mut();
    }
    let Some(storage_len) = capacity.checked_mul(item_size) else {
        return ptr::null_mut();
    };
    let Ok(storage) = Box::<[u8]>::try_new_uninit_slice(storage_len) else {
        return ptr::null_mut();
    };
    let Ok(queue) = Box::try_new(Queue {
        item_size,
        ring: RawSpinLock::new(Ring {
            storage,
            capacity,
            head: 0,
            tail: 0,
            len: 0,
        }),
        readable: WaitQueue::new(),
        writable: WaitQueue::new(),
    }) else {
        return ptr::null_mut();
    };
    Box::into_raw(queue).cast()
}

/// Appends one item by copy, waiting up to `wait_ticks` for space. Only the
/// send-to-back position is supported. Zero ticks never parks the task.
///
/// # Safety
/// Call from task context, with blocking permitted for a nonzero timeout. A
/// non-null handle must come from this provider and stay live until return.
/// When the item size is nonzero, a non-null `item` must cover that many
/// bytes in one live allocation outside the queue, readable and not modified
/// until return, including while waiting. Zero-size items do not use `item`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn xQueueGenericSend(
    queue: QueueHandle,
    item: *const c_void,
    wait_ticks: TickType,
    position: BaseType,
) -> BaseType {
    if position != QUEUE_SEND_TO_BACK {
        return PD_FAIL;
    }
    // SAFETY: a non-null handle was returned by Box::into_raw and stays live;
    // shared access to queue state is protected by the queue's synchronization.
    let Some(queue) = (unsafe { queue.cast::<Queue>().as_ref() }) else {
        return PD_FAIL;
    };
    let item = if queue.item_size == 0 {
        &[]
    } else if item.is_null() {
        return PD_FAIL;
    } else {
        // SAFETY: the caller supplies a stable, readable item-sized region.
        // The queue's allocated size bounds item_size, and MaybeUninit<u8>
        // allows bytewise copying of C objects with uninitialized padding.
        unsafe { slice::from_raw_parts(item.cast(), queue.item_size) }
    };
    if queue.transfer(wait_ticks, &queue.writable, |ring| ring.push(item)) {
        queue.readable.notify_one();
        PD_PASS
    } else {
        PD_FAIL
    }
}

/// Removes the oldest item and copies it to `item`, waiting up to `wait_ticks`
/// for an item. A failed receive leaves the destination unchanged.
///
/// # Safety
/// Call from task context, with blocking permitted for a nonzero timeout. A
/// non-null handle must come from this provider and stay live until return.
/// When the item size is nonzero, a non-null `item` must cover that many
/// bytes in one live allocation outside the queue, exclusively writable
/// until return, including while waiting. Zero-size items do not use `item`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn xQueueReceive(
    queue: QueueHandle,
    item: *mut c_void,
    wait_ticks: TickType,
) -> BaseType {
    // SAFETY: a non-null handle was returned by Box::into_raw and stays live;
    // shared access to queue state is protected by the queue's synchronization.
    let Some(queue) = (unsafe { queue.cast::<Queue>().as_ref() }) else {
        return PD_FAIL;
    };
    let item = if queue.item_size == 0 {
        &mut []
    } else if item.is_null() {
        return PD_FAIL;
    } else {
        // SAFETY: the caller grants exclusive access to the destination, which
        // need not be initialized. Its length is bounded by the queue's allocation.
        unsafe { slice::from_raw_parts_mut(item.cast(), queue.item_size) }
    };
    if queue.transfer(wait_ticks, &queue.readable, |ring| ring.pop(item)) {
        queue.writable.notify_one();
        PD_PASS
    } else {
        PD_FAIL
    }
}

/// Returns a snapshot of the number of queued items.
///
/// # Safety
/// Call from task context. A non-null handle must come from this provider and
/// stay live until return.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn uxQueueMessagesWaiting(queue: QueueHandle) -> UBaseType {
    // SAFETY: a non-null handle was returned by Box::into_raw and stays live;
    // shared access to queue state is protected by the queue's synchronization.
    let Some(queue) = (unsafe { queue.cast::<Queue>().as_ref() }) else {
        return 0;
    };
    queue.ring.lock().len
}

/// Releases a queue and its backing storage.
///
/// # Safety
/// Call from task context. A non-null handle must come from this provider and
/// must be deleted only once. The caller must prevent new uses and ensure all
/// concurrent operations, including blocked ones, have finished before delete.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vQueueDelete(queue: QueueHandle) {
    if !queue.is_null() {
        // SAFETY: the handle owns that Box allocation, and all borrowers have
        // finished. The caller transfers ownership back exactly once here.
        drop(unsafe { Box::from_raw(queue.cast::<Queue>()) });
    }
}

struct Queue {
    item_size: UBaseType,
    ring: RawSpinLock<Ring>,
    readable: WaitQueue,
    writable: WaitQueue,
}

impl Queue {
    fn transfer(
        &self,
        wait_ticks: TickType,
        waiters: &WaitQueue,
        mut attempt: impl FnMut(&mut Ring) -> bool,
    ) -> bool {
        let deadline = {
            let mut ring = self.ring.lock();
            if attempt(&mut ring) {
                return true;
            }
            if wait_ticks == 0 {
                return false;
            }
            tick_deadline(wait_ticks)
        };

        // Test availability and complete the copy under the same guard. The
        // wait queue invokes the predicate synchronously without its waiter
        // lock; the ring guard is dropped before parking or notifying anyone.
        let attempt = RefCell::new(attempt);
        matches!(
            waiters
                .try_wait_until_deadline(deadline, || attempt.borrow_mut()(&mut self.ring.lock())),
            Ok(false)
        )
    }
}

struct Ring {
    storage: Box<[MaybeUninit<u8>]>,
    capacity: UBaseType,
    head: usize,
    tail: usize,
    len: UBaseType,
}

impl Ring {
    // The caller supplies the fixed item size. Head and tail are byte offsets
    // at slot boundaries, both zero for a zero-size item queue. Length in
    // items distinguishes full from empty even when the offsets coincide.
    fn push(&mut self, item: &[MaybeUninit<u8>]) -> bool {
        if self.len == self.capacity {
            return false;
        }
        let end = self.tail + item.len();
        self.storage[self.tail..end].copy_from_slice(item);
        self.tail = if end == self.storage.len() { 0 } else { end };
        self.len += 1;
        true
    }

    fn pop(&mut self, item: &mut [MaybeUninit<u8>]) -> bool {
        if self.len == 0 {
            return false;
        }
        let end = self.head + item.len();
        item.copy_from_slice(&self.storage[self.head..end]);
        self.head = if end == self.storage.len() { 0 } else { end };
        self.len -= 1;
        true
    }
}
