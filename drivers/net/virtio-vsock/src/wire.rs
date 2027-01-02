//! VirtIO 1.2 socket wire format (section 5.10).

use rdif_vsock::{VsockAddr, VsockConnId};
pub(super) use virtio_spec::vsock::Op;
use virtio_spec::{
    le16, le32, le64,
    vsock::{Hdr, ShutdownF, Type},
};
use zerocopy::{FromBytes, IntoBytes};

pub(super) const HEADER_LEN: usize = size_of::<Hdr>();
pub(super) const EVENT_LEN: usize = size_of::<virtio_spec::vsock::Event>();
pub(super) const STREAM: u16 = Type::Stream as u16;
pub(super) const SHUTDOWN_RECEIVE: u32 = ShutdownF::RECEIVE.bits().to_ne();
pub(super) const SHUTDOWN_SEND: u32 = ShutdownF::SEND.bits().to_ne();
pub(super) const SHUTDOWN_BOTH: u32 = SHUTDOWN_RECEIVE | SHUTDOWN_SEND;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Credit {
    pub allocation: u32,
    pub forwarded: u32,
}

/// Packet metadata in host byte order. The tuple is always guest-relative.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Packet {
    pub id: VsockConnId,
    pub op: Op,
    pub kind: u16,
    pub flags: u32,
    pub credit: Credit,
}

impl Packet {
    pub fn stream(id: VsockConnId, op: Op, flags: u32, credit: Credit) -> Self {
        Self {
            id,
            op,
            kind: STREAM,
            flags,
            credit,
        }
    }

    pub fn encode(self, guest_cid: u64, payload: &[u8], dest: &mut [u8]) {
        let header = Hdr {
            src_cid: le64::from_ne(guest_cid),
            dst_cid: le64::from_ne(self.id.peer_addr.cid),
            src_port: le32::from_ne(self.id.local_port),
            dst_port: le32::from_ne(self.id.peer_addr.port),
            len: le32::from_ne(payload.len() as u32),
            type_: le16::from_ne(self.kind),
            op: le16::from_ne(self.op.into()),
            flags: le32::from_ne(self.flags),
            buf_alloc: le32::from_ne(self.credit.allocation),
            fwd_cnt: le32::from_ne(self.credit.forwarded),
        };
        let (encoded_header, encoded_payload) = dest.split_at_mut(HEADER_LEN);
        encoded_header.copy_from_slice(header.as_bytes());
        encoded_payload.copy_from_slice(payload);
    }

    pub fn decode(guest_cid: u64, data: &[u8]) -> Option<(Self, &[u8])> {
        let (header, body) = Hdr::read_from_prefix(data).ok()?;
        let id = VsockConnId {
            peer_addr: VsockAddr {
                cid: header.src_cid.to_ne(),
                port: header.src_port.to_ne(),
            },
            local_port: header.dst_port.to_ne(),
        };
        if header.dst_cid.to_ne() != guest_cid || !valid_id(id) {
            return None;
        }
        let body = body.get(..header.len.to_ne() as usize)?;
        let packet = Self {
            id,
            op: Op::try_from(header.op.to_ne()).unwrap_or(Op::Invalid),
            kind: header.type_.to_ne(),
            flags: header.flags.to_ne(),
            credit: Credit {
                allocation: header.buf_alloc.to_ne(),
                forwarded: header.fwd_cnt.to_ne(),
            },
        };
        Some((packet, body))
    }

    pub fn reset(self, credit: Credit) -> Self {
        Self {
            op: Op::Rst,
            flags: 0,
            credit,
            ..self
        }
    }
}

pub(super) fn valid_id(id: VsockConnId) -> bool {
    id.peer_addr.cid < u64::from(u32::MAX) && id.peer_addr.port != 0 && id.local_port != 0
}
