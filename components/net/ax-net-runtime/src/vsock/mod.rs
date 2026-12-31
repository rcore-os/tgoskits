//! Stream sockets backed by a dedicated vsock device worker.

pub(crate) mod connection_manager;
mod stream;

#[cfg(axtest)]
pub use connection_manager::{axtest_connection_pending, axtest_listen, axtest_unlisten};
#[cfg(axtest)]
pub use rdif_vsock::VsockEvent;
pub use rdif_vsock::{VsockAddr, VsockConnId};

pub use self::stream::VsockSocket;
