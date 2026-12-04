//! Host-side tests for priority-ordered wait queues, semaphores, scheduling
//! policies, and FreeRTOS-style RTOS primitives linked against `ax-runtime`.

use core::time::Duration;

use ax_api::task::{
    AxDeadlineFlags, AxDeadlinePolicy, AxFairMode, AxNice, AxRtPriority, AxSchedulePolicy,
    AxWaitOrder, AxWaitQueueHandle,
};
use ax_runtime::task::sync::{
    Semaphore, WaitOrder, WaitQueue,
    rtos::{
        EventGroup, EventWaitMode, NotifyAction, RtQueue, RtQueueError, RtosError, SoftwareTimer,
        TaskNotification, TimerMode,
    },
};

#[test]
fn wait_queue_and_semaphore_expose_fifo_and_priority_orders() {
    let fifo_wq = WaitQueue::new();
    let prio_wq = WaitQueue::new_priority();
    assert_eq!(fifo_wq.order(), WaitOrder::Fifo);
    assert_eq!(prio_wq.order(), WaitOrder::Priority);
    let _api_prio_wq = AxWaitQueueHandle::new_priority();
    assert_eq!(AxWaitOrder::Priority, WaitOrder::Priority);

    let fifo_sem = Semaphore::new(2);
    let prio_sem = Semaphore::new_priority(1);
    assert_eq!(fifo_sem.order(), WaitOrder::Fifo);
    assert_eq!(prio_sem.order(), WaitOrder::Priority);
    assert!(prio_sem.try_down());
    assert!(!prio_sem.try_down());
    prio_sem.up().unwrap();
    assert!(prio_sem.try_down());
}

#[test]
fn rt_queue_bounded_fifo_and_isr_paths_preserve_items() {
    let queue = RtQueue::new(3);
    assert_eq!(queue.capacity(), 3);
    assert!(queue.is_empty());
    assert!(!queue.is_full());

    queue.try_send(10u32).unwrap();
    let isr_outcome = queue.try_send_from_isr(20u32).unwrap();
    assert!(!isr_outcome.woke_waiter);
    queue.try_send(30u32).unwrap();
    assert!(queue.is_full());
    assert_eq!(queue.len(), 3);
    assert_eq!(queue.peek(), Some(10));

    let full_err = queue.try_send(40u32).unwrap_err();
    assert!(matches!(full_err, RtQueueError::Full(40)));

    assert_eq!(queue.try_recv().unwrap(), 10);
    let (item, outcome) = queue.try_recv_from_isr().unwrap();
    assert_eq!(item, 20);
    assert!(!outcome.woke_waiter);
    assert_eq!(queue.try_recv().unwrap(), 30);
    assert!(queue.is_empty());
    assert!(matches!(queue.try_recv(), Err(RtQueueError::Empty)));
}

#[test]
fn event_group_any_all_and_clear_on_exit_semantics() {
    let group = EventGroup::new();
    assert_eq!(group.get_bits(), 0);
    assert!(matches!(
        group.wait_bits(0, EventWaitMode::Any, false, Some(Duration::ZERO)),
        Err(RtosError::InvalidArgument)
    ));
    assert!(matches!(
        group.wait_bits(0b11, EventWaitMode::All, false, Some(Duration::ZERO)),
        Err(RtosError::TimedOut)
    ));

    assert_eq!(group.set_bits(0b01), 0b01);
    assert!(matches!(
        group.wait_bits(0b11, EventWaitMode::All, false, Some(Duration::ZERO)),
        Err(RtosError::TimedOut)
    ));
    assert_eq!(
        group
            .wait_bits(0b11, EventWaitMode::Any, false, Some(Duration::ZERO))
            .unwrap(),
        0b01
    );
    assert_eq!(group.get_bits(), 0b01);

    let (bits, outcome) = group.set_bits_from_isr(0b10);
    assert_eq!(bits, 0b11);
    assert!(!outcome.woke_waiter);

    let observed = group
        .wait_bits(0b11, EventWaitMode::All, true, Some(Duration::ZERO))
        .unwrap();
    assert_eq!(observed, 0b11);
    assert_eq!(group.get_bits(), 0);
}

#[test]
fn task_notification_actions_wait_and_take_semantics() {
    let notif = TaskNotification::new();
    assert!(!notif.is_pending());
    assert!(matches!(
        notif.wait(0, 0, Some(Duration::ZERO)),
        Err(RtosError::TimedOut)
    ));

    notif.notify(NotifyAction::SetBits(0x05)).unwrap();
    notif.notify(NotifyAction::SetBits(0x10)).unwrap();
    assert!(notif.is_pending());
    assert!(matches!(
        notif.notify(NotifyAction::SetValueWithoutOverwrite(0xFF)),
        Err(RtosError::ValueNotOverwritten)
    ));
    let val = notif.wait(0, 0x01, Some(Duration::ZERO)).unwrap();
    assert_eq!(val, 0x15);
    assert!(!notif.is_pending());
    assert_eq!(notif.peek_value(), 0x14);

    notif.notify(NotifyAction::SetValueWithOverwrite(0)).unwrap();
    let _ = notif.wait(0, 0, Some(Duration::ZERO)).unwrap();

    notif.notify(NotifyAction::Increment).unwrap();
    notif.notify_from_isr(NotifyAction::Increment).unwrap();
    assert_eq!(notif.take(false, Some(Duration::ZERO)).unwrap(), 2);
    assert_eq!(notif.take(true, Some(Duration::ZERO)).unwrap(), 1);
    assert!(matches!(
        notif.take(false, Some(Duration::ZERO)),
        Err(RtosError::TimedOut)
    ));
}

#[test]
fn software_timer_and_arceos_api_schedule_policies_validate_parameters() {
    assert!(matches!(
        SoftwareTimer::new(Duration::ZERO, TimerMode::OneShot, || {}),
        Err(RtosError::InvalidArgument)
    ));
    let timer = SoftwareTimer::new(Duration::from_millis(5), TimerMode::AutoReload, || {}).unwrap();
    assert!(!timer.is_active());
    assert_eq!(timer.period(), Duration::from_millis(5));
    assert_eq!(timer.expiry_count(), 0);

    let dl = AxDeadlinePolicy::new(1_000_000, 5_000_000, 10_000_000, AxDeadlineFlags::NONE)
        .unwrap();
    let p_dl = AxSchedulePolicy::deadline(dl);
    let p_rt = AxSchedulePolicy::fifo(AxRtPriority::new(80).unwrap());
    let p_rr =
        AxSchedulePolicy::round_robin_with_quantum(AxRtPriority::new(50).unwrap(), 2_000_000)
            .unwrap();
    let p_fair = AxSchedulePolicy::fair(AxNice::new(-5).unwrap(), AxFairMode::Normal);
    assert!(p_dl.class_rank() < p_rt.class_rank());
    assert_eq!(p_rt.class_rank(), p_rr.class_rank());
    assert!(p_rt.class_rank() < p_fair.class_rank());
}
