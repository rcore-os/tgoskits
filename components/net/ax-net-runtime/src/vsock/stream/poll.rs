//! Vsock readiness publication and final connection retirement.

use axpoll::{ExclusiveRegistrationSink, IoEvents, Pollable, SharedRegistrationSink};

use super::VsockStreamTransport;
use crate::{Shutdown, vsock::connection_manager::*};

impl Pollable for VsockStreamTransport {
    fn poll(&self) -> IoEvents {
        let Ok(conn) = self.get_connection() else {
            return IoEvents::empty();
        };

        let state = conn.lock();
        let connection_state = state.state();
        let rx_closed = state.rx_closed();
        let rx_ready = state.rx_buffer_used() > 0 || rx_closed;
        let tx_ready = state.send_capacity() != 0;
        let hung_up = state.tx_closed() && rx_closed;
        let refused = connection_state == ConnectionState::Closed && !state.established();
        drop(state);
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
        events.set(IoEvents::HUP, hung_up);
        events.set(IoEvents::ERR, refused);
        events
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        if let Ok(conn) = self.get_connection() {
            let (state, local_port) = {
                let state = conn.lock();
                (state.state(), state.local_addr().port)
            };
            match state {
                ConnectionState::Listening if events.contains(IoEvents::IN) => {
                    let queue = VSOCK_CONN_MANAGER.lock().get_listen_queue(local_port);
                    if let Some(queue) = queue {
                        let wakers = queue.lock().wakers.clone();
                        unsafe { sink.register_shared(&wakers, IoEvents::IN) };
                    }
                }
                ConnectionState::Connected | ConnectionState::Closed => {
                    if events.intersects(IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP) {
                        unsafe { conn.register_rx_shared(sink) };
                    }
                    if events.contains(IoEvents::OUT) {
                        unsafe { conn.register_tx_shared(sink) };
                    }
                }
                ConnectionState::Connecting if events.contains(IoEvents::OUT) => {
                    unsafe { conn.register_connect_shared(sink) };
                }
                _ => {}
            }
        }
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        if let Ok(conn) = self.get_connection() {
            let (state, local_port) = {
                let state = conn.lock();
                (state.state(), state.local_addr().port)
            };
            match state {
                ConnectionState::Listening if events.contains(IoEvents::IN) => {
                    let queue = VSOCK_CONN_MANAGER.lock().get_listen_queue(local_port);
                    if let Some(queue) = queue {
                        let wakers = queue.lock().wakers.clone();
                        unsafe { sink.register_exclusive(&wakers, IoEvents::IN) };
                    }
                }
                ConnectionState::Connected | ConnectionState::Closed => {
                    if events.intersects(IoEvents::IN | IoEvents::RDHUP | IoEvents::HUP) {
                        unsafe { conn.register_rx_exclusive(sink) };
                    }
                    if events.contains(IoEvents::OUT) {
                        unsafe { conn.register_tx_exclusive(sink) };
                    }
                }
                ConnectionState::Connecting if events.contains(IoEvents::OUT) => {
                    unsafe { conn.register_connect_exclusive(sink) };
                }
                _ => {}
            }
        }
    }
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
