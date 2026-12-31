//! Bounded local delivery in the sending task. The wire parser, transport
//! state machine, receive queues and backpressure are shared with the worker.
//! A busy or non-local path is left intact for the ordinary worker poll.

use super::*;

const INLINE_PACKETS: usize = 4;
const INLINE_EVENTS: usize = 8;

/// Wakers may re-enter a socket. The sender publishes only after dropping
/// its engine and, for UDP, the per-socket datagram assembly guard.
#[derive(Default)]
pub(crate) struct ReadyBatch(smallvec::SmallVec<[(Arc<Interest>, IoEvents); 4]>);

impl ReadyBatch {
    pub(super) fn collect(&mut self, engine: &mut Engine, limit: usize) -> bool {
        for _ in 0..limit {
            let Some(id) = engine.stack.pop_event() else {
                return false;
            };
            if let Some(interest) = engine.interests.get(&id).and_then(Weak::upgrade) {
                self.0
                    .push((interest, crate::inet::events(engine.stack.readiness(id))));
            }
        }
        true
    }

    pub(crate) fn publish(self) {
        for (interest, events) in self.0 {
            interest.publish(events);
        }
    }
}

impl Engine {
    pub(super) fn count_local(&mut self, bytes: usize) {
        self.local_bytes = self.local_bytes.saturating_add(bytes as u64);
        self.local_packets = self.local_packets.saturating_add(1);
    }

    fn finish_inline(&mut self, old: Option<u64>, wakes: &mut ReadyBatch) -> bool {
        // An earlier deadline needs a new timer. A stale early wake for
        // a cancelled timer is harmless and avoids a cross-CPU request.
        wakes.collect(self, INLINE_EVENTS)
            || self.stack.front_packet().is_some()
            || self
                .stack
                .next_deadline()
                .is_some_and(|new| old.is_none_or(|t| new < t))
    }
}

impl NetworkNamespace {
    /// Runs a short local send without forcing a trip through an idle worker.
    /// The caller serializes UDP writes until the destination accepts the
    /// packet, including the interval in which neither engine is held.
    pub(crate) fn send_local(
        &self,
        index: usize,
        protocol: u8,
        wakes: &mut ReadyBatch,
        send: impl FnOnce(&mut Stack) -> ax_net::R<usize>,
    ) -> NetResult<usize> {
        let mut engine = self.shards[index].lock();
        let idle = !engine.routing_local
            && engine.stack.front_packet().is_none()
            && self.ingress[index].lock().packets.is_empty()
            && self.raw_listeners[usize::from(protocol)].load(Ordering::Acquire) == 0;
        let old = engine.stack.next_deadline();
        let now = service::now();
        engine.stack.advance(now, 0);
        let result = send(&mut engine.stack);
        if !idle || result.is_err() {
            drop(engine);
            schedule(index);
            return result.map_err(Into::into);
        }
        let mut udp = None;
        for _ in 0..INLINE_PACKETS {
            let Some(packet) = engine.stack.front_packet() else {
                break;
            };
            let Some((src, dst, offset, proto, false)) = endpoints(packet) else {
                break;
            };
            if proto != protocol
                || !src.is_loopback()
                || !dst.is_loopback()
                || !self.control.owns(dst)
            {
                break;
            }
            let Some(ports) = packet.get(offset..offset + 4) else {
                break;
            };
            let peer = SocketAddr::new(src, u16::from_be_bytes([ports[0], ports[1]]));
            let local = SocketAddr::new(dst, u16::from_be_bytes([ports[2], ports[3]]));
            if proto == 6 && self.tcp_owner(local, peer) != index {
                break;
            }
            let packet = engine.stack.pop_packet().expect("inspected front packet");
            engine.count_local(packet.len());
            if proto == 17 {
                udp = Some((local, peer, packet));
                break;
            }
            let _ = engine
                .stack
                .ingress_on(InterfaceId::LOOPBACK.get(), &packet);
        }
        let more = engine.finish_inline(old, wakes);
        drop(engine);
        if more {
            schedule(index);
        }
        if let Some((local, peer, packet)) = udp {
            // Bind buckets precede engines. Never retain the source engine
            // across lookup or while waiting for a different flow owner.
            let target = self.udp_owner(local, peer);
            let mut engine = self.shards[target].lock();
            if !self.ingress[target].lock().packets.is_empty() {
                drop(engine);
                self.enqueue(
                    target,
                    InterfaceId::LOOPBACK,
                    Cow::Owned(packet),
                    Delivery::Normal,
                );
            } else {
                let old = engine.stack.next_deadline();
                engine.stack.advance(now, 0);
                let _ = engine
                    .stack
                    .ingress_on(InterfaceId::LOOPBACK.get(), &packet);
                let more = engine.finish_inline(old, wakes);
                drop(engine);
                if more {
                    schedule(target);
                }
            }
        }
        result.map_err(Into::into)
    }
}
