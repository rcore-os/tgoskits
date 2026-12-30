//! Each stream exposes socket state through StateLock. The connection manager
//! owns protocol state and readiness. A dedicated vsock worker processes device
//! events independently of IP flow owners.

use alloc::sync::Arc;

use ax_sync::Mutex;

use self::state::{State, StateLock};
use super::connection_manager::Connection;
use crate::{
    NetError, NetResult,
    general::GeneralOptions,
    options::{Configurable, GetSocketOption, SetSocketOption},
    vsock::VsockConnId,
};

mod ops;
mod poll;
mod state;

/// Stream transport for vsock sockets.
pub struct VsockStreamTransport {
    /// Connection id registered with the vsock manager.
    conn_id: Mutex<Option<VsockConnId>>,
    /// Shared connection state once bound, connecting, or connected.
    connection: Mutex<Option<Arc<Connection>>>,
    /// Public POSIX-facing stream state.
    state: StateLock,
    /// Shared socket options.
    general: GeneralOptions,
}

impl VsockStreamTransport {
    /// Create a new idle vsock stream transport.
    pub fn new() -> Self {
        Self {
            conn_id: Mutex::new_initialized(None),
            connection: Mutex::new_initialized(None),
            state: StateLock::new(State::Idle),
            general: GeneralOptions::new(1, 40, 0), // SOCK_STREAM
        }
    }

    /// Returns the manager connection associated with this stream.
    fn get_connection(&self) -> NetResult<Arc<Connection>> {
        self.connection.lock().clone().ok_or(NetError::NotConnected)
    }
}

impl Default for VsockStreamTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl Configurable for VsockStreamTransport {
    fn get_option_inner(&self, opt: &mut GetSocketOption) -> NetResult<bool> {
        self.general.get_option_inner(opt)
    }

    fn set_option_inner(&self, opt: SetSocketOption) -> NetResult<bool> {
        self.general.set_option_inner(opt)
    }
}
