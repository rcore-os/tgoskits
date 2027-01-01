use super::*;

#[test]
fn one_receive_notification_survives_short_reads_and_socket_backpressure() {
    let payload: Vec<_> = (0..8192).map(|i| (i % 251) as u8).collect();
    let mut output = Vec::new();
    let mut remaining = payload.len();
    // No second device event. First the socket has room for only part of
    // one packet, then the application consumes some data and wakes us.
    for (free, expected) in [(1000, 7192), (0, 7192), (8192, 0)] {
        remaining = drain_payload(remaining, free, |limit| {
            assert!(limit > 0 && limit <= VSOCK_RX_TMPBUF_SIZE);
            let start = output.len();
            let count = limit.min(731);
            output.extend_from_slice(&payload[start..start + count]);
            Ok(count)
        })
        .unwrap();
        assert_eq!(remaining, expected);
    }
    assert_eq!(output, payload);
}
