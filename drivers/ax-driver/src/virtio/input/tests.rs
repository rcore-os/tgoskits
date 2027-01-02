use ax_virtio_transport::InterruptSource;

use super::*;

#[test]
fn only_enabled_action_reads_and_clears_the_isr() {
    let state = AtomicU8::new(0);
    let status = InterruptStatus::QUEUE_INTERRUPT | InterruptStatus::DEVICE_CONFIGURATION_INTERRUPT;
    let mut interrupt: Interrupt = Box::new(ReadClear(status));

    assert_eq!(handle_irq(&state, &mut interrupt), Event::none());
    state.store(IRQ_ENABLED, Ordering::Release);
    assert_eq!(
        handle_irq(&state, &mut interrupt),
        Event {
            handled: true,
            input_ready: true,
        }
    );
    assert_eq!(handle_irq(&state, &mut interrupt), Event::none());

    let mut interrupt: Interrupt =
        Box::new(ReadClear(InterruptStatus::DEVICE_CONFIGURATION_INTERRUPT));
    assert_eq!(
        handle_irq(&state, &mut interrupt),
        Event {
            handled: true,
            input_ready: false,
        }
    );
}

struct ReadClear(InterruptStatus);

impl InterruptSource for ReadClear {
    fn ack(&mut self) -> InterruptStatus {
        mem::take(&mut self.0)
    }
}
