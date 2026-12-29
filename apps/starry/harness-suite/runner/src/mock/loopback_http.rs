//! Loopback HTTP/1.1 server used by D5_NET.
//!
//! It serves exactly two routes over `127.0.0.1:0`: `GET /health` replies with
//! `200 ok`, and `POST /echo` replies with the request body while recording the
//! `X-Harness` header and the body. The harness under test reaches it through
//! its shell tool (`curl -fsS --noproxy '*' <url>`), because the fake agent has
//! no native fetch tool; native search/git/fetch tools are a later extension.
//!
//! Request parsing and bounds are shared with the mock model server
//! ([`crate::mock::http`]); this module only owns the two route handlers and a
//! hit counter the dimension reads back independently of the agent.

use std::{
    io::{self, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

use crate::mock::http::read_request;

/// Snapshot of what the loopback server observed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoopbackStats {
    /// Requests parsed and answered (including 404s).
    pub hits: u64,
    /// Last `X-Harness` request header, header names lowercased by the parser.
    pub last_harness: Option<String>,
    /// Last request body, lossily decoded as UTF-8.
    pub last_body: Option<String>,
}

/// A loopback HTTP server bound to `127.0.0.1:0`.
pub struct LoopbackHttp {
    addr: SocketAddr,
    state: Arc<State>,
    accept_thread: Option<JoinHandle<()>>,
}

struct State {
    stats: Mutex<LoopbackStats>,
    stop: AtomicBool,
}

impl LoopbackHttp {
    /// Bind a random loopback port and serve connections on a background
    /// thread.
    pub fn start() -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let state = Arc::new(State {
            stats: Mutex::new(LoopbackStats::default()),
            stop: AtomicBool::new(false),
        });
        let accept_state = Arc::clone(&state);
        let accept_thread = thread::Builder::new()
            .name("loopback-http".into())
            .spawn(move || accept_loop(listener, accept_state))?;
        Ok(Self {
            addr,
            state,
            accept_thread: Some(accept_thread),
        })
    }

    /// Base URL (`http://127.0.0.1:<port>`) to hand to the harness.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Snapshot of the hit counter and last recorded header/body.
    pub fn stats(&self) -> LoopbackStats {
        lock(&self.state.stats).clone()
    }

    /// Stop accepting connections and join the accept thread. Idempotent.
    pub fn stop(&mut self) {
        let Some(handle) = self.accept_thread.take() else {
            return;
        };
        self.state.stop.store(true, Ordering::SeqCst);
        // Unblock `accept` so the accept thread observes the stop flag.
        let _ = TcpStream::connect(self.addr);
        let _ = handle.join();
    }
}

impl Drop for LoopbackHttp {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(listener: TcpListener, state: Arc<State>) {
    while let Ok((stream, _)) = listener.accept() {
        if state.stop.load(Ordering::SeqCst) {
            break;
        }
        let connection_state = Arc::clone(&state);
        // A failed spawn only drops this one connection.
        let _ = thread::Builder::new()
            .name("loopback-conn".into())
            .spawn(move || connection_state.handle_connection(stream));
    }
}

impl State {
    fn handle_connection(&self, mut stream: TcpStream) {
        let request = match read_request(&mut stream) {
            Ok(request) => request,
            Err(message) => {
                let _ = write_response(&mut stream, 400, message.as_bytes(), "text/plain");
                return;
            }
        };

        {
            let mut stats = lock(&self.stats);
            stats.hits += 1;
            stats.last_harness = request.headers.get("x-harness").cloned();
            stats.last_body = Some(String::from_utf8_lossy(&request.body).into_owned());
        }

        let _ = match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/health") => write_response(&mut stream, 200, b"ok", "text/plain"),
            ("POST", "/echo") => write_response(&mut stream, 200, &request.body, "text/plain"),
            (_, "/health" | "/echo") => {
                write_response(&mut stream, 405, b"method not allowed", "text/plain")
            }
            _ => write_response(&mut stream, 404, b"not found", "text/plain"),
        };
    }
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    body: &[u8],
    content_type: &str,
) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Unknown",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: \
         {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::{io::Write, net::TcpStream, time::Duration};

    use super::*;
    use crate::mock::http::{HttpResponse, read_response};

    /// Send one raw HTTP/1.1 request and parse the response.
    fn send(server: &LoopbackHttp, request: &str) -> HttpResponse {
        let url = server.base_url();
        let authority = url
            .strip_prefix("http://")
            .expect("loopback base URL starts with http://");
        let mut stream = TcpStream::connect(authority).expect("connect loopback server");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        stream.write_all(request.as_bytes()).expect("write request");
        stream.flush().expect("flush request");
        read_response(&mut stream).expect("read response")
    }

    #[test]
    fn serves_health_and_echo_and_records_stats() {
        let mut server = LoopbackHttp::start().expect("start loopback server");
        assert!(
            server.base_url().starts_with("http://127.0.0.1:"),
            "{}",
            server.base_url()
        );

        let health = send(
            &server,
            "GET /health HTTP/1.1\r\nHost: loopback\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(health.status, 200);
        assert_eq!(health.body, b"ok");

        let body = "payload";
        let echo_request = format!(
            "POST /echo HTTP/1.1\r\nHost: loopback\r\nX-Harness: d5\r\nContent-Length: \
             {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let echo = send(&server, &echo_request);
        assert_eq!(echo.status, 200);
        assert_eq!(echo.body, body.as_bytes());

        let stats = server.stats();
        assert_eq!(stats.hits, 2);
        assert_eq!(stats.last_harness.as_deref(), Some("d5"));
        assert_eq!(stats.last_body.as_deref(), Some("payload"));

        server.stop();
    }

    #[test]
    fn unknown_route_is_404_and_stop_is_idempotent() {
        let mut server = LoopbackHttp::start().expect("start loopback server");
        let missing = send(
            &server,
            "GET /missing HTTP/1.1\r\nHost: loopback\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(missing.status, 404);
        assert_eq!(server.stats().hits, 1);

        let url = server.base_url();
        let authority = url.strip_prefix("http://").expect("http base URL");
        server.stop();
        server.stop();
        assert!(
            TcpStream::connect(authority).is_err(),
            "listener still accepts connections after stop()"
        );
    }
}
