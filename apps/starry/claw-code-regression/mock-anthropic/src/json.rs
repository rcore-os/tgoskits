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

    pub fn as_arr(&self) -> Option<&[Json]> {
        if let Self::Arr(a) = self {
            Some(a)
        } else {
            None
        }
    }

    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Self::Obj(pairs) => pairs.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub(crate) fn to_compact_string(&self) -> String {
        match self {
            Self::Null => "null".into(),
            Self::Bool(b) => b.to_string(),
            Self::Num(n) => n.clone(),
            Self::Str(s) => quote(s),
            Self::Arr(a) => {
                let items: Vec<_> = a.iter().map(Self::to_compact_string).collect();
                format!("[{}]", items.join(","))
            }
            Self::Obj(o) => {
                let items: Vec<_> = o
                    .iter()
                    .map(|(k, v)| format!("{}:{}", quote(k), v.to_compact_string()))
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

pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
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
    out.push('"');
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
    fn parses_escapes_surrogates_and_nested_tool_result() {
        let raw = r#"{"stream":true,"n":-42.5e2,"x":null,"s":"a\"b\\c\/d\be\ff\ng\rh\ti\u0041\uD83D\uDE00","messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":[{"type":"text","text":"l1\nl2\\end"}]}]}]}"#;
        let v = parse(raw).unwrap();
        assert_eq!(v.get("stream").and_then(Json::as_bool), Some(true));
        assert_eq!(v.get("n"), Some(&Json::Num("-42.5e2".into())));
        assert_eq!(v.get("x"), Some(&Json::Null));
        assert_eq!(
            v.get("s").and_then(Json::as_str),
            Some("a\"b\\c/d\x08e\x0cf\ng\rh\tiA😀")
        );
        let tr = &v.get("messages").and_then(Json::as_arr).unwrap()[0]
            .get("content")
            .and_then(Json::as_arr)
            .unwrap()[0];
        assert_eq!(tr.get("tool_use_id").and_then(Json::as_str), Some("t1"));
        assert_eq!(tr.get("is_error").and_then(Json::as_bool), Some(true));
        let txt = tr.get("content").and_then(Json::as_arr).unwrap()[0]
            .get("text")
            .and_then(Json::as_str);
        assert_eq!(txt, Some("l1\nl2\\end"));
    }

    #[test]
    fn quote_roundtrips_and_parser_rejects_malformed() {
        let s = "hi \"w\" \\ \n\r\t\x00\x1f中文";
        let q = quote(s);
        assert!(q.contains("\\u0000") && q.contains("\\u001f"));
        assert_eq!(parse(&q).unwrap().as_str(), Some(s));
        for bad in [
            "{]",
            "1 x",
            "\"\\uD83D\"",
            "\"\\uDC00\"",
            "\"\\u你好\"",
            "\"\\u+123\"",
            "\"a\nb\"",
        ] {
            assert!(parse(bad).is_err(), "expected error for {bad}");
        }
    }
}
