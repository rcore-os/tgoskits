use alloc::vec::Vec;

use super::{
    PiOwnerRqAccountingPath, owner_rq_needs_current_settlement, publish_owner_after_waiter_detach,
};

#[test]
fn waiter_edge_is_detached_before_owner_update() {
    let mut events = Vec::new();

    publish_owner_after_waiter_detach(
        &mut events,
        |events| {
            events.push("detach waiter");
            Ok::<_, ()>(())
        },
        |events, _detached| {
            events.push("publish owner");
            Ok::<_, ()>(())
        },
        |_events, _detached| unreachable!("successful publication must not roll back"),
    )
    .unwrap();

    assert_eq!(events, ["detach waiter", "publish owner"]);
}

#[test]
fn failed_owner_update_restores_the_detached_waiter() {
    let mut events = Vec::new();

    let result = publish_owner_after_waiter_detach(
        &mut events,
        |events| {
            events.push("detach waiter");
            Ok::<_, &'static str>(())
        },
        |events, _detached| {
            events.push("publish owner");
            Err::<(), _>("owner update failed")
        },
        |events, _detached| events.push("restore waiter"),
    );

    assert_eq!(result, Err("owner update failed"));
    assert_eq!(events, ["detach waiter", "publish owner", "restore waiter"]);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TestSchedulerClass {
    Stop,
    Deadline,
    Realtime,
    Fair,
}

#[test]
fn pi_owner_update_accounts_the_linux_class_dequeue_path() {
    assert!(owner_rq_needs_current_settlement(
        PiOwnerRqAccountingPath::Running,
        Some(TestSchedulerClass::Stop),
        Some(TestSchedulerClass::Stop),
    ));

    for class in [
        TestSchedulerClass::Deadline,
        TestSchedulerClass::Realtime,
        TestSchedulerClass::Fair,
    ] {
        assert!(owner_rq_needs_current_settlement(
            PiOwnerRqAccountingPath::QueuedClassDequeue,
            Some(class),
            Some(class),
        ));
    }

    assert!(!owner_rq_needs_current_settlement(
        PiOwnerRqAccountingPath::QueuedClassDequeue,
        None,
        Some(TestSchedulerClass::Stop),
    ));
    assert!(!owner_rq_needs_current_settlement(
        PiOwnerRqAccountingPath::QueuedClassDequeue,
        Some(TestSchedulerClass::Fair),
        Some(TestSchedulerClass::Realtime),
    ));
    assert!(!owner_rq_needs_current_settlement(
        PiOwnerRqAccountingPath::Inactive,
        Some(TestSchedulerClass::Fair),
        Some(TestSchedulerClass::Fair),
    ));
    assert!(!owner_rq_needs_current_settlement(
        PiOwnerRqAccountingPath::QueuedClassDequeue,
        Some(TestSchedulerClass::Fair),
        None,
    ));
}
