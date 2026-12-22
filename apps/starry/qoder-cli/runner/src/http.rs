//! Compact pure-`std` HTTP/1.1 request parser and response/SSE writers.

use std::{
    collections::BTreeMap,
    io::{self, ErrorKind, Read, Write},
    net::TcpStream,
};

pub const MAX_HEADER_BYTES: usize = 64 * 1024;
pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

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

/// Buffered reader wrapper that retries `EINTR` and preserves leftover bytes.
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

    /// Reads the next HTTP/1.1 request, returning `Ok(None)` on clean EOF.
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

/// Escapes a string as a JSON string literal (including surrounding quotes).
pub fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Writes a complete `Content-Length` HTTP response and closes the connection.
pub fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &str,
) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: \
         {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

/// Streams server-sent `data:` frames terminated by `[DONE]`.
pub fn write_sse_stream(stream: &mut TcpStream, chunks: &[String]) -> io::Result<()> {
    stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
    )?;
    for chunk in chunks {
        stream.write_all(b"data: ")?;
        stream.write_all(chunk.as_bytes())?;
        stream.write_all(b"\n\n")?;
        stream.flush()?;
    }
    stream.write_all(b"data: [DONE]\n\n")?;
    stream.flush()
}
