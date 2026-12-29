use super::Stack;

// Keep the snapshot and its per-shard aggregation in sync.
macro_rules! counters {
    ($($name:ident),+ $(,)?) => {
        /// TCP (both families) and IPv4 UDP counters in Linux SNMP units.
        #[derive(Clone, Copy, Debug, Default)]
        pub struct SnmpStats {
            $(pub $name: u64,)+
        }

        impl core::ops::AddAssign for SnmpStats {
            fn add_assign(&mut self, other: Self) {
                $(self.$name = self.$name.saturating_add(other.$name);)+
            }
        }
    }
}

counters!(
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
    pub(super) fn udp_drop(&mut self) {
        self.udp_rcvbuf_errors += 1;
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
            ..self.snmp
        }
    }
}
