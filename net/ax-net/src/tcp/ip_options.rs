//! IPv4 option state owned by a TCP socket and inherited by passive children.

use alloc::sync::Arc;
use core::{
    num::NonZeroU8,
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
};

use crate::general::GeneralOptions;

/// Independent IPv4 values inherited at the completed-handshake boundary.
#[derive(Clone, Copy, Default)]
pub(crate) struct TcpIpOptionsSnapshot {
    recv_ttl: bool,
    recv_packet_info: bool,
    ttl: Option<NonZeroU8>,
}

/// One live option owner shared with this socket's listener registration.
pub(crate) struct TcpIpOptions {
    // Packet information has one live owner in GeneralOptions. Sharing that
    // owner lets the listener freeze the flag with the protocol-specific values.
    general: Arc<GeneralOptions>,
    recv_ttl: AtomicBool,
    // Zero encodes the valid None/default policy, never a wire TTL of zero.
    ttl: AtomicU8,
}

impl TcpIpOptions {
    pub(super) fn new(snapshot: TcpIpOptionsSnapshot, general: Arc<GeneralOptions>) -> Self {
        general.set_recv_packet_info(snapshot.recv_packet_info);
        Self {
            general,
            recv_ttl: AtomicBool::new(snapshot.recv_ttl),
            ttl: AtomicU8::new(snapshot.ttl.map_or(0, NonZeroU8::get)),
        }
    }

    /// Copies values while SOCKET_SET serializes listener changes and progress.
    pub(crate) fn snapshot(&self) -> TcpIpOptionsSnapshot {
        TcpIpOptionsSnapshot {
            recv_ttl: self.recv_ttl(),
            recv_packet_info: self.general.recv_packet_info(),
            ttl: self.ttl(),
        }
    }

    pub(super) fn recv_ttl(&self) -> bool {
        self.recv_ttl.load(Ordering::Relaxed)
    }

    pub(crate) fn ttl(&self) -> Option<NonZeroU8> {
        NonZeroU8::new(self.ttl.load(Ordering::Relaxed))
    }

    /// The caller serializes the snapshot and wire projection with SOCKET_SET.
    pub(super) fn set_ttl(&self, ttl: Option<NonZeroU8>) {
        self.ttl
            .store(ttl.map_or(0, NonZeroU8::get), Ordering::Relaxed);
    }

    /// The caller freezes ready listener children under SOCKET_SET first.
    pub(super) fn set_recv_ttl(&self, enabled: bool) {
        self.recv_ttl.store(enabled, Ordering::Relaxed);
    }
}

impl Default for TcpIpOptions {
    fn default() -> Self {
        Self::new(
            TcpIpOptionsSnapshot::default(),
            Arc::new(GeneralOptions::new(1, 2, 6)),
        )
    }
}
