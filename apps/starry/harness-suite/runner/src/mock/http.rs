//! Minimal HTTP/1.1 request parsing and response writing for the mock server.
//!
//! The mock server only talks to the harness under test over loopback, but it
//! still bounds every read and fails closed on malformed input instead of
//! blocking forever.

use std::{
    collections::BTreeMap,
    io::{self, ErrorKind, Read, Write},
    net::TcpStream,
    time::Duration,
};

/// Maximum size of the request line plus all headers.
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Maximum request body size.
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Read timeout so a stalled peer yields an error instead of a hang.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Methods that carry a body and therefore must declare `Content-Length`.
const BODY_METHODS: [&str; 4] = ["POST", "PUT", "DELETE", "PATCH"];

/// A parsed HTTP/1.1 request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// Request method, as sent (usually uppercase).
    pub method: String,
    /// Raw request target, including any query string.
    pub path: String,
    /// Header names lowercased; duplicate names are joined with `", "`.
    pub headers: BTreeMap<String, String>,
    /// Request body, exactly `Content-Length` bytes.
    pub body: Vec<u8>,
}

/// Read and parse one HTTP/1.1 request from `stream`.
///
/// Bounds: at most 64 KiB of request line plus headers and 16 MiB of body.
/// `Transfer-Encoding` is rejected (chunked requests are never expected from
/// the harness under test); `Content-Length` is mandatory for methods that
/// carry a body. Truncated requests and stalled peers return an error.
pub fn read_request(stream: &mut TcpStream) -> Result<HttpRequest, String> {
    stream
        .set_read_timeout(Some(READ_TIMEOUT))
        .map_err(|err| format!("set read timeout: {err}"))?;

    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            if pos > MAX_HEADER_BYTES {
                return Err("http headers too large".into());
            }
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err("http headers too large".into());
        }
        let n = read_some(stream, &mut chunk)?;
        if n == 0 {
            return Err("eof before http headers".into());
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let head = std::str::from_utf8(&buf[..head_end])
        .map_err(|_| "http headers are not valid utf-8".to_string())?;
    let mut request_line = head
        .split("\r\n")
        .next()
        .ok_or_else(|| "missing request line".to_string())?
        .split_whitespace();
    let method = request_line
        .next()
        .ok_or_else(|| "missing method".to_string())?
        .to_string();
    let path = request_line
        .next()
        .ok_or_else(|| "missing request target".to_string())?
        .to_string();

    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    for line in head.split("\r\n").skip(1) {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| format!("malformed header line: {line:?}"))?;
        let name = name.trim();
        if name.is_empty() {
            return Err("empty header name".into());
        }
        let value = value.trim();
        headers
            .entry(name.to_ascii_lowercase())
            .and_modify(|previous| {
                previous.push_str(", ");
                previous.push_str(value);
            })
            .or_insert_with(|| value.to_string());
    }

    if headers.contains_key("transfer-encoding") {
        return Err("transfer-encoding is not supported".into());
    }

    let declared_length = headers
        .get("content-length")
        .map(|value| {
            value
                .parse::<usize>()
                .map_err(|_| format!("invalid content-length: {value:?}"))
        })
        .transpose()?;
    let body_len = match declared_length {
        Some(len) => len,
        None if BODY_METHODS.contains(&method.as_str()) => {
            return Err(format!("{method} requires content-length"));
        }
        None => 0,
    };
    if body_len > MAX_BODY_BYTES {
        return Err("http body too large".into());
    }

    let mut body = buf[head_end + 4..].to_vec();
    body.truncate(body_len);
    while body.len() < body_len {
        let want = (body_len - body.len()).min(chunk.len());
        let n = read_some(stream, &mut chunk[..want])?;
        if n == 0 {
            return Err("truncated http body".into());
        }
        body.extend_from_slice(&chunk[..n]);
    }

    Ok(HttpRequest {
        method,
        path,
        headers,
        body,
    })
}

/// Write an HTTP/1.1 JSON response and close the connection.
pub fn write_json_response(stream: &mut TcpStream, status: u16, body: &str) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: \
         {}\r\nConnection: close\r\n\r\n",
        reason_phrase(status),
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

/// Write the HTTP/1.1 headers of a streaming (SSE) response.
///
/// No `Content-Length` is sent: the server closes the connection after the
/// event body.
pub fn write_sse_headers(stream: &mut TcpStream) -> io::Result<()> {
    stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
    )?;
    stream.flush()
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Unknown",
    }
}

fn read_some(stream: &mut TcpStream, buf: &mut [u8]) -> Result<usize, String> {
    loop {
        match stream.read(buf) {
            Ok(n) => return Ok(n),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("read http request: {err}")),
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::{Shutdown, TcpListener, TcpStream},
        thread,
    };

    use super::*;

    /// Send `raw` over a loopback connection and parse it server-side.
    fn read_from_raw(raw: Vec<u8>) -> Result<HttpRequest, String> {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let addr = listener.local_addr().expect("listener addr");
        let writer = thread::spawn(move || {
            let mut client = TcpStream::connect(addr).expect("connect writer");
            // Ignore errors: the parser may reject the request and stop
            // reading before the writer is done (oversized-header test).
            let _ = client.write_all(&raw);
            let _ = client.shutdown(Shutdown::Write);
        });
        let (mut stream, _) = listener.accept().expect("accept writer");
        let result = read_request(&mut stream);
        drop(stream);
        writer.join().expect("writer thread");
        result
    }

    fn connected_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let addr = listener.local_addr().expect("listener addr");
        let client = TcpStream::connect(addr).expect("connect client");
        let (server, _) = listener.accept().expect("accept client");
        (client, server)
    }

    #[test]
    fn reads_request_with_content_length_and_headers() {
        let body = r#"{"stream":true,"model":"m"}"#;
        let raw = format!(
            "POST /v1/messages?beta=true HTTP/1.1\r\nHost: localhost\r\nX-Api-Key: \
             secret\r\nCoNtEnT-LeNgTh: {}\r\n\r\n{body}",
            body.len()
        );
        let request = read_from_raw(raw.into_bytes()).expect("request parsed");
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/messages?beta=true");
        assert_eq!(
            request.headers.get("x-api-key").map(String::as_str),
            Some("secret")
        );
        let expected_len = body.len().to_string();
        assert_eq!(
            request.headers.get("content-length").map(String::as_str),
            Some(expected_len.as_str())
        );
        assert_eq!(request.body, body.as_bytes());
    }

    #[test]
    fn rejects_truncated_body_and_oversized_header() {
        let truncated = b"POST /v1/messages HTTP/1.1\r\nContent-Length: 100\r\n\r\nshort".to_vec();
        assert!(read_from_raw(truncated).is_err());

        let mut oversized = b"GET / HTTP/1.1\r\nX-Fill: ".to_vec();
        oversized.resize(MAX_HEADER_BYTES + 1024, b'a');
        assert!(read_from_raw(oversized).is_err());
    }

    #[test]
    fn rejects_chunked_and_missing_content_length() {
        let chunked =
            b"POST /v1/messages HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n".to_vec();
        assert!(read_from_raw(chunked).is_err());

        let no_length = b"POST /v1/messages HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec();
        assert!(read_from_raw(no_length).is_err());
    }

    #[test]
    fn writes_json_response_with_length_and_close() {
        let (mut client, mut server) = connected_pair();
        write_json_response(&mut server, 400, r#"{"error":"bad"}"#).expect("write response");
        drop(server);

        let mut raw = Vec::new();
        client.read_to_end(&mut raw).expect("read response");
        let text = String::from_utf8(raw).expect("utf-8 response");
        assert!(text.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{text}");
        assert!(
            text.contains("Content-Type: application/json\r\n"),
            "{text}"
        );
        assert!(text.contains("Content-Length: 15\r\n"), "{text}");
        assert!(text.contains("Connection: close\r\n"), "{text}");
        assert!(text.ends_with(r#"{"error":"bad"}"#), "{text}");
    }

    #[test]
    fn writes_sse_headers_without_content_length() {
        let (mut client, mut server) = connected_pair();
        write_sse_headers(&mut server).expect("write sse headers");
        server
            .write_all(b"event: ping\ndata: {}\n\n")
            .expect("write sse body");
        drop(server);

        let mut raw = Vec::new();
        client.read_to_end(&mut raw).expect("read response");
        let text = String::from_utf8(raw).expect("utf-8 response");
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
        assert!(
            text.contains("Content-Type: text/event-stream\r\n"),
            "{text}"
        );
        assert!(text.contains("Cache-Control: no-cache\r\n"), "{text}");
        assert!(text.contains("Connection: close\r\n"), "{text}");
        assert!(
            !text.to_ascii_lowercase().contains("content-length"),
            "{text}"
        );
    }
}
