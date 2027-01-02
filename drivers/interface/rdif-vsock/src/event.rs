use crate::VsockConnId;

/// Asynchronous transport event reported by a vsock device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VsockEvent {
    /// A peer requested a connection to a listening local port.
    ConnectionRequest(VsockConnId),
    /// The identified connection completed its handshake.
    Connected(VsockConnId),
    /// New bytes became available. A short read leaves the remainder of this
    /// event pending; the device need not send another notification for it.
    Received(VsockConnId, usize),
    /// The peer shut down one or both directions without resetting the stream.
    /// Directions are from the peer's perspective. The driver reports `send`
    /// only after making all preceding bytes available to the socket layer.
    PeerShutdown {
        /// Affected connection.
        id: VsockConnId,
        /// The peer will not accept further writes.
        receive: bool,
        /// The peer has finished sending. Local writes may still be possible.
        send: bool,
    },
    /// The peer closed the connection.
    Disconnected(VsockConnId),
    /// The peer advertised additional receive credit for the connection.
    CreditUpdate(VsockConnId),
    /// The device reported an event kind the transport does not recognize.
    Unknown,
}
