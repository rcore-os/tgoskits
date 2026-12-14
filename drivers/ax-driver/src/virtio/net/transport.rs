//! Shared access to the opaque raw driver's transport for confirmed reset.
use alloc::sync::Arc;

use ax_sync::RawSpinLock;
use rd_net::TxNotify;
use virtio_drivers::{
    PhysAddr, Result,
    transport::{DeviceStatus, DeviceType, InterruptStatus, Transport},
};
use zerocopy::{FromBytes, Immutable, IntoBytes};

// VirtIONetRaw uses queue 0 for receive and queue 1 for transmit.
const RX_QUEUE: u16 = 0;
const TX_QUEUE: u16 = 1;

/// All accesses remain inside the enclosing NetInner task/IRQ gate. The lock
/// also serializes the reset handle with the transport owned by VirtIONetRaw.
pub(super) struct ResettableTransport<T>(Arc<RawSpinLock<TransportState<T>>>);

#[derive(Default)]
struct NotificationState {
    // Set while a scope asks the raw driver to merge transport notifications.
    defer: bool,
    // Set only after the raw driver's should_notify check requests a kick.
    pending: bool,
}

impl NotificationState {
    fn notify(&mut self, transport: &mut impl Transport, queue: u16) {
        if self.defer {
            self.pending = true;
        } else {
            transport.notify(queue);
            self.pending = false;
        }
    }

    fn flush(&mut self, transport: &mut impl Transport, queue: u16) {
        self.defer = false;
        if self.pending {
            transport.notify(queue);
            self.pending = false;
        }
    }

    fn reset(&mut self) {
        self.defer = false;
        self.pending = false;
    }
}

struct TransportState<T> {
    transport: T,
    tx: NotificationState,
    rx: NotificationState,
}

impl<T> TransportState<T> {
    fn new(transport: T) -> Self {
        Self {
            transport,
            tx: NotificationState::default(),
            rx: NotificationState::default(),
        }
    }
}

/// Ends a submission's notification policy and completes a pending Immediate kick.
pub(super) struct TxNotifyGuard<'a, T: Transport> {
    transport: &'a ResettableTransport<T>,
    notify: TxNotify,
}

impl<T: Transport> ResettableTransport<T> {
    pub(super) fn new(transport: T) -> Self {
        Self(Arc::new(RawSpinLock::new(TransportState::new(transport))))
    }

    pub(super) fn begin_tx_notify(&self, notify: TxNotify) -> TxNotifyGuard<'_, T> {
        let mut state = self.0.lock_irqsave();
        state.tx.defer = notify == TxNotify::Deferred;
        drop(state);
        TxNotifyGuard {
            transport: self,
            notify,
        }
    }

    pub(super) fn begin_rx_refill(&self) {
        let mut state = self.0.lock_irqsave();
        state.rx.defer = true;
    }

    pub(super) fn flush_deferred_tx(&self) {
        let mut state = self.0.lock_irqsave();
        let TransportState { transport, tx, .. } = &mut *state;
        tx.flush(transport, TX_QUEUE);
    }

    pub(super) fn flush_deferred_rx(&self) {
        let mut state = self.0.lock_irqsave();
        let TransportState { transport, rx, .. } = &mut *state;
        rx.flush(transport, RX_QUEUE);
    }

    pub(super) fn reset(&self) -> bool {
        self.reset_with_clock(axklib::time::monotonic_nanos)
    }

    fn reset_with_clock(&self, mut monotonic_nanos: impl FnMut() -> u64) -> bool {
        let mut state = self.0.lock_irqsave();
        state.transport.set_status(DeviceStatus::empty());
        // VirtIO 1.2 sections 2.4 and 4.1.4.3: status zero acknowledges reset;
        // the device no longer accesses queues until initialization restarts.
        let started = monotonic_nanos();
        loop {
            if state.transport.get_status().is_empty() {
                state.tx.reset();
                state.rx.reset();
                return true;
            }
            if monotonic_nanos().wrapping_sub(started) >= 100_000_000 {
                return false;
            }
            core::hint::spin_loop();
        }
    }
}

impl<T: Transport> Drop for TxNotifyGuard<'_, T> {
    fn drop(&mut self) {
        let mut state = self.transport.0.lock_irqsave();
        if self.notify == TxNotify::Immediate {
            let TransportState { transport, tx, .. } = &mut *state;
            tx.flush(transport, TX_QUEUE);
        } else {
            state.tx.defer = false;
        }
    }
}

impl<T> Clone for ResettableTransport<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T: Transport> Transport for ResettableTransport<T> {
    fn device_type(&self) -> DeviceType {
        self.0.lock_irqsave().transport.device_type()
    }
    fn read_device_features(&mut self) -> u64 {
        self.0.lock_irqsave().transport.read_device_features()
    }
    fn write_driver_features(&mut self, features: u64) {
        self.0
            .lock_irqsave()
            .transport
            .write_driver_features(features);
    }
    fn max_queue_size(&mut self, queue: u16) -> u32 {
        self.0.lock_irqsave().transport.max_queue_size(queue)
    }
    fn notify(&mut self, queue: u16) {
        let mut state = self.0.lock_irqsave();
        let TransportState { transport, tx, rx } = &mut *state;
        match queue {
            RX_QUEUE => rx.notify(transport, RX_QUEUE),
            TX_QUEUE => tx.notify(transport, TX_QUEUE),
            _ => transport.notify(queue),
        }
    }
    fn get_status(&self) -> DeviceStatus {
        self.0.lock_irqsave().transport.get_status()
    }
    fn set_status(&mut self, status: DeviceStatus) {
        self.0.lock_irqsave().transport.set_status(status);
    }
    fn set_guest_page_size(&mut self, size: u32) {
        self.0.lock_irqsave().transport.set_guest_page_size(size);
    }
    fn requires_legacy_layout(&self) -> bool {
        self.0.lock_irqsave().transport.requires_legacy_layout()
    }
    fn queue_set(
        &mut self,
        queue: u16,
        size: u32,
        descriptors: PhysAddr,
        driver_area: PhysAddr,
        device_area: PhysAddr,
    ) {
        self.0.lock_irqsave().transport.queue_set(
            queue,
            size,
            descriptors,
            driver_area,
            device_area,
        );
    }
    fn queue_unset(&mut self, queue: u16) {
        self.0.lock_irqsave().transport.queue_unset(queue);
    }
    fn queue_used(&mut self, queue: u16) -> bool {
        self.0.lock_irqsave().transport.queue_used(queue)
    }
    fn ack_interrupt(&mut self) -> InterruptStatus {
        self.0.lock_irqsave().transport.ack_interrupt()
    }
    fn read_config_generation(&self) -> u32 {
        self.0.lock_irqsave().transport.read_config_generation()
    }
    fn read_config_space<U: FromBytes + IntoBytes>(&self, offset: usize) -> Result<U> {
        self.0.lock_irqsave().transport.read_config_space(offset)
    }
    fn write_config_space<U: IntoBytes + Immutable>(
        &mut self,
        offset: usize,
        value: U,
    ) -> Result<()> {
        self.0
            .lock_irqsave()
            .transport
            .write_config_space(offset, value)
    }
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use virtio_drivers::Error as VirtIoError;

    use super::*;

    #[derive(Default)]
    struct Observer {
        rx_notifies: AtomicUsize,
        tx_notifies: AtomicUsize,
        acknowledge_reset: AtomicBool,
    }

    struct TestTransport {
        observer: Arc<Observer>,
        status: DeviceStatus,
    }

    impl TestTransport {
        fn new(observer: Arc<Observer>, acknowledge_reset: bool) -> Self {
            observer
                .acknowledge_reset
                .store(acknowledge_reset, Ordering::Release);
            Self {
                observer,
                status: DeviceStatus::empty(),
            }
        }
    }

    impl Transport for TestTransport {
        fn device_type(&self) -> DeviceType {
            DeviceType::Network
        }

        fn read_device_features(&mut self) -> u64 {
            0
        }

        fn write_driver_features(&mut self, _driver_features: u64) {}

        fn max_queue_size(&mut self, _queue: u16) -> u32 {
            64
        }

        fn notify(&mut self, queue: u16) {
            match queue {
                RX_QUEUE => {
                    self.observer.rx_notifies.fetch_add(1, Ordering::Relaxed);
                }
                TX_QUEUE => {
                    self.observer.tx_notifies.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
        }

        fn get_status(&self) -> DeviceStatus {
            self.status
        }

        fn set_status(&mut self, status: DeviceStatus) {
            self.status =
                if status.is_empty() && !self.observer.acknowledge_reset.load(Ordering::Acquire) {
                    DeviceStatus::DRIVER_OK
                } else {
                    status
                };
        }

        fn set_guest_page_size(&mut self, _size: u32) {}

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
            InterruptStatus::empty()
        }

        fn read_config_generation(&self) -> u32 {
            0
        }

        fn read_config_space<U: FromBytes + IntoBytes>(&self, _offset: usize) -> Result<U> {
            Err(VirtIoError::Unsupported)
        }

        fn write_config_space<U: IntoBytes + Immutable>(
            &mut self,
            _offset: usize,
            _value: U,
        ) -> Result<()> {
            Err(VirtIoError::Unsupported)
        }
    }

    #[test]
    fn deferred_tx_kicks_flush_once_and_rx_notifies_immediately() {
        let observer = Arc::new(Observer::default());
        let transport = ResettableTransport::new(TestTransport::new(Arc::clone(&observer), true));
        let mut notifier = transport.clone();

        let deferred = transport.begin_tx_notify(TxNotify::Deferred);
        notifier.notify(TX_QUEUE);
        notifier.notify(TX_QUEUE);
        notifier.notify(RX_QUEUE);
        drop(deferred);

        assert_eq!(observer.tx_notifies.load(Ordering::Relaxed), 0);
        assert_eq!(observer.rx_notifies.load(Ordering::Relaxed), 1);

        transport.flush_deferred_tx();
        transport.flush_deferred_tx();

        assert_eq!(observer.tx_notifies.load(Ordering::Relaxed), 1);
        assert_eq!(observer.rx_notifies.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn immediate_tx_merges_pending_and_flushes_without_current_notification() {
        let observer = Arc::new(Observer::default());
        let transport = ResettableTransport::new(TestTransport::new(Arc::clone(&observer), true));
        let mut notifier = transport.clone();

        {
            let _deferred = transport.begin_tx_notify(TxNotify::Deferred);
            notifier.notify(TX_QUEUE);
        }
        assert_eq!(observer.tx_notifies.load(Ordering::Relaxed), 0);

        let immediate = transport.begin_tx_notify(TxNotify::Immediate);
        notifier.notify(TX_QUEUE);
        assert_eq!(observer.tx_notifies.load(Ordering::Relaxed), 1);
        drop(immediate);

        transport.flush_deferred_tx();
        assert_eq!(observer.tx_notifies.load(Ordering::Relaxed), 1);

        {
            let _deferred = transport.begin_tx_notify(TxNotify::Deferred);
            notifier.notify(TX_QUEUE);
        }
        drop(transport.begin_tx_notify(TxNotify::Immediate));

        assert_eq!(observer.tx_notifies.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn deferred_scope_does_not_change_later_notifications() {
        let observer = Arc::new(Observer::default());
        let transport = ResettableTransport::new(TestTransport::new(Arc::clone(&observer), true));
        let mut notifier = transport.clone();

        {
            let _deferred = transport.begin_tx_notify(TxNotify::Deferred);
        }
        notifier.notify(TX_QUEUE);

        assert_eq!(observer.tx_notifies.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn deferred_rx_flushes_only_an_actual_kick_and_single_submit_stays_immediate() {
        let observer = Arc::new(Observer::default());
        let transport = ResettableTransport::new(TestTransport::new(Arc::clone(&observer), true));
        let mut notifier = transport.clone();

        transport.flush_deferred_rx();
        assert_eq!(observer.rx_notifies.load(Ordering::Relaxed), 0);

        transport.begin_rx_refill();
        notifier.notify(RX_QUEUE);
        notifier.notify(RX_QUEUE);
        assert_eq!(observer.rx_notifies.load(Ordering::Relaxed), 0);

        transport.flush_deferred_rx();
        transport.flush_deferred_rx();
        assert_eq!(observer.rx_notifies.load(Ordering::Relaxed), 1);

        transport.begin_rx_refill();
        notifier.notify(RX_QUEUE);
        transport.flush_deferred_rx();
        assert_eq!(observer.rx_notifies.load(Ordering::Relaxed), 2);

        notifier.notify(RX_QUEUE);
        assert_eq!(observer.rx_notifies.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn reset_discards_pending_notifications_only_after_confirmation() {
        let observer = Arc::new(Observer::default());
        let transport = ResettableTransport::new(TestTransport::new(Arc::clone(&observer), false));
        let mut notifier = transport.clone();

        {
            let _tx_deferred = transport.begin_tx_notify(TxNotify::Deferred);
            transport.begin_rx_refill();
            notifier.notify(TX_QUEUE);
            notifier.notify(RX_QUEUE);
        }

        let mut timeout_clock = 0;
        assert!(!transport.reset_with_clock(|| {
            let now = timeout_clock;
            timeout_clock += 100_000_000;
            now
        }));
        transport.flush_deferred_tx();
        transport.flush_deferred_rx();
        assert_eq!(observer.tx_notifies.load(Ordering::Relaxed), 1);
        assert_eq!(observer.rx_notifies.load(Ordering::Relaxed), 1);

        {
            let _tx_deferred = transport.begin_tx_notify(TxNotify::Deferred);
            transport.begin_rx_refill();
            notifier.notify(TX_QUEUE);
            notifier.notify(RX_QUEUE);
        }
        observer.acknowledge_reset.store(true, Ordering::Release);

        assert!(transport.reset_with_clock(|| 0));
        transport.flush_deferred_tx();
        transport.flush_deferred_rx();
        assert_eq!(observer.tx_notifies.load(Ordering::Relaxed), 1);
        assert_eq!(observer.rx_notifies.load(Ordering::Relaxed), 1);
    }
}
