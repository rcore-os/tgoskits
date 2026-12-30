//! Per-connection vsock state and readiness capabilities.

use alloc::sync::Arc;

use ax_sync::{Mutex, MutexGuard};
use axpoll::{ExclusiveRegistrationSink, IoEvents, SharedRegistrationSink};
use axpoll_set::PollSet;
use ringbuf::{HeapCons, HeapProd, HeapRb, traits::*};

use super::VsockAddr;
use crate::NetError;

pub const VSOCK_RX_BUFFER_SIZE: usize = 64 * 1024; // 64KB receive buffer

/// Public state of a vsock connection tracked by the manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    /// Allocated but not listening/connecting.
    Idle,
    /// Registered as a listener.
    Listening,
    /// Outgoing connection request in progress.
    Connecting,
    /// Connected and usable for I/O.
    Connected,
    /// Disconnected or closed.
    Closed,
}

/// Stable connection capability shared by device events and stream transports.
///
/// Poll registrations live outside mutable connection state so task-context
/// wake publication never runs while owning `state`.
pub struct Connection {
    state: Mutex<ConnectionData>,
    rx_wakers: PollSet,
    tx_wakers: PollSet,
    connect_wakers: PollSet,
}

/// Mutable state serialized in ordinary task context.
pub(crate) struct ConnectionData {
    /// Manager-level connection state.
    state: ConnectionState,
    /// A close immediately after the handshake must not turn success into refusal.
    established: bool,
    /// A handshake failure is consumed once by SO_ERROR or blocking connect.
    connect_error: Option<NetError>,
    /// Local vsock address.
    local_addr: VsockAddr,
    /// Peer address, if known.
    peer_addr: Option<VsockAddr>,

    /// Producer side filled by device receive events.
    rx_producer: HeapProd<u8>,
    /// Consumer side drained by socket recv.
    rx_consumer: HeapCons<u8>,

    /// Whether the receive half is closed.
    rx_closed: bool,
    /// Whether the transmit half is closed.
    tx_closed: bool,
    send_capacity: usize,

    /// Received byte count.
    rx_bytes: usize,
    /// Transmitted byte count.
    tx_bytes: usize,
    /// Dropped byte count.
    dropped_bytes: usize,
}

impl Connection {
    pub(crate) fn new_shared(
        local_addr: VsockAddr,
        peer_addr: Option<VsockAddr>,
        state: ConnectionState,
    ) -> Arc<Self> {
        let rb = HeapRb::<u8>::new(VSOCK_RX_BUFFER_SIZE);
        let (rx_producer, rx_consumer) = rb.split();
        Arc::new(Self {
            state: Mutex::new_initialized(ConnectionData {
                state,
                established: state == ConnectionState::Connected,
                connect_error: None,
                local_addr,
                peer_addr,
                rx_producer,
                rx_consumer,
                rx_closed: false,
                tx_closed: false,
                send_capacity: 0,
                rx_bytes: 0,
                tx_bytes: 0,
                dropped_bytes: 0,
            }),
            rx_wakers: PollSet::new(),
            tx_wakers: PollSet::new(),
            connect_wakers: PollSet::new(),
        })
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, ConnectionData> {
        self.state.lock()
    }

    pub unsafe fn register_rx_shared(&self, sink: &mut dyn SharedRegistrationSink) {
        unsafe {
            sink.register_shared(
                &self.rx_wakers,
                IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP,
            )
        };
    }

    pub unsafe fn register_rx_exclusive(&self, sink: &mut dyn ExclusiveRegistrationSink) {
        unsafe {
            sink.register_exclusive(
                &self.rx_wakers,
                IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP,
            )
        };
    }

    pub unsafe fn register_tx_shared(&self, sink: &mut dyn SharedRegistrationSink) {
        unsafe { sink.register_shared(&self.tx_wakers, IoEvents::OUT) };
    }

    pub unsafe fn register_tx_exclusive(&self, sink: &mut dyn ExclusiveRegistrationSink) {
        unsafe { sink.register_exclusive(&self.tx_wakers, IoEvents::OUT) };
    }

    pub unsafe fn register_connect_shared(&self, sink: &mut dyn SharedRegistrationSink) {
        unsafe { sink.register_shared(&self.connect_wakers, IoEvents::OUT | IoEvents::ERR) };
    }

    pub unsafe fn register_connect_exclusive(&self, sink: &mut dyn ExclusiveRegistrationSink) {
        unsafe { sink.register_exclusive(&self.connect_wakers, IoEvents::OUT | IoEvents::ERR) };
    }

    pub fn wake_rx(&self) {
        let terminal = self.lock().rx_closed();
        // SAFETY: state was published and unlocked before notifying. Only
        // permanent receive shutdown releases all exclusive readers.
        unsafe {
            if terminal {
                self.rx_wakers
                    .wake_all(IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP);
            } else {
                self.rx_wakers.wake(IoEvents::IN);
            }
        }
    }

    pub fn wake_tx(&self) {
        let terminal = self.lock().tx_closed();
        // SAFETY: the published write shutdown is permanent. Credit changes
        // only wake one exclusive writer; callbacks run outside the lock.
        unsafe {
            if terminal {
                self.tx_wakers.wake_all(IoEvents::OUT | IoEvents::ERR);
            } else {
                self.tx_wakers.wake(IoEvents::OUT);
            }
        }
    }

    pub fn wake_connect(&self) {
        // SAFETY: the handshake result is final and visible before this wake.
        unsafe { self.connect_wakers.wake_all(IoEvents::OUT | IoEvents::ERR) };
    }

    pub(crate) fn stats(&self) -> ConnectionStats {
        let state = self.lock();
        ConnectionStats {
            rx_bytes: state.rx_bytes,
            tx_bytes: state.tx_bytes,
            dropped_bytes: state.dropped_bytes,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ConnectionStats {
    pub(crate) rx_bytes: usize,
    pub(crate) tx_bytes: usize,
    pub(crate) dropped_bytes: usize,
}

impl ConnectionData {
    /// Get the free space in the receive buffer
    #[inline]
    pub fn rx_buffer_free(&self) -> usize {
        self.rx_producer.vacant_len()
    }

    /// Get the used space in the receive buffer
    #[inline]
    pub fn rx_buffer_used(&self) -> usize {
        self.rx_consumer.occupied_len()
    }

    /// push data into the receive buffer
    pub fn push_rx_data(&mut self, data: &[u8]) -> usize {
        let available = self.rx_buffer_free();
        let to_write = data.len().min(available);

        if to_write > 0 {
            let written = self.rx_producer.push_slice(&data[..to_write]);
            self.rx_bytes += written;

            if written < data.len() {
                let dropped = data.len() - written;
                self.dropped_bytes += dropped;
                info!(
                    "Vsock connection {:?} rx buffer full, dropped {} bytes",
                    (self.local_addr, self.peer_addr),
                    dropped
                );
            }
            written
        } else {
            self.dropped_bytes += data.len();
            info!(
                "Vsock connection {:?} rx buffer full, dropped {} bytes",
                (self.local_addr, self.peer_addr),
                data.len()
            );
            0
        }
    }

    #[inline]
    pub fn rx_slices(&self) -> (&[u8], &[u8]) {
        self.rx_consumer.as_slices()
    }

    #[inline]
    pub fn advance_rx_read(&mut self, count: usize) {
        unsafe {
            self.rx_consumer.advance_read_index(count);
        }
    }

    #[inline]
    pub fn add_tx_bytes(&mut self, count: usize) {
        self.tx_bytes += count;
    }

    #[inline]
    pub fn local_addr(&self) -> VsockAddr {
        self.local_addr
    }

    #[inline]
    pub fn peer_addr(&self) -> Option<VsockAddr> {
        self.peer_addr
    }

    #[inline]
    pub fn set_state(&mut self, state: ConnectionState) {
        if state == ConnectionState::Closed {
            self.send_capacity = 0;
        }
        self.established |= state == ConnectionState::Connected;
        self.state = state;
    }

    /// Failure closes the transport without setting either shutdown bit.
    pub fn fail_connect(&mut self, error: NetError) {
        self.set_state(ConnectionState::Closed);
        self.connect_error = Some(error);
    }

    pub fn has_error(&self) -> bool {
        self.connect_error.is_some()
    }

    pub fn take_error(&mut self) -> Option<NetError> {
        self.connect_error.take()
    }

    pub fn established(&self) -> bool {
        self.established
    }

    pub fn send_capacity(&self) -> usize {
        self.send_capacity
    }

    /// Returns true on a transition from blocked to writable.
    pub fn set_send_capacity(&mut self, capacity: usize) -> bool {
        let was_blocked = self.send_capacity == 0;
        if self.state == ConnectionState::Connected && !self.tx_closed {
            self.send_capacity = capacity;
        }
        was_blocked && self.send_capacity != 0
    }

    #[inline]
    pub fn state(&self) -> ConnectionState {
        self.state
    }

    #[inline]
    pub fn rx_closed(&self) -> bool {
        self.rx_closed
    }

    #[inline]
    pub fn tx_closed(&self) -> bool {
        self.tx_closed
    }

    #[inline]
    pub fn set_rx_closed(&mut self, closed: bool) {
        self.rx_closed = closed;
    }

    #[inline]
    pub fn set_tx_closed(&mut self, closed: bool) {
        self.tx_closed = closed;
        if closed {
            self.send_capacity = 0;
        }
    }
}
