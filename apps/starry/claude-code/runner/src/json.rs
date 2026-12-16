//! Compact pure-`std` JSON parser and serializer.

use std::{collections::BTreeMap, fmt::Write as _};

const MAX_JSON_DEPTH: usize = 128;

/// Dynamic JSON value representation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<Value>),
    Object(BTreeMap<String, Value>),
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Self::String(s.to_string())
    }
}
impl From<String> for Value {
    fn from(s: String) -> Self {
        Self::String(s)
    }
}
impl From<i64> for Value {
    fn from(n: i64) -> Self {
        Self::Number(n.to_string())
    }
}
impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Self::Bool(b)
    }
}

impl Value {
    /// Constructs a JSON object from key-value pairs.
    pub fn obj<const N: usize>(entries: [(&str, Value); N]) -> Self {
        Self::Object(
            entries
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        )
    }

    /// Parses a complete JSON document from `input`.
    pub fn parse(input: &str) -> Result<Self, String> {
        let mut p = Parser {
            src: input,
            bytes: input.as_bytes(),
            pos: 0,
        };
        let val = p.parse_value(0)?;
        p.skip_ws();
        if p.pos != p.bytes.len() {
            return Err(format!("trailing JSON data at byte {}", p.pos));
        }
        Ok(val)
    }

    /// Serializes this value into compact JSON text.
    pub fn to_json_string(&self) -> String {
        let mut out = String::new();
        self.write_json(&mut out);
        out
    }

    pub fn as_str(&self) -> Option<&str> {
        if let Self::String(s) = self {
            Some(s)
        } else {
            None
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        if let Self::Bool(b) = self {
            Some(*b)
        } else {
            None
        }
    }
    pub fn as_array(&self) -> Option<&[Value]> {
        if let Self::Array(items) = self {
            Some(items)
        } else {
            None
        }
    }
    pub fn get(&self, key: &str) -> Option<&Value> {
        if let Self::Object(map) = self {
            map.get(key)
        } else {
            None
        }
    }
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Self::as_str)
    }

    fn write_json(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Number(raw) => out.push_str(raw),
            Self::String(s) => write_escaped_string(s, out),
            Self::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write_json(out);
                }
                out.push(']');
            }
            Self::Object(map) => {
                out.push('{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_escaped_string(k, out);
                    out.push(':');
                    v.write_json(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_escaped_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

struct Parser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn expect(&mut self, expected: u8) -> Result<(), String> {
        if self.peek() == Some(expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err(format!(
                "expected '{}' at byte {}",
                expected as char, self.pos
            ))
        }
    }

    fn consume_digits(&mut self) -> bool {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        self.pos > start
    }

    fn parse_value(&mut self, depth: usize) -> Result<Value, String> {
        if depth >= MAX_JSON_DEPTH {
            return Err("JSON nesting depth exceeded".into());
        }
        self.skip_ws();
        match self.peek() {
            Some(b'n') => self.parse_lit(b"null", Value::Null),
            Some(b't') => self.parse_lit(b"true", Value::Bool(true)),
            Some(b'f') => self.parse_lit(b"false", Value::Bool(false)),
            Some(b'"') => self.parse_string().map(Value::String),
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'{') => self.parse_object(depth + 1),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            other => Err(format!(
                "unexpected byte {:?} at {}",
                other.map(char::from),
                self.pos
            )),
        }
    }

    fn parse_lit(&mut self, lit: &[u8], val: Value) -> Result<Value, String> {
        let end = self.pos.checked_add(lit.len()).ok_or("offset overflow")?;
        if self.bytes.get(self.pos..end) != Some(lit) {
            return Err(format!("invalid literal at byte {}", self.pos));
        }
        self.pos = end;
        Ok(val)
    }

    fn parse_delimited<F>(&mut self, open: u8, close: u8, mut item: F) -> Result<(), String>
    where
        F: FnMut(&mut Self) -> Result<(), String>,
    {
        self.expect(open)?;
        self.skip_ws();
        if self.peek() == Some(close) {
            self.pos += 1;
            return Ok(());
        }
        loop {
            item(self)?;
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b) if b == close => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => {
                    return Err(format!(
                        "expected ',' or '{}' at byte {}",
                        close as char, self.pos
                    ));
                }
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<Value, String> {
        let mut items = Vec::new();
        self.parse_delimited(b'[', b']', |p| {
            items.push(p.parse_value(depth)?);
            Ok(())
        })?;
        Ok(Value::Array(items))
    }

    fn parse_object(&mut self, depth: usize) -> Result<Value, String> {
        let mut map = BTreeMap::new();
        self.parse_delimited(b'{', b'}', |p| {
            p.skip_ws();
            let key = p.parse_string()?;
            p.skip_ws();
            p.expect(b':')?;
            map.insert(key, p.parse_value(depth)?);
            Ok(())
        })?;
        Ok(Value::Object(map))
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let run_start = self.pos;
            while let Some(&b) = self.bytes.get(self.pos) {
                if b < 0x20 || b == b'"' || b == b'\\' {
                    break;
                }
                self.pos += 1;
            }
            if self.pos > run_start {
                out.push_str(&self.src[run_start..self.pos]);
            }
            match self.peek() {
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.pos += 1;
                    let esc = self.peek().ok_or("unterminated escape sequence")?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => out.push(self.parse_unicode_escape()?),
                        other => return Err(format!("invalid escape '\\{}'", other as char)),
                    }
                }
                Some(b) => return Err(format!("unescaped control byte 0x{b:02x} at {}", self.pos)),
                None => break,
            }
        }
        Err("unterminated JSON string".into())
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        let end = self.pos.checked_add(4).ok_or("offset overflow")?;
        let slice = self
            .src
            .get(self.pos..end)
            .ok_or("truncated \\uXXXX escape")?;
        if !slice.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("non-hex \\uXXXX escape at byte {}", self.pos));
        }
        let code = u16::from_str_radix(slice, 16).map_err(|e| e.to_string())?;
        self.pos = end;
        Ok(code)
    }

    fn parse_unicode_escape(&mut self) -> Result<char, String> {
        let code = self.parse_hex4()?;
        if (0xD800..=0xDBFF).contains(&code) {
            let next = self.pos.checked_add(2).ok_or("offset overflow")?;
            if self.bytes.get(self.pos..next) != Some(b"\\u") {
                return Err(format!("unpaired high surrogate 0x{code:04x}"));
            }
            self.pos = next;
            let low = self.parse_hex4()?;
            if !(0xDC00..=0xDFFF).contains(&low) {
                return Err(format!("invalid low surrogate 0x{low:04x}"));
            }
            let cp = 0x10000u32
                .checked_add(u32::from(code - 0xD800) << 10)
                .and_then(|v| v.checked_add(u32::from(low - 0xDC00)))
                .ok_or("surrogate codepoint overflow")?;
            return char::from_u32(cp).ok_or_else(|| format!("invalid codepoint 0x{cp:06x}"));
        }
        if (0xDC00..=0xDFFF).contains(&code) {
            return Err(format!("unpaired low surrogate 0x{code:04x}"));
        }
        char::from_u32(u32::from(code)).ok_or_else(|| format!("invalid codepoint 0x{code:04x}"))
    }

    fn parse_number(&mut self) -> Result<Value, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.consume_digits();
            }
            _ => return Err(format!("invalid number at byte {start}")),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !self.consume_digits() {
                return Err(format!("invalid fraction at {}", self.pos));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.consume_digits() {
                return Err(format!("invalid exponent at {}", self.pos));
            }
        }
        Ok(Value::Number(self.src[start..self.pos].to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_nested_and_escapes() {
        let raw = r#"{"arr":[1,-42,3.5e-2,true,false,null,"a\nb\tc\"\\/\b\f"],"obj":{"k":"v"}}"#;
        let parsed = Value::parse(raw).expect("valid json");
        assert_eq!(parsed.get("obj").and_then(|v| v.get_str("k")), Some("v"));
        assert_eq!(
            parsed,
            Value::parse(&parsed.to_json_string()).expect("roundtrip")
        );
    }

    #[test]
    fn unicode_bmp_and_surrogate_pairs() {
        let raw = r#"{"zh":"\u4e2d\u6587","emoji":"\ud83d\ude00","ctrl":"\u0001"}"#;
        let parsed = Value::parse(raw).expect("unicode json");
        assert_eq!(parsed.get_str("zh"), Some("中文"));
        assert_eq!(parsed.get_str("emoji"), Some("😀"));
        assert_eq!(parsed.get_str("ctrl"), Some("\u{0001}"));
        assert_eq!(
            parsed,
            Value::parse(&parsed.to_json_string()).expect("reparse")
        );
    }

    #[test]
    fn large_multikib_utf8_roundtrip() {
        let big = "中文😀line\n\"quoted\"\\path\t".repeat(2800);
        assert!(big.len() >= 64 * 1024);
        let doc = Value::obj([("big", big.as_str().into())]);
        let parsed = Value::parse(&doc.to_json_string()).expect("large utf8 parse");
        assert_eq!(parsed.get_str("big"), Some(big.as_str()));
    }

    #[test]
    fn rejects_malformed_inputs() {
        for bad in [
            r#"{"a":"\ud83d"}"#,
            r#"{"a":"\udc00"}"#,
            r#"{"a":"\u12xz"}"#,
            r#"{"a":1} trailing"#,
            r#"{"a":"#,
        ] {
            assert!(Value::parse(bad).is_err(), "expected error for {bad}");
        }
    }
}
