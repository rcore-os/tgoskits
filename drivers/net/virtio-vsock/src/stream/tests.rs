use zerocopy::IntoBytes;

use super::*;

const ID: Id = Id {
    peer_addr: VsockAddr { cid: 2, port: 41 },
    local_port: 42,
};

fn peer(op: Op, flags: u32, allocation: u32, forwarded: u32, bytes: &[u8]) -> alloc::vec::Vec<u8> {
    let header = Hdr {
        src_cid: ID.peer_addr.cid.into(),
        src_port: ID.peer_addr.port.into(),
        dst_cid: 17u64.into(),
        dst_port: ID.local_port.into(),
        op: u16::from(op).into(),
        flags: flags.into(),
        type_: u16::from(Type::Stream).into(),
        buf_alloc: allocation.into(),
        fwd_cnt: forwarded.into(),
        len: (bytes.len() as u32).into(),
    };
    [header.as_bytes(), bytes].concat()
}

fn control(streams: &mut Streams) -> Op {
    Op::try_from(streams.next_control().unwrap().op.to_ne()).unwrap()
}

#[test]
fn handshake_distinguishes_reset_from_out_of_sequence_reply() {
    let mut streams = Streams::new(17);
    streams.connect(ID).unwrap();
    assert_eq!(control(&mut streams), Op::Request);
    assert_eq!(
        streams.receive(&peer(Op::Invalid, 0, 0, 0, &[])),
        Event::Consumed
    );
    assert_eq!(
        streams.receive(&peer(Op::Rst, 0, 0, 0, &[])),
        Event::ConnectReset(ID)
    );
    assert!(streams.next_control().is_none());

    streams.connect(ID).unwrap();
    assert_eq!(control(&mut streams), Op::Request);
    assert_eq!(
        streams.receive(&peer(Op::CreditUpdate, 0, 8, 0, &[])),
        Event::ConnectProtocolError(ID)
    );
    assert_eq!(control(&mut streams), Op::Rst);
    assert!(matches!(
        streams.capacity(ID, DEPTH),
        Err(Error::NotConnected)
    ));
}

#[test]
fn write_readiness_requires_both_queue_space_and_wrapping_peer_credit() {
    let mut streams = Streams::new(17);
    streams.connect(ID).unwrap();
    assert_eq!(control(&mut streams), Op::Request);
    assert_eq!(streams.capacity(ID, DEPTH).unwrap(), 0);
    let ack = peer(Op::Response, 0, 8, 0, &[]);
    assert_eq!(streams.receive(&ack), Event::Connected(ID));
    assert_eq!(streams.capacity(ID, 1).unwrap(), 0);
    assert_eq!(streams.pending(1), None);
    assert_eq!(streams.pending(2), Some(Event::CreditUpdate(ID)));
    assert_eq!(streams.capacity(ID, 2).unwrap(), 8);
    streams.sent(ID, 8);
    assert_eq!(streams.capacity(ID, 2).unwrap(), 0);
    assert_eq!(streams.capacity(ID, 2).unwrap(), 0);
    assert_eq!(control(&mut streams), Op::CreditRequest);
    assert!(streams.next_control().is_none());
    let shrunk = peer(Op::CreditUpdate, 0, 3, 4, &[]);
    assert_eq!(streams.receive(&shrunk), Event::CreditUpdate(ID));
    assert_eq!(streams.capacity(ID, DEPTH).unwrap(), 0);

    // After 2^32 bytes in a long-lived stream, four bytes remain in flight.
    streams.connections.get_mut(&ID).unwrap().sent = 2;
    let wrap = peer(Op::CreditUpdate, 0, 10, u32::MAX - 1, &[]);
    assert_eq!(streams.receive(&wrap), Event::CreditUpdate(ID));
    assert_eq!(streams.capacity(ID, DEPTH).unwrap(), 6);
    streams.close(ID, false).unwrap();
    assert_eq!(control(&mut streams), Op::Shutdown);
    assert!(matches!(streams.capacity(ID, 2), Err(Error::NotConnected)));
}

#[test]
fn peer_shutdown_preserves_queued_bytes_and_distinguishes_the_two_directions() {
    let mut streams = Streams::new(17);
    streams.listen(ID.local_port).unwrap();
    let request = peer(Op::Request, 0, 32, 0, &[]);
    assert_eq!(streams.receive(&request), Event::ConnectionRequest(ID));
    assert_eq!(control(&mut streams), Op::Response);
    streams.unlisten(ID.local_port);
    let data = peer(Op::Rw, 0, 32, 0, b"hello");
    assert_eq!(streams.receive(&data), Event::Received(ID, 5));
    assert_eq!(
        streams.receive(&peer(Op::Shutdown, NO_TX, 32, 0, &[])),
        Event::Shutdown {
            connection: ID,
            receive: false,
            send: true
        }
    );
    assert_eq!(streams.capacity(ID, DEPTH).unwrap(), 32);
    let mut dst = [0; 5];
    assert_eq!(streams.recv(ID, &mut dst[..2]).unwrap(), 2);
    let credit = streams.next_control().unwrap();
    assert_eq!(credit.fwd_cnt.to_ne(), 2);
    assert_eq!(
        streams.receive(&peer(Op::Shutdown, NO_RX, 32, 0, &[])),
        Event::Disconnected(ID)
    );
    assert_eq!(control(&mut streams), Op::Rst);
    assert_eq!(streams.available(ID).unwrap(), 3);
    assert_eq!(streams.recv(ID, &mut dst[2..]).unwrap(), 3);
    assert_eq!(&dst, b"hello");
    assert!(matches!(streams.available(ID), Err(Error::NotConnected)));
    assert_eq!(
        streams.receive(&peer(Op::Rst, 0, 0, 0, &[])),
        Event::Consumed
    );
    assert!(streams.next_control().is_none());
    assert_eq!(streams.receive(&request), Event::Consumed);
    assert_eq!(control(&mut streams), Op::Rst);
}
