//! Task-owned stream state and payload-byte credit accounting.

use alloc::collections::{
    BTreeMap, BTreeSet, VecDeque,
    btree_map::{Entry, OccupiedEntry},
};

use rdif_vsock::{VsockConnId, VsockError, VsockEvent};

use crate::wire::{Credit, Op, Packet, SHUTDOWN_BOTH, SHUTDOWN_RECEIVE, SHUTDOWN_SEND, STREAM};

pub(super) const WINDOW: u32 = 32 * 1024;
// Bound the memory a peer can reserve by sending REQUEST packets to a listener.
const MAX_CONNECTIONS: usize = 256;

#[derive(Default)]
pub(super) struct Connections {
    streams: BTreeMap<VsockConnId, Stream>,
    listeners: BTreeSet<u32>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Connecting,
    Established,
    Closing,
}

struct Stream {
    phase: Phase,
    peer_shutdown: u32,
    reported_peer_shutdown: u32,
    peer_credit: Credit,
    transmitted: u32,
    forwarded: u32,
    credit_dirty: bool,
    credit_requested: bool,
    rx: VecDeque<u8>,
}

#[derive(Debug, Default)]
pub(super) struct Action {
    pub reply: Option<Packet>,
    pub event: Option<VsockEvent>,
}

enum Incoming {
    Reset,
    Reject,
    Update(StreamUpdate),
}

enum StreamUpdate {
    Connect,
    Data,
    Shutdown,
    CreditRequest,
    CreditUpdate,
}

impl Connections {
    pub fn listen(&mut self, port: u32) {
        self.listeners.insert(port);
    }

    pub fn connect(&mut self, id: VsockConnId) -> Result<Packet, VsockError> {
        if self.streams.contains_key(&id) {
            return Err(VsockError::AlreadyExists);
        }
        let stream = Self::new_stream(self.streams.len(), Phase::Connecting)?;
        let request = stream.packet(id, Op::Request, 0);
        self.streams.insert(id, stream);
        Ok(request)
    }

    pub fn capacity(&self, id: VsockConnId) -> Result<usize, VsockError> {
        let stream = self.streams.get(&id).ok_or(VsockError::NotConnected)?;
        match stream.phase {
            Phase::Connecting => Ok(0),
            Phase::Established if stream.peer_shutdown & SHUTDOWN_RECEIVE == 0 => {
                Ok(stream.peer_space())
            }
            _ => Err(VsockError::NotConnected),
        }
    }

    pub fn data_packet(&self, id: VsockConnId) -> Result<Packet, VsockError> {
        let stream = self.streams.get(&id).ok_or(VsockError::NotConnected)?;
        if stream.phase != Phase::Established || stream.peer_shutdown & SHUTDOWN_RECEIVE != 0 {
            return Err(VsockError::NotConnected);
        }
        Ok(stream.packet(id, Op::Rw, 0))
    }

    pub fn request_credit(&mut self, id: VsockConnId) -> Option<Packet> {
        let stream = self.streams.get_mut(&id)?;
        if stream.phase != Phase::Established
            || stream.peer_shutdown & SHUTDOWN_RECEIVE != 0
            || stream.credit_requested
            || stream.peer_space() != 0
        {
            return None;
        }
        stream.credit_requested = true;
        Some(stream.packet(id, Op::CreditRequest, 0))
    }

    /// Called only after the TX ring takes ownership of the payload.
    pub fn sent(&mut self, id: VsockConnId, len: usize) {
        let stream = self
            .streams
            .get_mut(&id)
            .expect("published data has a live stream");
        stream.transmitted = stream.transmitted.wrapping_add(len as u32);
        stream.credit_dirty = false;
    }

    pub fn recv(&mut self, id: VsockConnId, dest: &mut [u8]) -> Result<usize, VsockError> {
        let stream = self.streams.get_mut(&id).ok_or(VsockError::NotConnected)?;
        let len = dest.len().min(stream.rx.len());
        let (left, right) = stream.rx.as_slices();
        let split = len.min(left.len());
        dest[..split].copy_from_slice(&left[..split]);
        dest[split..len].copy_from_slice(&right[..len - split]);
        drop(stream.rx.drain(..len));
        stream.forwarded = stream.forwarded.wrapping_add(len as u32);
        stream.credit_dirty |= len != 0;
        Ok(len)
    }

    pub fn recv_avail(&self, id: VsockConnId) -> Result<usize, VsockError> {
        Ok(self
            .streams
            .get(&id)
            .ok_or(VsockError::NotConnected)?
            .rx
            .len())
    }

    pub fn disconnect(&mut self, id: VsockConnId) -> Result<Packet, VsockError> {
        let stream = self.streams.get_mut(&id).ok_or(VsockError::NotConnected)?;
        if stream.phase != Phase::Established {
            return Err(VsockError::NotConnected);
        }
        stream.phase = Phase::Closing;
        Ok(stream.packet(id, Op::Shutdown, SHUTDOWN_BOTH))
    }

    pub fn abort(&mut self, id: VsockConnId) -> Result<Packet, VsockError> {
        let stream = self.streams.remove(&id).ok_or(VsockError::NotConnected)?;
        Ok(stream.packet(id, Op::Rst, 0))
    }

    /// Transport reset drops every tuple and its credits, but not listeners.
    pub fn reset(&mut self) -> impl Iterator<Item = VsockConnId> + use<> {
        core::mem::take(&mut self.streams).into_keys()
    }

    /// With no TX space, leave packets requiring a response in their
    /// original RX slot. Validation must not mutate the stream on deferral.
    pub fn try_receive(&mut self, packet: Packet, body: &[u8], can_reply: bool) -> Option<Action> {
        if packet.kind != STREAM {
            return (can_reply || packet.op == Op::Rst).then(|| Self::reject_unmatched(packet));
        }
        let stream_count = self.streams.len();
        match self.streams.entry(packet.id) {
            Entry::Occupied(entry) => Self::receive_existing(entry, packet, body, can_reply),
            Entry::Vacant(_) if packet.op == Op::Rst => Some(Action::default()),
            Entry::Vacant(_) if !can_reply => None,
            Entry::Vacant(entry) => {
                if packet.op != Op::Request
                    || !body.is_empty()
                    || !self.listeners.contains(&packet.id.local_port)
                    // A new stream has not sent any bytes to acknowledge.
                    || packet.credit.forwarded != 0
                {
                    return Some(Self::reject_unmatched(packet));
                }
                let Ok(mut stream) = Self::new_stream(stream_count, Phase::Established) else {
                    return Some(Self::reject_unmatched(packet));
                };
                stream.peer_credit = packet.credit;
                let reply = stream.packet(packet.id, Op::Response, 0);
                entry.insert(stream);
                Some(Action {
                    reply: Some(reply),
                    event: Some(VsockEvent::ConnectionRequest(packet.id)),
                })
            }
        }
    }

    /// Local EOF must not wait for TX descriptors or control queue space.
    pub fn maintenance(&mut self, can_reply: bool) -> Option<Action> {
        let (&id, stream) = self.streams.iter_mut().find(|(_, stream)| {
            (can_reply && (stream.credit_dirty || stream.ready_to_close()))
                || stream.reportable_peer_shutdown() != 0
        })?;
        if can_reply && stream.ready_to_close() {
            // The terminal disconnect reports both directions together.
            return Some(self.reset_stream(id));
        }
        Some(Action {
            reply: (can_reply && core::mem::take(&mut stream.credit_dirty))
                .then(|| stream.packet(id, Op::CreditUpdate, 0)),
            event: stream.take_peer_shutdown(id),
        })
    }

    fn new_stream(count: usize, phase: Phase) -> Result<Stream, VsockError> {
        if count >= MAX_CONNECTIONS {
            return Err(VsockError::NotAvailable);
        }
        let mut rx = VecDeque::new();
        rx.try_reserve_exact(WINDOW as usize)
            .map_err(|_| VsockError::NotAvailable)?;
        Ok(Stream {
            phase,
            peer_shutdown: 0,
            reported_peer_shutdown: 0,
            peer_credit: Credit::default(),
            transmitted: 0,
            forwarded: 0,
            credit_dirty: false,
            credit_requested: false,
            rx,
        })
    }

    fn reject_unmatched(packet: Packet) -> Action {
        let reply = (packet.op != Op::Rst).then(|| packet.reset(Credit::default()));
        Action { reply, event: None }
    }

    fn receive_existing(
        mut entry: OccupiedEntry<'_, VsockConnId, Stream>,
        packet: Packet,
        body: &[u8],
        can_reply: bool,
    ) -> Option<Action> {
        let id = packet.id;
        let incoming = entry.get().classify(packet, body);
        if !can_reply
            && matches!(
                incoming,
                Incoming::Reject | Incoming::Update(StreamUpdate::CreditRequest)
            )
        {
            return None;
        }
        Some(match incoming {
            Incoming::Reset => {
                // A reset is never answered by another reset.
                entry.remove();
                Action::event(VsockEvent::Disconnected(id))
            }
            Incoming::Reject => Action {
                reply: Some(entry.remove().packet(id, Op::Rst, 0)),
                event: Some(VsockEvent::Disconnected(id)),
            },
            Incoming::Update(update) => {
                let stream = entry.get_mut();
                stream.update_credit(packet.credit);
                match update {
                    StreamUpdate::Connect => {
                        stream.phase = Phase::Established;
                        Action::event(VsockEvent::Connected(id))
                    }
                    StreamUpdate::Data if body.is_empty() => {
                        Action::event(VsockEvent::CreditUpdate(id))
                    }
                    StreamUpdate::Data => {
                        stream.rx.extend(body);
                        Action::event(VsockEvent::Received(id, body.len()))
                    }
                    StreamUpdate::Shutdown => {
                        stream.peer_shutdown |= packet.flags & SHUTDOWN_BOTH;
                        if can_reply && stream.ready_to_close() {
                            Action {
                                reply: Some(entry.remove().packet(id, Op::Rst, 0)),
                                event: Some(VsockEvent::Disconnected(id)),
                            }
                        } else {
                            Action::event(
                                stream
                                    .take_peer_shutdown(id)
                                    .unwrap_or(VsockEvent::CreditUpdate(id)),
                            )
                        }
                    }
                    StreamUpdate::CreditRequest => {
                        stream.credit_dirty = false;
                        Action {
                            reply: Some(stream.packet(id, Op::CreditUpdate, 0)),
                            event: Some(VsockEvent::Unknown),
                        }
                    }
                    StreamUpdate::CreditUpdate => {
                        stream.credit_requested = false;
                        Action::event(VsockEvent::CreditUpdate(id))
                    }
                }
            }
        })
    }

    fn reset_stream(&mut self, id: VsockConnId) -> Action {
        Action {
            reply: self.abort(id).ok(),
            event: Some(VsockEvent::Disconnected(id)),
        }
    }
}

impl Action {
    fn event(event: VsockEvent) -> Self {
        Self {
            reply: None,
            event: Some(event),
        }
    }
}

impl Stream {
    fn classify(&self, packet: Packet, body: &[u8]) -> Incoming {
        if packet.op == Op::Rst {
            return Incoming::Reset;
        }
        if (packet.op != Op::Rw && !body.is_empty()) || !self.valid_credit(packet.credit) {
            return Incoming::Reject;
        }
        let update = match packet.op {
            Op::Response if self.phase == Phase::Connecting => StreamUpdate::Connect,
            Op::Rw if self.accepts_data(body.len()) => StreamUpdate::Data,
            Op::Shutdown if self.phase != Phase::Connecting => StreamUpdate::Shutdown,
            Op::CreditRequest if self.phase != Phase::Connecting => StreamUpdate::CreditRequest,
            Op::CreditUpdate if self.phase != Phase::Connecting => StreamUpdate::CreditUpdate,
            _ => return Incoming::Reject,
        };
        Incoming::Update(update)
    }

    fn packet(&self, id: VsockConnId, op: Op, flags: u32) -> Packet {
        Packet::stream(
            id,
            op,
            flags,
            Credit {
                allocation: WINDOW,
                forwarded: self.forwarded,
            },
        )
    }

    fn peer_space(&self) -> usize {
        let in_flight = self.transmitted.wrapping_sub(self.peer_credit.forwarded);
        self.peer_credit
            .allocation
            .min(WINDOW)
            .saturating_sub(in_flight) as usize
    }

    fn valid_credit(&self, credit: Credit) -> bool {
        let in_flight = self.transmitted.wrapping_sub(self.peer_credit.forwarded);
        credit.forwarded.wrapping_sub(self.peer_credit.forwarded) <= in_flight
    }

    fn accepts_data(&self, len: usize) -> bool {
        self.phase != Phase::Connecting
            && self.peer_shutdown & SHUTDOWN_SEND == 0
            && len <= WINDOW as usize - self.rx.len()
    }

    fn update_credit(&mut self, credit: Credit) {
        if credit != self.peer_credit {
            self.credit_requested = false;
        }
        self.peer_credit = credit;
    }

    fn ready_to_close(&self) -> bool {
        self.peer_shutdown == SHUTDOWN_BOTH && self.rx.is_empty()
    }

    fn take_peer_shutdown(&mut self, id: VsockConnId) -> Option<VsockEvent> {
        let flags = self.reportable_peer_shutdown();
        if flags == 0 {
            return None;
        }
        self.reported_peer_shutdown |= flags;
        Some(VsockEvent::PeerShutdown {
            id,
            receive: flags & SHUTDOWN_RECEIVE != 0,
            send: flags & SHUTDOWN_SEND != 0,
        })
    }

    fn reportable_peer_shutdown(&self) -> u32 {
        let flags = self.peer_shutdown & !self.reported_peer_shutdown;
        if self.rx.is_empty() {
            flags
        } else {
            // The peer's SEND bit becomes local EOF only after we have
            // delivered all queued bytes. Its RECEIVE bit can stop TX now.
            flags & !SHUTDOWN_SEND
        }
    }
}

#[cfg(test)]
mod tests {
    use core::assert_matches;

    use rdif_vsock::VsockAddr;

    use super::*;

    const ID: VsockConnId = VsockConnId {
        peer_addr: VsockAddr { cid: 2, port: 3 },
        local_port: 4,
    };

    #[test]
    fn confirmed_connection_runs_out_of_credit_then_recovers_across_wrap() {
        let mut connections = Connections::default();
        assert_eq!(connections.connect(ID).unwrap().op, Op::Request);
        assert_eq!(connections.capacity(ID).unwrap(), 0);
        assert_eq!(
            connections.receive(peer(Op::Response, 0, 8, 0), &[]).event,
            Some(VsockEvent::Connected(ID))
        );

        // Set the free-running counters close to wrap without sending 4 GiB.
        let stream = connections.streams.get_mut(&ID).unwrap();
        stream.transmitted = u32::MAX - 3;
        stream.peer_credit.forwarded = u32::MAX - 3;
        assert_eq!(connections.capacity(ID).unwrap(), 8);
        connections.sent(ID, 8);
        assert_eq!(connections.capacity(ID).unwrap(), 0);
        assert_eq!(
            connections.request_credit(ID).unwrap().op,
            Op::CreditRequest
        );
        assert!(
            connections.request_credit(ID).is_none(),
            "one query per outstanding update"
        );

        connections.receive(peer(Op::CreditUpdate, 0, 2, u32::MAX - 1), &[]);
        assert_eq!(
            connections.capacity(ID).unwrap(),
            0,
            "a shrunken window must not underflow"
        );
        connections.receive(peer(Op::CreditUpdate, 0, 8, 2), &[]);
        assert_eq!(connections.capacity(ID).unwrap(), 6);
        assert_eq!(connections.disconnect(ID).unwrap().op, Op::Shutdown);
        connections.receive(peer(Op::CreditUpdate, 0, 8, 4), &[]);
        assert_matches!(connections.capacity(ID), Err(VsockError::NotConnected));
        let reset = connections
            .try_receive(peer(Op::Rst, 0, 0, 0), &[], false)
            .expect("a reset does not need a reply slot, even with stale credit");
        assert_eq!(reset.event, Some(VsockEvent::Disconnected(ID)));
        assert!(reset.reply.is_none());
    }

    #[test]
    fn peer_send_shutdown_on_empty_rx_reports_eof_without_closing_tx() {
        let mut connections = Connections::default();
        connections.connect(ID).unwrap();
        connections.receive(peer(Op::Response, 0, 8, 0), &[]);

        // Control TX is already saturated when the shutdown arrives.
        let shutdown = connections
            .try_receive(peer(Op::Shutdown, SHUTDOWN_SEND, 8, 0), &[], false)
            .expect("a local shutdown does not need a reply slot");
        let credit = peer(Op::CreditRequest, 0, 4, 0);
        assert!(connections.try_receive(credit, &[], false).is_none());
        assert_eq!(connections.capacity(ID).unwrap(), 8);
        let resumed = connections.try_receive(credit, &[], true).unwrap();
        assert_eq!(resumed.reply.unwrap().op, Op::CreditUpdate);
        assert_eq!(connections.capacity(ID).unwrap(), 4);
        assert_eq!(
            shutdown.event,
            Some(VsockEvent::PeerShutdown {
                id: ID,
                receive: false,
                send: true,
            })
        );
        assert!(shutdown.reply.is_none());
        assert_eq!(connections.data_packet(ID).unwrap().op, Op::Rw);
        let duplicate = connections.receive(peer(Op::Shutdown, SHUTDOWN_SEND, 4, 0), &[]);
        assert!(!matches!(
            duplicate.event,
            Some(VsockEvent::PeerShutdown { .. })
        ));
        assert!(connections.maintenance(true).is_none());
    }

    #[test]
    fn invalid_shutdown_defers_the_reset_without_closing_either_half() {
        let mut connections = Connections::default();
        connections.connect(ID).unwrap();
        connections.receive(peer(Op::Response, 0, 8, 0), &[]);

        // The peer cannot have consumed a byte we never sent.
        let invalid = peer(Op::Shutdown, SHUTDOWN_BOTH, 4, 1);
        assert!(connections.try_receive(invalid, &[], false).is_none());
        assert_eq!(connections.capacity(ID).unwrap(), 8);
        assert_eq!(
            connections
                .try_receive(peer(Op::Rw, 0, 8, 0), b"x", false)
                .unwrap()
                .event,
            Some(VsockEvent::Received(ID, 1))
        );

        let reset = connections.try_receive(invalid, &[], true).unwrap();
        assert_eq!(reset.event, Some(VsockEvent::Disconnected(ID)));
        assert_eq!(reset.reply.unwrap(), peer(Op::Rst, 0, WINDOW, 0));
        assert!(connections.recv_avail(ID).is_err());
    }

    #[test]
    fn peer_send_shutdown_waits_for_the_last_buffered_byte() {
        let mut connections = Connections::default();
        connections.connect(ID).unwrap();
        connections.receive(peer(Op::Response, 0, 8, 0), &[]);
        assert_eq!(
            connections.receive(peer(Op::Rw, 0, 8, 0), b"abc").event,
            Some(VsockEvent::Received(ID, 3))
        );

        let shutdown = connections.receive(peer(Op::Shutdown, SHUTDOWN_SEND, 8, 0), &[]);
        assert!(!matches!(
            shutdown.event,
            Some(VsockEvent::PeerShutdown { .. })
        ));
        assert!(connections.maintenance(true).is_none());
        let mut first = [0; 1];
        assert_eq!(connections.recv(ID, &mut first).unwrap(), 1);
        assert_eq!(&first, b"a");
        assert!(connections.maintenance(true).unwrap().event.is_none());
        assert!(
            connections.maintenance(true).is_none(),
            "waiting for the reader is not work"
        );

        let mut rest = [0; 2];
        assert_eq!(connections.recv(ID, &mut rest).unwrap(), 2);
        assert_eq!(&rest, b"bc");
        // Occupy every pending control slot. Local EOF is not a TX operation.
        let drained = connections.maintenance(false).unwrap();
        assert!(drained.reply.is_none());
        assert_eq!(
            drained.event,
            Some(VsockEvent::PeerShutdown {
                id: ID,
                receive: false,
                send: true,
            })
        );
        assert!(connections.maintenance(false).is_none());
        let resumed = connections.maintenance(true).unwrap();
        assert!(resumed.event.is_none());
        assert_eq!(resumed.reply.unwrap().credit.forwarded, 3);
        assert_eq!(connections.capacity(ID).unwrap(), 8);
        assert_eq!(connections.data_packet(ID).unwrap().op, Op::Rw);
        assert!(connections.maintenance(true).is_none());
    }

    #[test]
    fn peer_half_close_is_sticky_and_full_close_preserves_buffered_data() {
        let mut connections = Connections::default();
        connections.listen(ID.local_port);
        let accepted = connections.receive(peer(Op::Request, 0, 8, 0), &[]);
        assert_eq!(accepted.reply.unwrap().op, Op::Response);
        assert_eq!(accepted.event, Some(VsockEvent::ConnectionRequest(ID)));
        assert_eq!(
            connections.receive(peer(Op::Rw, 0, 8, 0), b"abc").event,
            Some(VsockEvent::Received(ID, 3))
        );
        connections.receive(peer(Op::Shutdown, SHUTDOWN_SEND, 8, 0), &[]);
        assert_eq!(connections.capacity(ID).unwrap(), 8, "peer still receives");
        let mut first = [0; 1];
        assert_eq!(connections.recv(ID, &mut first).unwrap(), 1);
        assert_eq!(&first, b"a");
        let credit = connections.maintenance(true).unwrap().reply.unwrap();
        assert_eq!(credit.op, Op::CreditUpdate);
        assert_eq!(credit.credit.forwarded, 1);
        let closing = connections.receive(peer(Op::Shutdown, SHUTDOWN_RECEIVE, 8, 0), &[]);
        assert_eq!(
            closing.event,
            Some(VsockEvent::PeerShutdown {
                id: ID,
                receive: true,
                send: false,
            })
        );
        assert!(
            connections.maintenance(true).is_none(),
            "do not reset before the buffer drains"
        );
        assert_matches!(connections.capacity(ID), Err(VsockError::NotConnected));
        let mut bytes = [0; 2];
        assert_eq!(connections.recv(ID, &mut bytes).unwrap(), 2);
        assert_eq!(&bytes, b"bc");
        let closed = connections.maintenance(true).unwrap();
        let reset = closed.reply.unwrap();
        assert_eq!(reset.op, Op::Rst, "both shutdown bits must remain set");
        assert_eq!(
            reset.credit.forwarded, 3,
            "only consumed payload is forwarded"
        );
        assert_eq!(closed.event, Some(VsockEvent::Disconnected(ID)));
    }

    #[test]
    fn transport_reset_retires_old_credit_but_keeps_the_listener() {
        let mut connections = Connections::default();
        assert_eq!(
            connections
                .receive(peer(Op::Request, 0, 8, 0), &[])
                .reply
                .unwrap()
                .op,
            Op::Rst
        );
        connections.listen(ID.local_port);
        connections.receive(peer(Op::Request, 0, 8, 0), &[]);
        assert_eq!(connections.capacity(ID).unwrap(), 8);

        assert_eq!(connections.reset().collect::<alloc::vec::Vec<_>>(), [ID]);
        let late = connections.receive(peer(Op::CreditUpdate, 0, 16, 0), &[]);
        assert_eq!(late.reply.unwrap().op, Op::Rst);
        assert_matches!(connections.capacity(ID), Err(VsockError::NotConnected));

        let accepted = connections.receive(peer(Op::Request, 0, 3, 0), &[]);
        assert_eq!(accepted.event, Some(VsockEvent::ConnectionRequest(ID)));
        assert_eq!(connections.capacity(ID).unwrap(), 3);
    }

    fn peer(op: Op, flags: u32, allocation: u32, forwarded: u32) -> Packet {
        Packet::stream(
            ID,
            op,
            flags,
            Credit {
                allocation,
                forwarded,
            },
        )
    }

    impl Connections {
        fn receive(&mut self, packet: Packet, body: &[u8]) -> Action {
            self.try_receive(packet, body, true).unwrap()
        }
    }
}
