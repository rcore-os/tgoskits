//! Exercise the common GRO/TSO classifier with actual stack output.
#![cfg(all(
    feature = "offload",
    feature = "metrics",
    feature = "raw",
    feature = "ipv4",
    feature = "ipv6"
))]
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use ax_net::{Config, Kind, Stack};

#[test]
fn aggregation_preserves_tcp_stream_and_raw_wire_images() {
    for local in [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ] {
        for observe in [false, true] {
            let mut stack = Stack::new(Config::default());
            let listener = stack.open(Kind::Tcp, local.is_ipv6()).unwrap();
            let addr = stack.bind(listener, SocketAddr::new(local, 8080)).unwrap();
            stack.listen(listener, 1).unwrap();
            let client = stack.open(Kind::Tcp, local.is_ipv6()).unwrap();
            stack.connect(client, local, addr).unwrap();
            for _ in 0..8 {
                let Some(packet) = stack.pop_packet() else {
                    break;
                };
                stack.ingress(&packet).unwrap();
            }
            let child = stack.accept(listener).unwrap();
            let mut options = *stack.options(client).unwrap();
            options.nodelay = true;
            stack.set_options(client, options).unwrap();
            let raw = observe.then(|| stack.open(Kind::Raw(6), local.is_ipv6()).unwrap());
            let data: Vec<_> = (0..2049).map(|i| i as u8).collect();
            assert_eq!(stack.send(client, &data, local, None).unwrap(), data.len());
            let first = stack.pop_packet().unwrap();
            let last = stack.pop_packet().unwrap();
            let mut corrupt = last.clone();
            *corrupt.last_mut().unwrap() ^= 1;
            assert!(ax_net_buffer::tcp::batch(&[&first, &corrupt], 8192).is_none());
            assert!(ax_net_buffer::tcp::batch(&[&first, &last], first.len()).is_none());
            if !observe {
                // An invalid packet cannot poison the following valid run.
                assert_eq!(stack.ingress_batch(1, &[&corrupt, &first, &last]), 2);
                assert_eq!(stack.metrics().gro_batches, 1);
                assert_eq!(stack.metrics().gro_packets, 2);
            } else {
                assert_eq!(stack.ingress_batch(1, &[&first, &last]), 2);
                assert_eq!(stack.metrics().gro_batches, 0);
            }
            if let Some(raw) = raw {
                for wire in [first, last] {
                    let mut buf = vec![0; wire.len() + 1];
                    let len = stack.peek(raw, &mut buf).unwrap().len;
                    let start = if local.is_ipv6() { 40 } else { 0 };
                    assert_eq!(buf[..len], wire[start..]);
                    stack.consume(raw, len).unwrap();
                }
            }
            let mut received = vec![0; data.len()];
            assert_eq!(stack.peek(child, &mut received).unwrap().len, data.len());
            assert_eq!(received, data);
        }
    }
}
