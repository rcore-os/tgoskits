//! IPv4 option state owned by a TCP socket and inherited by passive children.

use core::sync::atomic::{AtomicBool, Ordering};

/// Independent IPv4 values inherited at the completed-handshake boundary.
#[derive(Clone, Copy, Default)]
pub(crate) struct TcpIpOptionsSnapshot {
    recv_ttl: bool,
}

/// One live option owner shared with this socket's listener registration.
#[derive(Default)]
pub(crate) struct TcpIpOptions {
    recv_ttl: AtomicBool,
}

impl TcpIpOptions {
    pub(super) fn new(snapshot: TcpIpOptionsSnapshot) -> Self {
        Self {
            recv_ttl: AtomicBool::new(snapshot.recv_ttl),
        }
    }

    /// Copies values while SOCKET_SET serializes listener changes and progress.
    pub(crate) fn snapshot(&self) -> TcpIpOptionsSnapshot {
        TcpIpOptionsSnapshot {
            recv_ttl: self.recv_ttl(),
        }
    }

    pub(super) fn recv_ttl(&self) -> bool {
        self.recv_ttl.load(Ordering::Relaxed)
    }

    /// The caller freezes ready listener children under SOCKET_SET first.
    pub(super) fn set_recv_ttl(&self, enabled: bool) {
        self.recv_ttl.store(enabled, Ordering::Relaxed);
    }
}
