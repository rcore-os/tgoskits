use std::fmt::Write as _;

const MAX_DEPTH: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    /// Parse a complete JSON document. Trailing non-whitespace is an error.
    pub fn parse(input: &str) -> Result<Json, String> {
        parse(input)
    }

    /// Escape a string for embedding in a JSON string literal (without the
    /// surrounding quotes; the result is what goes between them).
    pub fn quote(s: &str) -> String {
        quote(s)
    }

    fn compact_string(s: &str) -> String {
        format!("\"{}\"", quote(s))
    }

    pub fn as_str(&self) -> Option<&str> {
        if let Self::Str(s) = self {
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

    pub fn as_i64(&self) -> Option<i64> {
        if let Self::Num(n) = self {
            n.parse().ok()
        } else {
            None
        }
    }

    pub fn as_array(&self) -> Option<&[Json]> {
        if let Self::Arr(a) = self {
            Some(a)
        } else {
            None
        }
    }

    /// Object member lookup; the last occurrence wins for duplicate keys.
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Self::Obj(pairs) => pairs.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Encode as compact JSON (no insignificant whitespace).
    pub fn to_compact_string(&self) -> String {
        match self {
            Self::Null => "null".into(),
            Self::Bool(b) => b.to_string(),
            Self::Num(n) => n.clone(),
            Self::Str(s) => Self::compact_string(s),
            Self::Arr(a) => {
                let items: Vec<_> = a.iter().map(Self::to_compact_string).collect();
                format!("[{}]", items.join(","))
            }
            Self::Obj(o) => {
                let items: Vec<_> = o
                    .iter()
                    .map(|(k, v)| format!("{}:{}", Self::compact_string(k), v.to_compact_string()))
                    .collect();
                format!("{{{}}}", items.join(","))
            }
        }
    }
}

pub fn parse(input: &str) -> Result<Json, String> {
    let mut p = Parser {
        src: input,
        b: input.as_bytes(),
        i: 0,
    };
    p.ws();
    let v = p.value(0)?;
    p.ws();
    if p.i != p.b.len() {
        return Err(format!("trailing bytes at {}", p.i));
    }
    Ok(v)
}

/// Escape `s` for the body of a JSON string literal. The returned text does
/// not include the surrounding quotes; callers add them when encoding a
/// complete JSON string value.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

struct Parser<'a> {
    src: &'a str,
    b: &'a [u8],
    i: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.i += 1;
        }
    }

    fn eat(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.b[self.i..].starts_with(lit) {
            self.i += lit.len();
            Ok(())
        } else {
            Err(format!("unexpected token at {}", self.i))
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json, String> {
        if depth > MAX_DEPTH {
            return Err("json nesting depth exceeded".into());
        }
        self.ws();
        match self.peek() {
            Some(b'n') => self.eat(b"null").map(|_| Json::Null),
            Some(b't') => self.eat(b"true").map(|_| Json::Bool(true)),
            Some(b'f') => self.eat(b"false").map(|_| Json::Bool(false)),
            Some(b'"') => self.string().map(Json::Str),
            Some(b'[') => self.array(depth + 1),
            Some(b'{') => self.object(depth + 1),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => Err(format!("expected json value at {}", self.i)),
        }
    }

    fn string(&mut self) -> Result<String, String> {
        self.eat(b"\"")?;
        let mut out = String::new();
        let mut start = self.i;
        while let Some(byte) = self.peek() {
            match byte {
                b'"' => {
                    out.push_str(&self.src[start..self.i]);
                    self.i += 1;
                    return Ok(out);
                }
                b'\\' => {
                    out.push_str(&self.src[start..self.i]);
                    self.i += 1;
                    out.push(self.escape()?);
                    start = self.i;
                }
                0x00..=0x1f => return Err(format!("unescaped control char at {}", self.i)),
                _ => self.i += 1,
            }
        }
        Err("unterminated string".into())
    }

    fn escape(&mut self) -> Result<char, String> {
        let esc = self.peek().ok_or("unterminated escape")?;
        self.i += 1;
        match esc {
            b'"' => Ok('"'),
            b'\\' => Ok('\\'),
            b'/' => Ok('/'),
            b'b' => Ok('\x08'),
            b'f' => Ok('\x0c'),
            b'n' => Ok('\n'),
            b'r' => Ok('\r'),
            b't' => Ok('\t'),
            b'u' => {
                let hi = self.hex4()?;
                if (0xd800..=0xdbff).contains(&hi) {
                    self.eat(b"\\u")?;
                    let lo = self.hex4()?;
                    if !(0xdc00..=0xdfff).contains(&lo) {
                        return Err("invalid low surrogate".into());
                    }
                    let cp = 0x10000 + (((hi as u32 - 0xd800) << 10) | (lo as u32 - 0xdc00));
                    char::from_u32(cp).ok_or_else(|| "invalid unicode scalar".into())
                } else if (0xdc00..=0xdfff).contains(&hi) {
                    Err("unexpected low surrogate".into())
                } else {
                    char::from_u32(hi as u32).ok_or_else(|| "invalid unicode scalar".into())
                }
            }
            _ => Err(format!("invalid escape at {}", self.i - 1)),
        }
    }

    fn hex4(&mut self) -> Result<u16, String> {
        let end = self.i.checked_add(4).ok_or("truncated \\u escape")?;
        let bytes = self.b.get(self.i..end).ok_or("truncated \\u escape")?;
        if !bytes.iter().all(u8::is_ascii_hexdigit) {
            return Err(format!("invalid hex escape at {}", self.i));
        }
        let s =
            std::str::from_utf8(bytes).map_err(|_| format!("invalid hex escape at {}", self.i))?;
        self.i = end;
        u16::from_str_radix(s, 16).map_err(|_| format!("invalid hex `{s}`"))
    }

    fn digits(&mut self) -> Result<(), String> {
        if !matches!(self.peek(), Some(b'0'..=b'9')) {
            return Err(format!("expected digit at {}", self.i));
        }
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.i += 1;
        }
        Ok(())
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        match self.peek() {
            Some(b'0') => self.i += 1,
            Some(b'1'..=b'9') => self.digits()?,
            _ => return Err(format!("invalid number at {start}")),
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            self.digits()?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            self.digits()?;
        }
        Ok(Json::Num(self.src[start..self.i].to_string()))
    }

    fn array(&mut self, depth: usize) -> Result<Json, String> {
        self.eat(b"[")?;
        self.ws();
        let mut out = Vec::new();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(Json::Arr(out));
        }
        loop {
            out.push(self.value(depth)?);
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(Json::Arr(out));
                }
                _ => return Err(format!("expected `,` or `]` at {}", self.i)),
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<Json, String> {
        self.eat(b"{")?;
        self.ws();
        let mut out = Vec::new();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(Json::Obj(out));
        }
        loop {
            self.ws();
            let k = self.string()?;
            self.ws();
            self.eat(b":")?;
            out.push((k, self.value(depth)?));
            self.ws();
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Json::Obj(out));
                }
                _ => return Err(format!("expected `,` or `}}` at {}", self.i)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_object_nested_array_and_escapes() {
        let v = Json::parse(r#"{"a":1,"b":[true,null,"x\n你"],"c":{"d":"e"}}"#).unwrap();
        assert_eq!(v.get("a").unwrap().as_i64(), Some(1));
        assert_eq!(v.get("b").unwrap().as_array().unwrap().len(), 3);
        assert_eq!(
            v.get("b").unwrap().as_array().unwrap()[2].as_str(),
            Some("x\n你")
        );
    }

    #[test]
    fn rejects_truncated_and_trailing_input() {
        assert!(Json::parse(r#"{"a":1"#).is_err());
        assert!(Json::parse(r#"{"a":1} x"#).is_err());
    }

    #[test]
    fn quote_roundtrips_through_parser() {
        let raw = "a\"b\\c\n你\u{1}";
        let quoted = Json::quote(raw);
        let v = Json::parse(&format!("\"{quoted}\"")).unwrap();
        assert_eq!(v.as_str(), Some(raw));
    }

    #[test]
    fn rejects_malformed_input() {
        for bad in [
            "{]",
            "1 x",
            "\"\\uD83D\"",
            "\"\\uDC00\"",
            "\"\\u你好\"",
            "\"\\u+123\"",
            "\"a\nb\"",
            "[1,]",
            "{\"a\":1,}",
            "",
        ] {
            assert!(parse(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn parses_numbers_booleans_and_unicode_surrogates() {
        let v = parse(r#"{"n":-42.5e2,"t":true,"f":false,"z":null,"e":""}"#).unwrap();
        assert_eq!(v.get("n"), Some(&Json::Num("-42.5e2".into())));
        assert_eq!(v.get("n").and_then(Json::as_i64), None);
        assert_eq!(v.get("t").and_then(Json::as_bool), Some(true));
        assert_eq!(v.get("f").and_then(Json::as_bool), Some(false));
        assert_eq!(v.get("z"), Some(&Json::Null));
        assert_eq!(v.get("e").and_then(Json::as_str), Some(""));
        let s = parse(r#""\uD83D\uDE00 \u0041""#).unwrap();
        assert_eq!(s.as_str(), Some("😀 A"));
        assert_eq!(parse("[]").unwrap(), Json::Arr(vec![]));
        assert_eq!(parse("{}").unwrap(), Json::Obj(vec![]));
    }

    #[test]
    fn compact_encoding_roundtrips() {
        let raw = r#"{"a":[1,true,null,"x\ny"],"b":{}}"#;
        let v = parse(raw).unwrap();
        assert_eq!(parse(&v.to_compact_string()).unwrap(), v);
        assert_eq!(v.to_compact_string(), raw);
    }

    #[test]
    fn nesting_depth_is_bounded() {
        let deep = "[".repeat(MAX_DEPTH + 2) + &"]".repeat(MAX_DEPTH + 2);
        assert!(parse(&deep).is_err());
        let ok = "[".repeat(MAX_DEPTH) + &"]".repeat(MAX_DEPTH);
        assert!(parse(&ok).is_ok());
    }
}
