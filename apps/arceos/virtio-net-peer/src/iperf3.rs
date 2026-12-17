//! Minimal iperf3 3.19.1-compatible TCP server/client (`arceos-compat-v1`)
//! used by the virtio-net benchmark.
//!
//! This module intentionally implements only the protocol subset exercised by a
//! single-stream IPv4 TCP test: forward or reverse, time-limited, with result
//! exchange and optional server output. The wire layout follows
//! `iperf-3.19.1/src`: 37-byte cookies, one-byte control states, and big-endian
//! length-prefixed JSON. The protocol compatibility target stays `3.19.1` for
//! interoperability, while benchmark logs identify this implementation as
//! `arceos-compat-v1`.

use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

use ax_std::os::arceos::api::{self, net::AxTcpSocketHandle};
use serde_json::{Map, Value, json};

const IPERF3_PORT: u16 = 5201;
const COOKIE_SIZE: usize = 37;
const DEFAULT_BLOCK_LEN: usize = 128 * 1024;
const MAX_BLOCK_LEN: usize = 16 * 1024 * 1024;
const MAX_JSON_LEN: usize = 64 * 1024;
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
const DATA_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const INITIAL_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const BENCHMARK_DURATION_SECONDS: u64 = 60;
const BENCHMARK_DURATION: Duration = Duration::from_secs(BENCHMARK_DURATION_SECONDS);
/// Tolerance for control/timer jitter before treating a short transfer as an
/// abnormal early exit.
const EARLY_END_TOLERANCE: Duration = Duration::from_millis(500);
const IPERF3_COMPAT_VERSION: &str = "3.19.1";
const IMPLEMENTATION_ID: &str = "arceos-compat-v1";

const TEST_START: u8 = 1;
const TEST_RUNNING: u8 = 2;
const TEST_END: u8 = 4;
const PARAM_EXCHANGE: u8 = 9;
const CREATE_STREAMS: u8 = 10;
const EXCHANGE_RESULTS: u8 = 13;
const DISPLAY_RESULTS: u8 = 14;
const ACCESS_DENIED: u8 = -1i8 as u8;
const IPERF_DONE: u8 = 16;

static COOKIE_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    Forward,
    Reverse,
}

impl Direction {
    fn as_str(self) -> &'static str {
        match self {
            Self::Forward => "forward",
            Self::Reverse => "reverse",
        }
    }
}

struct TcpSocket {
    raw: AxTcpSocketHandle,
}

pub(super) struct TcpListener {
    raw: AxTcpSocketHandle,
}

impl TcpSocket {
    fn connect(address: SocketAddr) -> io::Result<Self> {
        let raw = api::net::ax_tcp_socket();
        api::net::ax_tcp_connect(&raw, address).map_err(|error| api_io_error("connect", error))?;
        api::net::ax_tcp_set_nonblocking(&raw, true)
            .map_err(|error| api_io_error("enable nonblocking mode", error))?;
        Ok(Self { raw })
    }

    fn poll(&self) -> api::ApiResult<api::io::AxPollState> {
        api::net::ax_tcp_poll(&self.raw)
    }

    fn recv(&self, buffer: &mut [u8]) -> api::ApiResult<usize> {
        api::net::ax_tcp_recv(&self.raw, buffer)
    }

    fn send(&self, buffer: &[u8]) -> api::ApiResult<usize> {
        api::net::ax_tcp_send(&self.raw, buffer)
    }

    fn shutdown(&self) {
        let _ = api::net::ax_tcp_shutdown(&self.raw);
    }

    fn read_exact_until(&self, mut buffer: &mut [u8], deadline: Instant) -> io::Result<()> {
        while !buffer.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "iperf3 control read timed out",
                ));
            }
            if !self
                .poll()
                .map_err(|error| api_io_error("poll control socket", error))?
                .readable
            {
                thread::yield_now();
                continue;
            }
            match self.recv(buffer) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "iperf3 peer closed the connection",
                    ));
                }
                Ok(length) => buffer = &mut buffer[length..],
                Err(error) if is_would_block(&error) => thread::yield_now(),
                Err(error) => return Err(api_io_error("receive from control socket", error)),
            }
        }
        Ok(())
    }

    fn write_all_until(&self, mut buffer: &[u8], deadline: Instant) -> io::Result<()> {
        while !buffer.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "iperf3 control write timed out",
                ));
            }
            if !self
                .poll()
                .map_err(|error| api_io_error("poll control socket", error))?
                .writable
            {
                thread::yield_now();
                continue;
            }
            match self.send(buffer) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "iperf3 peer accepted zero bytes",
                    ));
                }
                Ok(length) => buffer = &buffer[length..],
                Err(error) if is_would_block(&error) => thread::yield_now(),
                Err(error) => return Err(api_io_error("send to control socket", error)),
            }
        }
        Ok(())
    }

    fn read_state(&self, deadline: Instant) -> io::Result<u8> {
        let mut state = [0u8; 1];
        self.read_exact_until(&mut state, deadline)?;
        Ok(state[0])
    }

    fn write_state(&self, state: u8) -> io::Result<()> {
        self.write_all_until(&[state], Instant::now() + CONTROL_TIMEOUT)
    }
}

impl TcpListener {
    fn bind(address: SocketAddr) -> io::Result<Self> {
        let raw = api::net::ax_tcp_socket();
        api::net::ax_tcp_bind(&raw, address)
            .map_err(|error| api_io_error("bind iperf3 listener", error))?;
        api::net::ax_tcp_listen(&raw, 128)
            .map_err(|error| api_io_error("listen for iperf3 connections", error))?;
        api::net::ax_tcp_set_nonblocking(&raw, true)
            .map_err(|error| api_io_error("enable nonblocking mode", error))?;
        Ok(Self { raw })
    }

    fn accept_until(&self, deadline: Instant) -> io::Result<TcpSocket> {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "iperf3 accept timed out",
                ));
            }
            let polled = api::net::ax_tcp_poll(&self.raw)
                .map_err(|error| api_io_error("poll iperf3 listener", error))?;
            if polled.readable {
                match api::net::ax_tcp_accept(&self.raw) {
                    Ok((raw, _peer)) => {
                        api::net::ax_tcp_set_nonblocking(&raw, true).map_err(|error| {
                            api_io_error("enable nonblocking mode on accepted socket", error)
                        })?;
                        return Ok(TcpSocket { raw });
                    }
                    Err(error) if is_would_block(&error) => {}
                    Err(error) => return Err(api_io_error("accept iperf3 connection", error)),
                }
            }
            thread::yield_now();
        }
    }
}

fn api_io_error(operation: &str, error: api::ApiError) -> io::Error {
    let kind = match error {
        api::ApiError::Net(ax_net::NetError::BrokenPipe) => io::ErrorKind::BrokenPipe,
        api::ApiError::Net(ax_net::NetError::ConnectionRefused) => io::ErrorKind::ConnectionRefused,
        api::ApiError::Net(ax_net::NetError::ConnectionReset) => io::ErrorKind::ConnectionReset,
        api::ApiError::Net(ax_net::NetError::Interrupted) => io::ErrorKind::Interrupted,
        api::ApiError::Net(ax_net::NetError::NotConnected) => io::ErrorKind::NotConnected,
        api::ApiError::Net(ax_net::NetError::TimedOut) => io::ErrorKind::TimedOut,
        api::ApiError::Net(ax_net::NetError::WouldBlock) => io::ErrorKind::WouldBlock,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, format!("iperf3 {operation}: {error}"))
}

fn is_would_block(error: &api::ApiError) -> bool {
    matches!(error, api::ApiError::Net(ax_net::NetError::WouldBlock))
}

fn now_deadline(duration: Duration) -> Instant {
    Instant::now() + duration
}

fn make_cookie(direction: Direction) -> [u8; COOKIE_SIZE] {
    let sequence = COOKIE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut cookie = [0u8; COOKIE_SIZE];
    cookie[..15].copy_from_slice(b"AXVISOR-IPERF3-");
    let sequence = format!("{sequence:016x}");
    cookie[15..31].copy_from_slice(sequence.as_bytes());
    cookie[31] = b'-';
    cookie[32] = match direction {
        Direction::Forward => b'F',
        Direction::Reverse => b'R',
    };
    cookie[33] = b'-';
    cookie[34] = b'0';
    cookie[35] = b'0';
    cookie
}

fn read_cookie(socket: &TcpSocket, deadline: Instant) -> io::Result<[u8; COOKIE_SIZE]> {
    let mut cookie = [0u8; COOKIE_SIZE];
    socket.read_exact_until(&mut cookie, deadline)?;
    Ok(cookie)
}

fn write_cookie(socket: &TcpSocket, cookie: &[u8; COOKIE_SIZE]) -> io::Result<()> {
    write_cookie_until(socket, cookie, now_deadline(CONTROL_TIMEOUT))
}

fn write_cookie_until(
    socket: &TcpSocket,
    cookie: &[u8; COOKIE_SIZE],
    deadline: Instant,
) -> io::Result<()> {
    socket.write_all_until(cookie, deadline)
}

fn read_json(socket: &TcpSocket, deadline: Instant) -> io::Result<Value> {
    let mut length = [0u8; 4];
    socket.read_exact_until(&mut length, deadline)?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_JSON_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "iperf3 JSON length is outside the supported range",
        ));
    }
    let mut payload = vec![0u8; length];
    socket.read_exact_until(&mut payload, deadline)?;
    serde_json::from_slice(&payload).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid iperf3 JSON: {error}"),
        )
    })
}

fn write_json(socket: &TcpSocket, value: &Value) -> io::Result<()> {
    let payload = serde_json::to_vec(value).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("serialize iperf3 JSON: {error}"),
        )
    })?;
    let length = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "iperf3 JSON is too large"))?;
    socket.write_all_until(&length.to_be_bytes(), now_deadline(CONTROL_TIMEOUT))?;
    socket.write_all_until(&payload, now_deadline(CONTROL_TIMEOUT))
}

struct TestParameters {
    duration: Duration,
    block_len: usize,
    reverse: bool,
    get_server_output: bool,
}

impl TestParameters {
    fn from_json(value: &Value) -> io::Result<Self> {
        if value.get("tcp").and_then(Value::as_bool) != Some(true) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "only iperf3 TCP tests are supported",
            ));
        }
        if value.get("parallel").and_then(Value::as_u64) != Some(1) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "only one iperf3 stream is supported",
            ));
        }
        if value.get("bidirectional").is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bidirectional iperf3 tests are not supported",
            ));
        }
        for key in ["num", "blockcount"] {
            if value.get(key).and_then(Value::as_u64).unwrap_or(0) != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "byte- or block-count iperf3 tests are not supported",
                ));
            }
        }
        let duration_seconds = value.get("time").and_then(Value::as_u64).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "missing iperf3 duration")
        })?;
        if !(1..=600).contains(&duration_seconds) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "iperf3 duration must be between 1 and 600 seconds",
            ));
        }
        let block_len = value
            .get("len")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_BLOCK_LEN as u64);
        let block_len = usize::try_from(block_len)
            .ok()
            .filter(|length| (1..=MAX_BLOCK_LEN).contains(length))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "iperf3 block length is outside the supported range",
                )
            })?;
        Ok(Self {
            duration: Duration::from_secs(duration_seconds),
            block_len,
            reverse: value.get("reverse").and_then(Value::as_bool) == Some(true),
            get_server_output: value
                .get("get_server_output")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                != 0,
        })
    }

    fn direction(&self) -> Direction {
        if self.reverse {
            Direction::Reverse
        } else {
            Direction::Forward
        }
    }
}

struct TransferResult {
    bytes: u64,
    elapsed: Duration,
}

pub(super) fn run_server(listener: TcpListener) -> io::Result<()> {
    loop {
        match serve_control_session(&listener) {
            Ok(()) => {}
            Err(error) => {
                println!("AXVISOR_IPERF3_SERVER_RETRY error={error}");
                thread::sleep(CONNECT_RETRY_INTERVAL);
            }
        }
    }
}

pub(super) fn create_server_listener() -> io::Result<TcpListener> {
    TcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, IPERF3_PORT)))
}

fn serve_control_session(listener: &TcpListener) -> io::Result<()> {
    let control = listener.accept_until(now_deadline(DATA_CONNECT_TIMEOUT))?;
    let control_cookie = read_cookie(&control, now_deadline(CONTROL_TIMEOUT))?;
    control.write_state(PARAM_EXCHANGE)?;
    let parameters =
        TestParameters::from_json(&read_json(&control, now_deadline(CONTROL_TIMEOUT))?)?;

    control.write_state(CREATE_STREAMS)?;
    let data = listener.accept_until(now_deadline(DATA_CONNECT_TIMEOUT))?;
    // iperf3 TCP data sockets carry only the 37-byte cookie before payload.
    let data_cookie = read_cookie(&data, now_deadline(CONTROL_TIMEOUT))?;
    if data_cookie != control_cookie {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "iperf3 data connection cookie mismatch",
        ));
    }

    // The measured window starts before TEST_START is published, so it covers
    // the client's full timer interval and an early TEST_END is unambiguous.
    let started = Instant::now();
    control.write_state(TEST_START)?;
    control.write_state(TEST_RUNNING)?;

    let transfer = match parameters.direction() {
        Direction::Forward => receive_until_test_end(&control, &data, &parameters, started)?,
        Direction::Reverse => send_until_test_end(&control, &data, &parameters, started)?,
    };

    control.write_state(EXCHANGE_RESULTS)?;
    let _client_results = read_json(&control, now_deadline(CONTROL_TIMEOUT))?;
    let server_results = result_json(
        transfer.bytes,
        transfer.elapsed,
        parameters.direction() == Direction::Reverse,
        parameters.get_server_output.then(|| {
            format!(
                "AXVISOR iperf3 server protocol=iperf3 direction={} bytes={} \
                 elapsed_seconds={:.6}\n",
                parameters.direction().as_str(),
                transfer.bytes,
                transfer.elapsed.as_secs_f64(),
            )
        }),
    );
    write_json(&control, &server_results)?;
    control.write_state(DISPLAY_RESULTS)?;
    wait_for_state(
        &control,
        IPERF_DONE,
        now_deadline(CONTROL_TIMEOUT),
        "client IPERF_DONE",
    )?;
    data.shutdown();
    control.shutdown();
    Ok(())
}

fn wait_for_state(
    control: &TcpSocket,
    expected: u8,
    deadline: Instant,
    description: &str,
) -> io::Result<u8> {
    let state = control.read_state(deadline)?;
    if state != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected {description}, received iperf3 state {state}"),
        ));
    }
    Ok(state)
}

fn receive_until_test_end(
    control: &TcpSocket,
    data: &TcpSocket,
    parameters: &TestParameters,
    started: Instant,
) -> io::Result<TransferResult> {
    let hard_deadline = started + parameters.duration + Duration::from_secs(10);
    let mut buffer = vec![0u8; parameters.block_len];
    let mut bytes = 0u64;

    loop {
        if Instant::now() >= hard_deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "iperf3 receiver did not observe TEST_END",
            ));
        }
        if control
            .poll()
            .map_err(|error| api_io_error("poll control socket", error))?
            .readable
        {
            let state = control.read_state(now_deadline(CONTROL_TIMEOUT))?;
            if state == TEST_END {
                break;
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected iperf3 state {state} while receiving"),
            ));
        }
        if data
            .poll()
            .map_err(|error| api_io_error("poll data socket", error))?
            .readable
        {
            match data.recv(&mut buffer) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "iperf3 sender closed the data connection",
                    ));
                }
                Ok(length) => bytes = bytes.saturating_add(length as u64),
                Err(error) if is_would_block(&error) => {}
                Err(error) => return Err(api_io_error("receive benchmark data", error)),
            }
            continue;
        }
        thread::yield_now();
    }

    let elapsed = started.elapsed();
    ensure_full_duration(elapsed, parameters.duration, parameters.direction())?;
    Ok(TransferResult { bytes, elapsed })
}

fn send_until_test_end(
    control: &TcpSocket,
    data: &TcpSocket,
    parameters: &TestParameters,
    started: Instant,
) -> io::Result<TransferResult> {
    let hard_deadline = started + parameters.duration + Duration::from_secs(10);
    let buffer = vec![0x5au8; parameters.block_len];
    let mut bytes = 0u64;

    loop {
        if Instant::now() >= hard_deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "iperf3 sender did not observe TEST_END",
            ));
        }
        if control
            .poll()
            .map_err(|error| api_io_error("poll control socket", error))?
            .readable
        {
            let state = control.read_state(now_deadline(CONTROL_TIMEOUT))?;
            if state == TEST_END {
                break;
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected iperf3 state {state} while sending"),
            ));
        }
        if data
            .poll()
            .map_err(|error| api_io_error("poll data socket", error))?
            .writable
        {
            match data.send(&buffer) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "iperf3 receiver accepted zero bytes",
                    ));
                }
                Ok(length) => bytes = bytes.saturating_add(length as u64),
                Err(error) if is_would_block(&error) => {}
                Err(error) => return Err(api_io_error("send benchmark data", error)),
            }
            continue;
        }
        thread::yield_now();
    }

    let elapsed = started.elapsed();
    ensure_full_duration(elapsed, parameters.duration, parameters.direction())?;
    Ok(TransferResult { bytes, elapsed })
}

pub(super) fn run_client(server_ip: Ipv4Addr) -> io::Result<()> {
    let mut forward_status = None;
    let mut reverse_status = None;

    for direction in [Direction::Forward, Direction::Reverse] {
        match run_client_direction(server_ip, direction) {
            Ok(result) => {
                let throughput_gbps = match throughput_gbps(result.bytes, result.elapsed) {
                    Ok(value) => value,
                    Err(error) => {
                        println!(
                            "AXVISOR_IPERF3_RESULT=FAIL direction={} status=1 \
                             reason=invalid_result pair=arceos-arceos error={error}",
                            direction.as_str(),
                        );
                        match direction {
                            Direction::Forward => forward_status = Some(1),
                            Direction::Reverse => reverse_status = Some(1),
                        }
                        continue;
                    }
                };
                let (sender, receiver) = match direction {
                    Direction::Forward => ("arceos-client", "arceos-server"),
                    Direction::Reverse => ("arceos-server", "arceos-client"),
                };
                let throughput = format_throughput(throughput_gbps);
                let elapsed = format_elapsed_seconds(result.elapsed);
                println!(
                    "AXVISOR_IPERF3_RESULT=PASS direction={} status=0 duration_seconds={} \
                     streams=1 throughput_gbps={} sender={sender} receiver={receiver} \
                     pair=arceos-arceos implementation={} receiver_bytes={} \
                     elapsed_seconds={elapsed}",
                    direction.as_str(),
                    BENCHMARK_DURATION_SECONDS,
                    throughput,
                    IMPLEMENTATION_ID,
                    result.bytes,
                );
                match direction {
                    Direction::Forward => forward_status = Some(0),
                    Direction::Reverse => reverse_status = Some(0),
                }
            }
            Err(error) => {
                println!(
                    "AXVISOR_IPERF3_RESULT=FAIL direction={} status=1 reason=protocol_error \
                     pair=arceos-arceos error={error}",
                    direction.as_str(),
                );
                match direction {
                    Direction::Forward => forward_status = Some(1),
                    Direction::Reverse => reverse_status = Some(1),
                }
            }
        }
    }

    if forward_status == Some(0) && reverse_status == Some(0) {
        println!(
            "AXVISOR_IPERF3_SUMMARY=PASS mode=both duration_seconds={} streams=1 forward_status=0 \
             reverse_status=0 pair=arceos-arceos",
            BENCHMARK_DURATION_SECONDS,
        );
        Ok(())
    } else {
        println!(
            "AXVISOR_IPERF3_SUMMARY=FAIL mode=both duration_seconds={} streams=1 \
             forward_status={} reverse_status={} pair=arceos-arceos",
            BENCHMARK_DURATION_SECONDS,
            forward_status.unwrap_or(1),
            reverse_status.unwrap_or(1),
        );
        Err(io::Error::other("iperf3 direction failed"))
    }
}

fn run_client_direction(server_ip: Ipv4Addr, direction: Direction) -> io::Result<TransferResult> {
    let address = SocketAddr::from((server_ip, IPERF3_PORT));
    let (control, cookie) = begin_control_session(address, direction)?;
    let parameters = client_parameters(direction);
    write_json(&control, &parameters)?;
    wait_for_state(
        &control,
        CREATE_STREAMS,
        now_deadline(CONTROL_TIMEOUT),
        "server CREATE_STREAMS",
    )?;

    let data =
        connect_with_retry(address).map_err(|error| stage_error("data connection", error))?;
    // The TCP data connection has no extra handshake beyond the shared cookie.
    write_cookie(&data, &cookie)?;
    wait_for_state(
        &control,
        TEST_START,
        now_deadline(CONTROL_TIMEOUT),
        "server TEST_START",
    )?;
    wait_for_state(
        &control,
        TEST_RUNNING,
        now_deadline(CONTROL_TIMEOUT),
        "server TEST_RUNNING",
    )?;

    let local = match direction {
        Direction::Forward => send_for_duration(&control, &data, BENCHMARK_DURATION)?,
        Direction::Reverse => receive_for_duration(&control, &data, BENCHMARK_DURATION)?,
    };
    control.write_state(TEST_END)?;
    wait_for_state(
        &control,
        EXCHANGE_RESULTS,
        now_deadline(CONTROL_TIMEOUT),
        "server EXCHANGE_RESULTS",
    )?;
    write_json(
        &control,
        &result_json(
            local.bytes,
            local.elapsed,
            direction == Direction::Forward,
            None,
        ),
    )?;
    let server_results = read_json(&control, now_deadline(CONTROL_TIMEOUT))?;
    wait_for_state(
        &control,
        DISPLAY_RESULTS,
        now_deadline(CONTROL_TIMEOUT),
        "server DISPLAY_RESULTS",
    )?;
    control.write_state(IPERF_DONE)?;
    data.shutdown();
    control.shutdown();

    let result = match direction {
        Direction::Forward => result_from_json(&server_results)?,
        Direction::Reverse => local,
    };
    ensure_full_duration(result.elapsed, BENCHMARK_DURATION, direction)?;
    Ok(result)
}

fn client_parameters(direction: Direction) -> Value {
    let mut parameters = Map::new();
    parameters.insert(String::from("tcp"), Value::Bool(true));
    parameters.insert(String::from("omit"), json!(0));
    parameters.insert(String::from("time"), json!(BENCHMARK_DURATION_SECONDS));
    parameters.insert(String::from("num"), json!(0));
    parameters.insert(String::from("blockcount"), json!(0));
    parameters.insert(String::from("parallel"), json!(1));
    parameters.insert(String::from("len"), json!(DEFAULT_BLOCK_LEN));
    if direction == Direction::Reverse {
        parameters.insert(String::from("reverse"), Value::Bool(true));
    }
    parameters.insert(String::from("client_version"), json!(IPERF3_COMPAT_VERSION));
    Value::Object(parameters)
}

fn send_for_duration(
    control: &TcpSocket,
    data: &TcpSocket,
    duration: Duration,
) -> io::Result<TransferResult> {
    let buffer = vec![0x5au8; DEFAULT_BLOCK_LEN];
    let started = Instant::now();
    let deadline = started + duration;
    let mut bytes = 0u64;
    while Instant::now() < deadline {
        ensure_control_idle(control, "sending benchmark data")?;
        if data
            .poll()
            .map_err(|error| api_io_error("poll data socket", error))?
            .writable
        {
            match data.send(&buffer) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "iperf3 receiver accepted zero bytes",
                    ));
                }
                Ok(length) => bytes = bytes.saturating_add(length as u64),
                Err(error) if is_would_block(&error) => {}
                Err(error) => return Err(api_io_error("send benchmark data", error)),
            }
            continue;
        }
        thread::yield_now();
    }
    let elapsed = started.elapsed();
    ensure_full_duration(elapsed, duration, Direction::Forward)?;
    Ok(TransferResult { bytes, elapsed })
}

fn receive_for_duration(
    control: &TcpSocket,
    data: &TcpSocket,
    duration: Duration,
) -> io::Result<TransferResult> {
    let mut buffer = vec![0u8; DEFAULT_BLOCK_LEN];
    let started = Instant::now();
    let deadline = started + duration;
    let mut bytes = 0u64;
    while Instant::now() < deadline {
        ensure_control_idle(control, "receiving benchmark data")?;
        if data
            .poll()
            .map_err(|error| api_io_error("poll data socket", error))?
            .readable
        {
            match data.recv(&mut buffer) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "iperf3 sender closed the data connection",
                    ));
                }
                Ok(length) => bytes = bytes.saturating_add(length as u64),
                Err(error) if is_would_block(&error) => {}
                Err(error) => return Err(api_io_error("receive benchmark data", error)),
            }
            continue;
        }
        thread::yield_now();
    }
    let elapsed = started.elapsed();
    ensure_full_duration(elapsed, duration, Direction::Reverse)?;
    Ok(TransferResult { bytes, elapsed })
}

fn ensure_control_idle(control: &TcpSocket, phase: &str) -> io::Result<()> {
    if control
        .poll()
        .map_err(|error| api_io_error("poll control socket", error))?
        .readable
    {
        let state = control.read_state(now_deadline(CONTROL_TIMEOUT))?;
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected iperf3 state {state} while {phase}"),
        ));
    }
    Ok(())
}

fn ensure_full_duration(
    elapsed: Duration,
    requested: Duration,
    direction: Direction,
) -> io::Result<()> {
    if elapsed.saturating_add(EARLY_END_TOLERANCE) < requested {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "iperf3 {} transfer ended after {:.6}s, before requested {}s",
                direction.as_str(),
                elapsed.as_secs_f64(),
                requested.as_secs(),
            ),
        ));
    }
    Ok(())
}

fn begin_control_session(
    address: SocketAddr,
    direction: Direction,
) -> io::Result<(TcpSocket, [u8; COOKIE_SIZE])> {
    let deadline = now_deadline(INITIAL_HANDSHAKE_TIMEOUT);
    let mut attempts = 0u64;
    loop {
        attempts += 1;
        let cookie = make_cookie(direction);
        match begin_control_attempt(address, &cookie, deadline) {
            Ok(control) => return Ok((control, cookie)),
            Err(error)
                if is_transient_initial_handshake_error(&error) && Instant::now() < deadline =>
            {
                println!(
                    "AXVISOR_IPERF3_HANDSHAKE_RETRY direction={} attempt={attempts} \
                     target={address} error={error}",
                    direction.as_str(),
                );
                let remaining = deadline.saturating_duration_since(Instant::now());
                thread::sleep(CONNECT_RETRY_INTERVAL.min(remaining));
            }
            Err(error) => {
                return Err(stage_error(
                    "initial control handshake",
                    io::Error::new(error.kind(), format!("{error} after {attempts} attempt(s)")),
                ));
            }
        }
    }
}

fn begin_control_attempt(
    address: SocketAddr,
    cookie: &[u8; COOKIE_SIZE],
    deadline: Instant,
) -> io::Result<TcpSocket> {
    let control = TcpSocket::connect(address)
        .map_err(|error| stage_error("initial control connect", error))?;
    write_cookie_until(&control, cookie, deadline)
        .map_err(|error| stage_error("initial control cookie write", error))?;
    let state = control
        .read_state(deadline)
        .map_err(|error| stage_error("initial control PARAM_EXCHANGE read", error))?;
    match state {
        PARAM_EXCHANGE => Ok(control),
        // ACCESS_DENIED before parameter exchange is iperf's temporary-busy
        // response and is safe to replace with a fresh control session.
        ACCESS_DENIED => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "iperf3 server is temporarily busy",
        )),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected server PARAM_EXCHANGE, received iperf3 state {state}"),
        )),
    }
}

fn is_transient_initial_handshake_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::Interrupted
            | io::ErrorKind::TimedOut
            | io::ErrorKind::WouldBlock
    )
}

fn stage_error(stage: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("iperf3 {stage}: {error}"))
}

fn connect_with_retry(address: SocketAddr) -> io::Result<TcpSocket> {
    let deadline = now_deadline(Duration::from_secs(120));
    let mut attempts = 0u64;
    loop {
        match TcpSocket::connect(address) {
            Ok(socket) => return Ok(socket),
            Err(error) if Instant::now() < deadline => {
                attempts += 1;
                if attempts <= 5 || attempts.is_multiple_of(10) {
                    println!(
                        "AXVISOR_IPERF3_CONNECT_RETRY attempt={attempts} target={address} \
                         error={error}"
                    );
                }
                thread::sleep(CONNECT_RETRY_INTERVAL);
            }
            Err(error) => return Err(error),
        }
    }
}

fn result_json(
    bytes: u64,
    elapsed: Duration,
    local_sender: bool,
    server_output: Option<String>,
) -> Value {
    let mut result = Map::new();
    let sender_has_retransmits = if local_sender { 0 } else { -1 };
    result.insert(String::from("cpu_util_total"), json!(0.0));
    result.insert(String::from("cpu_util_user"), json!(0.0));
    result.insert(String::from("cpu_util_system"), json!(0.0));
    result.insert(
        String::from("sender_has_retransmits"),
        json!(sender_has_retransmits),
    );
    result.insert(
        String::from("streams"),
        json!([{
            "id": 1,
            "bytes": bytes,
            "retransmits": -1,
            "jitter": 0.0,
            "errors": 0,
            "omitted_errors": 0,
            "packets": 0,
            "omitted_packets": 0,
            "start_time": 0.0,
            "end_time": elapsed.as_secs_f64(),
        }]),
    );
    if let Some(output) = server_output {
        result.insert(String::from("server_output_text"), Value::String(output));
    }
    Value::Object(result)
}

fn result_from_json(result: &Value) -> io::Result<TransferResult> {
    let stream = result
        .get("streams")
        .and_then(Value::as_array)
        .and_then(|streams| streams.first())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "iperf3 result has no stream"))?;
    let bytes = stream
        .get("bytes")
        .and_then(Value::as_u64)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "iperf3 result has no bytes"))?;
    let start_seconds = match stream.get("start_time") {
        Some(value) => value
            .as_f64()
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "iperf3 result has an invalid stream start time",
                )
            })?,
        None => 0.0,
    };
    let end_seconds = stream
        .get("end_time")
        .and_then(Value::as_f64)
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "iperf3 result has an invalid stream end time",
            )
        })?;
    let interval_seconds = end_seconds - start_seconds;
    if !interval_seconds.is_finite() || interval_seconds <= 0.0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "iperf3 result has a non-positive stream interval",
        ));
    }
    let elapsed = Duration::try_from_secs_f64(interval_seconds).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "iperf3 result stream interval is outside the Duration range",
        )
    })?;
    if elapsed.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "iperf3 result has a zero-length stream interval",
        ));
    }
    Ok(TransferResult { bytes, elapsed })
}

fn throughput_gbps(bytes: u64, elapsed: Duration) -> io::Result<f64> {
    let seconds = elapsed.as_secs_f64();
    let throughput = bytes as f64 * 8.0 / seconds / 1e9;
    if seconds > 0.0 && throughput.is_finite() && throughput > 0.0 {
        Ok(throughput)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "iperf3 throughput is not a positive finite value",
        ))
    }
}

fn format_throughput(value: f64) -> String {
    let scientific = format!("{value:.8e}");
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let Ok(exponent) = exponent.parse::<i32>() else {
        return scientific;
    };
    let mut digits = mantissa.replace('.', "");
    while digits.len() > 6 && digits.ends_with('0') {
        digits.pop();
    }

    let decimal_position = exponent + 1;
    if decimal_position <= 0 {
        let zeros = "0".repeat((-decimal_position) as usize);
        format!("0.{zeros}{digits}")
    } else if decimal_position as usize >= digits.len() {
        let zeros = "0".repeat(decimal_position as usize - digits.len());
        format!("{digits}{zeros}")
    } else {
        let split = decimal_position as usize;
        format!("{}.{}", &digits[..split], &digits[split..])
    }
}

fn format_elapsed_seconds(elapsed: Duration) -> String {
    format!("{:.9}", elapsed.as_secs_f64())
}
