//! Host-facing character backend for virtual serial ports.

use alloc::sync::{Arc, Weak};
use core::fmt::Debug;

/// Bounded, non-blocking transport for one virtual UART generation.
///
/// Implementations enqueue or dequeue an accepted prefix in prepared storage.
/// They must not perform host I/O, allocate, or wait for another producer.
pub trait SerialBackend: Send + Sync + Debug {
    /// Enqueues at most the offered bytes and returns the accepted prefix.
    fn try_write(&self, bytes: &[u8]) -> usize;

    /// Dequeues at most the given input capacity.
    fn try_read(&self, buffer: &mut [u8]) -> usize;

    /// Binds the UART to an existing host device worker when available.
    ///
    /// Returning true delegates all frontend polling to that worker. The weak
    /// reference must not keep the retired VM's device graph alive.
    fn bind_poller(&self, _poller: Weak<dyn crate::PollableDeviceOps>) -> bool {
        false
    }

    /// Publishes a poll obligation to the worker selected by `bind_poller`.
    /// Returns false when the runtime's poll port should be used instead.
    fn notify_poller(&self) -> bool {
        false
    }
}

/// Creates one backend for each virtual UART runtime generation.
///
/// VM resets rebuild the virtual device graph. Returning a fresh backend keeps
/// callbacks retained by an old graph from reaching the replacement runtime.
pub trait SerialBackendFactory: Send + Sync + Debug {
    /// Creates the backend owned by the next virtual UART instance.
    fn create(&self) -> Arc<dyn SerialBackend>;
}

/// Backend used when no terminal service is attached.
#[derive(Debug, Default)]
pub struct NullSerialBackend;

impl SerialBackend for NullSerialBackend {
    fn try_write(&self, bytes: &[u8]) -> usize {
        bytes.len()
    }

    fn try_read(&self, _buffer: &mut [u8]) -> usize {
        0
    }
}

/// Factory used when no terminal service is attached.
#[derive(Debug, Default)]
pub struct NullSerialBackendFactory;

impl SerialBackendFactory for NullSerialBackendFactory {
    fn create(&self) -> Arc<dyn SerialBackend> {
        Arc::new(NullSerialBackend)
    }
}
