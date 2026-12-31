use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::{EnqueueError, Error, R, Stack, wire};

// Keep the snapshot and its per-shard aggregation in sync.
macro_rules! counters {
    ($($name:ident),+ $(,)?) => {
        /// Dual-stack TCP and IPv4 IP, ICMP and UDP counters in Linux SNMP units.
        #[derive(Clone, Debug, Default)]
        pub struct SnmpStats {
            $(pub $name: u64,)+
            /// Sparse ICMP histogram. Bit 8 distinguishes output from input.
            pub icmp_types:BTreeMap<u16,u64>,
        }

        impl core::ops::AddAssign for SnmpStats {
            fn add_assign(&mut self, other: Self) {
                $(self.$name = self.$name.saturating_add(other.$name);)+
                for (kind,count) in other.icmp_types {
                    let total=self.icmp_types.entry(kind).or_default();
                    *total=total.saturating_add(count);
                }
            }
        }
    }
}

counters!(
    ip_in_receives,
    ip_in_hdr_errors,
    ip_in_addr_errors,
    ip_forw_datagrams,
    ip_in_unknown_protos,
    ip_in_discards,
    ip_in_delivers,
    ip_out_requests,
    ip_out_discards,
    ip_out_no_routes,
    ip_reasm_timeout,
    ip_reasm_reqds,
    ip_reasm_oks,
    ip_reasm_fails,
    ip_frag_oks,
    ip_frag_fails,
    ip_frag_creates,
    ip_out_transmits,
    icmp_in_msgs,
    icmp_in_errors,
    icmp_in_csum_errors,
    icmp_out_msgs,
    icmp_out_errors,
    icmp_out_rate_limit_global,
    icmp_out_rate_limit_host,
    tcp_active_opens,
    tcp_passive_opens,
    tcp_attempt_fails,
    tcp_estab_resets,
    tcp_curr_estab,
    tcp_in_segs,
    tcp_out_segs,
    tcp_retrans_segs,
    tcp_in_errs,
    tcp_out_rsts,
    tcp_in_csum_errors,
    udp_in_datagrams,
    udp_no_ports,
    udp_in_errors,
    udp_out_datagrams,
    udp_rcvbuf_errors,
    udp_sndbuf_errors,
    udp_in_csum_errors,
    udp_ignored_multi,
    udp_mem_errors,
);

impl SnmpStats {
    pub(super) fn udp_drop(&mut self, error: EnqueueError) {
        match error {
            EnqueueError::Full => self.udp_rcvbuf_errors += 1,
            EnqueueError::Memory => self.udp_mem_errors += 1,
        }
        self.udp_in_errors += 1;
    }

    #[cfg(feature = "tcp")]
    pub(super) fn closed(&mut self, state: super::tcp::State) {
        use super::tcp::State::*;
        match state {
            SynSent | SynReceived => self.tcp_attempt_fails += 1,
            Established | CloseWait => self.tcp_estab_resets += 1,
            _ => {}
        }
    }
}

impl Stack {
    /// Snapshot this engine. Only established and close-wait sockets count as current.
    pub fn snmp_stats(&self) -> SnmpStats {
        SnmpStats {
            #[cfg(feature = "tcp")]
            tcp_curr_estab: self.sockets.values().filter(|s| s.tcp.active()).count() as u64,
            tcp_retrans_segs: self.metrics.retransmits,
            ..self.snmp.clone()
        }
    }
}

/// Shared by the UDP recipients of one broadcast or multicast datagram.
/// Packet validation and the no-listener decision belong to the datagram.
/// Socket queue failures, in contrast, are charged at each failed admission.
pub struct UdpFanout {
    first: AtomicBool,
    matched: AtomicBool,
    remaining: AtomicUsize,
}

impl UdpFanout {
    /// Count only UDP deliveries. A raw observer is never a UDP recipient.
    pub fn new(copies: usize) -> Self {
        Self {
            first: AtomicBool::new(true),
            matched: AtomicBool::new(false),
            remaining: AtomicUsize::new(copies),
        }
    }

    /// A worker queue discarded one copy before UDP could look up the socket.
    /// Do not infer the absence of a listener from incomplete delivery.
    pub fn skip(&self) {
        self.finish(true);
    }

    fn finish(&self, matched: bool) -> bool {
        if matched {
            self.matched.store(true, Ordering::Relaxed);
        }
        // Each owner publishes its lookup result to the last participant.
        self.remaining.fetch_sub(1, Ordering::AcqRel) == 1 && !self.matched.load(Ordering::Acquire)
    }
}

impl Stack {
    /// Account for an IPv4 packet rejected by the namespace before flow lookup.
    pub fn record_ipv4_rejection(&mut self, header_error: bool) {
        self.snmp.ip_in_receives += 1;
        if header_error {
            self.snmp.ip_in_hdr_errors += 1;
        } else {
            self.snmp.ip_in_addr_errors += 1;
        }
    }

    /// The caller could not select an IPv4 route for a local transmission.
    pub fn record_ipv4_no_route(&mut self) {
        self.snmp.ip_out_no_routes += 1;
    }

    /// An IPv4 datagram could not be admitted to the protocol input queue.
    pub fn record_ipv4_discard(&mut self) {
        self.snmp.ip_in_receives += 1;
        self.snmp.ip_in_discards += 1;
    }

    /// Deliver one copy of a complete UDP multicast or broadcast packet.
    pub fn ingress_fanout(&mut self, interface: u32, packet: &[u8], fanout: &UdpFanout) -> R<()> {
        let first = fanout.first.swap(false, Ordering::Relaxed);
        let v4 = packet.first().is_some_and(|b| b >> 4 == 4);
        let result = (|| {
            let f = wire::parse(packet).inspect_err(|_| {
                if first && v4 {
                    self.record_ipv4_rejection(true);
                }
            })?;
            if f.src.is_multicast()
                || f.dst.is_unspecified()
                || f.proto != 17
                || f.fragment.is_some()
            {
                if first && v4 {
                    self.record_ipv4_rejection(false);
                }
                return Err(Error::Invalid);
            }
            if first && v4 {
                self.snmp.ip_in_receives += 1;
                self.snmp.ip_in_delivers += 1;
            }
            let raw = self.notify_raw(interface, f);
            self.input_udp(interface, f, true, raw, first)
        })();
        if fanout.finish(result != Ok(false)) && v4 {
            self.snmp.udp_ignored_multi += 1;
        }
        if first {
            self.metrics.rx_packets += 1;
            self.metrics.rx_bytes += packet.len() as u64;
            self.metrics.rejected += u64::from(result.is_err());
        }
        result.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Kind, Socket};

    #[test]
    fn failed_datagram_reservation_never_consumes_socket_capacity() {
        let mut socket = Socket::new(Kind::Udp, false);
        let mut stats = SnmpStats::default();
        // Capacity overflow forces a real TryReserveError without exhausting
        // the host allocator or changing allocation policy for other tests.
        stats.udp_drop(socket.reserve_datagram(usize::MAX).unwrap_err());
        assert_eq!(
            (
                stats.udp_in_errors,
                stats.udp_mem_errors,
                stats.udp_rcvbuf_errors
            ),
            (1, 1, 0)
        );
        assert!(socket.packets.is_empty());
        assert_eq!(socket.bytes, 0);
        assert!(socket.reserve_datagram(64).is_ok());
    }
}
