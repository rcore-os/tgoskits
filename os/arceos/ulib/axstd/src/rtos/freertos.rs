//! Thin FreeRTOS C ABI compatibility layer backed by ArceOS `ax-task` RT primitives.
//!
//! Enables FreeRTOS-style tasks, queues, binary/counting/PI-mutex semaphores,
//! event groups, and software timers to run directly on ArceOS. Enable the
//! `freertos-c-abi` feature to export `#[unsafe(export_name = "...")]` C symbols
//! matching `os/arceos/ulib/axstd/include/FreeRTOS.h`.

use alloc::{boxed::Box, string::String, sync::Arc, vec::Vec};
use core::{
    ffi::{CStr, c_char, c_void},
    ptr,
    sync::atomic::Ordering,
    time::Duration,
};

use super::{
    EventGroup, EventWaitMode, PiMutex, RtPriority, RtQueue, SchedulePolicy, Semaphore,
    SoftwareTimer, TimerMode,
};
use crate::thread;

/// FreeRTOS base signed integer type (`BaseType_t`).
pub type BaseType = isize;
/// FreeRTOS base unsigned integer type (`UBaseType_t`).
pub type UBaseType = usize;
/// FreeRTOS tick counter type (`TickType_t`, 1 tick = 1 ms).
pub type TickType = u32;
/// FreeRTOS 32-bit event bits mask (`EventBits_t`).
pub type EventBits = u32;

/// Boolean true / success return value (`pdTRUE` / `pdPASS`).
pub const PD_TRUE: BaseType = 1;
/// Boolean false / failure return value (`pdFALSE` / `pdFAIL`).
pub const PD_FALSE: BaseType = 0;
/// Alias for `PD_TRUE` used by creation and send APIs (`pdPASS`).
pub const PD_PASS: BaseType = PD_TRUE;
/// Alias for `PD_FALSE` used by creation and send APIs (`pdFAIL`).
pub const PD_FAIL: BaseType = PD_FALSE;
/// Infinite wait sentinel matching FreeRTOS `portMAX_DELAY`.
pub const PORT_MAX_DELAY: TickType = TickType::MAX;
/// Tick period in milliseconds (`configTICK_RATE_HZ = 1000`).
pub const PORT_TICK_PERIOD_MS: TickType = 1;

/// Opaque handle to a FreeRTOS-compatible task (`TaskHandle_t`).
pub type TaskHandle = *mut c_void;
/// Opaque handle to a FreeRTOS-compatible byte queue (`QueueHandle_t`).
pub type QueueHandle = *mut c_void;
/// Opaque handle to a FreeRTOS-compatible binary, counting, or PI mutex semaphore.
pub type SemaphoreHandle = *mut c_void;
/// Opaque handle to a FreeRTOS-compatible event group (`EventGroupHandle_t`).
pub type EventGroupHandle = *mut c_void;
/// Opaque handle to a FreeRTOS-compatible software timer (`TimerHandle_t`).
pub type TimerHandle = *mut c_void;

/// FreeRTOS task entry function pointer (`TaskFunction_t`).
pub type TaskFunction = unsafe extern "C" fn(*mut c_void);
/// FreeRTOS software timer callback function pointer (`TimerCallbackFunction_t`).
pub type TimerCallbackFunction = unsafe extern "C" fn(TimerHandle);

struct RawQueue {
    item_size: usize,
    inner: RtQueue<Vec<u8>>,
}

enum RawSemaphore {
    Counting(Semaphore),
    Mutex(PiMutex<()>),
}

struct RawTask {
    handle: thread::JoinHandle<()>,
}

struct RawTimer {
    timer: SoftwareTimer,
    timer_id: usize,
}

#[inline]
fn ticks_to_timeout(ticks: TickType) -> Option<Duration> {
    if ticks == PORT_MAX_DELAY {
        None
    } else {
        Some(Duration::from_millis(
            u64::from(ticks) * u64::from(PORT_TICK_PERIOD_MS),
        ))
    }
}

#[inline]
fn freertos_prio_to_policy(priority: UBaseType) -> SchedulePolicy {
    if priority == 0 {
        SchedulePolicy::default()
    } else {
        let clamped = priority.min(99) as u8;
        let rt_prio = RtPriority::new(clamped).expect("clamped RT priority 1..=99 must be valid");
        SchedulePolicy::fifo(rt_prio)
    }
}

/// Converts milliseconds to FreeRTOS ticks (`pdMS_TO_TICKS`).
pub const fn pd_ms_to_ticks(ms: u32) -> TickType {
    ms / PORT_TICK_PERIOD_MS
}

/// Creates a FreeRTOS-compatible task (`xTaskCreate`).
///
/// Priority `0` maps to `Fair`; priorities `1..=99` map to `SCHED_FIFO`.
///
/// # Safety
/// `task_code` must be a valid C function pointer, `name` null or a valid
/// NUL-terminated C string, and `created_task` null or a writable pointer.
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xTaskCreate"))]
pub unsafe extern "C" fn x_task_create(
    task_code: TaskFunction,
    name: *const c_char,
    stack_depth: u32,
    parameters: *mut c_void,
    priority: UBaseType,
    created_task: *mut TaskHandle,
) -> BaseType {
    let task_name = if name.is_null() {
        String::from("freertos-task")
    } else {
        // SAFETY: caller guarantees `name` is a valid NUL-terminated string.
        unsafe { CStr::from_ptr(name) }
            .to_str()
            .map(String::from)
            .unwrap_or_else(|_| String::from("freertos-task"))
    };
    let stack_bytes = (stack_depth as usize)
        .saturating_mul(core::mem::size_of::<usize>())
        .max(ax_api::config::TASK_STACK_SIZE);
    let policy = freertos_prio_to_policy(priority);
    let param_addr = parameters as usize;

    let Ok(handle) = thread::Builder::new()
        .name(task_name)
        .stack_size(stack_bytes)
        .policy(policy)
        .spawn(move || {
            // SAFETY: caller guarantees `task_code` and `parameters` remain valid.
            unsafe { task_code(param_addr as *mut c_void) };
        })
    else {
        return PD_FAIL;
    };

    if !created_task.is_null() {
        let boxed = Box::new(RawTask { handle });
        // SAFETY: caller guarantees `created_task` is writable.
        unsafe {
            *created_task = Box::into_raw(boxed).cast::<c_void>();
        }
    }
    PD_PASS
}

/// Joins and frees a task handle created via [`x_task_create`] (`vTaskJoinAndDelete`).
///
/// # Safety
/// `task` must be null or a live handle previously written by [`x_task_create`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "vTaskJoinAndDelete"))]
pub unsafe extern "C" fn v_task_join_and_delete(task: TaskHandle) {
    if task.is_null() {
        return;
    }
    // SAFETY: `task` was produced by `Box::into_raw(Box<RawTask>)`.
    let raw = unsafe { Box::from_raw(task.cast::<RawTask>()) };
    let _ = raw.handle.join();
}

/// Delays the calling task for `ticks_to_delay` ticks (`vTaskDelay`).
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "vTaskDelay"))]
pub extern "C" fn v_task_delay(ticks_to_delay: TickType) {
    if ticks_to_delay == 0 {
        thread::yield_now();
    } else {
        thread::sleep(Duration::from_millis(
            u64::from(ticks_to_delay) * u64::from(PORT_TICK_PERIOD_MS),
        ));
    }
}

/// Yields the calling task to any equal-priority ready task (`taskYIELD`).
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "taskYIELD"))]
pub extern "C" fn task_yield() {
    thread::yield_now();
}

/// Returns the monotonic system tick count (`xTaskGetTickCount`).
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xTaskGetTickCount"))]
pub extern "C" fn x_task_get_tick_count() -> TickType {
    let now = ax_api::time::ax_monotonic_time();
    (now.as_millis() / u128::from(PORT_TICK_PERIOD_MS)) as TickType
}

/// Updates a task's scheduling priority (`vTaskPrioritySet`).
///
/// # Safety
/// `task` must be null or a valid [`TaskHandle`] from [`x_task_create`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "vTaskPrioritySet"))]
pub unsafe extern "C" fn v_task_priority_set(task: TaskHandle, new_priority: UBaseType) {
    let policy = freertos_prio_to_policy(new_priority);
    if task.is_null() {
        let _ = thread::set_current_policy(policy);
    } else {
        // SAFETY: caller guarantees `task` is a live `RawTask` pointer.
        let raw = unsafe { &*task.cast::<RawTask>() };
        let _ = raw.handle.set_policy(policy);
    }
}

/// Returns the effective RT priority of a task (`uxTaskPriorityGet`).
///
/// # Safety
/// `task` must be null or a valid [`TaskHandle`] from [`x_task_create`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "uxTaskPriorityGet"))]
pub unsafe extern "C" fn ux_task_priority_get(task: TaskHandle) -> UBaseType {
    let policy = if task.is_null() {
        thread::current_effective_policy().ok()
    } else {
        // SAFETY: caller guarantees `task` is a live `RawTask` pointer.
        let raw = unsafe { &*task.cast::<RawTask>() };
        raw.handle.effective_policy().ok()
    };
    match policy {
        Some(SchedulePolicy::Fifo { priority })
        | Some(SchedulePolicy::RoundRobin { priority, .. }) => usize::from(priority.get()),
        Some(SchedulePolicy::Deadline(_)) => 100,
        _ => 0,
    }
}

/// Creates a bounded fixed-item-size queue (`xQueueCreate`).
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xQueueCreate"))]
pub extern "C" fn x_queue_create(queue_length: UBaseType, item_size: UBaseType) -> QueueHandle {
    if queue_length == 0 {
        return ptr::null_mut();
    }
    let raw = Box::new(RawQueue {
        item_size,
        inner: RtQueue::new(queue_length),
    });
    Box::into_raw(raw).cast::<c_void>()
}

/// Destroys a queue previously created by [`x_queue_create`] (`vQueueDelete`).
///
/// # Safety
/// `queue` must be null or a valid unused [`QueueHandle`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "vQueueDelete"))]
pub unsafe extern "C" fn v_queue_delete(queue: QueueHandle) {
    if !queue.is_null() {
        // SAFETY: `queue` was created via `Box::into_raw(Box<RawQueue>)`.
        let _ = unsafe { Box::from_raw(queue.cast::<RawQueue>()) };
    }
}

/// Sends one item by byte-copy to the back of `queue` (`xQueueSend`).
///
/// # Safety
/// `queue` must be valid and `item_to_queue` readable for `item_size` bytes.
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xQueueSend"))]
pub unsafe extern "C" fn x_queue_send(
    queue: QueueHandle,
    item_to_queue: *const c_void,
    ticks_to_wait: TickType,
) -> BaseType {
    if queue.is_null() {
        return PD_FAIL;
    }
    // SAFETY: caller guarantees `queue` is live.
    let q = unsafe { &*queue.cast::<RawQueue>() };
    let mut payload = Vec::with_capacity(q.item_size);
    if q.item_size > 0 {
        if item_to_queue.is_null() {
            return PD_FAIL;
        }
        // SAFETY: caller guarantees `item_to_queue` has `item_size` readable bytes.
        let src = unsafe { core::slice::from_raw_parts(item_to_queue.cast::<u8>(), q.item_size) };
        payload.extend_from_slice(src);
    }
    let res = match ticks_to_timeout(ticks_to_wait) {
        None => q.inner.send(payload),
        Some(dur) => q.inner.send_timeout(payload, dur),
    };
    if res.is_ok() { PD_PASS } else { PD_FAIL }
}

/// Non-blocking ISR-safe queue send (`xQueueSendFromISR`).
///
/// # Safety
/// `queue` must be valid, `item_to_queue` readable for `item_size` bytes, and
/// `higher_priority_task_woken` null or writable.
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xQueueSendFromISR"))]
pub unsafe extern "C" fn x_queue_send_from_isr(
    queue: QueueHandle,
    item_to_queue: *const c_void,
    higher_priority_task_woken: *mut BaseType,
) -> BaseType {
    if queue.is_null() {
        return PD_FAIL;
    }
    // SAFETY: caller guarantees `queue` is live.
    let q = unsafe { &*queue.cast::<RawQueue>() };
    let mut payload = Vec::new();
    if q.item_size > 0 {
        if item_to_queue.is_null() {
            return PD_FAIL;
        }
        // SAFETY: caller guarantees `item_to_queue` has `item_size` readable bytes.
        let src = unsafe { core::slice::from_raw_parts(item_to_queue.cast::<u8>(), q.item_size) };
        payload.extend_from_slice(src);
    }
    match q.inner.try_send_from_isr(payload) {
        Ok(outcome) => {
            if !higher_priority_task_woken.is_null() && outcome.higher_priority_woken {
                // SAFETY: caller guarantees pointer is writable.
                unsafe { *higher_priority_task_woken = PD_TRUE };
            }
            PD_PASS
        }
        Err(_) => PD_FAIL,
    }
}

/// Receives one item by byte-copy from `queue` (`xQueueReceive`).
///
/// # Safety
/// `queue` must be valid and `buffer` writable for `item_size` bytes.
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xQueueReceive"))]
pub unsafe extern "C" fn x_queue_receive(
    queue: QueueHandle,
    buffer: *mut c_void,
    ticks_to_wait: TickType,
) -> BaseType {
    if queue.is_null() {
        return PD_FAIL;
    }
    // SAFETY: caller guarantees `queue` is live.
    let q = unsafe { &*queue.cast::<RawQueue>() };
    let res = match ticks_to_timeout(ticks_to_wait) {
        None => q.inner.recv(),
        Some(dur) => q.inner.recv_timeout(dur),
    };
    match res {
        Ok(payload) => {
            if q.item_size > 0 {
                if buffer.is_null() {
                    return PD_FAIL;
                }
                // SAFETY: caller guarantees `buffer` has `item_size` writable bytes.
                unsafe {
                    ptr::copy_nonoverlapping(payload.as_ptr(), buffer.cast::<u8>(), q.item_size);
                }
            }
            PD_PASS
        }
        Err(_) => PD_FAIL,
    }
}

/// Returns the number of buffered items in `queue` (`uxQueueMessagesWaiting`).
///
/// # Safety
/// `queue` must be null or a valid [`QueueHandle`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "uxQueueMessagesWaiting"))]
pub unsafe extern "C" fn ux_queue_messages_waiting(queue: QueueHandle) -> UBaseType {
    if queue.is_null() {
        return 0;
    }
    // SAFETY: caller guarantees `queue` is live.
    unsafe { &*queue.cast::<RawQueue>() }.inner.len()
}

/// Creates a priority-ordered binary semaphore (`xSemaphoreCreateBinary`).
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xSemaphoreCreateBinary"))]
pub extern "C" fn x_semaphore_create_binary() -> SemaphoreHandle {
    let sem = Box::new(RawSemaphore::Counting(Semaphore::new_priority(0)));
    Box::into_raw(sem).cast::<c_void>()
}

/// Creates a priority-ordered counting semaphore (`xSemaphoreCreateCounting`).
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xSemaphoreCreateCounting"))]
pub extern "C" fn x_semaphore_create_counting(
    max_count: UBaseType,
    initial_count: UBaseType,
) -> SemaphoreHandle {
    if max_count == 0 || initial_count > max_count {
        return ptr::null_mut();
    }
    let sem = Box::new(RawSemaphore::Counting(Semaphore::new_priority(
        initial_count,
    )));
    Box::into_raw(sem).cast::<c_void>()
}

/// Creates a priority-inheriting mutex (`xSemaphoreCreateMutex`).
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xSemaphoreCreateMutex"))]
pub extern "C" fn x_semaphore_create_mutex() -> SemaphoreHandle {
    let sem = Box::new(RawSemaphore::Mutex(PiMutex::new(())));
    Box::into_raw(sem).cast::<c_void>()
}

/// Acquires a binary/counting semaphore or PI mutex (`xSemaphoreTake`).
///
/// # Safety
/// `semaphore` must be a valid [`SemaphoreHandle`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xSemaphoreTake"))]
pub unsafe extern "C" fn x_semaphore_take(
    semaphore: SemaphoreHandle,
    ticks_to_wait: TickType,
) -> BaseType {
    if semaphore.is_null() {
        return PD_FALSE;
    }
    // SAFETY: caller guarantees `semaphore` is live.
    let sem = unsafe { &*semaphore.cast::<RawSemaphore>() };
    match sem {
        RawSemaphore::Counting(s) => match ticks_to_timeout(ticks_to_wait) {
            None => {
                if s.down().is_ok() {
                    PD_TRUE
                } else {
                    PD_FALSE
                }
            }
            Some(dur) if dur.is_zero() => {
                if s.try_down() {
                    PD_TRUE
                } else {
                    PD_FALSE
                }
            }
            Some(dur) => {
                let dl = ax_runtime::task::runtime::task_runtime::monotonic_now()
                    .deadline_after(dur);
                if s.down_until(dl).is_ok() {
                    PD_TRUE
                } else {
                    PD_FALSE
                }
            }
        },
        RawSemaphore::Mutex(lock) => {
            if ticks_to_wait == 0 {
                if let Some(guard) = lock.try_lock() {
                    core::mem::forget(guard);
                    PD_TRUE
                } else {
                    PD_FALSE
                }
            } else {
                let guard = lock.lock();
                core::mem::forget(guard);
                PD_TRUE
            }
        }
    }
}

/// Releases a binary/counting semaphore or PI mutex (`xSemaphoreGive`).
///
/// # Safety
/// `semaphore` must be a valid [`SemaphoreHandle`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xSemaphoreGive"))]
pub unsafe extern "C" fn x_semaphore_give(semaphore: SemaphoreHandle) -> BaseType {
    if semaphore.is_null() {
        return PD_FALSE;
    }
    // SAFETY: caller guarantees `semaphore` is live.
    let sem = unsafe { &*semaphore.cast::<RawSemaphore>() };
    match sem {
        RawSemaphore::Counting(s) => {
            if s.up().is_ok() {
                PD_TRUE
            } else {
                PD_FALSE
            }
        }
        RawSemaphore::Mutex(lock) => {
            // SAFETY: inspecting ownership does not violate lock invariants.
            if !unsafe { lock.raw() }.is_owned_by_current() {
                return PD_FALSE;
            }
            // SAFETY: verified that the current task owns the forgotten guard.
            unsafe { lock.force_unlock() };
            PD_TRUE
        }
    }
}

/// Releases a binary/counting semaphore from ISR context (`xSemaphoreGiveFromISR`).
///
/// # Safety
/// `semaphore` must be a valid non-mutex handle and `higher_priority_task_woken`
/// must be null or writable.
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xSemaphoreGiveFromISR"))]
pub unsafe extern "C" fn x_semaphore_give_from_isr(
    semaphore: SemaphoreHandle,
    higher_priority_task_woken: *mut BaseType,
) -> BaseType {
    if semaphore.is_null() {
        return PD_FALSE;
    }
    // SAFETY: caller guarantees `semaphore` is live.
    let sem = unsafe { &*semaphore.cast::<RawSemaphore>() };
    match sem {
        RawSemaphore::Counting(s) => {
            if s.up().is_ok() {
                if !higher_priority_task_woken.is_null() {
                    // SAFETY: caller guarantees pointer is writable.
                    unsafe { *higher_priority_task_woken = PD_TRUE };
                }
                PD_TRUE
            } else {
                PD_FALSE
            }
        }
        RawSemaphore::Mutex(_) => PD_FALSE,
    }
}

/// Destroys a semaphore (`vSemaphoreDelete`).
///
/// # Safety
/// `semaphore` must be null or a valid unused [`SemaphoreHandle`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "vSemaphoreDelete"))]
pub unsafe extern "C" fn v_semaphore_delete(semaphore: SemaphoreHandle) {
    if !semaphore.is_null() {
        // SAFETY: `semaphore` was created via `Box::into_raw(Box<RawSemaphore>)`.
        let _ = unsafe { Box::from_raw(semaphore.cast::<RawSemaphore>()) };
    }
}

/// Creates a 32-bit event group (`xEventGroupCreate`).
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xEventGroupCreate"))]
pub extern "C" fn x_event_group_create() -> EventGroupHandle {
    let eg = Box::new(EventGroup::new());
    Box::into_raw(eg).cast::<c_void>()
}

/// Destroys an event group (`vEventGroupDelete`).
///
/// # Safety
/// `event_group` must be null or a valid unused [`EventGroupHandle`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "vEventGroupDelete"))]
pub unsafe extern "C" fn v_event_group_delete(event_group: EventGroupHandle) {
    if !event_group.is_null() {
        // SAFETY: `event_group` was created via `Box::into_raw(Box<EventGroup>)`.
        let _ = unsafe { Box::from_raw(event_group.cast::<EventGroup>()) };
    }
}

/// Sets bits in an event group (`xEventGroupSetBits`).
///
/// # Safety
/// `event_group` must be a valid [`EventGroupHandle`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xEventGroupSetBits"))]
pub unsafe extern "C" fn x_event_group_set_bits(
    event_group: EventGroupHandle,
    bits_to_set: EventBits,
) -> EventBits {
    if event_group.is_null() {
        return 0;
    }
    // SAFETY: caller guarantees `event_group` is live.
    unsafe { &*event_group.cast::<EventGroup>() }.set_bits(bits_to_set)
}

/// Sets bits in an event group from ISR context (`xEventGroupSetBitsFromISR`).
///
/// # Safety
/// `event_group` must be valid and `higher_priority_task_woken` null or writable.
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xEventGroupSetBitsFromISR"))]
pub unsafe extern "C" fn x_event_group_set_bits_from_isr(
    event_group: EventGroupHandle,
    bits_to_set: EventBits,
    higher_priority_task_woken: *mut BaseType,
) -> BaseType {
    if event_group.is_null() {
        return PD_FAIL;
    }
    // SAFETY: caller guarantees `event_group` is live.
    let (_bits, outcome) =
        unsafe { &*event_group.cast::<EventGroup>() }.set_bits_from_isr(bits_to_set);
    if !higher_priority_task_woken.is_null() && outcome.higher_priority_woken {
        // SAFETY: caller guarantees pointer is writable.
        unsafe { *higher_priority_task_woken = PD_TRUE };
    }
    PD_PASS
}

/// Clears bits in an event group (`xEventGroupClearBits`).
///
/// # Safety
/// `event_group` must be a valid [`EventGroupHandle`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xEventGroupClearBits"))]
pub unsafe extern "C" fn x_event_group_clear_bits(
    event_group: EventGroupHandle,
    bits_to_clear: EventBits,
) -> EventBits {
    if event_group.is_null() {
        return 0;
    }
    // SAFETY: caller guarantees `event_group` is live.
    unsafe { &*event_group.cast::<EventGroup>() }.clear_bits(bits_to_clear)
}

/// Reads the current event group bits (`xEventGroupGetBits`).
///
/// # Safety
/// `event_group` must be a valid [`EventGroupHandle`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xEventGroupGetBits"))]
pub unsafe extern "C" fn x_event_group_get_bits(event_group: EventGroupHandle) -> EventBits {
    if event_group.is_null() {
        return 0;
    }
    // SAFETY: caller guarantees `event_group` is live.
    unsafe { &*event_group.cast::<EventGroup>() }.get_bits()
}

/// Waits for event bits matching `bits_to_wait_for` (`xEventGroupWaitBits`).
///
/// # Safety
/// `event_group` must be a valid [`EventGroupHandle`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xEventGroupWaitBits"))]
pub unsafe extern "C" fn x_event_group_wait_bits(
    event_group: EventGroupHandle,
    bits_to_wait_for: EventBits,
    clear_on_exit: BaseType,
    wait_for_all_bits: BaseType,
    ticks_to_wait: TickType,
) -> EventBits {
    if event_group.is_null() {
        return 0;
    }
    // SAFETY: caller guarantees `event_group` is live.
    let eg = unsafe { &*event_group.cast::<EventGroup>() };
    let mode = if wait_for_all_bits != PD_FALSE {
        EventWaitMode::All
    } else {
        EventWaitMode::Any
    };
    let clear = clear_on_exit != PD_FALSE;
    match eg.wait_bits(
        bits_to_wait_for,
        mode,
        clear,
        ticks_to_timeout(ticks_to_wait),
    ) {
        Ok(bits) => bits,
        Err(_) => eg.get_bits(),
    }
}

/// Creates a software timer (`xTimerCreate`).
///
/// # Safety
/// `callback_function` must be a valid C function pointer safe in `ktimers/%u`.
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xTimerCreate"))]
pub unsafe extern "C" fn x_timer_create(
    _timer_name: *const c_char,
    timer_period_in_ticks: TickType,
    auto_reload: BaseType,
    timer_id: *mut c_void,
    callback_function: TimerCallbackFunction,
) -> TimerHandle {
    if timer_period_in_ticks == 0 {
        return ptr::null_mut();
    }
    let period = Duration::from_millis(
        u64::from(timer_period_in_ticks) * u64::from(PORT_TICK_PERIOD_MS),
    );
    let mode = if auto_reload != PD_FALSE {
        TimerMode::AutoReload
    } else {
        TimerMode::OneShot
    };
    let handle_slot = Arc::new(core::sync::atomic::AtomicUsize::new(0));
    let cb_slot = Arc::clone(&handle_slot);
    let Ok(timer) = SoftwareTimer::new(period, mode, move || {
        let raw_handle = cb_slot.load(Ordering::Acquire) as TimerHandle;
        // SAFETY: caller guarantees `callback_function` remains valid.
        unsafe { callback_function(raw_handle) };
    }) else {
        return ptr::null_mut();
    };
    let raw = Box::into_raw(Box::new(RawTimer {
        timer,
        timer_id: timer_id as usize,
    }))
    .cast::<c_void>();
    handle_slot.store(raw as usize, Ordering::Release);
    raw
}

/// Returns the user timer ID (`pvTimerGetTimerID`).
///
/// # Safety
/// `timer` must be a valid [`TimerHandle`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "pvTimerGetTimerID"))]
pub unsafe extern "C" fn pv_timer_get_timer_id(timer: TimerHandle) -> *mut c_void {
    if timer.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: caller guarantees `timer` is live.
    unsafe { &*timer.cast::<RawTimer>() }.timer_id as *mut c_void
}

/// Starts a software timer (`xTimerStart`).
///
/// # Safety
/// `timer` must be a valid [`TimerHandle`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xTimerStart"))]
pub unsafe extern "C" fn x_timer_start(timer: TimerHandle, _ticks_to_wait: TickType) -> BaseType {
    if timer.is_null() {
        return PD_FAIL;
    }
    // SAFETY: caller guarantees `timer` is live.
    if unsafe { &*timer.cast::<RawTimer>() }.timer.start().is_ok() {
        PD_PASS
    } else {
        PD_FAIL
    }
}

/// Stops a software timer (`xTimerStop`).
///
/// # Safety
/// `timer` must be a valid [`TimerHandle`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xTimerStop"))]
pub unsafe extern "C" fn x_timer_stop(timer: TimerHandle, _ticks_to_wait: TickType) -> BaseType {
    if timer.is_null() {
        return PD_FAIL;
    }
    // SAFETY: caller guarantees `timer` is live.
    if unsafe { &*timer.cast::<RawTimer>() }.timer.stop().is_ok() {
        PD_PASS
    } else {
        PD_FAIL
    }
}

/// Resets a software timer (`xTimerReset`).
///
/// # Safety
/// `timer` must be a valid [`TimerHandle`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xTimerReset"))]
pub unsafe extern "C" fn x_timer_reset(timer: TimerHandle, _ticks_to_wait: TickType) -> BaseType {
    if timer.is_null() {
        return PD_FAIL;
    }
    // SAFETY: caller guarantees `timer` is live.
    if unsafe { &*timer.cast::<RawTimer>() }.timer.reset().is_ok() {
        PD_PASS
    } else {
        PD_FAIL
    }
}

/// Destroys a software timer (`xTimerDelete`).
///
/// # Safety
/// `timer` must be null or a valid unused [`TimerHandle`].
#[cfg_attr(feature = "freertos-c-abi", unsafe(export_name = "xTimerDelete"))]
pub unsafe extern "C" fn x_timer_delete(timer: TimerHandle, _ticks_to_wait: TickType) -> BaseType {
    if !timer.is_null() {
        // SAFETY: `timer` was created via `Box::into_raw(Box<RawTimer>)`.
        let _ = unsafe { Box::from_raw(timer.cast::<RawTimer>()) };
    }
    PD_PASS
}
