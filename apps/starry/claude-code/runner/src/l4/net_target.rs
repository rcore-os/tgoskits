use std::{
    io::{ErrorKind, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::Path,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use super::{DimResult, bad_req, check_common_req, find_result, run_print_session, to_dim_result};
use crate::{
    http::{ConnReader, write_json_response},
    json::Value,
    mock::{MockRequest, MockResponse, MockStats, ToolCall},
    workdir::WorkdirGuard,
};

pub(super) const D5_GET_ID: &str = "toolu_l4_d5_curl_get";
pub(super) const D5_POST_ID: &str = "toolu_l4_d5_curl_post";
pub(super) const D5_HEALTH_TOKEN: &str = "STARRY_L4_HTTP_HEALTH_OK";
pub(super) const D5_POST_PAYLOAD: &str = "STARRY_L4_POST_ECHO_42";
pub(super) const D5_DONE: &str = "L4_D5_NET_DONE";

// ============================================================================
// D5_NET: Guest loopback HTTP/1.1 target (`127.0.0.1:0`) + `Bash` `curl`
// ============================================================================

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub(super) struct HttpTargetStats {
    pub(super) get_hits: usize,
    pub(super) post_hits: usize,
    pub(super) post_header_ok: bool,
    pub(super) post_body_ok: bool,
}

const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(10);
const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(6);

struct ExitSignal(Arc<(Mutex<bool>, Condvar)>);

impl Drop for ExitSignal {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut exited = match lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *exited = true;
        cvar.notify_all();
    }
}

pub(super) struct LoopbackHttpTarget {
    port: u16,
    shutdown: Arc<AtomicBool>,
    exited: Arc<(Mutex<bool>, Condvar)>,
    stats: Arc<Mutex<HttpTargetStats>>,
    thread: Option<JoinHandle<()>>,
}

impl LoopbackHttpTarget {
    pub(super) fn start() -> Result<Self, String> {
        let listener =
            TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind loopback target: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("set loopback target nonblocking: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("target local_addr: {e}"))?
            .port();
        let shutdown = Arc::new(AtomicBool::new(false));
        let exited = Arc::new((Mutex::new(false), Condvar::new()));
        let stats = Arc::new(Mutex::new(HttpTargetStats::default()));
        let (sh_bg, ex_bg, st_bg) = (
            Arc::clone(&shutdown),
            Arc::clone(&exited),
            Arc::clone(&stats),
        );

        let thread = thread::spawn(move || {
            let _exit_signal = ExitSignal(ex_bg);
            while !sh_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if sh_bg.load(Ordering::Acquire) {
                            break;
                        }
                        // Ensure accepted sockets use blocking I/O even on kernels
                        // where accept() inherits O_NONBLOCK from the listener.
                        if stream.set_nonblocking(false).is_err() {
                            continue;
                        }
                        handle_target_conn(stream, &st_bg);
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(ACCEPT_POLL_INTERVAL);
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            port,
            shutdown,
            exited,
            stats,
            thread: Some(thread),
        })
    }

    pub(super) fn port(&self) -> u16 {
        self.port
    }

    pub(super) fn shutdown(mut self) -> Result<HttpTargetStats, String> {
        self.stop_bg()?;
        self.stats
            .lock()
            .map(|st| st.clone())
            .map_err(|_| "loopback HTTP target stats lock poisoned".to_string())
    }

    fn stop_bg(&mut self) -> Result<(), String> {
        let Some(handle) = self.thread.take() else {
            return Ok(());
        };
        self.shutdown.store(true, Ordering::Release);
        // Best-effort wake; the nonblocking accept loop exits on its own even if connect fails.
        let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(100));

        let (lock, cvar) = &*self.exited;
        let guard = match lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let (guard, _) = cvar
            .wait_timeout_while(guard, STOP_WAIT_TIMEOUT, |done| !*done)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let stopped = *guard;
        drop(guard);

        if !stopped {
            return Err("timed out waiting for loopback HTTP target thread to stop".to_string());
        }
        handle
            .join()
            .map_err(|_| "loopback HTTP target thread panicked".to_string())
    }
}

impl Drop for LoopbackHttpTarget {
    fn drop(&mut self) {
        let _ = self.stop_bg();
    }
}

pub(super) fn handle_target_conn(stream: TcpStream, stats: &Mutex<HttpTargetStats>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = ConnReader::new(stream);
    let req = match reader.read_request() {
        Ok(Some(req)) => req,
        Ok(None) => return,
        Err(_) => {
            let _ =
                write_json_response(&mut writer, 400, "Bad Request", "{\"error\":\"malformed\"}");
            return;
        }
    };

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health") => {
            {
                let Ok(mut st) = stats.lock() else {
                    return;
                };
                st.get_hits += 1;
            }
            let body = format!("{{\"status\":\"ok\",\"token\":\"{D5_HEALTH_TOKEN}\"}}");
            let _ = write_json_response(&mut writer, 200, "OK", &body);
        }
        ("POST", "/echo") => {
            let hdr_ok = req
                .headers
                .get("x-starry-l4")
                .is_some_and(|v| v.trim() == "ok");
            let body_str = String::from_utf8_lossy(&req.body).into_owned();
            let body_ok = body_str == D5_POST_PAYLOAD;
            {
                let Ok(mut st) = stats.lock() else {
                    return;
                };
                st.post_hits += 1;
                st.post_header_ok = st.post_header_ok || hdr_ok;
                st.post_body_ok = st.post_body_ok || body_ok;
            }
            if hdr_ok && body_ok {
                let resp = format!("ECHO:{body_str}");
                let raw = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: \
                     {}\r\nConnection: close\r\n\r\n{resp}",
                    resp.len()
                );
                let _ = writer.write_all(raw.as_bytes());
                let _ = writer.flush();
            } else {
                let _ = write_json_response(
                    &mut writer,
                    400,
                    "Bad Request",
                    "{\"error\":\"mismatch\"}",
                );
            }
        }
        _ => {
            let _ = write_json_response(&mut writer, 404, "Not Found", "{\"error\":\"not_found\"}");
        }
    }
}

pub(super) fn handle_d5_net(req: &MockRequest, target_port: u16) -> MockResponse {
    if let Some(err) = check_common_req(req, &["Bash"]) {
        return err;
    }

    if let Some(res) = find_result(&req.tool_results, D5_POST_ID) {
        if res.is_error {
            return bad_req(format!("curl POST error: {}", res.content));
        }
        let expected_echo = format!("ECHO:{D5_POST_PAYLOAD}");
        if !res.content.contains(&expected_echo) {
            return bad_req(format!(
                "curl POST missing '{expected_echo}': {:?}",
                res.content
            ));
        }
        return MockResponse::Text(D5_DONE.to_string());
    }

    if let Some(res) = find_result(&req.tool_results, D5_GET_ID) {
        if res.is_error {
            return bad_req(format!("curl GET error: {}", res.content));
        }
        if !res.content.contains(D5_HEALTH_TOKEN) {
            return bad_req(format!(
                "curl GET missing '{D5_HEALTH_TOKEN}': {:?}",
                res.content
            ));
        }
        let cmd = format!(
            "curl -fsS --noproxy '*' -X POST -H 'X-Starry-L4: ok' --data '{D5_POST_PAYLOAD}' http://127.0.0.1:{target_port}/echo"
        );
        return MockResponse::ToolUse(ToolCall {
            id: D5_POST_ID.to_string(),
            name: "Bash".to_string(),
            input: Value::obj([("command", Value::String(cmd))]),
        });
    }

    if !req.tool_results.is_empty() {
        return bad_req(format!(
            "unexpected D5 tool_results: {:?}",
            req.tool_results
        ));
    }

    let cmd = format!("curl -fsS --noproxy '*' http://127.0.0.1:{target_port}/health");
    MockResponse::ToolUse(ToolCall {
        id: D5_GET_ID.to_string(),
        name: "Bash".to_string(),
        input: Value::obj([("command", Value::String(cmd))]),
    })
}

pub(super) fn run_d5_net(parent: &Path, claude_bin: &str) -> DimResult {
    let t0 = Instant::now();
    let res = (|| -> Result<MockStats, String> {
        let guard = WorkdirGuard::create(Some(parent.join("d5_net")), "claude-l4-d5")?;
        let target = LoopbackHttpTarget::start()?;
        let port = target.port();
        let prompt = format!(
            "Query GET http://127.0.0.1:{port}/health and POST http://127.0.0.1:{port}/echo with \
             curl."
        );
        let stats = run_print_session(
            &guard,
            claude_bin,
            &prompt,
            D5_DONE,
            (3, 3, 3, 2, 2, 0),
            move |req| handle_d5_net(req, port),
        )?;
        let http_st = target.shutdown()?;
        if http_st
            != (HttpTargetStats {
                get_hits: 1,
                post_hits: 1,
                post_header_ok: true,
                post_body_ok: true,
            })
        {
            return Err(format!("loopback HTTP target stats mismatch: {http_st:?}"));
        }
        Ok(stats)
    })();
    to_dim_result(
        "D5_NET",
        "loopback_http_curl",
        t0.elapsed(),
        res,
        "GET /health + POST /echo verified",
    )
}
