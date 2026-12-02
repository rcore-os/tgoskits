use std::{
    collections::BTreeMap,
    fmt::Write as _,
    io::{self, ErrorKind, Read, Write},
};

use crate::{ToolCall, json::quote};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const USAGE_START: &str = r#"{"input_tokens":16,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":0}"#;
const USAGE_END: &str = r#"{"input_tokens":16,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":8}"#;

pub const COUNT_TOKENS_JSON: &str = r#"{"input_tokens":16}"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

fn err_invalid(msg: impl ToString) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, msg.to_string())
}

fn err_eof(msg: &str) -> io::Error {
    io::Error::new(ErrorKind::UnexpectedEof, msg)
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn read_retry<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match r.read(buf) {
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            res => return res,
        }
    }
}

fn fill_to<R: Read>(r: &mut R, buf: &mut Vec<u8>, target: usize) -> io::Result<()> {
    let mut tmp = [0u8; 4096];
    while buf.len() < target {
        let want = (target - buf.len()).min(tmp.len());
        let n = read_retry(r, &mut tmp[..want])?;
        if n == 0 {
            return Err(err_eof("truncated http body"));
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Ok(())
}

fn read_crlf_line<R: Read>(r: &mut R, raw: &mut Vec<u8>, pos: &mut usize) -> io::Result<String> {
    let mut tmp = [0u8; 256];
    loop {
        if let Some(rel) = find_bytes(&raw[*pos..], b"\r\n") {
            let line = std::str::from_utf8(&raw[*pos..*pos + rel])
                .map_err(err_invalid)?
                .to_string();
            *pos += rel + 2;
            return Ok(line);
        }
        if raw.len().saturating_sub(*pos) >= MAX_HEADER_BYTES {
            return Err(err_invalid("chunk line too large"));
        }
        let n = read_retry(r, &mut tmp)?;
        if n == 0 {
            return Err(err_eof("truncated chunk line"));
        }
        raw.extend_from_slice(&tmp[..n]);
    }
}

pub fn read_request<R: Read>(reader: &mut R) -> io::Result<HttpRequest> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let head_end = loop {
        if let Some(pos) = find_bytes(&buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(err_invalid("http headers too large"));
        }
        let n = read_retry(reader, &mut tmp)?;
        if n == 0 {
            return Err(err_eof("eof before http headers"));
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let head = std::str::from_utf8(&buf[..head_end]).map_err(err_invalid)?;
    let mut lines = head.split("\r\n");
    let mut parts = lines
        .next()
        .ok_or_else(|| err_invalid("missing request line"))?
        .split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| err_invalid("missing method"))?
        .into();
    let path = parts
        .next()
        .ok_or_else(|| err_invalid("missing path"))?
        .into();

    let mut headers = BTreeMap::new();
    for line in lines.filter(|l| !l.is_empty()) {
        let (k, v) = line
            .split_once(':')
            .ok_or_else(|| err_invalid("bad header"))?;
        let val = v.trim();
        headers
            .entry(k.trim().to_ascii_lowercase())
            .and_modify(|prev: &mut String| {
                prev.push_str(", ");
                prev.push_str(val);
            })
            .or_insert_with(|| val.to_string());
    }

    let mut rest = buf[head_end + 4..].to_vec();
    let chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let body = if chunked {
        let (mut pos, mut out) = (0, Vec::new());
        loop {
            let line = read_crlf_line(reader, &mut rest, &mut pos)?;
            let hex = line.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(hex, 16).map_err(err_invalid)?;
            if size == 0 {
                while !read_crlf_line(reader, &mut rest, &mut pos)?.is_empty() {}
                break out;
            }
            if out
                .len()
                .checked_add(size)
                .filter(|&total| total <= MAX_BODY_BYTES)
                .is_none()
            {
                return Err(err_invalid("http body too large"));
            }
            let chunk_end = pos
                .checked_add(size)
                .ok_or_else(|| err_invalid("chunk offset overflow"))?;
            let crlf_end = chunk_end
                .checked_add(2)
                .ok_or_else(|| err_invalid("chunk offset overflow"))?;
            fill_to(reader, &mut rest, crlf_end)?;
            if &rest[chunk_end..crlf_end] != b"\r\n" {
                return Err(err_invalid("missing chunk crlf"));
            }
            out.extend_from_slice(&rest[pos..chunk_end]);
            pos = crlf_end;
        }
    } else {
        let len = match headers.get("content-length") {
            Some(v) => v.parse::<usize>().map_err(err_invalid)?,
            None => 0,
        };
        if len > MAX_BODY_BYTES {
            return Err(err_invalid("http body too large"));
        }
        rest.truncate(len);
        fill_to(reader, &mut rest, len)?;
        rest
    };

    Ok(HttpRequest {
        method,
        path,
        headers,
        body,
    })
}

pub fn write_response<W: Write>(
    writer: &mut W,
    status: u16,
    reason: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n");
    for (k, v) in extra_headers {
        let _ = write!(head, "{k}: {v}\r\n");
    }
    let _ = write!(
        head,
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    writer.write_all(head.as_bytes())?;
    writer.write_all(body)?;
    writer.flush()
}

pub fn split_utf8_chunks(s: &str) -> Vec<&str> {
    let n = s.chars().count();
    if n <= 1 {
        return vec![s];
    }
    let mid = s
        .char_indices()
        .nth(n / 2)
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    vec![&s[..mid], &s[mid..]]
}

fn push_sse(out: &mut String, event: &str, data: &str) {
    let _ = writeln!(out, "event: {event}\ndata: {data}\n");
}

fn push_start(out: &mut String, model: &str, id: &str) {
    push_sse(
        out,
        "message_start",
        &format!(
            r#"{{"type":"message_start","message":{{"id":{},"type":"message","role":"assistant","content":[],"model":{},"stop_reason":null,"stop_sequence":null,"usage":{USAGE_START}}}}}"#,
            quote(id),
            quote(model),
        ),
    );
}

fn push_end(out: &mut String, stop_reason: &str) {
    push_sse(
        out,
        "message_delta",
        &format!(
            r#"{{"type":"message_delta","delta":{{"stop_reason":{},"stop_sequence":null}},"usage":{USAGE_END}}}"#,
            quote(stop_reason),
        ),
    );
    push_sse(out, "message_stop", r#"{"type":"message_stop"}"#);
}

pub fn text_sse(model: &str, msg_id: &str, text: &str) -> String {
    let mut out = String::new();
    push_start(&mut out, model, msg_id);
    push_sse(
        &mut out,
        "content_block_start",
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
    );
    for chunk in split_utf8_chunks(text) {
        push_sse(
            &mut out,
            "content_block_delta",
            &format!(
                r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":{}}}}}"#,
                quote(chunk),
            ),
        );
    }
    push_sse(
        &mut out,
        "content_block_stop",
        r#"{"type":"content_block_stop","index":0}"#,
    );
    push_end(&mut out, "end_turn");
    out
}

pub fn tool_uses_sse(model: &str, msg_id: &str, calls: &[ToolCall]) -> String {
    let mut out = String::new();
    push_start(&mut out, model, msg_id);
    for (idx, c) in calls.iter().enumerate() {
        push_sse(
            &mut out,
            "content_block_start",
            &format!(
                r#"{{"type":"content_block_start","index":{idx},"content_block":{{"type":"tool_use","id":{},"name":{},"input":{{}}}}}}"#,
                quote(&c.id),
                quote(&c.name),
            ),
        );
        for chunk in split_utf8_chunks(&c.input_json) {
            push_sse(
                &mut out,
                "content_block_delta",
                &format!(
                    r#"{{"type":"content_block_delta","index":{idx},"delta":{{"type":"input_json_delta","partial_json":{}}}}}"#,
                    quote(chunk),
                ),
            );
        }
        push_sse(
            &mut out,
            "content_block_stop",
            &format!(r#"{{"type":"content_block_stop","index":{idx}}}"#),
        );
    }
    push_end(&mut out, "tool_use");
    out
}

pub fn text_json(model: &str, msg_id: &str, text: &str) -> String {
    format!(
        r#"{{"id":{},"type":"message","role":"assistant","content":[{{"type":"text","text":{}}}],"model":{},"stop_reason":"end_turn","stop_sequence":null,"usage":{USAGE_END}}}"#,
        quote(msg_id),
        quote(text),
        quote(model),
    )
}

pub fn tool_uses_json(model: &str, msg_id: &str, calls: &[ToolCall]) -> String {
    let blocks: Vec<_> = calls
        .iter()
        .map(|c| {
            format!(
                r#"{{"type":"tool_use","id":{},"name":{},"input":{}}}"#,
                quote(&c.id),
                quote(&c.name),
                c.input_json,
            )
        })
        .collect();
    format!(
        r#"{{"id":{},"type":"message","role":"assistant","content":[{}],"model":{},"stop_reason":"tool_use","stop_sequence":null,"usage":{USAGE_END}}}"#,
        quote(msg_id),
        blocks.join(","),
        quote(model),
    )
}

pub fn error_json(error_type: &str, message: &str) -> String {
    format!(
        r#"{{"type":"error","error":{{"type":{},"message":{}}}}}"#,
        quote(error_type),
        quote(message),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::{self, Json};

    struct FragReader<'a>(&'a [u8], usize, usize);
    impl<'a> Read for FragReader<'a> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = (self.0.len() - self.1).min(self.2).min(buf.len());
            buf[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
            self.1 += n;
            Ok(n)
        }
    }

    #[test]
    fn parses_content_length_and_chunked_with_partial_reads() {
        let body = r#"{"stream":true}"#;
        let raw = format!(
            "POST /v1/messages HTTP/1.1\r\nCoNtEnT-LeNgTh: {}\r\nX-Api-Key: k\r\n\r\n{body}",
            body.len()
        );
        let req = read_request(&mut FragReader(raw.as_bytes(), 0, 3)).unwrap();
        assert_eq!(req.headers.get("x-api-key").map(String::as_str), Some("k"));
        assert_eq!(req.body, body.as_bytes());

        let chunked = concat!(
            "POST /v1/messages HTTP/1.1\r\nTransfer-Encoding: Chunked\r\n\r\n",
            "7;ext=1\r\n{\"a\":1,\r\n9\r\n\"b\":\"ok\"}\r\n0\r\nX-Tr: 1\r\n\r\n"
        );
        let req2 = read_request(&mut FragReader(chunked.as_bytes(), 0, 2)).unwrap();
        assert_eq!(req2.body, br#"{"a":1,"b":"ok"}"#);

        struct EintrReader<R>(R, bool);
        impl<R: Read> Read for EintrReader<R> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.1 = !self.1;
                if self.1 {
                    return Err(io::Error::new(ErrorKind::Interrupted, "eintr"));
                }
                self.0.read(buf)
            }
        }
        let req3 = read_request(&mut EintrReader(
            FragReader(chunked.as_bytes(), 0, 3),
            false,
        ))
        .unwrap();
        assert_eq!(req3.body, br#"{"a":1,"b":"ok"}"#);

        let huge_cl = format!(
            "POST /v1/messages HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        assert!(read_request(&mut huge_cl.as_bytes()).is_err());

        let huge_chunk =
            "POST /v1/messages HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\n";
        assert!(read_request(&mut huge_chunk.as_bytes()).is_err());
    }

    #[test]
    fn sse_and_json_builders_emit_valid_utf8_chunks() {
        let sse = text_sse("claude-sonnet-4-6", "m1", "你好世界");
        let deltas: Vec<_> = sse
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| {
                json::parse(d)
                    .unwrap()
                    .get("delta")?
                    .get("text")?
                    .as_str()
                    .map(str::to_string)
            })
            .collect();
        assert!(deltas.len() >= 2 && deltas.concat() == "你好世界");

        let call = crate::bash_call("t1", "echo 中文");
        let tsse = tool_uses_sse("claude-sonnet-4-6", "m2", std::slice::from_ref(&call));
        let parts: Vec<_> = tsse
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| {
                json::parse(d)
                    .unwrap()
                    .get("delta")?
                    .get("partial_json")?
                    .as_str()
                    .map(str::to_string)
            })
            .collect();
        assert!(parts.len() >= 2 && parts.concat() == call.input_json);

        let tj = json::parse(&text_json("m", "id1", "ok")).unwrap();
        assert_eq!(
            tj.get("stop_reason").and_then(Json::as_str),
            Some("end_turn")
        );
        let err = json::parse(&error_json("rate_limit_error", "slow")).unwrap();
        assert_eq!(
            err.get("error")
                .and_then(|e| e.get("type"))
                .and_then(Json::as_str),
            Some("rate_limit_error")
        );
    }
}
