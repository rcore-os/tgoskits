//! Replay the selected, unmodified Linux v7.4 packetdrill scenarios with a
//! virtual clock. No scripts are executed. Only the grammar used here is
//! accepted, and every emitted packet must be matched by the next observation.
#![cfg(all(feature = "tcp", feature = "ipv4"))]
use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
};

use ax_net::{Config, Kind, Outcome, Request, RequestId, SocketId, Stack};
use ax_operation::Submission;
use etherparse::{IpNumber, Ipv4Header, Ipv4HeaderSlice, TcpHeader, TcpHeaderSlice};

const LOCAL: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const PEER: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 2);
const PORT: u16 = 8021;
const REMOTE: u16 = 50000;

fn ms(t: &str) -> u64 {
    (t.trim_start_matches('+').parse::<f64>().unwrap() * 1000.0).round() as u64
}

fn options(list: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    for item in list.split(',') {
        let fields = item.split_whitespace().collect::<Vec<_>>();
        match fields.as_slice() {
            ["mss", n] => {
                bytes.extend([2, 4]);
                bytes.extend(n.parse::<u16>().unwrap().to_be_bytes());
            }
            ["nop"] => bytes.push(1),
            ["sackOK"] => bytes.extend([4, 2]),
            ["wscale", n] => bytes.extend([3, 3, n.parse().unwrap()]),
            ["TS", "val", ts, "ecr", echo] => {
                bytes.extend([8, 10]);
                for v in [ts, echo] {
                    bytes.extend(v.parse::<u32>().unwrap().to_be_bytes());
                }
            }
            _ => panic!("unsupported option {item}"),
        }
    }
    bytes
}

struct Replay {
    stack: Stack,
    fds: BTreeMap<i32, SocketId>,
    now: u64,
    local_port: u16,
    isn: Option<u32>,
    connect: Option<(RequestId, u64)>,
    nonblocking: bool,
}

impl Replay {
    fn packet(&mut self, input: bool, line: &str) {
        let (header, opts) = match line.split_once('<') {
            None => (line, Some(Vec::new())),
            Some((h, tail)) => {
                let raw = tail.strip_suffix('>').unwrap();
                (h, (raw != "...").then(|| options(raw)))
            }
        };
        let mut fields = header.split_whitespace();
        let flags = fields.next().unwrap().bytes().fold(0, |bits, flag| {
            bits | match flag {
                b'F' => 1,
                b'S' => 2,
                b'R' => 4,
                b'P' => 8,
                b'.' => 16,
                _ => panic!("unexpected TCP flags"),
            }
        });
        let range = fields.next().unwrap().strip_suffix(')').unwrap();
        let (seq, rest) = range.split_once(':').unwrap();
        let (end, len) = rest.split_once('(').unwrap();
        let seq = seq.parse::<u32>().unwrap();
        let len = len.parse::<usize>().unwrap();
        assert_eq!(seq + len as u32, end.parse::<u32>().unwrap());
        let mut ack = None;
        let mut win = None;
        while let Some(name) = fields.next() {
            let value = fields.next().unwrap();
            match name {
                "ack" => ack = Some(value.parse::<u32>().unwrap()),
                "win" => win = Some(value.parse::<u16>().unwrap()),
                _ => panic!("unsupported header {name}"),
            }
        }
        if input {
            let payload = vec![0x5a; len];
            let mut h = TcpHeader::new(REMOTE, self.local_port, seq, win.unwrap());
            h.syn = flags & 2 != 0;
            h.fin = flags & 1 != 0;
            h.rst = flags & 4 != 0;
            h.psh = flags & 8 != 0;
            h.ack = flags & 16 != 0;
            if let Some(ack) = ack {
                h.acknowledgment_number = self.isn.unwrap().wrapping_add(ack);
            }
            h.set_options_raw(&opts.unwrap()).unwrap();
            let mut ip = Ipv4Header::new(
                h.header_len() as u16 + len as u16,
                64,
                IpNumber::TCP,
                PEER.octets(),
                LOCAL.octets(),
            )
            .unwrap();
            ip.header_checksum = ip.calc_header_checksum();
            h.checksum = h.calc_checksum_ipv4(&ip, &payload).unwrap();
            let mut p = ip.to_bytes().to_vec();
            p.extend(h.to_bytes());
            p.extend(payload);
            self.stack.ingress(&p).unwrap();
        } else {
            let p = self.stack.pop_packet().expect("missing outbound packet");
            let ip = Ipv4HeaderSlice::from_slice(&p).unwrap();
            assert_eq!(ip.source_addr(), LOCAL);
            assert_eq!(ip.destination_addr(), PEER);
            let h = TcpHeaderSlice::from_slice(&p[ip.slice().len()..]).unwrap();
            let data = &p[ip.slice().len() + h.slice().len()..];
            assert_eq!(h.checksum(), h.calc_checksum_ipv4(&ip, data).unwrap());
            assert_eq!(h.source_port(), self.local_port);
            assert_eq!(h.destination_port(), REMOTE);
            assert_eq!(h.slice()[13], flags);
            assert_eq!(data.len(), len);
            if h.syn() {
                self.isn = Some(h.sequence_number());
            }
            assert_eq!(h.sequence_number().wrapping_sub(self.isn.unwrap()), seq);
            if let Some(ack) = ack {
                assert_eq!(h.acknowledgment_number(), ack);
            }
            if let Some(win) = win {
                assert_eq!(h.window_size(), win);
            }
            if let Some(opts) = opts {
                assert_eq!(&h.slice()[20..], opts);
            }
        }
    }

    fn syscall(&mut self, line: &str, until: Option<u64>) {
        let (op, result) = line.split_once(" = ").unwrap();
        let expected = result
            .split_whitespace()
            .next()
            .unwrap()
            .parse::<i32>()
            .unwrap();
        let (name, raw) = op.strip_suffix(')').unwrap().split_once('(').unwrap();
        let args = raw.split(", ").collect::<Vec<_>>();
        if name == "socket" {
            assert_eq!(raw, "..., SOCK_STREAM, IPPROTO_TCP");
            let id = self.stack.open(Kind::Tcp, false).unwrap();
            assert!(self.fds.insert(expected, id).is_none());
            return;
        }
        let fd = args[0].parse::<i32>().unwrap();
        let id = self.fds[&fd];
        let result = match name {
            "setsockopt" => {
                assert_eq!(&args[1..], ["SOL_SOCKET", "SO_REUSEADDR", "[1]", "4"]);
                let mut opts = *self.stack.options(id).unwrap();
                opts.reuse_addr = true;
                self.stack.set_options(id, opts).unwrap();
                0
            }
            "bind" => {
                self.stack
                    .bind(id, SocketAddr::new(LOCAL.into(), PORT))
                    .unwrap();
                0
            }
            "listen" => {
                self.stack.listen(id, args[1].parse().unwrap()).unwrap();
                0
            }
            "accept" => {
                let child = self.stack.accept(id).unwrap();
                assert!(self.fds.insert(expected, child).is_none());
                expected
            }
            "fcntl" => {
                assert_eq!(&args[1..], ["F_SETFL", "O_RDWR|O_NONBLOCK"]);
                self.nonblocking = true;
                0
            }
            "connect" => {
                let req = Request::Connect {
                    id,
                    src: LOCAL.into(),
                    dst: SocketAddr::new(PEER.into(), REMOTE),
                };
                let Submission::Pending(token) = self.stack.submit(req).unwrap() else {
                    panic!("handshake completed before SYN-ACK")
                };
                self.local_port = self.stack.addresses(id).unwrap().0.unwrap().port();
                if self.nonblocking {
                    assert!(line.contains("EINPROGRESS"));
                    self.connect = Some((token, u64::MAX));
                    -1
                } else {
                    self.connect = Some((token, until.unwrap()));
                    0
                }
            }
            "close" => {
                if let Some((token, _)) = self.connect.take() {
                    assert!(self.nonblocking && self.stack.cancel(token).is_some());
                }
                self.stack.close(self.fds.remove(&fd).unwrap());
                0
            }
            "shutdown" => {
                assert_eq!(args[1], "SHUT_WR");
                self.stack.shutdown(id, false, true).unwrap();
                0
            }
            "write" | "send" => {
                let n = args[2].parse().unwrap();
                self.stack
                    .send(id, &vec![0x33; n], IpAddr::V4(LOCAL), None)
                    .unwrap() as i32
            }
            "read" => {
                let n = args[2].parse().unwrap();
                let mut buf = vec![0; n];
                let meta = self.stack.peek(id, &mut buf).unwrap();
                self.stack.consume(id, meta.len).unwrap();
                meta.len as i32
            }
            _ => panic!("unsupported operation {line}"),
        };
        assert_eq!(result, expected);
    }

    fn run(script: &str) {
        let mut r = Self {
            stack: Stack::new(Config {
                socket_buffer_bytes: 15 * 1024 * 1024,
                ..Default::default()
            }),
            fds: BTreeMap::new(),
            local_port: PORT,
            now: 0,
            isn: None,
            connect: None,
            nonblocking: false,
        };
        for raw in script.lines() {
            let line = raw.trim();
            if line.is_empty()
                || line.starts_with("//")
                || matches!(line, "`./defaults.sh`" | "--mss=1000")
            {
                continue;
            }
            eprintln!("{line}");
            let (clock, event) = line.split_once(char::is_whitespace).unwrap();
            let (start, until) = clock
                .split_once("...")
                .map_or((clock, None), |(a, b)| (a, Some(ms(b))));
            let start = start.split_once('~').map_or(start, |(a, _)| a);
            if start != "*" {
                r.now = if start.starts_with('+') {
                    r.now + ms(start)
                } else {
                    ms(start)
                };
            }
            r.stack.advance(r.now, 64);
            let event = event.trim();
            if !event.starts_with('>') {
                assert!(r.stack.pop_packet().is_none(), "unexpected outbound packet");
            }
            match &event[..1] {
                "<" | ">" => r.packet(event.starts_with('<'), event[1..].trim()),
                _ => r.syscall(event, until),
            }
            r.stack.advance(r.now, 64);
            if let Some((token, deadline)) = r.connect {
                if let Some(done) = r.stack.take_completion(token) {
                    assert!(matches!(done, Ok(Outcome::Connected)));
                    assert!(r.now <= deadline);
                    r.connect = None;
                }
            }
        }
        assert!(r.connect.is_none());
        assert!(r.stack.pop_packet().is_none());
    }
}

macro_rules! scripts {
    ($($name:ident),*) => {$(
        #[test]
        fn $name() {
            Replay::run(include_str!(concat!("packetdrill/",stringify!($name),".pkt")));
        }
    )*}
}

scripts!(tcp_basic_client, tcp_close_no_rst);
#[test]
fn disorder_fin() {
    Replay::run(include_str!("packetdrill/tcp_disorder_fin_in_FIN_WAIT.pkt"));
}
// A Rust identifier cannot contain the dashes used by packetdrill.
#[test]
fn active_close() {
    Replay::run(include_str!(
        "packetdrill/tcp_close_close-local-close-then-remote-fin.pkt"
    ));
}
#[test]
fn passive_close() {
    Replay::run(include_str!(
        "packetdrill/tcp_close_close-remote-fin-then-close.pkt"
    ));
}
#[test]
fn syn_sent_close() {
    Replay::run(include_str!("packetdrill/tcp_close_close-on-syn-sent.pkt"));
}
#[test]
fn blocking_connect() {
    Replay::run(include_str!(
        "packetdrill/tcp_blocking_blocking-connect.pkt"
    ));
}
