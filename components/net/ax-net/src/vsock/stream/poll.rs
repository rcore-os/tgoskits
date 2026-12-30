//! Vsock readiness publication and final connection retirement.

use axpoll::{IoEvents, Query, Readiness};

use super::VsockStreamTransport;
use crate::{Shutdown, vsock::connection_manager::*};

impl Readiness for VsockStreamTransport {
    fn poll_ready(&self, q: &mut Query<'_>) -> IoEvents {
        q.watch(
            &self.source,
            IoEvents::IN | IoEvents::OUT | IoEvents::ERR | IoEvents::HUP | IoEvents::RDHUP,
        );
        let Ok(conn) = self.get_connection() else {
            return IoEvents::empty();
        };

        let state = conn.lock();
        let connection_state = state.state();
        let rx_ready = state.rx_buffer_used() > 0 || state.rx_closed();
        let tx_closed = state.tx_closed();
        let rx_closed = state.rx_closed();
        drop(state);
        let send_capacity = if tx_closed {
            0
        } else {
            let connection_id = *self.conn_id.lock();
            connection_id
                .and_then(|conn_id| crate::device::vsock_send_capacity(conn_id).ok())
                .unwrap_or(0)
        };
        let tx_ready = tx_poll_ready(connection_state, tx_closed, send_capacity);
        let mut events = IoEvents::empty();

        match connection_state {
            ConnectionState::Listening => {
                let conn_id = *self.conn_id.lock();
                if let Some(conn_id) = conn_id {
                    events.set(
                        IoEvents::IN,
                        VSOCK_CONN_MANAGER.lock().can_accept(conn_id.local_port),
                    );
                }
            }
            ConnectionState::Connected | ConnectionState::Closed => {
                events.set(IoEvents::IN, rx_ready);
                events.set(IoEvents::OUT, tx_ready);
            }
            ConnectionState::Connecting => {
                events.set(IoEvents::OUT, false);
            }
            _ => {}
        }
        events.set(IoEvents::RDHUP, rx_closed);
        events.set(IoEvents::HUP, rx_closed && tx_closed);
        if connection_state == ConnectionState::Closed
            && self.state.get() == crate::state::State::Connecting
        {
            events |= IoEvents::ERR | IoEvents::OUT;
        }
        events
    }
}

const fn tx_poll_ready(state: ConnectionState, tx_closed: bool, send_capacity: usize) -> bool {
    matches!(state, ConnectionState::Connected | ConnectionState::Closed)
        && !tx_closed
        && send_capacity != 0
}

impl Drop for VsockStreamTransport {
    fn drop(&mut self) {
        let _ = self.shutdown(Shutdown::Both);

        let conn_id = *self.conn_id.lock();
        if let Some(conn_id) = conn_id {
            let connection = self.connection.lock().clone();
            let removed = connection.as_ref().and_then(|connection| {
                VSOCK_CONN_MANAGER
                    .lock()
                    .remove_connection_if(conn_id, connection)
            });
            if let Some(connection) = removed {
                retire_connection(conn_id, connection);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connected_socket_without_transport_credit_is_not_writable() {
        assert!(!tx_poll_ready(ConnectionState::Connected, false, 0));
        assert!(tx_poll_ready(ConnectionState::Connected, false, 1));
        assert!(!tx_poll_ready(ConnectionState::Connected, true, 1));
    }
}
