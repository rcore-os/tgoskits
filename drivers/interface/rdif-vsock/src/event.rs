use crate::VsockConnId;

/// Asynchronous transport event reported by a vsock device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VsockEvent {
    /// A peer requested a connection to a listening local port.
    ConnectionRequest(VsockConnId),
    /// The identified connection completed its handshake.
    Connected(VsockConnId),
    /// The transport reset an outgoing connection before it was established.
    ConnectReset(VsockConnId),
    /// An unexpected reply terminated the outgoing handshake.
    ConnectProtocolError(VsockConnId),
    /// Data became available for the connection; the second element is the
    /// device-reported byte count for the pending data.
    Received(VsockConnId, usize),
    /// The peer shut down one or both directions of the stream.
    Shutdown {
        /// Connection reported by the device.
        connection: VsockConnId,
        /// The peer stopped receiving local writes.
        receive: bool,
        /// The peer will send no more bytes.
        send: bool,
    },
    /// The peer closed an established connection.
    Disconnected(VsockConnId),
    /// The peer advertised additional receive credit for the connection.
    CreditUpdate(VsockConnId),
    /// The transport consumed a packet or reset without producing a socket
    /// notification. Count it against the poll budget and keep draining.
    Consumed,
    /// The device reported an event kind the transport does not recognize.
    Unknown,
}
