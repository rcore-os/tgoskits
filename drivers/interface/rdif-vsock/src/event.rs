use crate::VsockConnId;

/// Asynchronous transport event reported by a vsock device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VsockEvent {
    /// A peer requested a connection to a listening local port.
    ConnectionRequest(VsockConnId),
    /// The identified connection completed its handshake.
    Connected(VsockConnId),
    /// Data became available for the connection; the second element is the
    /// device-reported byte count for the pending data.
    Received(VsockConnId, usize),
    /// The peer closed the connection.
    Disconnected(VsockConnId),
    /// The peer advertised additional receive credit for the connection.
    CreditUpdate(VsockConnId),
    /// The device reported an event kind the transport does not recognize.
    Unknown,
}
