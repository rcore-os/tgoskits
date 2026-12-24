/// A virtio-vsock endpoint address consisting of a context ID and port.
#[derive(Copy, Clone, Debug, Default, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct VsockAddr {
    /// Guest context identifier selecting the source or destination machine.
    pub cid: u64,
    /// 32-bit port number within the context ID.
    pub port: u32,
}

/// Identifies a vsock connection by its remote endpoint and local port.
#[derive(Copy, Clone, Debug, Default, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct VsockConnId {
    /// Remote host context ID and port; zeroed for an unbound listener.
    pub peer_addr: VsockAddr,
    /// Local port identifying the connection within the guest.
    pub local_port: u32,
}

impl VsockConnId {
    /// Creates an identifier for a listening socket on `local_port` with no peer
    /// address.
    pub const fn listening(local_port: u32) -> Self {
        Self {
            peer_addr: VsockAddr { cid: 0, port: 0 },
            local_port,
        }
    }
}
