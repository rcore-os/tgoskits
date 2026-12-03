//! Incremental Server-Sent Events parser.
//!
//! Works on raw bytes so multi-byte UTF-8 sequences split across TCP reads
//! are only decoded once a complete line has arrived.

#[derive(Debug, Default)]
pub struct SseParser {
    /// Bytes received but not yet forming a complete line.
    pending: Vec<u8>,
    /// `data:` field values accumulated for the event being assembled.
    data: Vec<String>,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed raw bytes and return the `data:` payloads of events completed.
    ///
    /// Events are dispatched on the blank line that terminates them, per the
    /// SSE specification. Comments (`: ...`) and non-`data` fields are ignored.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        self.pending.extend_from_slice(bytes);
        let mut events = Vec::new();

        while let Some(newline) = self.pending.iter().position(|&byte| byte == b'\n') {
            let mut line: Vec<u8> = self.pending.drain(..=newline).collect();
            line.pop(); // trailing '\n'
            if line.last() == Some(&b'\r') {
                line.pop();
            }

            if line.is_empty() {
                if !self.data.is_empty() {
                    events.push(self.data.join("\n"));
                    self.data.clear();
                }
            } else if let Some(value) = line.strip_prefix(b"data:") {
                let value = value.strip_prefix(b" ").unwrap_or(value);
                self.data.push(String::from_utf8_lossy(value).into_owned());
            }
            // Comments and other fields (`event:`, `id:`, `retry:`) are ignored.
        }

        events
    }
}
