use crate::{DriverGeneric, VsockConnId, VsockError, VsockEvent, VsockIrqEndpoints};

/// Task-context transport interface for one virtio-vsock device.
pub trait Interface: DriverGeneric {
    /// Returns the guest context ID assigned to this device.
    fn guest_cid(&self) -> u64;

    /// Starts accepting incoming connections on `port`.
    ///
    /// Returns an error if the port cannot be listened on.
    fn listen(&mut self, port: u32) -> Result<(), VsockError>;

    /// Stops accepting new requests without affecting established streams.
    fn unlisten(&mut self, port: u32);

    /// Starts an outbound connection from `id.local_port` to `id.peer_addr`.
    fn connect(&mut self, id: VsockConnId) -> Result<(), VsockError>;

    /// Returns the bytes that one send may publish without waiting for peer
    /// credit.
    ///
    /// The value is a task-context transport snapshot. Implementations must
    /// account for protocol flow control and must return zero rather than an
    /// optimistic capacity when the peer window is exhausted.
    fn send_capacity(&mut self, id: VsockConnId) -> Result<usize, VsockError>;

    /// Queues up to `buf.len()` bytes for `id` and returns the number of bytes
    /// accepted.
    ///
    /// Returns [`VsockError::Retry`] when no peer credit is available and
    /// [`VsockError::NotConnected`] when `id` is not an open connection.
    fn send(&mut self, id: VsockConnId, buf: &[u8]) -> Result<usize, VsockError>;

    /// Copies up to `buf.len()` available bytes from `id` and returns the number
    /// of bytes read.
    fn recv(&mut self, id: VsockConnId, buf: &mut [u8]) -> Result<usize, VsockError>;

    /// Returns the number of bytes currently available to receive for `id`.
    /// A peer close preserves unread bytes. After the last byte is consumed,
    /// a disconnected stream may return zero or [`VsockError::NotConnected`].
    fn recv_avail(&mut self, id: VsockConnId) -> Result<usize, VsockError>;

    /// Shuts down the specified local directions of an open stream.
    fn shutdown(
        &mut self,
        _id: VsockConnId,
        _receive: bool,
        _send: bool,
    ) -> Result<(), VsockError> {
        Err(VsockError::NotSupported)
    }

    /// Begins a graceful close of connection `id`.
    fn disconnect(&mut self, id: VsockConnId) -> Result<(), VsockError>;

    /// Force-closes connection `id` without a graceful shutdown handshake.
    fn abort(&mut self, id: VsockConnId) -> Result<(), VsockError>;

    /// Returns the next pending transport event, or `None` if no event is
    /// queued.
    fn poll_event(&mut self) -> Result<Option<VsockEvent>, VsockError>;

    /// Transfers the device's mandatory IRQ capabilities to the runtime.
    ///
    /// A second call must return [`VsockError::NotAvailable`].
    fn take_irq_endpoints(&mut self) -> Result<VsockIrqEndpoints, VsockError>;
}
