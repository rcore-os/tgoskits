extern crate std;
use std::sync::Mutex;

use virtio_drivers::{
    Error as VirtIoError, PhysAddr, Result as VirtIoResult,
    transport::{DeviceStatus, DeviceType, InterruptStatus},
};
use zerocopy::{FromBytes, Immutable, IntoBytes};

use super::*;

struct Registers(Mutex<TestTransport>);

// SAFETY: the test mutex permanently owns its transport. IRQ simulation
// exclusively uses try_lock, even when the task is already holding the lock.
unsafe impl RegisterLock for Registers {
    type State = TestTransport;
    fn new(value: TestTransport) -> Self {
        Self(Mutex::new(value))
    }
    fn with<R>(&self, f: impl FnOnce(&mut TestTransport) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }
    fn try_with<R>(&self, f: impl FnOnce(&mut TestTransport) -> R) -> Option<R> {
        Some(f(&mut *self.0.try_lock().ok()?))
    }
}

#[derive(Default)]
struct TestTransport {
    interrupt: InterruptStatus,
    status: DeviceStatus,
    stuck: bool,
    resets: usize,
    pending_reads: core::cell::Cell<usize>,
}

impl TestTransport {
    fn publish_queue_interrupt(&mut self) {
        self.interrupt |= InterruptStatus::QUEUE_INTERRUPT;
    }
}

impl Transport for TestTransport {
    fn device_type(&self) -> DeviceType {
        DeviceType::Socket
    }

    fn read_device_features(&mut self) -> u64 {
        assert_eq!(self.pending_reads.get(), 0);
        virtio_spec::F::VERSION_1.bits().to_ne() as u64
    }

    fn write_driver_features(&mut self, _driver_features: u64) {}

    fn max_queue_size(&mut self, _queue: u16) -> u32 {
        256
    }

    fn notify(&mut self, _queue: u16) {}

    fn get_status(&self) -> DeviceStatus {
        if let Some(remaining) = self.pending_reads.get().checked_sub(1) {
            self.pending_reads.set(remaining);
            return DeviceStatus::DRIVER_OK;
        }
        self.status
    }

    fn set_status(&mut self, status: DeviceStatus) {
        if status.is_empty() {
            self.resets += 1;
            if self.stuck {
                return;
            }
        }
        self.status = status;
    }

    fn set_guest_page_size(&mut self, _guest_page_size: u32) {}

    fn requires_legacy_layout(&self) -> bool {
        false
    }

    fn queue_set(
        &mut self,
        _queue: u16,
        _size: u32,
        _descriptors: PhysAddr,
        _driver_area: PhysAddr,
        _device_area: PhysAddr,
    ) {
    }

    fn queue_unset(&mut self, _queue: u16) {}

    fn queue_used(&mut self, _queue: u16) -> bool {
        false
    }

    fn ack_interrupt(&mut self) -> InterruptStatus {
        core::mem::take(&mut self.interrupt)
    }

    fn read_config_generation(&self) -> u32 {
        0
    }

    fn read_config_space<U: FromBytes + IntoBytes>(&self, _offset: usize) -> VirtIoResult<U> {
        Err(VirtIoError::Unsupported)
    }

    fn write_config_space<U: IntoBytes + Immutable>(
        &mut self,
        _offset: usize,
        _value: U,
    ) -> VirtIoResult<()> {
        Err(VirtIoError::Unsupported)
    }
}

#[test]
fn shutdown_requires_confirmation_and_never_restarts_reset() {
    for (status, stuck) in [
        (DeviceStatus::DRIVER_OK, false),
        (DeviceStatus::DRIVER_OK, true),
        (DeviceStatus::FAILED, false),
        (DeviceStatus::DEVICE_NEEDS_RESET, false),
    ] {
        let irq = Arc::new(Irq::<Registers>::new(TestTransport {
            status,
            stuck,
            ..Default::default()
        }));
        let VsockIrqEndpoints {
            mut hard_irq,
            mut control,
        } = irq.endpoints(|_| true);
        if stuck {
            assert!(matches!(control.shutdown(), Err(VsockError::Retry)));
            irq.registers.with(|dev| dev.status = DeviceStatus::empty());
        }
        control.shutdown().unwrap();
        irq.registers.with(TestTransport::publish_queue_interrupt);
        assert_eq!(hard_irq(), VsockHardIrqResult::Handled);
        irq.shutdown().unwrap();
        assert_eq!(irq.registers.with(|dev| dev.resets), 1);
        assert!(matches!(control.quiesce(), Err(VsockError::NotAvailable)));
        assert!(matches!(
            control.rearm_and_check(),
            Err(VsockError::NotAvailable)
        ));
    }
}

#[test]
fn hard_irq_and_worker_recheck_close_every_wakeup_window() {
    let irq = Arc::new(Irq::<Registers>::new(TestTransport {
        status: DeviceStatus::DRIVER_OK,
        ..Default::default()
    }));
    let VsockIrqEndpoints {
        mut hard_irq,
        mut control,
    } = irq.endpoints(|_| true);
    assert_eq!(hard_irq(), VsockHardIrqResult::Spurious);
    irq.registers.with(TestTransport::publish_queue_interrupt);
    assert_eq!(hard_irq(), VsockHardIrqResult::Schedule);
    control.quiesce().unwrap();
    assert_eq!(control.rearm_and_check().unwrap(), VsockRearmResult::Idle);
    control.quiesce().unwrap();
    irq.registers.with(TestTransport::publish_queue_interrupt);
    assert_eq!(hard_irq(), VsockHardIrqResult::Handled);
    assert_eq!(
        control.rearm_and_check().unwrap(),
        VsockRearmResult::WorkPending
    );
    assert_eq!(control.rearm_and_check().unwrap(), VsockRearmResult::Idle);
    irq.registers.with(|dev| {
        dev.publish_queue_interrupt();
        assert_eq!(hard_irq(), VsockHardIrqResult::ProbeDeferred);
    });
    control.quiesce().unwrap();
    assert_eq!(control.rearm_and_check().unwrap(), VsockRearmResult::Idle);
    control.shutdown().unwrap();
}

#[test]
fn intx_failures_and_invalid_status_are_reported() {
    let irq = Arc::new(Irq::<Registers>::new(TestTransport {
        status: DeviceStatus::DRIVER_OK,
        ..Default::default()
    }));
    let mut control = irq.endpoints(|_| false).control;
    control.quiesce().unwrap();
    assert!(matches!(
        control.rearm_and_check(),
        Err(VsockError::NotAvailable)
    ));
    assert!(matches!(control.mask(), Err(VsockError::NotAvailable)));
    for status in [
        DeviceStatus::from_bits_retain(0xff),
        DeviceStatus::from_bits_truncate(0xff),
    ] {
        irq.registers.with(|dev| dev.status = status);
        assert!(matches!(irq.shutdown(), Err(VsockError::NotAvailable)));
    }
    assert_eq!(irq.registers.with(|dev| dev.resets), 0);
}

#[test]
fn negotiation_waits_for_reset_before_selecting_features() {
    let mut transport = TestTransport {
        pending_reads: core::cell::Cell::new(1025),
        ..Default::default()
    };
    let mut waits = 0;
    let result = ax_virtio_queue::negotiate_split(
        &mut transport,
        || {
            waits += 1;
            Ok(())
        },
        |offered, _| offered,
    );
    assert_eq!(result, Ok(virtio_spec::F::VERSION_1.bits().to_ne() as u64));
    assert_eq!(transport.resets, 1);
    assert_eq!(waits, 1025);

    transport.pending_reads.set(1);
    let cancelled = ax_virtio_queue::negotiate_split(
        &mut transport,
        || Err(VirtIoError::NotReady),
        |_, _| panic!("cancelled probe reached feature selection"),
    );
    assert_eq!(cancelled, Err(VirtIoError::NotReady));
    assert!(transport.status.is_empty());
}
