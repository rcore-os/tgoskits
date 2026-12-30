//! Network registration must unwind every successfully bound endpoint.

use irq_framework::{HwIrq, IrqDomainId};
use rd_net::NetPollGroupId;

use super::*;

#[axtest::axtest]
fn failed_initialization_unwinds_irq_leases_in_reverse_order() {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum Event {
        Register(u32),
        Enable(u32),
        Open(u32),
        Mask(u32),
        Synchronize(u32),
        Release(u32),
    }
    use Event::*;

    struct Endpoint;
    impl rd_net::NetHardIrqHandler for Endpoint {
        fn handle_irq(&mut self) -> NetHardIrqResult {
            NetHardIrqResult::Spurious
        }
    }

    struct Controller {
        events: Arc<RawSpinLock<Vec<Event>>>,
        fail: Event,
    }

    struct Lease {
        id: u32,
        owner: usize,
        fail: Event,
        events: Arc<RawSpinLock<Vec<Event>>>,
    }

    struct Gate {
        id: u32,
        fail: Event,
        events: Arc<RawSpinLock<Vec<Event>>>,
    }

    impl rd_net::NetInterruptGate for Gate {
        fn enable(&mut self) -> Result<(), NetError> {
            self.events.lock_irqsave().push(Open(self.id));
            if self.fail == Open(self.id) || self.fail == Mask(self.id) {
                return Err(NetError::IrqUnavailable);
            }
            Ok(())
        }

        fn disable(&mut self) -> Result<(), NetError> {
            self.events.lock_irqsave().push(Mask(self.id));
            if self.fail == Mask(self.id) {
                return Err(NetError::IrqUnavailable);
            }
            Ok(())
        }
    }

    impl PinnedNetIrqRegistrar for Controller {
        fn register(
            &self,
            _: String,
            irq: IrqId,
            owner: usize,
            _: PinnedNetIrqAction,
        ) -> Result<Box<dyn PinnedNetIrqRegistration>, PinnedNetIrqError> {
            let id = irq.hwirq.0;
            self.events.lock_irqsave().push(Register(id));
            if self.fail == Register(id) {
                return Err(irq_framework::IrqError::Busy.into());
            }
            Ok(Box::new(Lease {
                id,
                owner,
                fail: self.fail,
                events: self.events.clone(),
            }))
        }
    }

    impl PinnedNetIrqRegistration for Lease {
        fn owner_cpu(&self) -> usize {
            self.owner
        }
        fn enable(&self) -> Result<(), PinnedNetIrqError> {
            self.events.lock_irqsave().push(Enable(self.id));
            if self.fail == Enable(self.id) {
                return Err(PinnedNetIrqError::Other);
            }
            Ok(())
        }
        fn disable_and_synchronize(&self) -> Result<(), PinnedNetIrqError> {
            self.events.lock_irqsave().push(Synchronize(self.id));
            Ok(())
        }
        fn unregister(self: Box<Self>) -> Result<(), PinnedNetIrqError> {
            self.events.lock_irqsave().push(Release(self.id));
            if self.fail == Register(3) && self.id == 2 {
                // The failed hardware fence must not skip the remaining owners.
                return Err(PinnedNetIrqError::Other);
            }
            Ok(())
        }
    }

    for (fail, error, expected) in [
        (
            Register(3),
            Some(PinnedNetIrqError::Busy),
            vec![
                Register(1),
                Register(2),
                Register(3),
                Synchronize(2),
                Synchronize(1),
                Release(2),
                Release(1),
            ],
        ),
        (
            Enable(2),
            Some(PinnedNetIrqError::Other),
            vec![
                Register(1),
                Register(2),
                Register(3),
                Enable(1),
                Enable(2),
                Synchronize(3),
                Synchronize(2),
                Synchronize(1),
                Release(3),
                Release(2),
                Release(1),
            ],
        ),
        (
            Open(2),
            None,
            vec![
                Register(1),
                Register(2),
                Register(3),
                Enable(1),
                Enable(2),
                Enable(3),
                Open(1),
                Open(2),
                Mask(2),
                Mask(1),
                Synchronize(3),
                Synchronize(2),
                Synchronize(1),
                Release(3),
                Release(2),
                Release(1),
            ],
        ),
        (
            Mask(2),
            None,
            vec![
                Register(1),
                Register(2),
                Register(3),
                Enable(1),
                Enable(2),
                Enable(3),
                Open(1),
                Open(2),
                Mask(2),
                Mask(1),
                Synchronize(3),
                Synchronize(2),
                Synchronize(1),
            ],
        ),
    ] {
        let controller = Controller {
            fail,
            events: Arc::new(RawSpinLock::new(Vec::new())),
        };
        let mut endpoints = (1u16..=3).map(|id| {
            let source_id = NetIrqSourceId::new(id);
            let identity = NetQueueIdentity {
                discovery_order: 0,
                group_id: NetPollGroupId::new(id),
                owner_cpu: 1,
            };
            let endpoint = NetHardIrqEndpoint::new(source_id, Box::new(Endpoint));
            let group = PollGroupState::new(
                identity,
                Arc::new(QueueNotification::new()),
                Some(false),
                None,
            );
            IrqSource {
                irq: IrqId::new(IrqDomainId(1), HwIrq(u32::from(id))),
                name: format!("queue-{id}"),
                owner_cpu: 1,
                source_id,
                groups: vec![(endpoint, Arc::new(group))],
            }
        });
        let mut gates = [1, 2, 3].map(|id| {
            Some(Box::new(Gate {
                id,
                fail,
                events: controller.events.clone(),
            }) as Box<dyn rd_net::NetInterruptGate>)
        });
        let Err(failure) = register_and_enable_endpoints(&controller, &mut endpoints, &mut gates)
        else {
            panic!("failed IRQ startup must prevent publication")
        };
        assert_eq!(failure.synchronized, fail != Mask(2));
        match error {
            Some(error) => assert!(
                matches!(failure.error, NetworkRuntimeError::IrqRegistration(e) if e == error)
            ),
            None => assert!(matches!(
                failure.error,
                NetworkRuntimeError::QueueInit(NetError::IrqUnavailable)
            )),
        }
        assert_eq!(*controller.events.lock_irqsave(), expected);
    }
}

#[axtest::axtest]
fn first_arm_and_rearm_preserve_concurrent_work() {
    let group = PollGroupState::new(
        NetQueueIdentity {
            discovery_order: 0,
            group_id: NetPollGroupId::new(0),
            owner_cpu: ax_percpu::this_cpu_id(),
        },
        Arc::new(QueueNotification::new()),
        Some(false),
        None,
    );
    // Startup IRQs wake the control state machine but cannot run data queues.
    group.schedule_irq(None);
    assert!(!group.claim());
    group.activate().unwrap();
    group.schedule_irq(None);
    assert!(group.claim());
    group.schedule_irq(None);
    assert!(!group.begin_rearm());
    assert!(group.claim());
    assert!(group.begin_rearm());
    group.schedule_irq(None);
    assert!(group.claim());
    group.disable();
    assert!(group.activate().is_err());
    assert!(!group.claim());
}
