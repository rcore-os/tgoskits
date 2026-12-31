//! Per-stream state owned by the queue worker. All counters are modulo 2^32.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};

use rdif_vsock::{VsockAddr, VsockConnId as Id, VsockError as Error, VsockEvent as Event};
use virtio_spec::vsock::{Hdr, Op, ShutdownF, Type};
use zerocopy::FromBytes;

use crate::queue::{DEPTH, MAX_PAYLOAD};

const WINDOW: u32 = 64 * 1024;
const NO_RX: u32 = ShutdownF::RECEIVE.bits().to_ne();
const NO_TX: u32 = ShutdownF::SEND.bits().to_ne();
const BOTH: u32 = NO_RX | NO_TX;

#[derive(Default)]
struct Stream {
    established: bool,
    closed: bool,
    local: u32,
    peer: u32,
    inbound: VecDeque<u8>,
    forwarded: u32,
    sent: u32,
    peer_allocation: u32,
    peer_forwarded: u32,
    requested_credit: bool,
}

impl Stream {
    fn may_send(&self) -> bool {
        self.established && !self.closed && self.local & NO_TX == 0 && self.peer & NO_RX == 0
    }

    fn credit(&self) -> usize {
        let outstanding = self.sent.wrapping_sub(self.peer_forwarded);
        self.peer_allocation.saturating_sub(outstanding) as usize
    }

    fn update(&mut self, header: Hdr) {
        self.peer_allocation = header.buf_alloc.to_ne();
        self.peer_forwarded = header.fwd_cnt.to_ne();
        if self.credit() > 0 {
            self.requested_credit = false;
        }
    }
}

pub(super) struct Streams {
    pub(super) cid: u64,
    ports: BTreeSet<u32>,
    connections: BTreeMap<Id, Stream>,
    blocked: BTreeSet<Id>,
    controls: VecDeque<Hdr>,
    resets: VecDeque<Id>,
}

impl Streams {
    pub(super) fn new(cid: u64) -> Self {
        Self {
            cid,
            ports: BTreeSet::new(),
            connections: BTreeMap::new(),
            blocked: BTreeSet::new(),
            controls: VecDeque::with_capacity(DEPTH),
            resets: VecDeque::new(),
        }
    }

    pub(super) fn listen(&mut self, port: u32) -> Result<(), Error> {
        if port == 0 {
            return Err(Error::NotAvailable);
        }
        if !self.ports.insert(port) {
            return Err(Error::AlreadyExists);
        }
        Ok(())
    }

    pub(super) fn unlisten(&mut self, port: u32) {
        self.ports.remove(&port);
    }

    fn header(&self, id: Id, op: Op, flags: u32, len: usize) -> Hdr {
        Hdr {
            src_cid: self.cid.into(),
            dst_cid: id.peer_addr.cid.into(),
            src_port: id.local_port.into(),
            dst_port: id.peer_addr.port.into(),
            type_: u16::from(Type::Stream).into(),
            op: u16::from(op).into(),
            flags: flags.into(),
            len: (len as u32).into(),
            buf_alloc: WINDOW.into(),
            fwd_cnt: self.connections.get(&id).map_or(0, |s| s.forwarded).into(),
        }
    }

    fn queue(&mut self, id: Id, op: Op, flags: u32) {
        let header = self.header(id, op, flags, 0);
        if op == Op::CreditUpdate
            && let Some(pending) = self.controls.iter_mut().rev().find(|queued| {
                queued.src_port.to_ne() == header.src_port.to_ne()
                    && queued.dst_port.to_ne() == header.dst_port.to_ne()
                    && queued.dst_cid.to_ne() == header.dst_cid.to_ne()
            })
            && pending.op.to_ne() == header.op.to_ne()
        {
            *pending = header;
            return;
        }
        self.controls.push_back(header);
    }

    pub(super) fn next_control(&mut self) -> Option<Hdr> {
        self.controls.pop_front()
    }

    pub(super) fn may_poll_rx(&self) -> bool {
        self.controls.len() < DEPTH
    }

    pub(super) fn connect(&mut self, id: Id) -> Result<(), Error> {
        if id.local_port == 0 || id.peer_addr.port == 0 {
            return Err(Error::NotAvailable);
        }
        if self.connections.contains_key(&id) {
            return Err(Error::AlreadyExists);
        }
        if self.controls.len() >= DEPTH {
            return Err(Error::Retry);
        }
        self.connections.insert(id, Stream::default());
        self.queue(id, Op::Request, 0);
        Ok(())
    }

    pub(super) fn capacity(&mut self, id: Id, free_slots: usize) -> Result<usize, Error> {
        let stream = self.connections.get_mut(&id).ok_or(Error::NotConnected)?;
        if !stream.may_send() {
            return Ok(0);
        }
        let credit = stream.credit();
        if credit == 0 {
            if !stream.requested_credit {
                stream.requested_credit = true;
                self.queue(id, Op::CreditRequest, 0);
            }
            return Ok(0);
        }
        // Leave a slot for control packets even when a sender saturates TX.
        if free_slots < 2 || !self.controls.is_empty() {
            self.blocked.insert(id);
            return Ok(0);
        }
        Ok(credit.min(MAX_PAYLOAD))
    }

    pub(super) fn data_header(&self, id: Id, len: usize) -> Hdr {
        self.header(id, Op::Rw, 0, len)
    }

    pub(super) fn sent(&mut self, id: Id, bytes: usize) {
        let stream = self
            .connections
            .get_mut(&id)
            .expect("TX checked the stream");
        stream.sent = stream.sent.wrapping_add(bytes as u32);
    }

    pub(super) fn available(&self, id: Id) -> Result<usize, Error> {
        self.connections
            .get(&id)
            .map(|s| s.inbound.len())
            .ok_or(Error::NotConnected)
    }

    pub(super) fn recv(&mut self, id: Id, dst: &mut [u8]) -> Result<usize, Error> {
        let stream = self.connections.get_mut(&id).ok_or(Error::NotConnected)?;
        let count = stream.inbound.len().min(dst.len());
        if count == 0 {
            return Ok(0);
        }
        let (first, second) = stream.inbound.as_slices();
        let n = first.len().min(count);
        dst[..n].copy_from_slice(&first[..n]);
        dst[n..count].copy_from_slice(&second[..count - n]);
        stream.inbound.drain(..count);
        stream.forwarded = stream.forwarded.wrapping_add(count as u32);
        if !stream.closed {
            self.queue(id, Op::CreditUpdate, 0);
        } else if stream.inbound.is_empty() {
            self.connections.remove(&id);
        }
        Ok(count)
    }

    pub(super) fn shutdown(&mut self, id: Id, receive: bool, send: bool) -> Result<(), Error> {
        let stream = self.connections.get_mut(&id).ok_or(Error::NotConnected)?;
        if !stream.established || stream.closed {
            return Err(Error::NotConnected);
        }
        let flags = ((u32::from(receive) * NO_RX) | (u32::from(send) * NO_TX)) & !stream.local;
        if flags != 0 {
            stream.local |= flags;
            if receive {
                stream.inbound.clear();
            }
            self.queue(id, Op::Shutdown, flags);
        }
        Ok(())
    }

    pub(super) fn close(&mut self, id: Id, force: bool) -> Result<(), Error> {
        let stream = self.connections.get(&id).ok_or(Error::NotConnected)?;
        if !stream.closed {
            if force || !stream.established {
                self.queue(id, Op::Rst, 0);
            } else if stream.local != BOTH {
                self.queue(id, Op::Shutdown, BOTH);
            }
        }
        self.blocked.remove(&id);
        self.connections.remove(&id);
        Ok(())
    }

    fn disconnected(&mut self, id: Id) -> Event {
        self.blocked.remove(&id);
        if let Some(stream) = self.connections.get_mut(&id) {
            if !stream.established {
                self.connections.remove(&id);
                return Event::ConnectReset(id);
            }
            stream.closed = true;
            if stream.inbound.is_empty() {
                self.connections.remove(&id);
            }
        }
        Event::Disconnected(id)
    }

    pub(super) fn reset(&mut self, cid: u64) {
        self.cid = cid;
        self.controls.clear();
        self.blocked.clear();
        self.resets.extend(
            self.connections
                .iter()
                .filter_map(|(id, s)| (!s.closed).then_some(*id)),
        );
    }

    pub(super) fn pending(&mut self, free_slots: usize) -> Option<Event> {
        if let Some(id) = self.resets.pop_front() {
            return Some(self.disconnected(id));
        }
        if free_slots > 1 && self.controls.is_empty() {
            return self.blocked.pop_first().map(Event::CreditUpdate);
        }
        None
    }

    pub(super) fn receive(&mut self, packet: &[u8]) -> Event {
        let Ok((header, data)) = Hdr::read_from_prefix(packet) else {
            return Event::Unknown;
        };
        let id = Id {
            peer_addr: VsockAddr {
                cid: header.src_cid.to_ne(),
                port: header.src_port.to_ne(),
            },
            local_port: header.dst_port.to_ne(),
        };
        if header.dst_cid.to_ne() != self.cid || id.peer_addr.port == 0 || id.local_port == 0 {
            return Event::Unknown;
        }
        let op = Op::try_from(header.op.to_ne()).unwrap_or(Op::Invalid);
        if header.type_.to_ne() != u16::from(Type::Stream)
            || header.len.to_ne() as usize != data.len()
            || (op != Op::Rw && !data.is_empty())
        {
            if op != Op::Rst {
                self.queue(id, Op::Rst, 0);
            }
            return Event::Unknown;
        }
        if op == Op::Request
            && self.ports.contains(&id.local_port)
            && !self.connections.contains_key(&id)
        {
            let mut stream = Stream {
                established: true,
                ..Stream::default()
            };
            stream.update(header);
            self.connections.insert(id, stream);
            self.queue(id, Op::Response, 0);
            return Event::ConnectionRequest(id);
        }
        let Some(stream) = self.connections.get_mut(&id).filter(|s| !s.closed) else {
            // A peer may acknowledge SHUTDOWN after close removed the stream.
            // Never reply to a reset with another reset.
            if op != Op::Rst {
                self.queue(id, Op::Rst, 0);
            }
            return Event::Consumed;
        };
        stream.update(header);
        if op == Op::Rst {
            return self.disconnected(id);
        }
        if !stream.established {
            return match op {
                Op::Response => {
                    stream.established = true;
                    Event::Connected(id)
                }
                // Linux ignores the explicit INVALID opcode, but unknown
                // numeric opcodes are unexpected replies.
                Op::Invalid if header.op.to_ne() == u16::from(Op::Invalid) => Event::Consumed,
                _ => {
                    self.queue(id, Op::Rst, 0);
                    self.blocked.remove(&id);
                    self.connections.remove(&id);
                    Event::ConnectProtocolError(id)
                }
            };
        }
        match op {
            Op::Rw
                if stream.local & NO_RX == 0
                    && stream.peer & NO_TX == 0
                    && data.len() <= WINDOW as usize - stream.inbound.len() =>
            {
                stream.inbound.extend(data);
                return Event::Received(id, data.len());
            }
            Op::CreditUpdate => return Event::CreditUpdate(id),
            Op::CreditRequest => {
                self.queue(id, Op::CreditUpdate, 0);
                return Event::CreditUpdate(id);
            }
            Op::Shutdown => {
                let flags = header.flags.to_ne() & BOTH;
                stream.peer |= flags;
                if stream.peer == BOTH {
                    self.queue(id, Op::Rst, 0);
                    return self.disconnected(id);
                }
                return Event::Shutdown {
                    connection: id,
                    receive: flags & NO_RX != 0,
                    send: flags & NO_TX != 0,
                };
            }
            _ => {}
        }
        self.queue(id, Op::Rst, 0);
        self.disconnected(id)
    }
}

#[cfg(test)]
mod tests;
