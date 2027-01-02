//! Loopback mock model server.
//!
//! One thread per connection; the protocol plugin and the scripted handler are
//! shared behind mutexes (the trait only promises `Send`). The handler decides
//! *what* to reply; this module owns HTTP framing and the protocol counters.

use std::{
    io::{self, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
};

use crate::{
    mock::{
        http::{read_request, write_json_response, write_sse_headers},
        json::quote,
    },
    protocol::{MockReply, ModelProtocol, ModelRequest},
};

/// Snapshot of the mock server counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MockStats {
    /// Requests that were read and parsed successfully.
    pub total_requests: u64,
    /// Requests served as server-sent events.
    pub sse_responses: u64,
    /// Requests that passed protocol validation.
    pub auth_verified: u64,
    /// Tool calls emitted to the harness.
    pub tool_calls_emitted: u64,
    /// Tool results received from the harness.
    pub tool_results_received: u64,
    /// Tool results the harness flagged as errors.
    pub tool_errors_received: u64,
}

/// Scripted reply generator shared by all connections.
type Handler = Box<dyn FnMut(&ModelRequest) -> MockReply + Send + 'static>;

/// A mock model server bound to `127.0.0.1:0`.
pub struct MockServer {
    addr: SocketAddr,
    state: Arc<ServerState>,
    accept_thread: Option<JoinHandle<()>>,
}

struct ServerState {
    protocol: Mutex<Box<dyn ModelProtocol>>,
    handler: Mutex<Handler>,
    counters: Counters,
    stop: AtomicBool,
    sequence: AtomicU64,
    /// Request-level evidence lines (`[mock] req#N ...`) for the report.
    events: Mutex<Vec<String>>,
}

#[derive(Default)]
struct Counters {
    total_requests: AtomicU64,
    sse_responses: AtomicU64,
    auth_verified: AtomicU64,
    tool_calls_emitted: AtomicU64,
    tool_results_received: AtomicU64,
    tool_errors_received: AtomicU64,
}

impl Counters {
    fn snapshot(&self) -> MockStats {
        MockStats {
            total_requests: self.total_requests.load(Ordering::SeqCst),
            sse_responses: self.sse_responses.load(Ordering::SeqCst),
            auth_verified: self.auth_verified.load(Ordering::SeqCst),
            tool_calls_emitted: self.tool_calls_emitted.load(Ordering::SeqCst),
            tool_results_received: self.tool_results_received.load(Ordering::SeqCst),
            tool_errors_received: self.tool_errors_received.load(Ordering::SeqCst),
        }
    }
}

impl MockServer {
    /// Start serving on a random loopback port.
    pub fn start(
        protocol: Box<dyn ModelProtocol>,
        handler: Box<dyn FnMut(&ModelRequest) -> MockReply + Send + 'static>,
    ) -> io::Result<MockServer> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let state = Arc::new(ServerState {
            protocol: Mutex::new(protocol),
            handler: Mutex::new(handler),
            counters: Counters::default(),
            stop: AtomicBool::new(false),
            sequence: AtomicU64::new(0),
            events: Mutex::new(Vec::new()),
        });
        let accept_state = Arc::clone(&state);
        let accept_thread = thread::Builder::new()
            .name("mock-server".into())
            .spawn(move || accept_loop(listener, accept_state))?;
        Ok(MockServer {
            addr,
            state,
            accept_thread: Some(accept_thread),
        })
    }

    /// Base URL to inject into the harness under test.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Snapshot of the protocol counters.
    pub fn stats(&self) -> MockStats {
        self.state.counters.snapshot()
    }

    /// Snapshot of the request-level evidence log (oldest first).
    pub fn event_log(&self) -> Vec<String> {
        lock(&self.state.events).clone()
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

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(listener: TcpListener, state: Arc<ServerState>) {
    while let Ok((stream, _)) = listener.accept() {
        if state.stop.load(Ordering::SeqCst) {
            break;
        }
        let connection_state = Arc::clone(&state);
        // A failed spawn only drops this one connection.
        let _ = thread::Builder::new()
            .name("mock-conn".into())
            .spawn(move || connection_state.handle_connection(stream));
    }
}

impl ServerState {
    fn record(&self, line: impl Into<String>) {
        lock(&self.events).push(format!("[mock] {}", line.into()));
    }

    fn handle_connection(&self, mut stream: TcpStream) {
        let request = match read_request(&mut stream) {
            Ok(request) => request,
            Err(message) => {
                let _ = write_json_response(&mut stream, 400, &error_body(&message));
                return;
            }
        };
        self.counters.total_requests.fetch_add(1, Ordering::SeqCst);

        let parsed = {
            let protocol = lock(&self.protocol);
            match protocol.validate(&request) {
                Ok(()) => {
                    self.counters.auth_verified.fetch_add(1, Ordering::SeqCst);
                    protocol.parse(&request)
                }
                Err(message) => Err(message),
            }
        };
        let mut model_request = match parsed {
            Ok(model_request) => model_request,
            Err(message) => {
                let _ = write_json_response(&mut stream, 400, &error_body(&message));
                return;
            }
        };
        model_request.request_index = self.sequence.fetch_add(1, Ordering::SeqCst);

        self.record(format!(
            "req#{} request tools={} tool_results={}",
            model_request.request_index,
            model_request.tools.len(),
            model_request.tool_results.len()
        ));
        for result in &model_request.tool_results {
            self.record(format!(
                "req#{} tool_result id={} error={} content={:?}",
                model_request.request_index,
                result.id,
                result.is_error,
                snippet(&result.content, 160)
            ));
        }

        let reply = {
            let mut handler = lock(&self.handler);
            handler(&model_request)
        };

        match &reply {
            MockReply::Tools(calls) => {
                self.record(format!(
                    "req#{} reply tools={}",
                    model_request.request_index,
                    calls.len()
                ));
                for call in calls {
                    self.record(format!(
                        "req#{} tool_call name={} id={} input={:?}",
                        model_request.request_index,
                        call.name,
                        call.id,
                        snippet(&call.input_json, 160)
                    ));
                }
            }
            MockReply::Text(_) => {
                self.record(format!("req#{} reply text", model_request.request_index))
            }
            MockReply::HttpError { status, .. } => self.record(format!(
                "req#{} reply error={}",
                model_request.request_index, status
            )),
        }

        if model_request.stream {
            self.counters.sse_responses.fetch_add(1, Ordering::SeqCst);
        }
        if let MockReply::Tools(calls) = &reply {
            self.counters
                .tool_calls_emitted
                .fetch_add(calls.len() as u64, Ordering::SeqCst);
        }
        self.counters
            .tool_results_received
            .fetch_add(model_request.tool_results.len() as u64, Ordering::SeqCst);
        let tool_errors = model_request
            .tool_results
            .iter()
            .filter(|result| result.is_error)
            .count() as u64;
        self.counters
            .tool_errors_received
            .fetch_add(tool_errors, Ordering::SeqCst);

        match &reply {
            MockReply::HttpError { status, message } => {
                let _ = write_json_response(&mut stream, *status, &error_body(message));
            }
            reply => {
                let body = {
                    let protocol = lock(&self.protocol);
                    protocol.encode(reply, model_request.stream)
                };
                if model_request.stream {
                    if write_sse_headers(&mut stream).is_ok() {
                        let _ = stream.write_all(&body);
                        let _ = stream.flush();
                    }
                } else {
                    let body = String::from_utf8_lossy(&body);
                    let _ = write_json_response(&mut stream, 200, body.as_ref());
                }
            }
        }
    }
}

fn error_body(message: &str) -> String {
    // `quote` returns an escaped body without the surrounding quotes.
    format!("{{\"error\":\"{}\"}}", quote(message))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// First `max` chars of `text`, with an ellipsis when it was cut.
fn snippet(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::{Shutdown, TcpStream},
        sync::{Arc, Mutex},
        time::Duration,
    };

    use super::*;
    use crate::{
        mock::{http::HttpRequest, json::Json},
        protocol::{ToolCall, ToolResult},
    };

    struct TestProtocol {
        stream: bool,
        tool_results: Vec<ToolResult>,
    }

    impl TestProtocol {
        fn new() -> Self {
            Self {
                stream: false,
                tool_results: Vec::new(),
            }
        }

        fn streaming(tool_results: Vec<ToolResult>) -> Self {
            Self {
                stream: true,
                tool_results,
            }
        }
    }

    impl ModelProtocol for TestProtocol {
        fn id(&self) -> &'static str {
            "test"
        }

        fn validate(&self, req: &HttpRequest) -> Result<(), String> {
            match req.headers.get("x-api-key").map(String::as_str) {
                Some("k") => Ok(()),
                _ => Err("missing or bad x-api-key".into()),
            }
        }

        fn parse(&self, _req: &HttpRequest) -> Result<ModelRequest, String> {
            Ok(ModelRequest {
                stream: self.stream,
                tool_results: self.tool_results.clone(),
                ..ModelRequest::default()
            })
        }

        fn encode(&self, reply: &MockReply, _stream: bool) -> Vec<u8> {
            match reply {
                MockReply::Text(text) => {
                    format!(r#"{{"text":"{}"}}"#, Json::quote(text)).into_bytes()
                }
                MockReply::Tools(calls) => format!("sse:{}", calls.len()).into_bytes(),
                MockReply::HttpError { message, .. } => message.clone().into_bytes(),
            }
        }
    }

    /// Send one POST to the server and return the raw response text.
    fn send(server: &MockServer, extra_headers: &str, body: &str) -> String {
        let mut stream = TcpStream::connect(server.addr).expect("connect server");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        let request = format!(
            "POST /v1/messages HTTP/1.1\r\nHost: localhost\r\n{extra_headers}Content-Length: \
             {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).expect("write request");
        stream.shutdown(Shutdown::Write).expect("shutdown write");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("read response");
        String::from_utf8(raw).expect("utf-8 response")
    }

    #[test]
    fn serves_text_reply_and_counts_request() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let handler_seen = Arc::clone(&seen);
        let mut server = MockServer::start(
            Box::new(TestProtocol::new()),
            Box::new(move |request: &ModelRequest| {
                handler_seen
                    .lock()
                    .expect("lock seen")
                    .push(request.request_index);
                MockReply::Text("ok".into())
            }),
        )
        .expect("start mock server");

        assert!(server.base_url().starts_with("http://127.0.0.1:"));

        let response = send(&server, "X-Api-Key: k\r\n", "{}");
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(
            response.contains("Content-Type: application/json\r\n"),
            "{response}"
        );
        assert!(response.ends_with(r#"{"text":"ok"}"#), "{response}");

        let stats = server.stats();
        assert_eq!(stats.total_requests, 1);
        assert_eq!(stats.auth_verified, 1);
        assert_eq!(stats.sse_responses, 0);
        assert_eq!(stats.tool_calls_emitted, 0);
        assert_eq!(*seen.lock().expect("lock seen"), vec![0]);

        server.stop();
        server.stop(); // idempotent
    }

    #[test]
    fn streams_tool_reply_and_counts_emissions() {
        let mut server = MockServer::start(
            Box::new(TestProtocol::streaming(vec![
                ToolResult {
                    id: "r1".into(),
                    content: "done".into(),
                    is_error: false,
                },
                ToolResult {
                    id: "r2".into(),
                    content: "boom".into(),
                    is_error: true,
                },
            ])),
            Box::new(|_: &ModelRequest| {
                MockReply::Tools(vec![
                    ToolCall {
                        id: "t1".into(),
                        name: "write_file".into(),
                        input_json: "{}".into(),
                    },
                    ToolCall {
                        id: "t2".into(),
                        name: "read_file".into(),
                        input_json: "{}".into(),
                    },
                ])
            }),
        )
        .expect("start mock server");

        let response = send(&server, "X-Api-Key: k\r\n", "{}");
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(
            response.contains("Content-Type: text/event-stream\r\n"),
            "{response}"
        );
        assert!(response.contains("Connection: close\r\n"), "{response}");
        assert!(
            !response.to_ascii_lowercase().contains("content-length"),
            "{response}"
        );
        assert!(response.ends_with("sse:2"), "{response}");

        let stats = server.stats();
        assert_eq!(stats.total_requests, 1);
        assert_eq!(stats.auth_verified, 1);
        assert_eq!(stats.sse_responses, 1);
        assert_eq!(stats.tool_calls_emitted, 2);
        assert_eq!(stats.tool_results_received, 2);
        assert_eq!(stats.tool_errors_received, 1);
        server.stop();
    }

    #[test]
    fn rejects_invalid_auth_with_400() {
        let mut server = MockServer::start(
            Box::new(TestProtocol::new()),
            Box::new(|_: &ModelRequest| MockReply::Text("never".into())),
        )
        .expect("start mock server");

        let response = send(&server, "", "{}");
        assert!(
            response.starts_with("HTTP/1.1 400 Bad Request\r\n"),
            "{response}"
        );
        assert!(
            response.ends_with(r#"{"error":"missing or bad x-api-key"}"#),
            "{response}"
        );

        let stats = server.stats();
        assert_eq!(stats.total_requests, 1);
        assert_eq!(stats.auth_verified, 0);
        assert_eq!(stats.sse_responses, 0);
        server.stop();
    }

    #[test]
    fn replies_with_configured_http_error() {
        let mut server = MockServer::start(
            Box::new(TestProtocol::new()),
            Box::new(|_: &ModelRequest| MockReply::HttpError {
                status: 503,
                message: "overloaded".into(),
            }),
        )
        .expect("start mock server");

        let response = send(&server, "X-Api-Key: k\r\n", "{}");
        assert!(
            response.starts_with("HTTP/1.1 503 Service Unavailable\r\n"),
            "{response}"
        );
        assert!(response.contains("overloaded"), "{response}");
        assert_eq!(server.stats().total_requests, 1);
        server.stop();
    }

    #[test]
    fn rejects_malformed_http_without_counting() {
        let mut server = MockServer::start(
            Box::new(TestProtocol::new()),
            Box::new(|_: &ModelRequest| MockReply::Text("never".into())),
        )
        .expect("start mock server");

        let mut stream = TcpStream::connect(server.addr).expect("connect server");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        stream.write_all(b"garbage\r\n\r\n").expect("write garbage");
        stream.shutdown(Shutdown::Write).expect("shutdown write");
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).expect("read response");
        let response = String::from_utf8(raw).expect("utf-8 response");
        assert!(
            response.starts_with("HTTP/1.1 400 Bad Request\r\n"),
            "{response}"
        );
        assert_eq!(server.stats().total_requests, 0);
        server.stop();
    }
}
