//! Compact pure-`std` HTTP/1.1 request parser and Anthropic SSE encoder.

use std::{
    collections::BTreeMap,
    io::{self, ErrorKind, Read, Write},
};

use crate::json::Value;

pub const MAX_HEADER_BYTES: usize = 64 * 1024;
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Parsed HTTP/1.1 request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// Returns a header value using case-insensitive lookup.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

/// Buffered reader wrapper that retries `EINTR` and preserves leftover bytes across requests.
pub struct ConnReader<R> {
    reader: R,
    buf: Vec<u8>,
}

impl<R: Read> ConnReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            buf: Vec::new(),
        }
    }

    fn read_more(&mut self, ctx: &str) -> Result<usize, String> {
        let mut tmp = [0u8; 4096];
        loop {
            match self.reader.read(&mut tmp) {
                Ok(n) => {
                    if n > 0 {
                        self.buf.extend_from_slice(&tmp[..n]);
                    }
                    return Ok(n);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("{ctx}: {e}")),
            }
        }
    }

    fn read_exact_bytes(&mut self, len: usize) -> Result<Vec<u8>, String> {
        while self.buf.len() < len {
            if self.read_more("HTTP body read")? == 0 {
                return Err(format!(
                    "unexpected EOF in HTTP body ({} < {len})",
                    self.buf.len()
                ));
            }
        }
        Ok(self.buf.drain(..len).collect())
    }

    fn read_until(
        &mut self,
        delim: &[u8],
        max_len: usize,
        ctx: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        loop {
            if let Some(pos) = self.buf.windows(delim.len()).position(|w| w == delim) {
                if pos > max_len {
                    return Err(format!("{ctx} exceeds limit"));
                }
                let chunk: Vec<u8> = self.buf.drain(..pos).collect();
                self.buf.drain(..delim.len());
                return Ok(Some(chunk));
            }
            if self.buf.len() > max_len {
                return Err(format!("{ctx} exceeds limit"));
            }
            if self.read_more(ctx)? == 0 {
                return if self.buf.is_empty() {
                    Ok(None)
                } else {
                    Err(format!("unexpected EOF in {ctx}"))
                };
            }
        }
    }

    fn read_crlf_line(&mut self, max_len: usize) -> Result<String, String> {
        let bytes = self
            .read_until(b"\r\n", max_len, "HTTP line")?
            .ok_or("unexpected EOF in HTTP line")?;
        String::from_utf8(bytes).map_err(|_| "non-UTF-8 HTTP line".into())
    }

    /// Reads the next HTTP/1.1 request, returning `Ok(None)` on clean EOF before headers.
    pub fn read_request(&mut self) -> Result<Option<HttpRequest>, String> {
        let Some(header_raw) = self.read_until(b"\r\n\r\n", MAX_HEADER_BYTES, "HTTP headers")?
        else {
            return Ok(None);
        };
        let header_str = std::str::from_utf8(&header_raw).map_err(|_| "non-UTF-8 headers")?;
        let mut lines = header_str.split("\r\n");
        let mut req_parts = lines
            .next()
            .ok_or("missing HTTP request line")?
            .split_whitespace();
        let method = req_parts.next().ok_or("missing HTTP method")?.to_string();
        let target = req_parts.next().ok_or("missing HTTP target")?;
        let _ver = req_parts.next().ok_or("missing HTTP version")?;
        if req_parts.next().is_some() {
            return Err("malformed HTTP request line".into());
        }
        let path = target.split('?').next().unwrap_or(target).to_string();

        let mut headers = BTreeMap::new();
        for line in lines.filter(|l| !l.is_empty()) {
            let (name, val) = line.split_once(':').ok_or("malformed HTTP header")?;
            headers.insert(name.trim().to_ascii_lowercase(), val.trim().to_string());
        }
        let body = self.read_body(&headers)?;
        Ok(Some(HttpRequest {
            method,
            path,
            headers,
            body,
        }))
    }

    fn read_body(&mut self, headers: &BTreeMap<String, String>) -> Result<Vec<u8>, String> {
        if headers
            .get("transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
        {
            return self.read_chunked_body();
        }
        let Some(cl_raw) = headers.get("content-length") else {
            return Ok(Vec::new());
        };
        let len = cl_raw
            .parse::<usize>()
            .map_err(|_| format!("invalid Content-Length: {cl_raw}"))?;
        if len > MAX_BODY_BYTES {
            return Err(format!("Content-Length {len} exceeds MAX_BODY_BYTES"));
        }
        self.read_exact_bytes(len)
    }

    fn read_chunked_body(&mut self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        loop {
            let size_line = self.read_crlf_line(1024)?;
            let hex = size_line.split(';').next().unwrap_or("").trim();
            if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("invalid chunk size '{hex}'"));
            }
            let chunk_len = usize::from_str_radix(hex, 16).map_err(|_| "chunk size overflow")?;
            if chunk_len == 0 {
                let mut trailer_bytes = 0usize;
                loop {
                    let trailer = self.read_crlf_line(4096)?;
                    trailer_bytes = trailer_bytes
                        .checked_add(trailer.len() + 2)
                        .ok_or("trailer overflow")?;
                    if trailer_bytes > MAX_HEADER_BYTES {
                        return Err("trailers exceed MAX_HEADER_BYTES".into());
                    }
                    if trailer.is_empty() {
                        return Ok(out);
                    }
                }
            }
            let total = out
                .len()
                .checked_add(chunk_len)
                .ok_or("chunked body overflow")?;
            if total > MAX_BODY_BYTES {
                return Err("chunked body exceeds MAX_BODY_BYTES".into());
            }
            out.extend_from_slice(&self.read_exact_bytes(chunk_len)?);
            if !self.read_crlf_line(2)?.is_empty() {
                return Err("missing CRLF after chunk".into());
            }
        }
    }
}

/// Single Anthropic Server-Sent Event frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: &'static str,
    pub data: String,
}

impl SseEvent {
    pub fn encode(&self) -> String {
        format!("event: {}\ndata: {}\n\n", self.event, self.data)
    }
}

fn json_str(s: &str) -> String {
    Value::from(s).to_json_string()
}
fn sse(event: &'static str, data: impl Into<String>) -> SseEvent {
    SseEvent {
        event,
        data: data.into(),
    }
}

fn split_utf8_chunks(input: &str, max_parts: usize) -> Vec<&str> {
    if input.len() <= 1 || max_parts <= 1 {
        return vec![input];
    }
    let parts = max_parts.min(input.len());
    let step = input.len() / parts;
    let (mut out, mut start) = (Vec::with_capacity(parts), 0);
    for i in 1..parts {
        let mut idx = (i * step).min(input.len());
        while idx < input.len() && !input.is_char_boundary(idx) {
            idx += 1;
        }
        if idx > start && idx < input.len() {
            out.push(&input[start..idx]);
            start = idx;
        }
    }
    if start < input.len() {
        out.push(&input[start..]);
    }
    out
}

fn build_sse_envelope(
    model: &str,
    msg_id: &str,
    block_json: &str,
    deltas: Vec<String>,
    stop_reason: &str,
    output_tokens: i64,
) -> Vec<SseEvent> {
    let mut events = Vec::with_capacity(deltas.len() + 5);
    events.push(sse("message_start", format!(
        r#"{{"type":"message_start","message":{{"id":{},"type":"message","role":"assistant","content":[],"model":{},"stop_reason":null,"stop_sequence":null,"usage":{{"input_tokens":100,"output_tokens":1}}}}}}"#,
        json_str(msg_id), json_str(model)
    )));
    events.push(sse(
        "content_block_start",
        format!(r#"{{"type":"content_block_start","index":0,"content_block":{block_json}}}"#),
    ));
    for delta in deltas {
        events.push(sse(
            "content_block_delta",
            format!(r#"{{"type":"content_block_delta","index":0,"delta":{delta}}}"#),
        ));
    }
    events.push(sse(
        "content_block_stop",
        r#"{"type":"content_block_stop","index":0}"#,
    ));
    events.push(sse("message_delta", format!(
        r#"{{"type":"message_delta","delta":{{"stop_reason":{},"stop_sequence":null}},"usage":{{"output_tokens":{output_tokens}}}}}"#,
        json_str(stop_reason)
    )));
    events.push(sse("message_stop", r#"{"type":"message_stop"}"#));
    events
}

/// Encodes a `tool_use` turn as a multi-chunk Anthropic SSE stream.
pub fn encode_tool_use_sse(
    model: &str,
    msg_id: &str,
    tool_id: &str,
    tool_name: &str,
    input: &Value,
) -> Vec<SseEvent> {
    let raw = input.to_json_string();
    let deltas = split_utf8_chunks(&raw, 3)
        .into_iter()
        .map(|c| {
            format!(
                r#"{{"type":"input_json_delta","partial_json":{}}}"#,
                json_str(c)
            )
        })
        .collect();
    let block = format!(
        r#"{{"type":"tool_use","id":{},"name":{},"input":{{}}}}"#,
        json_str(tool_id),
        json_str(tool_name)
    );
    build_sse_envelope(model, msg_id, &block, deltas, "tool_use", 42)
}

/// Encodes an `end_turn` text response as a multi-chunk Anthropic SSE stream.
pub fn encode_text_sse(model: &str, msg_id: &str, text: &str) -> Vec<SseEvent> {
    let deltas = split_utf8_chunks(text, 3)
        .into_iter()
        .map(|c| format!(r#"{{"type":"text_delta","text":{}}}"#, json_str(c)))
        .collect();
    build_sse_envelope(
        model,
        msg_id,
        r#"{"type":"text","text":""}"#,
        deltas,
        "end_turn",
        12,
    )
}

/// Writes an HTTP/1.1 200 SSE response containing all encoded event frames.
pub fn write_sse_response<W: Write>(writer: &mut W, events: &[SseEvent]) -> io::Result<()> {
    writer.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
    )?;
    for ev in events {
        writer.write_all(ev.encode().as_bytes())?;
    }
    writer.flush()
}

/// Writes a non-streaming HTTP/1.1 JSON response with `Content-Length` and `Connection: close`.
pub fn write_json_response<W: Write>(
    writer: &mut W,
    status: u16,
    reason: &str,
    body: &str,
) -> io::Result<()> {
    let hdr = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: \
         {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    writer.write_all(hdr.as_bytes())?;
    writer.write_all(body.as_bytes())?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    struct SplitEintrReader<'a> {
        data: &'a [u8],
        pos: usize,
        step: usize,
        eintr: bool,
    }

    impl<'a> Read for SplitEintrReader<'a> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.eintr = !self.eintr;
            if self.eintr {
                return Err(io::Error::from(ErrorKind::Interrupted));
            }
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            let n = self.step.min(buf.len()).min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn parses_content_length_and_strips_query() {
        let raw = b"POST /v1/messages?beta=true HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Api-Key: sk-test\r\nContent-Length: 13\r\n\r\n{\"hello\":123}";
        let mut reader = ConnReader::new(SplitEintrReader {
            data: raw,
            pos: 0,
            step: 7,
            eintr: false,
        });
        let req = reader.read_request().expect("ok").expect("some");
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/v1/messages");
        assert_eq!(req.header("x-api-key"), Some("sk-test"));
        assert_eq!(req.body, b"{\"hello\":123}");
        assert!(reader.read_request().expect("eof").is_none());
    }

    #[test]
    fn parses_chunked_body_with_extensions_and_trailers() {
        let raw = b"POST /v1/messages HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5;ext=1\r\nhello\r\n6\r\n world\r\n0\r\nX-Trailer: done\r\n\r\n";
        let req = ConnReader::new(Cursor::new(raw.as_slice()))
            .read_request()
            .expect("ok")
            .expect("some");
        assert_eq!(req.body, b"hello world");
    }

    #[test]
    fn rejects_malformed_chunked_size() {
        let raw = b"POST /v1/messages HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n+5\r\nhello\r\n0\r\n\r\n";
        assert!(
            ConnReader::new(Cursor::new(raw.as_slice()))
                .read_request()
                .is_err()
        );
    }

    #[test]
    fn rejects_oversized_headers_and_body() {
        assert!(
            ConnReader::new(Cursor::new(vec![b'a'; MAX_HEADER_BYTES + 16]))
                .read_request()
                .is_err()
        );
        let cl = format!(
            "POST /v1/messages HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        assert!(
            ConnReader::new(Cursor::new(cl.into_bytes()))
                .read_request()
                .is_err()
        );
    }

    #[test]
    fn encodes_multichunk_sse_safely_with_utf8() {
        let input = Value::obj([("msg", "你好世界CLAUDE".into())]);
        let events = encode_tool_use_sse("claude-opus-5-5", "msg_1", "toolu_1", "Write", &input);
        assert_eq!(events.first().map(|e| e.event), Some("message_start"));
        assert_eq!(events.last().map(|e| e.event), Some("message_stop"));
        let delta_json: String = events
            .iter()
            .filter(|e| e.event == "content_block_delta")
            .filter_map(|e| {
                Value::parse(&e.data)
                    .ok()?
                    .get("delta")?
                    .get_str("partial_json")
                    .map(str::to_string)
            })
            .collect();
        assert_eq!(delta_json, input.to_json_string());

        let text_events = encode_text_sse("claude-opus-5-5", "msg_2", "结果OK!");
        let text: String = text_events
            .iter()
            .filter(|e| e.event == "content_block_delta")
            .filter_map(|e| {
                Value::parse(&e.data)
                    .ok()?
                    .get("delta")?
                    .get_str("text")
                    .map(str::to_string)
            })
            .collect();
        assert_eq!(text, "结果OK!");
    }
}
