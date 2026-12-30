use rdif_eth::{
    RxChecksum, RxHash, RxMetadata, TxChecksumOffload, TxNetworkProtocol, TxTransportProtocol,
};

pub const DESC_OWN: u32 = 1 << 31;
pub const RING_END: u32 = 1 << 30;
pub const FIRST_FRAG: u32 = 1 << 29;
pub const LAST_FRAG: u32 = 1 << 28;

const TX_TRANSPORT_OFFSET_SHIFT: u32 = 18;
const TX_TRANSPORT_OFFSET_MAX: u16 = 0x03ff;
const TX_IPV6_CHECKSUM: u32 = 1 << 28;
const TX_IPV4_CHECKSUM: u32 = 1 << 29;
const TX_TCP_CHECKSUM: u32 = 1 << 30;
const TX_UDP_CHECKSUM: u32 = 1 << 31;

pub const RX_RES: u32 = 1 << 21;
pub const RX_RUNT: u32 = 1 << 20;
pub const RX_CRC: u32 = 1 << 19;

const RX_PACKET_LEN_MASK: u32 = 0x3fff;
const ETH_FCS_LEN: usize = 4;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TxDesc {
    pub opts1: u32,
    pub opts2: u32,
    pub addr: u64,
}

impl TxDesc {
    // RTL8125 Giant Send v2 uses opts1 for the TCP offset and reuses
    // the checksum fields in opts2 for an eleven-bit MSS.
    pub fn giant_send(
        addr: u64,
        len: usize,
        ring_end: bool,
        checksum: TxChecksumOffload,
        mss: u16,
    ) -> Option<Self> {
        let offset = checksum.transport_offset;
        let (flag, min_offset) = match checksum.network {
            TxNetworkProtocol::Ipv4 => (1 << 26, 34),
            TxNetworkProtocol::Ipv6 => (1 << 25, 54),
        };
        if checksum.transport != TxTransportProtocol::Tcp
            || !(min_offset..=0x7f).contains(&offset)
            || !offset.is_multiple_of(2)
            || !(1..=0x7ff).contains(&mss)
            || len > 8192
        {
            return None;
        }
        let payload_bound = len.checked_sub(usize::from(offset) + 20)?;
        if payload_bound == 0 || payload_bound.div_ceil(usize::from(mss)) > 64 {
            return None;
        }
        let mut desc = Self::new_cpu_owned(addr, len, ring_end, None)?;
        desc.opts1 |= flag | (u32::from(offset) << TX_TRANSPORT_OFFSET_SHIFT);
        desc.opts2 = u32::from(mss) << 18;
        Some(desc)
    }

    // Like Linux tcp_v6_gso_csum_prep(), seed only the IPv6 addresses
    // and protocol. Hardware inserts the per-segment lengths. Validate
    // before touching either field so a rejected token remains retryable.
    pub fn prepare_tcp_v6(frame: &mut [u8], offset: u16) -> Option<()> {
        let tcp = usize::from(offset);
        let ip = tcp.checked_sub(40).filter(|start| *start >= 14)?;
        let body = frame.get(tcp..)?;
        let tcp_len = usize::from(*body.get(12)? >> 4) * 4;
        if frame[ip] >> 4 != 6
            || frame[ip + 6] != 6
            || usize::from(u16::from_be_bytes([frame[ip + 4], frame[ip + 5]])) != body.len()
            || !(20..body.len()).contains(&tcp_len)
            || body[16..18] != [0, 0]
        {
            return None;
        }
        let seed = !ax_net_buffer::Checksum::pseudo_header(&frame[ip + 8..tcp], 6, 0).finish();
        frame[ip + 4..ip + 6].fill(0);
        frame[tcp + 16..tcp + 18].copy_from_slice(&seed.to_be_bytes());
        Some(())
    }

    pub fn new_cpu_owned(
        addr: u64,
        len: usize,
        ring_end: bool,
        checksum: Option<TxChecksumOffload>,
    ) -> Option<Self> {
        let mut opts1 = FIRST_FRAG | LAST_FRAG | len as u32;
        if ring_end {
            opts1 |= RING_END;
        }
        let opts2 = match checksum {
            None => 0,
            Some(checksum) if checksum.transport_offset <= TX_TRANSPORT_OFFSET_MAX => {
                let network = match checksum.network {
                    TxNetworkProtocol::Ipv4 => TX_IPV4_CHECKSUM,
                    TxNetworkProtocol::Ipv6 => TX_IPV6_CHECKSUM,
                };
                let transport = match checksum.transport {
                    TxTransportProtocol::Tcp => TX_TCP_CHECKSUM,
                    TxTransportProtocol::Udp => TX_UDP_CHECKSUM,
                };
                network
                    | transport
                    | (u32::from(checksum.transport_offset) << TX_TRANSPORT_OFFSET_SHIFT)
            }
            Some(_) => return None,
        };
        Some(Self { opts1, opts2, addr })
    }

    pub fn release_to_hw(mut self) -> Self {
        self.opts1 |= DESC_OWN;
        self
    }

    pub fn len(&self) -> usize {
        (self.opts1 & RX_PACKET_LEN_MASK) as usize
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct RxDesc {
    pub opts1: u32,
    pub opts2: u32,
    pub addr: u64,
}

impl RxDesc {
    pub fn new_cpu_owned(addr: u64, len: usize, ring_end: bool) -> Self {
        let mut opts1 = len as u32;
        if ring_end {
            opts1 |= RING_END;
        }
        Self {
            opts1,
            opts2: 0,
            addr,
        }
    }

    pub fn release_to_hw(mut self) -> Self {
        self.opts1 |= DESC_OWN;
        self
    }

    pub fn has_error(&self) -> bool {
        self.opts1 & (RX_RES | RX_RUNT | RX_CRC) != 0
    }

    pub fn is_whole_packet(&self) -> bool {
        self.opts1 & (FIRST_FRAG | LAST_FRAG) == FIRST_FRAG | LAST_FRAG
    }

    pub fn packet_len(&self) -> usize {
        let len = (self.opts1 & RX_PACKET_LEN_MASK) as usize;
        len.saturating_sub(ETH_FCS_LEN)
    }
}

#[cfg(test)]
mod tests {
    use rdif_eth::{TxChecksumOffload, TxNetworkProtocol, TxTransportProtocol};

    use super::*;

    #[test]
    fn rss_receive_uses_v3_fragment_bits_and_keeps_length_and_errors() {
        let decode = |opts1| {
            RxDescV3 {
                opts1,
                ..RxDescV3::default()
            }
            .normalized()
        };
        let complete = decode(0x0300_006b);
        assert!(complete.is_whole_packet());
        assert!(!complete.has_error());
        assert_eq!(complete.packet_len(), 0x6b - ETH_FCS_LEN);
        for partial in [0x0100_006b, 0x0200_006b, 0x3000_006b] {
            assert!(!decode(partial).is_whole_packet());
        }
        assert!(decode(0x0310_006b).has_error());
    }

    #[test]
    fn giant_send_keeps_ownership_with_cpu_until_release() {
        let request = TxChecksumOffload {
            network: TxNetworkProtocol::Ipv4,
            transport: TxTransportProtocol::Tcp,
            transport_offset: 34,
        };
        let desc = TxDesc::giant_send(0x1000, 3054, true, request, 1460).unwrap();
        assert_eq!(
            desc.opts1,
            RING_END | FIRST_FRAG | LAST_FRAG | (1 << 26) | (34 << 18) | 3054
        );
        assert_eq!(desc.opts2, 1460 << 18);
        assert_eq!(desc.release_to_hw().opts1, desc.opts1 | DESC_OWN);
        assert!(
            TxDesc::giant_send(
                0x1000,
                3054,
                true,
                TxChecksumOffload {
                    network: TxNetworkProtocol::Ipv6,
                    ..request
                },
                1460
            )
            .is_none()
        );
    }

    #[test]
    fn giant_send_ipv6_uses_the_tcp_offset_and_only_the_v6_flag() {
        // Includes one VLAN tag. The offset is relative to the Ethernet header.
        let request = TxChecksumOffload {
            network: TxNetworkProtocol::Ipv6,
            transport: TxTransportProtocol::Tcp,
            transport_offset: 58,
        };
        let desc = TxDesc::giant_send(0x2000, 2958, false, request, 1440)
            .expect("TCPv6 is a Giant Send v2 transport");
        assert_eq!(
            desc.opts1,
            FIRST_FRAG | LAST_FRAG | (1 << 25) | (58 << 18) | 2958
        );
        assert_eq!(desc.opts2, 1440 << 18);
        assert_eq!(desc.addr, 0x2000);
        assert_eq!(desc.release_to_hw().opts1, desc.opts1 | DESC_OWN);
        for invalid in [
            TxChecksumOffload {
                transport_offset: 52,
                ..request
            },
            TxChecksumOffload {
                transport: TxTransportProtocol::Udp,
                ..request
            },
        ] {
            assert!(TxDesc::giant_send(0x2000, 2958, false, invalid, 1440).is_none());
        }
    }

    #[test]
    fn tcpv6_preparation_excludes_the_super_packet_length_and_preserves_rejected_frames() {
        let mut frame = [0u8; 18 + 40 + 20 + 128];
        frame[18] = 0x60;
        frame[22..24].copy_from_slice(&148u16.to_be_bytes());
        frame[24] = 6;
        frame[26..28].copy_from_slice(&[0xff, 0xfe]);
        frame[41] = 1;
        frame[57] = 2;
        frame[70] = 0x50;
        let original = frame;
        assert!(TxDesc::prepare_tcp_v6(&mut frame[..100], 58).is_none());
        assert_eq!(frame, original);
        TxDesc::prepare_tcp_v6(&mut frame, 58).unwrap();
        let mut expected = original;
        expected[22..24].fill(0);
        // Fold 0xfffe + 1 + 2 + IPPROTO_TCP, including end-around carry.
        expected[74..76].copy_from_slice(&8u16.to_be_bytes());
        assert_eq!(frame, expected);
    }

    #[test]
    fn transmit_checksum_request_uses_csum_v2_descriptor_fields() {
        let desc = TxDesc::new_cpu_owned(
            0x1000,
            1500,
            false,
            Some(TxChecksumOffload {
                network: TxNetworkProtocol::Ipv4,
                transport: TxTransportProtocol::Tcp,
                transport_offset: 34,
            }),
        )
        .expect("the checksum request must fit the descriptor");

        assert_eq!(desc.opts2, (1 << 29) | (1 << 30) | (34 << 18));
    }

    #[test]
    fn transmit_checksum_request_rejects_unrepresentable_offset() {
        assert!(
            TxDesc::new_cpu_owned(
                0x1000,
                1500,
                false,
                Some(TxChecksumOffload {
                    network: TxNetworkProtocol::Ipv6,
                    transport: TxTransportProtocol::Udp,
                    transport_offset: 0x0400,
                }),
            )
            .is_none()
        );
    }
}

/// RTL8125B extended receive descriptor. Ownership is the last dword.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct RxDescV3 {
    reserved: u64,
    hash: u32,
    header_len: u16,
    header_info: u16,
    addr: u64,
    opts2: u32,
    opts1: u32,
}

const _: () = {
    assert!(size_of::<RxDescV3>() == 32);
    assert!(core::mem::offset_of!(RxDescV3, hash) == 8);
    assert!(core::mem::offset_of!(RxDescV3, header_info) == 14);
    assert!(core::mem::offset_of!(RxDescV3, opts2) == 24);
    assert!(core::mem::offset_of!(RxDescV3, opts1) == 28);
};

impl RxDescV3 {
    fn normalized(self) -> RxDesc {
        // V3 moves FirstFrag/LastFrag to bits 25/24. Bits 29/28
        // belong to the descriptor type and must never imply a complete frame.
        let mut opts1 = self.opts1 & (DESC_OWN | RING_END | RX_PACKET_LEN_MASK);
        if self.opts1 & (1 << 25) != 0 {
            opts1 |= FIRST_FRAG;
        }
        if self.opts1 & (1 << 24) != 0 {
            opts1 |= LAST_FRAG;
        }
        if self.opts1 & ((1 << 20) | (1 << 19) | (1 << 18) | (1 << 17)) != 0 {
            opts1 |= RX_RES;
        }
        RxDesc {
            opts1,
            opts2: self.opts2,
            addr: self.addr,
        }
    }

    // r8125 rtl8125_rx_v3_csum uses DDWord4.opts2, whereas
    // rtl8125_rx_hash_v3 uses DDWord2.HeaderInfo and RSSResult.
    fn metadata(self) -> RxMetadata {
        const TCP: u32 = 1 << 28;
        const UDP: u32 = 1 << 29;
        let failure_bit = match self.opts2 & (TCP | UDP) {
            TCP => 1 << 24,
            UDP => 1 << 25,
            _ => 0,
        };
        let checksum = if failure_bit == 0 {
            RxChecksum::Unknown
        } else if self.opts2 & failure_bit != 0 {
            RxChecksum::Failed
        } else {
            RxChecksum::Passed
        };
        let hash = if self.header_info & ((1 << 10) | (1 << 12)) == 0 {
            None
        } else if self.header_info & ((1 << 9) | (1 << 13)) != 0 {
            Some(RxHash::Transport(self.hash))
        } else {
            Some(RxHash::Network(self.hash))
        };
        RxMetadata { checksum, hash }
    }
}

pub(crate) enum RxRing {
    Legacy(dma_api::CoherentArray<RxDesc>),
    Rss(dma_api::CoherentArray<RxDescV3>),
}

impl RxRing {
    pub fn base(&self) -> u64 {
        match self {
            Self::Legacy(ring) => ring.dma_addr().as_u64(),
            Self::Rss(ring) => ring.dma_addr().as_u64(),
        }
    }

    pub fn set_cpu(&mut self, index: usize, desc: RxDesc) {
        match self {
            Self::Legacy(ring) => {
                ring.set_cpu(index, desc);
            }
            Self::Rss(ring) => {
                ring.set_cpu(
                    index,
                    RxDescV3 {
                        addr: desc.addr,
                        opts1: desc.opts1,
                        ..RxDescV3::default()
                    },
                );
            }
        }
    }

    pub fn publish(&mut self, index: usize, status: u32) {
        // SAFETY: check the slot before deriving a pointer, then update
        // only the aligned OWN/status word. All other fields are immutable
        // from the release barrier until the device relinquishes ownership.
        unsafe {
            match self {
                Self::Legacy(ring) => {
                    assert!(index < ring.len());
                    core::ptr::addr_of_mut!((*ring.as_ptr().as_ptr().add(index)).opts1)
                        .write_volatile(status);
                }
                Self::Rss(ring) => {
                    assert!(index < ring.len());
                    core::ptr::addr_of_mut!((*ring.as_ptr().as_ptr().add(index)).opts1)
                        .write_volatile(status);
                }
            }
        }
    }

    /// Poll only the aligned ownership word until the DMA acquire barrier.
    pub fn status(&self, index: usize) -> Option<u32> {
        // SAFETY: both layouts place opts1 at a naturally aligned dword.
        // The coherent ring lives for the entire borrow and the index is
        // checked before forming the slot pointer. No payload is read here.
        unsafe {
            match self {
                Self::Legacy(ring) if index < ring.len() => Some(
                    core::ptr::addr_of!((*ring.as_ptr().as_ptr().add(index)).opts1).read_volatile(),
                ),
                Self::Rss(ring) if index < ring.len() => Some(
                    core::ptr::addr_of!((*ring.as_ptr().as_ptr().add(index)).opts1).read_volatile(),
                ),
                _ => None,
            }
        }
    }

    pub fn read_completion(&self, index: usize) -> Option<(RxDesc, RxMetadata)> {
        match self {
            Self::Legacy(ring) => {
                if index >= ring.len() {
                    return None;
                }
                // SAFETY: this coherent descriptor is in bounds. The queue
                // rechecks it after the acquire barrier before use.
                let desc = unsafe { ring.as_ptr().as_ptr().add(index).read_volatile() };
                Some((desc, RxMetadata::default()))
            }
            Self::Rss(ring) => {
                if index >= ring.len() {
                    return None;
                }
                // SAFETY: same bounded coherent read as the legacy ring.
                let raw = unsafe { ring.as_ptr().as_ptr().add(index).read_volatile() };
                Some((raw.normalized(), raw.metadata()))
            }
        }
    }
}
