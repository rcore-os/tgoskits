//! Ethernet device adapter.
//!
//! The adapter translates between the generic ax-net device contract and
//! Ethernet NIC drivers. It owns neighbor discovery state, emits Ethernet/ARP
//! frames and feeds IP packets into the router RX buffer. Hardware readiness is
//! owned below this adapter by fixed-CPU queue executors.
//!
//! # Responsibilities
//!
//! - Wrap complete IP packets in Ethernet frames for TX.
//! - Parse inbound Ethernet frames, update ARP state, and deliver IP payloads
//!   to the router's RX packet buffer.
//! - Buffer a bounded number of packets while ARP resolution for a next hop is
//!   pending.
//! - Consume and publish frames through the protocol-side SPSC port.
//!
//! # Non-Responsibilities
//!
//! The adapter does not decide which interface should be used for a destination
//! and does not inspect TCP/UDP socket state. Route selection is performed by
//! the router before Ethernet sees the packet.

use alloc::{boxed::Box, collections::VecDeque, string::String, sync::Arc, vec, vec::Vec};

use hashbrown::HashMap;
use smoltcp::{
    storage::{PacketBuffer, PacketMetadata},
    time::{Duration, Instant},
    wire::{
        ArpOperation, ArpPacket, ArpRepr, EthernetAddress, EthernetFrame, EthernetProtocol,
        EthernetRepr, IpAddress, IpVersion, Ipv4Cidr,
    },
};

use crate::{
    config::InterfaceId,
    consts::{ETHERNET_MAX_PENDING_PACKETS, STANDARD_MTU},
    device::{
        ArpEntry, Device, DeviceRxPacket, DeviceRxPoll, ETH_ZLEN, EthernetFramePort,
        NetDeviceError, NetDeviceResult, ProtocolEthernetFrame, TxNotify, TxSubmitOptions,
    },
};

const EMPTY_MAC: EthernetAddress = EthernetAddress([0; 6]);

/// Destination filter applied before a frame reaches ARP or the IP stack.
fn accepts_destination(
    destination: EthernetAddress,
    own: EthernetAddress,
    accept_multicast: bool,
) -> bool {
    destination.is_broadcast()
        || destination == EMPTY_MAC
        || destination == own
        || (accept_multicast && destination.is_multicast())
}

/// Returns the uplink runtime bound to `interface_id`, if any, so a second
/// NIC cannot drain guest egress or feed the switch with foreign frames.
fn uplink_for(interface_id: InterfaceId) -> Option<Arc<crate::uplink::UplinkRuntime>> {
    crate::uplink::runtime().filter(|uplink| uplink.matches_interface(interface_id))
}

/// Forwards a copy of one received physical frame to the L2 uplink sink before
/// the destination-MAC filter, so the switch still sees frames addressed to
/// guest MACs that the host interface would drop.
fn dispatch_uplink_ingress(uplink: Option<&crate::uplink::UplinkRuntime>, frame: &[u8]) {
    if let Some(uplink) = uplink {
        uplink.deliver_ingress(frame);
    }
}

struct Neighbor {
    hardware_address: EthernetAddress,
    expires_at: Instant,
}

struct PendingNeighbor {
    requested_at: Instant,
}

pub struct EthernetDevice {
    interface_id: InterfaceId,
    name: String,
    inner: Box<dyn EthernetFramePort>,
    neighbors: HashMap<IpAddress, Neighbor>,
    pending_neighbors: HashMap<IpAddress, PendingNeighbor>,
    ip: Option<Ipv4Cidr>,
    accept_multicast: bool,

    pending_packets: PacketBuffer<'static, IpAddress>,
    /// First time a still-unresolved next hop occupied a pending slot.
    /// Used to age out packets for a peer that never answers ARP, so one
    /// unreachable address cannot hold the queue until it reports full.
    pending_since: HashMap<IpAddress, Instant>,
    /// Replies owned by the protocol executor until TX space is available.
    /// A full data queue must not prevent a peer from resolving our address.
    pending_arp_replies: VecDeque<(EthernetAddress, ArpRepr)>,
    /// Individual L2 frame lengths of packets transmitted on a side path
    /// during ARP resolution (inside `recv()`/`process_arp()`). Drained by
    /// the protocol executor via [`Device::drain_deferred_tx`].
    deferred_tx_frame_lens: Vec<usize>,
    /// Individual L2 frame lengths of non-IP frames (ARP) received during
    /// `recv()`. These frames are processed internally and never enqueued
    /// into the IP buffer, but must still count toward RX statistics.
    /// Drained by the protocol executor via [`Device::drain_deferred_rx`].
    deferred_rx_frame_lens: Vec<usize>,
    /// Count of TX errors accumulated during device operations (buffer
    /// allocation failures, transmit hardware errors). Drained by the
    /// protocol executor via [`Device::drain_deferred_tx_errors`].
    deferred_tx_errors: u64,
    /// Count of TX drops accumulated during device operations (pending
    /// buffer overflow, enqueue failure). Drained by the protocol executor
    /// via [`Device::drain_deferred_tx_drops`].
    deferred_tx_drops: u64,
    /// Count of RX errors accumulated during device operations (driver
    /// receive errors, malformed frames). Drained by the protocol executor
    /// via [`Device::drain_deferred_rx_errors`].
    deferred_rx_errors: u64,
    /// Count of RX drops accumulated during device operations (frames with
    /// unsupported EtherType that were successfully received at L2 but
    /// cannot be processed by the stack). Drained by the protocol executor
    /// via [`Device::drain_deferred_rx_drops`].
    deferred_rx_drops: u64,
}

impl EthernetDevice {
    /// Lifetime of a resolved unicast neighbour entry.  Linux uses 5 minutes
    /// for unicast neighbours; sticking to that value keeps long-running
    /// streams (e.g. a cold-start API response that takes >60 s to begin
    /// flowing) from invalidating the gateway entry mid-flow, which would
    /// otherwise force every queued ACK back into the ARP-pending buffer
    /// at once.
    const NEIGHBOR_TTL: Duration = Duration::from_secs(300);
    const ARP_REQUEST_RETRY: Duration = Duration::from_secs(1);
    /// How long an unresolved next hop may occupy the pending queue.
    ///
    /// A TCP connect to an address nobody owns retries and enqueues another
    /// packet on every attempt. Those packets stay queued until ARP succeeds,
    /// so one unreachable peer fills all `ETHERNET_MAX_PENDING_PACKETS` slots
    /// and later sends, including ones for a neighbour that does answer, hit
    /// `Pending packets buffer is full` and are dropped. Aging the hop out
    /// frees the slots; the next send starts resolution again.
    const PENDING_PACKET_TTL: Duration = Duration::from_secs(8);

    /// Creates the protocol-side adapter for an IRQ-backed queue pipeline.
    pub fn new(
        interface_id: InterfaceId,
        name: String,
        inner: Box<dyn EthernetFramePort>,
        ip: Option<Ipv4Cidr>,
    ) -> Self {
        let pending_packets = PacketBuffer::new(
            vec![PacketMetadata::EMPTY; ETHERNET_MAX_PENDING_PACKETS],
            vec![
                0u8;
                (STANDARD_MTU + EthernetFrame::<&[u8]>::header_len())
                    * ETHERNET_MAX_PENDING_PACKETS
            ],
        );
        Self {
            interface_id,
            name,
            inner,
            neighbors: HashMap::new(),
            pending_neighbors: HashMap::new(),
            ip,
            accept_multicast: false,

            pending_packets,
            pending_since: HashMap::new(),
            pending_arp_replies: VecDeque::new(),
            deferred_tx_frame_lens: Vec::new(),
            deferred_rx_frame_lens: Vec::new(),
            deferred_tx_errors: 0,
            deferred_tx_drops: 0,
            deferred_rx_errors: 0,
            deferred_rx_drops: 0,
        }
    }

    /// Records the first time `next_hop` occupied a pending slot. A later
    /// enqueue for the same unresolved hop keeps that time, so the TTL measures
    /// how long the hop has been stuck, not how recently it was retried.
    fn note_pending(&mut self, next_hop: IpAddress, timestamp: Instant) {
        self.pending_since.entry(next_hop).or_insert(timestamp);
    }

    /// Drops every pending packet whose next hop has stayed unresolved for
    /// `PENDING_PACKET_TTL`. Survivors keep their arrival order and their
    /// original enqueue time.
    fn expire_stale_pending(&mut self, now: Instant) {
        let capacity = self.pending_packets.packet_capacity();
        let mut kept: Vec<(IpAddress, Vec<u8>)> = Vec::new();
        let mut dropped = 0u64;
        for _ in 0..capacity {
            let Ok((&next_hop, packet)) = self.pending_packets.peek() else {
                break;
            };
            let stale = self
                .pending_since
                .get(&next_hop)
                .is_some_and(|enqueued_at| now >= *enqueued_at + Self::PENDING_PACKET_TTL);
            let packet = packet.to_vec();
            self.pending_packets
                .dequeue()
                .expect("peek succeeded moments ago; dequeue must succeed");
            if stale {
                dropped += 1;
            } else {
                kept.push((next_hop, packet));
            }
        }
        let mut still_pending = HashMap::new();
        for (next_hop, packet) in kept {
            let Ok(dst) = self.pending_packets.enqueue(packet.len(), next_hop) else {
                warn!(
                    "{}: pending buffer overflow while restoring aged queue entry to {}",
                    self.name, next_hop
                );
                dropped += 1;
                continue;
            };
            dst.copy_from_slice(&packet);
            if let Some(enqueued_at) = self.pending_since.get(&next_hop) {
                still_pending.insert(next_hop, *enqueued_at);
            }
        }
        self.pending_since = still_pending;
        self.deferred_tx_drops += dropped;
    }

    /// Moves queued guest frames onto the physical device TX path.
    ///
    /// Runs on the protocol executor, the only producer of this port's TX ring,
    /// so the fixed-CPU queue owner still performs the actual DMA submission.
    /// The pass is bounded so a flooding guest cannot starve host traffic
    /// within one poll.
    fn flush_uplink_egress(&mut self) {
        let Some(uplink) = uplink_for(self.interface_id) else {
            return;
        };
        let name = &self.name;
        let port = &mut *self.inner;
        uplink.drain_egress(crate::uplink::EGRESS_DRAIN_BUDGET, &mut |frame| {
            match port.transmit_frame_with_options(
                frame.len(),
                TxSubmitOptions::default(),
                &mut |target| target.copy_from_slice(frame),
            ) {
                Ok(()) => true,
                // Transient pressure: keep the frame queued for the next poll.
                Err(NetDeviceError::Again) => false,
                Err(error) => {
                    warn!("{name}: uplink transmit failed: {error:?}");
                    true
                }
            }
        });
    }

    #[inline]
    fn hardware_address(&self) -> EthernetAddress {
        EthernetAddress(self.inner.mac_address())
    }

    /// Also passes frames sent to multicast addresses up the stack.
    pub(crate) fn set_accept_multicast(&mut self, accept: bool) {
        self.accept_multicast = accept;
    }

    fn transmit_ip_to(
        &mut self,
        destination: EthernetAddress,
        packet: &[u8],
    ) -> NetDeviceResult<usize> {
        if !self.flush_arp_replies() {
            return Err(NetDeviceError::Again);
        }
        let protocol = match IpVersion::of_packet(packet) {
            Ok(IpVersion::Ipv4) => EthernetProtocol::Ipv4,
            Ok(IpVersion::Ipv6) => EthernetProtocol::Ipv6,
            Err(_) => return Err(NetDeviceError::InvalidParam),
        };
        // The frame is gone either way, so a drop is neither sent nor retried.
        match Self::send_to_with_options(
            &mut *self.inner,
            destination,
            packet.len(),
            |buffer| buffer.copy_from_slice(packet),
            protocol,
            TxNotify::Deferred,
        ) {
            Err(NetDeviceError::Dropped) => {
                self.deferred_tx_drops += 1;
                Ok(0)
            }
            result => result,
        }
    }

    /// Builds an Ethernet frame around `size` bytes of payload written by `f`,
    /// emits it via `inner.transmit()`, and returns the total L2 frame length
    /// (including padding to [`ETH_ZLEN`], excluding FCS) on success.
    /// [`NetDeviceError::Again`] leaves ownership with the caller so it can
    /// retain and retry the packet after TX descriptors become available.
    fn send_to<F>(
        inner: &mut dyn EthernetFramePort,
        dst: EthernetAddress,
        size: usize,
        f: F,
        proto: EthernetProtocol,
    ) -> NetDeviceResult<usize>
    where
        F: FnOnce(&mut [u8]),
    {
        Self::send_to_with_options(inner, dst, size, f, proto, TxNotify::Immediate)
    }

    fn send_to_with_options<F>(
        inner: &mut dyn EthernetFramePort,
        dst: EthernetAddress,
        size: usize,
        f: F,
        proto: EthernetProtocol,
        notify: TxNotify,
    ) -> NetDeviceResult<usize>
    where
        F: FnOnce(&mut [u8]),
    {
        let repr = EthernetRepr {
            src_addr: EthernetAddress(inner.mac_address()),
            dst_addr: dst,
            ethertype: proto,
        };

        let total_frame_len = repr.buffer_len() + size;
        // Drivers pad short frames to ETH_ZLEN (60 bytes) in transmit(). The
        // returned length reflects the actual on-wire frame length excluding
        // FCS, aligned with Linux /proc/net/dev semantics.
        let wire_len = total_frame_len.max(ETH_ZLEN);

        let mut fill_once = Some(f);
        let mut fill = |packet: &mut [u8]| {
            let mut frame = EthernetFrame::new_unchecked(packet);
            repr.emit(&mut frame);
            fill_once
                .take()
                .expect("frame port must fill each packet exactly once")(
                frame.payload_mut()
            );
            trace!(
                "SEND {} bytes: {:02X?}",
                frame.as_ref().len(),
                frame.as_ref()
            );
        };
        inner.transmit_frame_with_options(
            total_frame_len,
            TxSubmitOptions {
                checksum: None,
                notify,
            },
            &mut fill,
        )?;
        Ok(wire_len)
    }

    fn flush_arp_replies(&mut self) -> bool {
        while let Some((destination, reply)) = self.pending_arp_replies.front().copied() {
            match Self::send_to(
                &mut *self.inner,
                destination,
                reply.buffer_len(),
                |buffer| reply.emit(&mut ArpPacket::new_unchecked(buffer)),
                EthernetProtocol::Arp,
            ) {
                Ok(frame_len) => self.deferred_tx_frame_lens.push(frame_len),
                Err(NetDeviceError::Again) => return false,
                Err(NetDeviceError::Dropped) => self.deferred_tx_drops += 1,
                Err(error) => {
                    warn!("{}: failed to send ARP reply: {error:?}", self.name);
                    self.deferred_tx_errors += 1;
                }
            }
            self.pending_arp_replies.pop_front();
        }
        true
    }

    /// Parses and handles a single Ethernet frame.
    ///
    /// Returns the raw Ethernet frame length (excluding FCS) for IP packets
    /// delivered into `buffer`, or 0 for non-IP frames (ARP, unknown
    /// EtherType), malformed frames, or frames not addressed to this device.
    fn handle_frame(
        &mut self,
        frame: &[u8],
        interface_id: InterfaceId,
        buffer: &mut PacketBuffer<InterfaceId>,
        timestamp: Instant,
        snoop: &mut dyn FnMut(&[u8]),
    ) -> usize {
        let frame_len = frame.len();
        let raw = frame;
        let frame = EthernetFrame::new_unchecked(frame);
        let Ok(repr) = EthernetRepr::parse(&frame) else {
            warn!("Dropping malformed Ethernet frame");
            self.deferred_rx_errors += 1;
            return 0;
        };

        // The uplink sees the frame before this host-only MAC filter drops it.
        dispatch_uplink_ingress(uplink_for(self.interface_id).as_deref(), raw);
        if !accepts_destination(
            repr.dst_addr,
            self.hardware_address(),
            self.accept_multicast,
        ) {
            return 0;
        }

        match repr.ethertype {
            EthernetProtocol::Ipv4 | EthernetProtocol::Ipv6 => {
                snoop(frame.payload());
                buffer
                    .enqueue(frame.payload().len(), interface_id)
                    .expect(
                        "recv precondition: buffer checked !rx_buffer.is_full() before calling \
                         recv()",
                    )
                    .copy_from_slice(frame.payload());
                frame_len
            }
            EthernetProtocol::Arp => {
                self.process_arp(frame.payload(), timestamp);
                // ARP frames are successfully received L2 frames — record
                // their length for RX statistics even though they were not
                // enqueued into the IP buffer.
                self.deferred_rx_frame_lens.push(frame_len);
                0
            }
            _ => {
                // Any other EtherType that has already passed the L2 validity
                // and destination-MAC filter is a good frame the host received
                // from the device. Per Linux rtnl_link_stats64, rx_packets /
                // rx_bytes count every good packet received. Linux also
                // increments rx_dropped (and sometimes rx_nohandler) for the
                // same frame because the protocol is unsupported by the stack.
                self.deferred_rx_frame_lens.push(frame_len);
                self.deferred_rx_drops += 1;
                0
            }
        }
    }

    fn handle_non_ip_frame(&mut self, frame: &[u8], timestamp: Instant) {
        let frame_len = frame.len();
        let frame = EthernetFrame::new_unchecked(frame);
        let Ok(repr) = EthernetRepr::parse(&frame) else {
            self.deferred_rx_errors += 1;
            return;
        };
        match repr.ethertype {
            EthernetProtocol::Arp => {
                self.process_arp(frame.payload(), timestamp);
                self.deferred_rx_frame_lens.push(frame_len);
            }
            EthernetProtocol::Ipv4 | EthernetProtocol::Ipv6 => {}
            _ => {
                self.deferred_rx_frame_lens.push(frame_len);
                self.deferred_rx_drops += 1;
            }
        }
    }

    fn request_arp(&mut self, target_ip: IpAddress, timestamp: Instant) -> NetDeviceResult {
        let IpAddress::Ipv4(target_ipv4) = target_ip else {
            warn!("IPv6 address ARP is not supported: {}", target_ip);
            return Err(NetDeviceError::InvalidParam);
        };
        let Some(ip) = self.ip else {
            warn!("cannot request ARP for {target_ipv4}: ethernet IPv4 is not configured");
            return Err(NetDeviceError::InvalidParam);
        };
        info!("{}: requesting ARP for {}", self.name, target_ipv4);

        let arp_repr = ArpRepr::EthernetIpv4 {
            operation: ArpOperation::Request,
            source_hardware_addr: self.hardware_address(),
            source_protocol_addr: ip.address(),
            target_hardware_addr: EMPTY_MAC,
            target_protocol_addr: target_ipv4,
        };

        match Self::send_to(
            &mut *self.inner,
            EthernetAddress::BROADCAST,
            arp_repr.buffer_len(),
            |buf| arp_repr.emit(&mut ArpPacket::new_unchecked(buf)),
            EthernetProtocol::Arp,
        ) {
            // ARP requests are successfully transmitted L2 frames — record
            // their length so the protocol executor can count them in TX stats.
            Ok(arp_frame_len) => self.deferred_tx_frame_lens.push(arp_frame_len),
            // A dropped request is retried after `ARP_REQUEST_RETRY`, as one
            // lost on the wire would be.
            Err(NetDeviceError::Dropped) => self.deferred_tx_drops += 1,
            Err(error) => return Err(error),
        }

        self.pending_neighbors.insert(
            target_ip,
            PendingNeighbor {
                requested_at: timestamp,
            },
        );
        Ok(())
    }

    fn process_arp(&mut self, payload: &[u8], now: Instant) {
        let Ok(repr) = ArpPacket::new_checked(payload).and_then(|packet| ArpRepr::parse(&packet))
        else {
            warn!("Dropping malformed ARP packet");
            self.deferred_rx_errors += 1;
            return;
        };

        if let ArpRepr::EthernetIpv4 {
            operation,
            source_hardware_addr,
            source_protocol_addr,
            target_hardware_addr,
            target_protocol_addr,
        } = repr
        {
            let is_unicast_mac =
                target_hardware_addr != EMPTY_MAC && !target_hardware_addr.is_broadcast();
            if is_unicast_mac && self.hardware_address() != target_hardware_addr {
                // Only process packet that are for us
                return;
            }

            if let ArpOperation::Unknown(_) = operation {
                return;
            }

            if !source_hardware_addr.is_unicast()
                || source_protocol_addr.is_broadcast()
                || source_protocol_addr.is_multicast()
                || source_protocol_addr.is_unspecified()
            {
                return;
            }
            let Some(ip) = self.ip else {
                return;
            };
            if ip.address() != target_protocol_addr {
                return;
            }

            info!(
                "{}: ARP {} -> {}",
                self.name, source_protocol_addr, source_hardware_addr
            );
            let resolved = IpAddress::Ipv4(source_protocol_addr);
            self.pending_neighbors.remove(&resolved);
            self.pending_since.remove(&resolved);
            self.neighbors.insert(
                IpAddress::Ipv4(source_protocol_addr),
                Neighbor {
                    hardware_address: source_hardware_addr,
                    expires_at: now + Self::NEIGHBOR_TTL,
                },
            );

            if let ArpOperation::Request = operation {
                let response = ArpRepr::EthernetIpv4 {
                    operation: ArpOperation::Reply,
                    source_hardware_addr: self.hardware_address(),
                    source_protocol_addr: ip.address(),
                    target_hardware_addr: source_hardware_addr,
                    target_protocol_addr: source_protocol_addr,
                };

                // Coalesce repeated probes while blocked, and bound storage
                // independently of the number of peers sending requests.
                let reply = (source_hardware_addr, response);
                if !self.pending_arp_replies.contains(&reply) {
                    if self.pending_arp_replies.len() < ETHERNET_MAX_PENDING_PACKETS {
                        self.pending_arp_replies.push_back(reply);
                    } else {
                        self.deferred_tx_drops += 1;
                    }
                }
                self.flush_arp_replies();
            }

            // Drain every entry in the pending queue and either send it (if
            // the next-hop is now resolved) or re-queue it in arrival order.
            // Peeking the head and stopping on the first mismatch would
            // permanently block packets queued behind an unresolvable
            // next-hop (e.g. a SYN to a fake IP at the head holds back a
            // SYN to the gateway behind it).
            //
            // The kept buffer is pre-sized so the drain does not have to
            // grow it through reallocations while a high-priority ARP IRQ
            // is being processed.
            let mut kept: Vec<(IpAddress, Vec<u8>)> =
                Vec::with_capacity(ETHERNET_MAX_PENDING_PACKETS);
            for _ in 0..ETHERNET_MAX_PENDING_PACKETS {
                let Ok((&next_hop, buf)) = self.pending_packets.peek() else {
                    break;
                };
                enum Action {
                    Send(EthernetAddress, Vec<u8>),
                    Refresh(Vec<u8>),
                    Keep(Vec<u8>),
                }
                let action = match self.neighbors.get(&next_hop) {
                    Some(neighbor) if neighbor.expires_at > now => {
                        Action::Send(neighbor.hardware_address, buf.to_vec())
                    }
                    Some(_) => Action::Refresh(buf.to_vec()),
                    None => Action::Keep(buf.to_vec()),
                };
                self.pending_packets
                    .dequeue()
                    .expect("peek succeeded moments ago; dequeue must succeed");

                match action {
                    Action::Send(mac, payload) => {
                        info!(
                            "{}: sending pending IPv4 packet to {} via {}",
                            self.name, next_hop, mac
                        );
                        match self.transmit_ip_to(mac, &payload) {
                            Ok(0) => {}
                            Ok(frame_len) => self.deferred_tx_frame_lens.push(frame_len),
                            Err(NetDeviceError::Again) => kept.push((next_hop, payload)),
                            Err(err) => {
                                warn!(
                                    "{}: failed to send pending packet to {}: {err:?}",
                                    self.name, next_hop
                                );
                                self.deferred_tx_errors += 1;
                            }
                        }
                    }
                    Action::Refresh(payload) => {
                        self.neighbors.remove(&next_hop);
                        if let Err(err) = self.request_arp(next_hop, now)
                            && !matches!(err, NetDeviceError::Again)
                        {
                            warn!(
                                "{}: failed to refresh ARP entry for {}: {err:?}",
                                self.name, next_hop
                            );
                            self.deferred_tx_errors += 1;
                        }
                        kept.push((next_hop, payload));
                    }
                    Action::Keep(payload) => {
                        kept.push((next_hop, payload));
                    }
                }
            }
            for (next_hop, payload) in kept {
                let Ok(dst) = self.pending_packets.enqueue(payload.len(), next_hop) else {
                    warn!(
                        "{}: pending buffer overflow while restoring queue entry to {}",
                        self.name, next_hop
                    );
                    break;
                };
                dst.copy_from_slice(&payload);
                self.note_pending(next_hop, now);
            }
        }
    }
}

impl Device for EthernetDevice {
    fn name(&self) -> &str {
        &self.name
    }

    fn recv(
        &mut self,
        interface_id: InterfaceId,
        buffer: &mut PacketBuffer<InterfaceId>,
        timestamp: Instant,
        snoop: &mut dyn FnMut(&[u8]),
    ) -> usize {
        self.flush_uplink_egress();
        // TX completions already wake the protocol executor. Retry control
        // traffic on that poll even if no new RX packet or IP send arrives.
        self.flush_arp_replies();
        loop {
            let rx_buf = match self.inner.receive() {
                Ok(buf) => buf,
                Err(err) => {
                    if !matches!(err, crate::device::NetDeviceError::Again) {
                        warn!("receive failed: {:?}", err);
                        self.deferred_rx_errors += 1;
                    }
                    return 0;
                }
            };
            trace!(
                "RECV {} bytes: {:02X?}",
                rx_buf.packet_len(),
                rx_buf.packet()
            );

            let frame_len =
                self.handle_frame(rx_buf.packet(), interface_id, buffer, timestamp, snoop);
            if frame_len > 0 {
                return frame_len;
            }
        }
    }

    fn poll_owned_rx(&mut self, timestamp: Instant) -> DeviceRxPoll {
        self.flush_arp_replies();
        self.flush_uplink_egress();
        let uplink = uplink_for(self.interface_id);
        loop {
            let frame = match self.inner.receive_owned() {
                Ok(Some(frame)) => frame,
                Ok(None) => return DeviceRxPoll::Unsupported,
                Err(NetDeviceError::Again) => return DeviceRxPoll::Idle,
                Err(err) => {
                    warn!("receive failed: {err:?}");
                    self.deferred_rx_errors += 1;
                    return DeviceRxPoll::Idle;
                }
            };
            let hardware_address = self.hardware_address();
            let accept_multicast = self.accept_multicast;
            let mut malformed = false;
            let mut side_frame = false;
            let packet_range = frame.read_with(|packet| {
                trace!("RECV {} bytes: {:02X?}", packet.len(), packet);
                let Ok(ethernet) = EthernetFrame::new_checked(packet) else {
                    malformed = true;
                    return None;
                };
                let Ok(repr) = EthernetRepr::parse(&ethernet) else {
                    malformed = true;
                    return None;
                };
                dispatch_uplink_ingress(uplink.as_deref(), packet);
                if !accepts_destination(repr.dst_addr, hardware_address, accept_multicast) {
                    return None;
                }
                match repr.ethertype {
                    EthernetProtocol::Ipv4 | EthernetProtocol::Ipv6 => {
                        let payload_len = ethernet.payload().len();
                        let payload_start = packet.len() - payload_len;
                        Some(payload_start..payload_start + payload_len)
                    }
                    _ => {
                        side_frame = true;
                        None
                    }
                }
            });
            if malformed {
                self.deferred_rx_errors += 1;
            }
            if side_frame {
                frame.read_with(|packet| self.handle_non_ip_frame(packet, timestamp));
            }
            if let Some(packet_range) = packet_range {
                let frame_len = frame.packet_len();
                return DeviceRxPoll::Packet(DeviceRxPacket::with_packet_range(
                    frame_len,
                    frame,
                    packet_range,
                ));
            }
        }
    }

    fn recv_direct(
        &mut self,
        timestamp: Instant,
        deliver: &mut dyn FnMut(&[u8]) -> bool,
        snoop: &mut dyn FnMut(&[u8]),
    ) -> Option<usize> {
        self.flush_arp_replies();
        self.flush_uplink_egress();
        let uplink = uplink_for(self.interface_id);
        loop {
            let hardware_address = self.hardware_address();
            let accept_multicast = self.accept_multicast;
            let mut side_frame = None;
            let mut malformed = false;
            let mut dropped = false;
            let result = self.inner.receive_with(&mut |packet| {
                trace!("RECV {} bytes: {:02X?}", packet.len(), packet);
                let Ok(frame) = EthernetFrame::new_checked(packet) else {
                    malformed = true;
                    return 0;
                };
                let Ok(repr) = EthernetRepr::parse(&frame) else {
                    malformed = true;
                    return 0;
                };
                dispatch_uplink_ingress(uplink.as_deref(), packet);
                if !accepts_destination(repr.dst_addr, hardware_address, accept_multicast) {
                    return 0;
                }
                match repr.ethertype {
                    EthernetProtocol::Ipv4 | EthernetProtocol::Ipv6 => {
                        snoop(frame.payload());
                        if deliver(frame.payload()) {
                            packet.len()
                        } else {
                            dropped = true;
                            0
                        }
                    }
                    _ => {
                        match ProtocolEthernetFrame::copy_from_slice(packet) {
                            Ok(frame) => side_frame = Some(frame),
                            Err(_) => malformed = true,
                        }
                        0
                    }
                }
            });
            let frame_len = match result {
                Ok(frame_len) => frame_len,
                Err(NetDeviceError::Again) => return Some(0),
                Err(err) => {
                    warn!("receive failed: {err:?}");
                    self.deferred_rx_errors += 1;
                    return Some(0);
                }
            };
            if malformed {
                self.deferred_rx_errors += 1;
            }
            if dropped {
                self.deferred_rx_drops += 1;
            }
            if let Some(frame) = side_frame {
                self.handle_non_ip_frame(frame.packet(), timestamp);
            }
            if frame_len > 0 {
                return Some(frame_len);
            }
        }
    }

    fn send(&mut self, next_hop: IpAddress, packet: &[u8], timestamp: Instant) -> usize {
        match self.try_send(next_hop, packet, timestamp) {
            Ok(frame_len) => frame_len,
            Err(NetDeviceError::Again) => {
                // This compatibility entry point cannot retain the caller's
                // packet for retry after transient queue pressure.
                self.deferred_tx_drops += 1;
                0
            }
            Err(err) => {
                warn!("{}: transmit failed: {err:?}", self.name);
                self.deferred_tx_errors += 1;
                0
            }
        }
    }

    fn try_send(
        &mut self,
        next_hop: IpAddress,
        packet: &[u8],
        timestamp: Instant,
    ) -> NetDeviceResult<usize> {
        let is_subnet_broadcast =
            self.ip.and_then(|ip| ip.broadcast()).map(IpAddress::Ipv4) == Some(next_hop);
        if next_hop.is_broadcast() || is_subnet_broadcast {
            return self.transmit_ip_to(EthernetAddress::BROADCAST, packet);
        }
        if next_hop.is_multicast() {
            let hardware_address = match next_hop {
                IpAddress::Ipv4(address) => {
                    // RFC 1112 section 6.4: retain only the low 23 address bits.
                    let octets = address.octets();
                    EthernetAddress([0x01, 0x00, 0x5e, octets[1] & 0x7f, octets[2], octets[3]])
                }
                IpAddress::Ipv6(address) => {
                    // RFC 2464 section 7: 33:33 followed by the low 32 bits.
                    let octets = address.octets();
                    EthernetAddress([0x33, 0x33, octets[12], octets[13], octets[14], octets[15]])
                }
            };
            return self.transmit_ip_to(hardware_address, packet);
        }

        let need_request = match self.neighbors.get(&next_hop) {
            Some(neighbor) if neighbor.expires_at > timestamp => {
                let hardware_address = neighbor.hardware_address;
                return self.transmit_ip_to(hardware_address, packet);
            }
            Some(_) => {
                self.neighbors.remove(&next_hop);
                true
            }
            None => self
                .pending_neighbors
                .get(&next_hop)
                .is_none_or(|pending| timestamp >= pending.requested_at + Self::ARP_REQUEST_RETRY),
        };
        if need_request {
            self.request_arp(next_hop, timestamp)?;
        }
        self.expire_stale_pending(timestamp);
        if self.pending_packets.is_full() {
            warn!(
                "{}: Pending packets buffer is full, dropping packet",
                self.name
            );
            self.deferred_tx_drops += 1;
            return Ok(0);
        }
        let Ok(dst_buffer) = self.pending_packets.enqueue(packet.len(), next_hop) else {
            warn!("Failed to enqueue packet in pending packets buffer");
            self.deferred_tx_drops += 1;
            return Ok(0);
        };
        dst_buffer.copy_from_slice(packet);
        self.note_pending(next_hop, timestamp);
        Ok(0)
    }

    fn try_forward(
        &mut self,
        next_hop: IpAddress,
        packet: &[u8],
        timestamp: Instant,
    ) -> NetDeviceResult<usize> {
        if !matches!(next_hop, IpAddress::Ipv4(_))
            || next_hop.is_broadcast()
            || next_hop.is_multicast()
            || self.ip.and_then(|ip| ip.broadcast()).map(IpAddress::Ipv4) == Some(next_hop)
        {
            return Err(NetDeviceError::InvalidParam);
        }
        if let Some(neighbor) = self
            .neighbors
            .get(&next_hop)
            .filter(|neighbor| neighbor.expires_at > timestamp)
        {
            return self.transmit_ip_to(neighbor.hardware_address, packet);
        }
        if self
            .pending_neighbors
            .get(&next_hop)
            .is_none_or(|pending| timestamp >= pending.requested_at + Self::ARP_REQUEST_RETRY)
        {
            self.request_arp(next_hop, timestamp)?;
        }
        Err(NetDeviceError::Again)
    }

    fn drain_deferred_tx(&mut self) -> Vec<usize> {
        core::mem::take(&mut self.deferred_tx_frame_lens)
    }

    fn drain_deferred_rx(&mut self) -> Vec<usize> {
        core::mem::take(&mut self.deferred_rx_frame_lens)
    }

    fn drain_deferred_tx_errors(&mut self) -> u64 {
        core::mem::take(&mut self.deferred_tx_errors)
    }

    fn drain_deferred_tx_drops(&mut self) -> u64 {
        core::mem::take(&mut self.deferred_tx_drops)
    }

    fn drain_deferred_rx_errors(&mut self) -> u64 {
        core::mem::take(&mut self.deferred_rx_errors)
    }

    fn drain_deferred_rx_drops(&mut self) -> u64 {
        core::mem::take(&mut self.deferred_rx_drops) + self.inner.drain_rx_drops()
    }

    fn set_ipv4_addr(&mut self, addr: Option<Ipv4Cidr>) {
        self.ip = addr;
        self.neighbors.clear();
        self.pending_neighbors.clear();
        self.pending_since.clear();
        self.deferred_tx_drops += self.pending_arp_replies.len() as u64;
        self.pending_arp_replies.clear();
        // The deferred TX/RX frame-length accumulators are deliberately left
        // intact. They hold L2 frames that were already successfully
        // transmitted to or received from the device before this call; those
        // are completed link-layer events. Per Linux rtnl_link_stats64,
        // interface counters are cumulative and survive routine interface
        // operations such as an IPv4 reconfiguration, so an IP context change
        // must not retract counts that the protocol executor has not drained yet.
        // Neighbor/pending state above is IP-context specific and is cleared.
    }

    fn arp_entries(&self, timestamp: Instant) -> Vec<ArpEntry> {
        self.neighbors
            .iter()
            .filter_map(|(ip_addr, neighbor)| {
                if neighbor.expires_at <= timestamp {
                    return None;
                }
                let IpAddress::Ipv4(ip_addr) = ip_addr else {
                    return None;
                };
                Some(ArpEntry {
                    ip_addr: ip_addr.octets(),
                    hw_type: 1,
                    flags: 2,
                    hw_addr: neighbor.hardware_address.0,
                    device: self.name.clone(),
                })
            })
            .collect()
    }
}

#[cfg(test)]
/// Unit tests for EthernetDevice counters: ARP, frame-length, and
/// error/drop paths.
mod ethernet_counter_tests {
    use alloc::{collections::VecDeque, sync::Arc};

    use ax_sync::RawSpinLock;
    use smoltcp::wire::{Ipv4Address, Ipv4Cidr};

    use super::*;
    use crate::device::{NetDeviceError, NetDeviceResult, TxChecksumCapabilities};

    // ── Mock protocol-port infrastructure ──────────────────────────────

    /// Minimal protocol frame port for testing EthernetDevice ARP paths.
    struct MockEthernetDriver {
        mac: [u8; 6],
        checksum_capabilities: TxChecksumCapabilities,
        /// Pre-canned frames returned by `receive()` in FIFO order.
        rx_frames: VecDeque<Vec<u8>>,
        /// Frames transmitted through `transmit()`, captured for inspection.
        tx_frames: Vec<Vec<u8>>,
        /// When set, frame publication returns an error.
        tx_alloc_fail: bool,
    }

    impl MockEthernetDriver {
        fn new(mac: [u8; 6]) -> Self {
            Self {
                mac,
                checksum_capabilities: TxChecksumCapabilities::NONE,
                rx_frames: VecDeque::new(),
                tx_frames: Vec::new(),
                tx_alloc_fail: false,
            }
        }

        fn enqueue_rx_frame(&mut self, frame: Vec<u8>) {
            self.rx_frames.push_back(frame);
        }
    }

    impl EthernetFramePort for MockEthernetDriver {
        fn device_name(&self) -> &str {
            "mock"
        }

        fn mac_address(&self) -> [u8; 6] {
            self.mac
        }

        fn checksum_capabilities(&self) -> TxChecksumCapabilities {
            self.checksum_capabilities
        }

        fn transmit(&mut self, frame: &ProtocolEthernetFrame) -> NetDeviceResult {
            if self.tx_alloc_fail {
                return Err(NetDeviceError::Again);
            }
            self.tx_frames.push(frame.packet().to_vec());
            Ok(())
        }

        fn receive(&mut self) -> NetDeviceResult<ProtocolEthernetFrame> {
            self.rx_frames
                .pop_front()
                .map(|packet| ProtocolEthernetFrame::copy_from_slice(&packet).unwrap())
                .ok_or(NetDeviceError::Again)
        }
    }

    #[derive(Default)]
    struct TxProbe {
        requests: RawSpinLock<Vec<(Vec<u8>, TxSubmitOptions)>>,
        failure: RawSpinLock<Option<NetDeviceError>>,
        rx_frames: RawSpinLock<VecDeque<Vec<u8>>>,
        blocked: RawSpinLock<bool>,
    }

    struct RecordingFramePort {
        probe: Arc<TxProbe>,
        checksum_capabilities: TxChecksumCapabilities,
    }

    impl EthernetFramePort for RecordingFramePort {
        fn device_name(&self) -> &str {
            "recording"
        }

        fn mac_address(&self) -> [u8; 6] {
            DEV_MAC
        }

        fn checksum_capabilities(&self) -> TxChecksumCapabilities {
            self.checksum_capabilities
        }

        fn transmit(&mut self, frame: &ProtocolEthernetFrame) -> NetDeviceResult {
            if *self.probe.blocked.lock_irqsave() {
                return Err(NetDeviceError::Again);
            }
            if let Some(error) = self.probe.failure.lock_irqsave().take() {
                return Err(error);
            }
            self.probe
                .requests
                .lock_irqsave()
                .push((frame.packet().to_vec(), TxSubmitOptions::default()));
            Ok(())
        }

        fn transmit_frame_with_options(
            &mut self,
            frame_len: usize,
            options: TxSubmitOptions,
            fill: &mut dyn FnMut(&mut [u8]),
        ) -> NetDeviceResult {
            if *self.probe.blocked.lock_irqsave() {
                return Err(NetDeviceError::Again);
            }
            if let Some(error) = self.probe.failure.lock_irqsave().take() {
                return Err(error);
            }
            let mut frame = vec![0u8; frame_len];
            fill(&mut frame);
            self.probe.requests.lock_irqsave().push((frame, options));
            Ok(())
        }

        fn receive(&mut self) -> NetDeviceResult<ProtocolEthernetFrame> {
            self.probe
                .rx_frames
                .lock_irqsave()
                .pop_front()
                .map(|packet| ProtocolEthernetFrame::copy_from_slice(&packet).unwrap())
                .ok_or(NetDeviceError::Again)
        }
    }

    // ── Helpers ────────────────────────────────────────────────────────

    const DEV_MAC: [u8; 6] = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF];
    const REMOTE_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
    const DEV_IP: Ipv4Address = Ipv4Address::new(10, 0, 0, 2);
    const REMOTE_IP: Ipv4Address = Ipv4Address::new(10, 0, 0, 1);

    fn device_ip_cidr() -> Ipv4Cidr {
        Ipv4Cidr::new(DEV_IP, 24)
    }

    fn make_test_device(mock: MockEthernetDriver) -> EthernetDevice {
        EthernetDevice::new(
            InterfaceId::new(2),
            "mock0".into(),
            Box::new(mock),
            Some(device_ip_cidr()),
        )
    }

    fn make_recording_device(
        checksum_capabilities: TxChecksumCapabilities,
    ) -> (EthernetDevice, Arc<TxProbe>) {
        let probe = Arc::new(TxProbe::default());
        let port = RecordingFramePort {
            probe: Arc::clone(&probe),
            checksum_capabilities,
        };
        (
            EthernetDevice::new(
                InterfaceId::new(2),
                "recording0".into(),
                Box::new(port),
                Some(device_ip_cidr()),
            ),
            probe,
        )
    }

    fn raw_tcp_packet() -> Vec<u8> {
        let mut packet = vec![0u8; 60];
        let packet_len = packet.len() as u16;
        packet[0] = 0x45;
        packet[2..4].copy_from_slice(&packet_len.to_be_bytes());
        packet[8] = 64;
        packet[9] = 6;
        packet[12..16].copy_from_slice(&DEV_IP.octets());
        packet[16..20].copy_from_slice(&REMOTE_IP.octets());
        packet[20..22].copy_from_slice(&41000u16.to_be_bytes());
        packet[22..24].copy_from_slice(&5201u16.to_be_bytes());
        packet[32] = 5 << 4;
        packet
    }

    fn enqueue_pending_packet(device: &mut EthernetDevice, packet: &[u8]) {
        device
            .pending_packets
            .enqueue(packet.len(), IpAddress::Ipv4(REMOTE_IP))
            .expect("the empty pending queue has capacity")
            .copy_from_slice(packet);
        device.note_pending(IpAddress::Ipv4(REMOTE_IP), Instant::ZERO);
    }

    fn process_remote_arp_reply(device: &mut EthernetDevice, timestamp: Instant) {
        let reply = build_arp_frame(
            ArpOperation::Reply,
            REMOTE_MAC,
            DEV_MAC,
            REMOTE_IP,
            DEV_IP,
            DEV_MAC,
        );
        device.process_arp(&reply[EthernetFrame::<&[u8]>::header_len()..], timestamp);
    }

    /// Builds a complete Ethernet frame containing an ARP packet.
    fn build_arp_frame(
        operation: ArpOperation,
        src_mac: [u8; 6],
        dst_mac: [u8; 6],
        src_ip: Ipv4Address,
        dst_ip: Ipv4Address,
        target_mac: [u8; 6],
    ) -> Vec<u8> {
        let arp_repr = ArpRepr::EthernetIpv4 {
            operation,
            source_hardware_addr: EthernetAddress(src_mac),
            source_protocol_addr: src_ip,
            target_hardware_addr: EthernetAddress(target_mac),
            target_protocol_addr: dst_ip,
        };
        let eth_repr = EthernetRepr {
            src_addr: EthernetAddress(src_mac),
            dst_addr: EthernetAddress(dst_mac),
            ethertype: EthernetProtocol::Arp,
        };

        let total_len = eth_repr.buffer_len() + arp_repr.buffer_len();
        let mut buf = alloc::vec![0u8; total_len];
        let mut frame = EthernetFrame::new_unchecked(&mut buf);
        eth_repr.emit(&mut frame);
        arp_repr.emit(&mut ArpPacket::new_unchecked(frame.payload_mut()));
        buf
    }

    fn test_packet_buffer() -> PacketBuffer<'static, InterfaceId> {
        PacketBuffer::new(vec![PacketMetadata::EMPTY; 4], vec![0u8; STANDARD_MTU * 4])
    }

    // ── ARP RX: received ARP frames are counted in drain_deferred_rx ─────

    #[test]
    fn arp_request_rx_is_counted_in_drain_deferred_rx() {
        let mut mock = MockEthernetDriver::new(DEV_MAC);
        let arp_frame = build_arp_frame(
            ArpOperation::Request,
            REMOTE_MAC,
            DEV_MAC,
            REMOTE_IP,
            DEV_IP,
            EMPTY_MAC.0,
        );
        let frame_len = arp_frame.len();
        mock.enqueue_rx_frame(arp_frame);

        let mut device = make_test_device(mock);
        let mut buffer = test_packet_buffer();
        let ts = Instant::from_millis(0);

        // recv() processes the ARP request and returns 0 (no IP packet).
        let result = device.recv(InterfaceId::new(1), &mut buffer, ts, &mut |_| {});
        assert_eq!(result, 0);

        // The ARP frame length is recorded in the async RX side-channel.
        let rx_lens = device.drain_deferred_rx();
        assert_eq!(rx_lens, &[frame_len]);

        // Second drain is empty.
        assert!(device.drain_deferred_rx().is_empty());
    }

    #[test]
    fn arp_reply_rx_is_counted_in_drain_deferred_rx() {
        let ts = Instant::from_millis(0);

        // Build a device with both a pending neighbor entry and a
        // queued ARP reply frame.
        let mut mock = MockEthernetDriver::new(DEV_MAC);
        let arp_reply = build_arp_frame(
            ArpOperation::Reply,
            REMOTE_MAC,
            DEV_MAC,
            REMOTE_IP,
            DEV_IP,
            DEV_MAC,
        );
        let frame_len = arp_reply.len();
        mock.enqueue_rx_frame(arp_reply);

        let mut device = make_test_device(mock);
        // A pending neighbor is required for process_arp() to handle the
        // reply as relevant.
        device.pending_neighbors.insert(
            IpAddress::Ipv4(REMOTE_IP),
            PendingNeighbor { requested_at: ts },
        );

        let mut buffer = test_packet_buffer();
        let result = device.recv(InterfaceId::new(1), &mut buffer, ts, &mut |_| {});
        assert_eq!(result, 0); // ARP reply is not an IP packet

        let rx_lens = device.drain_deferred_rx();
        assert_eq!(rx_lens, &[frame_len]);
    }

    // ── ARP TX: transmitted ARP frames are counted in drain_deferred_tx ──

    #[test]
    fn arp_request_tx_is_counted_in_drain_deferred_tx() {
        let mock = MockEthernetDriver::new(DEV_MAC);
        let mut device = make_test_device(mock);
        let ts = Instant::from_millis(0);

        // Sending to an unknown neighbor triggers ARP request.
        let result = device.send(IpAddress::Ipv4(REMOTE_IP), &[0u8; 64], ts);
        // Packet is queued pending ARP; send() returns 0.
        assert_eq!(result, 0);

        // The ARP request frame length should be in drain_deferred_tx.
        let tx_lens = device.drain_deferred_tx();
        assert_eq!(tx_lens.len(), 1);
        // ARP request over Ethernet: 14 (eth hdr) + 28 (ARP) = 42 bytes.
        // With ETH_ZLEN padding: max(42, 60) = 60.
        assert_eq!(tx_lens[0], 60);
    }

    #[test]
    fn arp_reply_tx_is_counted_in_drain_deferred_tx() {
        let mut mock = MockEthernetDriver::new(DEV_MAC);
        // ARP request addressed to device from remote.
        let arp_request = build_arp_frame(
            ArpOperation::Request,
            REMOTE_MAC,
            DEV_MAC,
            REMOTE_IP,
            DEV_IP,
            EMPTY_MAC.0,
        );
        mock.enqueue_rx_frame(arp_request);

        let mut device = make_test_device(mock);
        let mut buffer = test_packet_buffer();
        let ts = Instant::from_millis(0);

        // recv() processes the ARP request, which triggers an ARP reply.
        let result = device.recv(InterfaceId::new(1), &mut buffer, ts, &mut |_| {});
        assert_eq!(result, 0);

        // Both the ARP request RX and ARP reply TX should be counted.
        let rx_lens = device.drain_deferred_rx();
        assert_eq!(rx_lens.len(), 1); // ARP request RX

        let tx_lens = device.drain_deferred_tx();
        assert_eq!(tx_lens.len(), 1); // ARP reply TX
        // ARP reply over Ethernet: 14 (eth hdr) + 28 (ARP) = 42 → padded to 60.
        assert_eq!(tx_lens[0], 60);
    }

    #[test]
    fn arp_reply_survives_tx_backpressure_and_precedes_bulk_ip() {
        let (mut device, probe) = make_recording_device(TxChecksumCapabilities::NONE);
        probe.rx_frames.lock_irqsave().push_back(build_arp_frame(
            ArpOperation::Request,
            REMOTE_MAC,
            DEV_MAC,
            REMOTE_IP,
            DEV_IP,
            EMPTY_MAC.0,
        ));
        *probe.failure.lock_irqsave() = Some(NetDeviceError::Again);
        device.recv(
            InterfaceId::new(1),
            &mut test_packet_buffer(),
            Instant::ZERO,
            &mut |_| {},
        );

        let packet = raw_tcp_packet();
        device
            .try_send(IpAddress::Ipv4(REMOTE_IP), &packet, Instant::ZERO)
            .unwrap();

        let requests = probe.requests.lock_irqsave();
        assert_eq!(requests.len(), 2, "queue pressure lost the ARP reply");
        let reply = EthernetFrame::new_checked(&requests[0].0).unwrap();
        assert_eq!(reply.ethertype(), EthernetProtocol::Arp);
        assert_eq!(reply.dst_addr(), EthernetAddress(REMOTE_MAC));
        assert_eq!(
            ArpRepr::parse(&ArpPacket::new_checked(reply.payload()).unwrap()).unwrap(),
            ArpRepr::EthernetIpv4 {
                operation: ArpOperation::Reply,
                source_hardware_addr: EthernetAddress(DEV_MAC),
                source_protocol_addr: DEV_IP,
                target_hardware_addr: EthernetAddress(REMOTE_MAC),
                target_protocol_addr: REMOTE_IP,
            }
        );
        assert_eq!(requests[0].1.notify, TxNotify::Immediate);
        assert_eq!(&requests[1].0[14..], &packet);
        drop(requests);
        assert_eq!(device.drain_deferred_tx(), vec![ETH_ZLEN]);
        assert_eq!(device.drain_deferred_tx_drops(), 0);
    }

    #[test]
    fn arp_reply_retries_on_tx_completion_poll_without_new_rx() {
        for receive_path in 0..3 {
            let (mut device, probe) = make_recording_device(TxChecksumCapabilities::NONE);
            *probe.blocked.lock_irqsave() = true;
            for _ in 0..3 {
                probe.rx_frames.lock_irqsave().push_back(build_arp_frame(
                    ArpOperation::Request,
                    REMOTE_MAC,
                    DEV_MAC,
                    REMOTE_IP,
                    DEV_IP,
                    EMPTY_MAC.0,
                ));
            }
            let mut buffer = test_packet_buffer();
            device.recv(InterfaceId::new(1), &mut buffer, Instant::ZERO, &mut |_| {});
            *probe.blocked.lock_irqsave() = false;

            match receive_path {
                0 => {
                    device.recv(InterfaceId::new(1), &mut buffer, Instant::ZERO, &mut |_| {});
                }
                1 => {
                    let _ = device.poll_owned_rx(Instant::ZERO);
                }
                _ => {
                    let _ = device.recv_direct(Instant::ZERO, &mut |_| false, &mut |_| {});
                }
            }

            let requests = probe.requests.lock_irqsave();
            assert_eq!(
                requests.len(),
                1,
                "poll path {receive_path} lost or duplicated the reply"
            );
            let frame = EthernetFrame::new_checked(&requests[0].0).unwrap();
            assert_eq!(frame.ethertype(), EthernetProtocol::Arp);
            assert_eq!(frame.dst_addr(), EthernetAddress(REMOTE_MAC));
            drop(requests);
            assert_eq!(device.drain_deferred_tx(), vec![ETH_ZLEN]);
            assert_eq!(device.drain_deferred_tx_drops(), 0);
        }
    }

    #[test]
    fn pending_arp_replies_are_bounded_and_cancelled_on_address_change() {
        let (mut device, probe) = make_recording_device(TxChecksumCapabilities::NONE);
        *probe.blocked.lock_irqsave() = true;
        for index in 0..=ETHERNET_MAX_PENDING_PACKETS {
            probe.rx_frames.lock_irqsave().push_back(build_arp_frame(
                ArpOperation::Request,
                REMOTE_MAC,
                DEV_MAC,
                Ipv4Address::from((0x0a00_0101 + index as u32).to_be_bytes()),
                DEV_IP,
                EMPTY_MAC.0,
            ));
        }
        device.recv(
            InterfaceId::new(1),
            &mut test_packet_buffer(),
            Instant::ZERO,
            &mut |_| {},
        );
        assert_eq!(device.drain_deferred_tx_drops(), 1);
        device.set_ipv4_addr(None);
        *probe.blocked.lock_irqsave() = false;
        let _ = device.poll_owned_rx(Instant::ZERO);
        assert!(
            probe.requests.lock_irqsave().is_empty(),
            "sent replies for a removed address"
        );
        assert_eq!(
            device.drain_deferred_tx_drops(),
            ETHERNET_MAX_PENDING_PACKETS as u64
        );
    }

    #[test]
    fn pending_raw_tcp_packet_preserves_checksum_after_arp_resolution() {
        let (mut device, probe) = make_recording_device(TxChecksumCapabilities::TCP_UDP);
        let packet = raw_tcp_packet();
        enqueue_pending_packet(&mut device, &packet);

        process_remote_arp_reply(&mut device, Instant::from_millis(0));

        let requests = probe.requests.lock_irqsave();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            &requests[0].0[EthernetFrame::<&[u8]>::header_len()..],
            &packet
        );
        assert_eq!(requests[0].1.notify, TxNotify::Deferred);
        assert_eq!(requests[0].1.checksum, None);
    }

    #[test]
    fn ethernet_preserves_raw_udp_checksum_without_requesting_offload() {
        let (mut device, probe) = make_recording_device(TxChecksumCapabilities::TCP_UDP);
        for len in [32usize, 60] {
            for checksum in [0u16, 0x1234] {
                let mut packet = vec![0u8; len];
                packet[0] = 0x45;
                packet[2..4].copy_from_slice(&(len as u16).to_be_bytes());
                packet[8] = 64;
                packet[9] = 17;
                packet[12..16].copy_from_slice(&DEV_IP.octets());
                packet[16..20].copy_from_slice(&REMOTE_IP.octets());
                packet[24..26].copy_from_slice(&((len - 20) as u16).to_be_bytes());
                packet[26..28].copy_from_slice(&checksum.to_be_bytes());
                device
                    .transmit_ip_to(EthernetAddress(REMOTE_MAC), &packet)
                    .unwrap();
                let requests = probe.requests.lock_irqsave();
                let (frame, options) = requests.last().unwrap();
                assert_eq!(
                    &frame[14..14 + len],
                    &packet,
                    "Ethernet rewrote raw UDP transport bytes"
                );
                assert_eq!(
                    options.checksum, None,
                    "zero checksum is not an offload request"
                );
            }
        }
    }

    #[test]
    fn pending_packet_survives_arp_resolution_tx_backpressure() {
        let (mut device, probe) = make_recording_device(TxChecksumCapabilities::TCP_UDP);
        let packet = raw_tcp_packet();
        enqueue_pending_packet(&mut device, &packet);
        *probe.failure.lock_irqsave() = Some(NetDeviceError::Again);

        process_remote_arp_reply(&mut device, Instant::from_millis(0));

        let (&next_hop, queued) = device
            .pending_packets
            .peek()
            .expect("transient queue pressure must retain the pending packet");
        assert_eq!(next_hop, IpAddress::Ipv4(REMOTE_IP));
        assert_eq!(queued, packet);
        assert_eq!(device.drain_deferred_tx_errors(), 0);
        assert_eq!(device.drain_deferred_tx_drops(), 0);
    }

    #[test]
    fn multicast_egress_uses_the_ip_version_specific_destination_mac() {
        use smoltcp::wire::Ipv6Address;

        let destinations = [
            (
                IpAddress::Ipv4(Ipv4Address::new(224, 0, 0, 1)),
                [1, 0, 0x5e, 0, 0, 1],
            ),
            (
                IpAddress::Ipv4(Ipv4Address::new(239, 255, 18, 52)),
                [1, 0, 0x5e, 0x7f, 18, 52],
            ),
            (
                IpAddress::Ipv6(Ipv6Address::new(0xff02, 0, 0, 0, 0, 1, 0xff12, 0x3456)),
                [0x33, 0x33, 0xff, 0x12, 0x34, 0x56],
            ),
            (IpAddress::Ipv4(Ipv4Address::BROADCAST), [0xff; 6]),
            (IpAddress::Ipv4(Ipv4Address::new(10, 0, 0, 255)), [0xff; 6]),
        ];
        for (destination, expected_mac) in destinations {
            let (mut device, probe) = make_recording_device(TxChecksumCapabilities::TCP_UDP);
            let packet = match destination {
                IpAddress::Ipv4(address) => {
                    let mut packet = raw_tcp_packet();
                    packet[16..20].copy_from_slice(&address.octets());
                    packet
                }
                IpAddress::Ipv6(address) => {
                    let mut packet = vec![0u8; 40];
                    packet[0] = 0x60;
                    packet[24..40].copy_from_slice(&address.octets());
                    packet
                }
            };
            *probe.failure.lock_irqsave() = Some(NetDeviceError::Again);
            assert_eq!(
                device.try_send(destination, &packet, Instant::ZERO),
                Err(NetDeviceError::Again)
            );
            assert!(probe.requests.lock_irqsave().is_empty());
            assert!(device.pending_packets.is_empty());
            assert!(device.pending_neighbors.is_empty());
            assert!(
                device
                    .try_send(destination, &packet, Instant::ZERO)
                    .unwrap()
                    > 0
            );
            let requests = probe.requests.lock_irqsave();
            assert_eq!(requests.len(), 1);
            let frame = EthernetFrame::new_checked(&requests[0].0).unwrap();
            assert_eq!(
                frame.dst_addr(),
                EthernetAddress(expected_mac),
                "destination {destination}"
            );
            assert_eq!(&frame.payload()[..packet.len()], packet);
            assert_eq!(requests[0].1.checksum, None);
            assert_eq!(device.drain_deferred_tx_errors(), 0);
            assert_eq!(device.drain_deferred_tx_drops(), 0);
        }
    }

    #[test]
    fn unreachable_peer_releases_pending_slots_so_a_later_neighbour_can_queue() {
        let (mut device, _probe) = make_recording_device(TxChecksumCapabilities::NONE);
        let absent = IpAddress::Ipv4(Ipv4Address::new(10, 0, 2, 19));
        let neighbour = IpAddress::Ipv4(REMOTE_IP);
        let started = Instant::from_secs(0);
        let packet = raw_tcp_packet();

        // The old queue kept every unresolved packet until it reported full, so
        // one unreachable peer occupied every slot and the next send was dropped.
        for _ in 0..ETHERNET_MAX_PENDING_PACKETS {
            assert_eq!(device.try_send(absent, &packet, started), Ok(0));
        }
        assert!(device.pending_packets.is_full());
        assert_eq!(device.try_send(neighbour, &packet, started), Ok(0));
        assert_eq!(device.drain_deferred_tx_drops(), 1);

        // Once the absent hop is older than the TTL, that send frees its slots
        // and the neighbour packet is queued instead of dropped.
        let expired = started + EthernetDevice::PENDING_PACKET_TTL;
        assert_eq!(device.try_send(neighbour, &packet, expired), Ok(0));
        assert_eq!(
            device.drain_deferred_tx_drops(),
            ETHERNET_MAX_PENDING_PACKETS as u64
        );
        assert!(!device.pending_packets.is_full());
        assert_eq!(device.pending_since.get(&neighbour), Some(&expired));
        assert!(!device.pending_since.contains_key(&absent));

        // A retry of the same neighbour inside the TTL keeps the original age
        // and does not drop the packet that was just accepted.
        let still_fresh = expired + Duration::from_secs(1);
        assert_eq!(device.try_send(neighbour, &packet, still_fresh), Ok(0));
        assert_eq!(device.drain_deferred_tx_drops(), 0);
        assert_eq!(device.pending_since.get(&neighbour), Some(&expired));
    }

    #[test]
    fn arp_request_backpressure_is_returned_to_the_router() {
        let (mut device, probe) = make_recording_device(TxChecksumCapabilities::TCP_UDP);
        let packet = raw_tcp_packet();
        *probe.failure.lock_irqsave() = Some(NetDeviceError::Again);

        let result = device.try_send(IpAddress::Ipv4(REMOTE_IP), &packet, Instant::from_millis(0));

        assert_eq!(result, Err(NetDeviceError::Again));
        assert!(device.pending_packets.is_empty());
        assert_eq!(device.drain_deferred_tx_errors(), 0);
        assert_eq!(device.drain_deferred_tx_drops(), 0);
    }

    #[test]
    fn consecutive_arp_frames_accumulate_in_drain_deferred_rx() {
        let mut mock = MockEthernetDriver::new(DEV_MAC);
        let frame1 = build_arp_frame(
            ArpOperation::Request,
            REMOTE_MAC,
            DEV_MAC,
            REMOTE_IP,
            DEV_IP,
            EMPTY_MAC.0,
        );
        let frame2 = build_arp_frame(
            ArpOperation::Request,
            REMOTE_MAC,
            DEV_MAC,
            Ipv4Address::new(10, 0, 0, 3),
            DEV_IP,
            EMPTY_MAC.0,
        );
        let len1 = frame1.len();
        let len2 = frame2.len();
        mock.enqueue_rx_frame(frame1);
        mock.enqueue_rx_frame(frame2);

        let mut device = make_test_device(mock);
        let mut buffer = test_packet_buffer();
        let ts = Instant::from_millis(0);

        // First recv() call processes one ARP frame then returns 0 (no IP).
        let result = device.recv(InterfaceId::new(1), &mut buffer, ts, &mut |_| {});
        assert_eq!(result, 0);

        // Both ARP frame lengths should be accumulated.
        let rx_lens = device.drain_deferred_rx();
        assert_eq!(rx_lens, &[len1, len2]);

        // Drain clears the accumulator.
        assert!(device.drain_deferred_rx().is_empty());
    }

    // ── set_ipv4_addr preserves undrained frame length accumulators ───────

    /// Verifies that set_ipv4_addr() does NOT clear deferred TX/RX frame
    /// length accumulators. Per Linux rtnl_link_stats64, tx_packets counts
    /// frames successfully transmitted to the device, and IP reconfiguration
    /// cannot retract those events. If the protocol executor has not yet drained
    /// deferred_tx_frame_lens after a successful ARP TX, those lengths must
    /// still be available after set_ipv4_addr() so the protocol executor can count them.
    #[test]
    fn set_ipv4_addr_preserves_undrained_frame_lens() {
        let mock = MockEthernetDriver::new(DEV_MAC);
        let mut device = make_test_device(mock);
        let ts = Instant::from_millis(0);

        // Trigger an ARP request TX by sending to an unknown neighbor.
        let result = device.send(IpAddress::Ipv4(REMOTE_IP), &[0u8; 64], ts);
        assert_eq!(result, 0); // Packet is queued pending ARP

        // The ARP request frame length is in deferred_tx_frame_lens.
        let tx_lens_before = device.drain_deferred_tx();
        assert_eq!(tx_lens_before.len(), 1);
        assert_eq!(tx_lens_before[0], 60); // ARP request padded to ETH_ZLEN

        // Simulate another ARP request before the protocol executor drains.
        let result = device.send(
            IpAddress::Ipv4(Ipv4Address::new(10, 0, 0, 99)),
            &[0u8; 64],
            ts,
        );
        assert_eq!(result, 0);

        // Now there's one undrained ARP TX.
        assert_eq!(device.deferred_tx_frame_lens.len(), 1);

        // Runtime reconfigures the IPv4 address (e.g., DHCP renew).
        device.set_ipv4_addr(Some(Ipv4Cidr::new(Ipv4Address::new(10, 0, 0, 99), 24)));

        // The undrained ARP TX length must still be present so the protocol executor
        // can drain and count it. Clearing it here would permanently lose the
        // tx_packets/tx_bytes for an event that already succeeded.
        let tx_lens_after = device.drain_deferred_tx();
        assert_eq!(tx_lens_after.len(), 1);
        assert_eq!(tx_lens_after[0], 60);
    }

    // ── Non-ARP frames are counted in drain_deferred_rx ───────────────────

    /// Verifies that valid L2 frames with an unknown EtherType (not ARP, not
    /// IPv4) are counted in both drain_deferred_rx() (for rx_packets/rx_bytes)
    /// and drain_deferred_rx_drops() (for rx_dropped). Per Linux semantics,
    /// rx_packets includes all good packets received from the device, and
    /// rx_dropped is also incremented for the same frame because the protocol
    /// is unsupported by the stack.
    #[test]
    fn unknown_ethertype_frame_is_counted_in_drain_deferred_rx() {
        let mut mock = MockEthernetDriver::new(DEV_MAC);

        // Build a frame with EtherType 0x8100 (802.1Q VLAN tag), which this
        // stack does not support. The frame is well-formed and addressed to
        // the device, so it should count as a received packet.
        let eth_repr = EthernetRepr {
            src_addr: EthernetAddress(REMOTE_MAC),
            dst_addr: EthernetAddress(DEV_MAC),
            ethertype: EthernetProtocol::Unknown(0x8100),
        };
        let payload = [0xAAu8; 46]; // 14 + 46 = 60 bytes (ETH_ZLEN)
        let mut frame_buf = alloc::vec![0u8; eth_repr.buffer_len() + payload.len()];
        let mut frame = EthernetFrame::new_unchecked(&mut frame_buf);
        eth_repr.emit(&mut frame);
        frame.payload_mut().copy_from_slice(&payload);
        let frame_len = frame_buf.len();

        mock.enqueue_rx_frame(frame_buf);

        let mut device = make_test_device(mock);
        let mut buffer = test_packet_buffer();
        let ts = Instant::from_millis(0);

        // recv() processes the unknown frame and returns 0 (no IP packet).
        let result = device.recv(InterfaceId::new(1), &mut buffer, ts, &mut |_| {});
        assert_eq!(result, 0);

        // The frame length is recorded in the RX side-channel.
        let rx_lens = device.drain_deferred_rx();
        assert_eq!(rx_lens, &[frame_len]);

        // Also verify that the unsupported EtherType frame is counted as
        // rx_dropped, matching Linux behaviour for protocol-unsupported frames.
        let rx_drops = device.drain_deferred_rx_drops();
        assert_eq!(rx_drops, 1);
    }

    // ── ETH_ZLEN boundary test for send_to() wire_len ──────────────────

    /// Verifies that `send_to()` pads short frames to ETH_ZLEN (60 bytes)
    /// and returns the actual frame length for longer payloads. Covers
    /// below-ETH_ZLEN (0), at-ETH_ZLEN (46), and above-ETH_ZLEN (100).
    #[test]
    fn send_to_wire_len_respects_eth_zlen_padding() {
        let dst = EthernetAddress(REMOTE_MAC);

        // 0-byte payload: 14 + 0 = 14 → padded to 60.
        let mut mock = MockEthernetDriver::new(DEV_MAC);
        let wire_len =
            EthernetDevice::send_to(&mut mock, dst, 0, |_buf| {}, EthernetProtocol::Ipv4);
        assert_eq!(wire_len, Ok(60));

        // 46-byte payload: 14 + 46 = 60 → exactly at ETH_ZLEN, no padding needed.
        let mut mock = MockEthernetDriver::new(DEV_MAC);
        let wire_len = EthernetDevice::send_to(
            &mut mock,
            dst,
            46,
            |buf| buf.copy_from_slice(&[0xAAu8; 46]),
            EthernetProtocol::Ipv4,
        );
        assert_eq!(wire_len, Ok(60));

        // 100-byte payload: 14 + 100 = 114 → above ETH_ZLEN, no padding.
        let mut mock = MockEthernetDriver::new(DEV_MAC);
        let wire_len = EthernetDevice::send_to(
            &mut mock,
            dst,
            100,
            |buf| buf.copy_from_slice(&[0xAAu8; 100]),
            EthernetProtocol::Ipv4,
        );
        assert_eq!(wire_len, Ok(114));
    }

    // ── Integration: combined ARP + IP recv/drain cycle ────────────────

    /// Simulates one protocol-executor drain cycle: receive IP frames, drain
    /// deferred TX (ARP replies/requests), and drain deferred RX (received
    /// ARP frames). Verifies that all three counting paths produce correct
    /// byte counts in a single combined cycle.
    #[test]
    fn combined_arp_ip_recv_drain_cycle() {
        let mut mock = MockEthernetDriver::new(DEV_MAC);

        // Preload one ARP request frame addressed to the device.
        let arp_req = build_arp_frame(
            ArpOperation::Request,
            REMOTE_MAC,
            DEV_MAC,
            REMOTE_IP,
            DEV_IP,
            DEV_MAC,
        );
        mock.enqueue_rx_frame(arp_req);

        // Preload one IP frame addressed to the device.
        let eth = EthernetRepr {
            src_addr: EthernetAddress(REMOTE_MAC),
            dst_addr: EthernetAddress(DEV_MAC),
            ethertype: EthernetProtocol::Ipv4,
        };
        let ip_payload = [0x11u8; 64];
        let mut ip_frame = alloc::vec![0u8; eth.buffer_len() + ip_payload.len()];
        let mut frame = EthernetFrame::new_unchecked(&mut ip_frame);
        eth.emit(&mut frame);
        frame.payload_mut().copy_from_slice(&ip_payload);
        let expected_ip_frame_len = ip_frame.len();
        mock.enqueue_rx_frame(ip_frame);

        let mut device = make_test_device(mock);
        let mut buffer = test_packet_buffer();
        let iface = InterfaceId::new(1);

        // recv() loops internally — the ARP request is processed first
        // (returns 0, loop continues), then the IP packet is enqueued
        // and its L2 frame length is returned.
        let frame_len = device.recv(iface, &mut buffer, Instant::from_millis(0), &mut |_| {});
        assert_eq!(frame_len, expected_ip_frame_len);

        // Drain deferred RX: the received ARP request was stored.
        // RX uses the raw frame length from the driver (42 bytes); ETH_ZLEN
        // padding applies only on the TX path.
        let rx_lens = device.drain_deferred_rx();
        assert_eq!(rx_lens.len(), 1);
        assert_eq!(rx_lens[0], 42); // 14 eth hdr + 28 ARP

        // Drain deferred TX: the ARP reply that process_arp() sent.
        let tx_lens = device.drain_deferred_tx();
        assert_eq!(tx_lens.len(), 1);
        assert_eq!(tx_lens[0], 60); // 42-byte ARP reply padded to ETH_ZLEN

        // Second drain is idempotent.
        assert!(device.drain_deferred_rx().is_empty());
        assert!(device.drain_deferred_tx().is_empty());
    }

    // ── Error / drop counter tests ────────────────────────────────────

    #[test]
    fn malformed_ethernet_frame_counts_rx_errors() {
        let mut mock = MockEthernetDriver::new(DEV_MAC);
        mock.enqueue_rx_frame(alloc::vec![0xFF]); // too short for Ethernet header
        let mut device = make_test_device(mock);
        let mut buffer = test_packet_buffer();
        let ts = Instant::from_millis(0);

        let result = device.recv(InterfaceId::new(1), &mut buffer, ts, &mut |_| {});
        assert_eq!(result, 0);
        assert_eq!(device.drain_deferred_rx_errors(), 1);
        // Drain is idempotent.
        assert_eq!(device.drain_deferred_rx_errors(), 0);
    }

    #[test]
    fn malformed_arp_payload_counts_rx_errors() {
        let mut mock = MockEthernetDriver::new(DEV_MAC);
        // Build a valid Ethernet frame wrapping garbage ARP payload.
        let eth = EthernetRepr {
            src_addr: EthernetAddress(REMOTE_MAC),
            dst_addr: EthernetAddress(DEV_MAC),
            ethertype: EthernetProtocol::Arp,
        };
        let mut frame = alloc::vec![0u8; eth.buffer_len() + 16];
        let mut eth_frame = EthernetFrame::new_unchecked(&mut frame);
        eth.emit(&mut eth_frame);
        // Overwrite ARP payload with garbage that ArpRepr::parse will reject.
        eth_frame.payload_mut()[..16].fill(0xFF);
        mock.enqueue_rx_frame(frame);

        let mut device = make_test_device(mock);
        let mut buffer = test_packet_buffer();
        let ts = Instant::from_millis(0);
        let result = device.recv(InterfaceId::new(1), &mut buffer, ts, &mut |_| {});
        assert_eq!(result, 0);
        // Malformed ARP → rx_errors.  The outer Ethernet frame was valid
        // so deferred_rx_frame_lens also records it.
        assert_eq!(device.drain_deferred_rx_errors(), 1);
        assert!(!device.drain_deferred_rx().is_empty());
    }

    #[test]
    fn pending_buffer_full_counts_tx_drops() {
        let mock = MockEthernetDriver::new(DEV_MAC);
        let mut device = make_test_device(mock);
        let ts = Instant::from_millis(0);

        // Fill the pending buffer — each send to a distinct unknown
        // neighbour triggers one ARP request and enqueues the packet.
        // After N fills the buffer the next send increments tx_drops.
        let base = Ipv4Address::new(10, 0, 0, 100);
        for i in 0..crate::consts::ETHERNET_MAX_PENDING_PACKETS {
            let ip = IpAddress::Ipv4(Ipv4Address::from(u32::from(base) + i as u32));
            let result = device.send(ip, &[0u8; 64], ts);
            assert_eq!(result, 0, "packet {i} should be queued, not dropped");
            // Drain deferred TX (ARP requests) so they don't accumulate
            // and complicate assertions.
            let _ = device.drain_deferred_tx();
        }

        // Buffer is full — this send must increment tx_drops.
        let extra_ip = IpAddress::Ipv4(Ipv4Address::new(10, 0, 1, 1));
        let result = device.send(extra_ip, &[0u8; 64], ts);
        assert_eq!(result, 0);
        assert_eq!(device.drain_deferred_tx_drops(), 1);
        assert_eq!(device.drain_deferred_tx_drops(), 0);
    }

    #[test]
    fn compatibility_send_counts_transient_backpressure_as_a_drop() {
        let mut mock = MockEthernetDriver::new(DEV_MAC);
        mock.tx_alloc_fail = true;

        let mut device = make_test_device(mock);
        let ts = Instant::from_millis(0);

        // The compatibility send path cannot retain the caller's packet.
        let broadcast = IpAddress::Ipv4(Ipv4Address::BROADCAST);
        let packet = raw_tcp_packet();
        let result = device.send(broadcast, &packet, ts);
        assert_eq!(result, 0);
        assert_eq!(device.drain_deferred_tx_errors(), 0);
        assert_eq!(device.drain_deferred_tx_drops(), 1);
        assert_eq!(device.drain_deferred_tx_drops(), 0);
        // No bytes/packets were counted on failure.
        let tx_lens = device.drain_deferred_tx();
        assert!(tx_lens.is_empty());
    }
}
