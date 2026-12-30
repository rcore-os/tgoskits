//! Pure-safe terminal capability query responder and incremental ANSI/UTF-8 stream decoder.

const MAX_INCOMPLETE_CSI_LEN: usize = 64;
const MAX_INCOMPLETE_QUERY_LEN: usize = 32;
const MAX_INCOMPLETE_OSC_LEN: usize = 4096;

enum CsiScan {
    Complete(usize),
    AbortedAt(usize),
    Incomplete,
}

const QUERY_KIND_CPR: u8 = 1 << 0;
const QUERY_KIND_PRIMARY_DA1: u8 = 1 << 1;
const QUERY_KIND_SECONDARY_DA2: u8 = 1 << 2;
const QUERY_KIND_KITTY_KBD: u8 = 1 << 3;
const QUERY_KIND_OSC_FG: u8 = 1 << 4;
const QUERY_KIND_OSC_BG: u8 = 1 << 5;

/// Summary of terminal capability queries whose replies were written back to the PTY master.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuerySummary {
    pub answered: usize,
    kinds_mask: u8,
}

impl QuerySummary {
    pub const fn has_primary_da1(self) -> bool {
        (self.kinds_mask & QUERY_KIND_PRIMARY_DA1) != 0
    }

    pub const fn has_kitty_keyboard(self) -> bool {
        (self.kinds_mask & QUERY_KIND_KITTY_KBD) != 0
    }

    pub const fn has_cursor_position(self) -> bool {
        (self.kinds_mask & QUERY_KIND_CPR) != 0
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ScanMatch {
    pub count: usize,
    pub kinds_mask: u8,
}

/// Incremental scanner for terminal capability queries emitted by Ink / xterm TUIs.
#[derive(Default)]
pub struct QueryResponder {
    pending: Vec<u8>,
    pub queries_answered: usize,
    answered_kinds_mask: u8,
}

impl QueryResponder {
    /// Scans raw PTY master bytes and returns `(reply_bytes, matched_queries)` without
    /// recording them as answered until the caller confirms the PTY master write succeeded.
    pub(super) fn scan(&mut self, chunk: &[u8]) -> (Vec<u8>, ScanMatch) {
        self.pending.extend_from_slice(chunk);
        let mut replies = Vec::new();
        let mut matched = ScanMatch::default();
        let mut i = 0;

        while i < self.pending.len() {
            if self.pending[i] != 0x1b {
                i += 1;
                continue;
            }
            let rem = &self.pending[i..];
            if rem.len() < 2 {
                break;
            }
            match rem[1] {
                b'[' => match scan_csi(rem) {
                    CsiScan::Complete(end) => {
                        let seq = &rem[..=end];
                        if let Some((reply, kind)) = csi_query_reply(seq) {
                            replies.extend_from_slice(reply);
                            matched.count += 1;
                            matched.kinds_mask |= kind;
                        }
                        i += end + 1;
                    }
                    CsiScan::AbortedAt(next_esc) => {
                        i += next_esc;
                    }
                    CsiScan::Incomplete => {
                        if rem.len() <= MAX_INCOMPLETE_QUERY_LEN {
                            break;
                        }
                        i += 2;
                    }
                },
                b']' => {
                    let Some(end) = find_ctrl_str_end(rem, true) else {
                        if rem.len() <= MAX_INCOMPLETE_QUERY_LEN {
                            break;
                        }
                        i += 2;
                        continue;
                    };
                    let seq = &rem[..=end];
                    if let Some((reply, kind)) = osc_query_reply(seq) {
                        replies.extend_from_slice(reply);
                        matched.count += 1;
                        matched.kinds_mask |= kind;
                    }
                    i += end + 1;
                }
                _ => {
                    i += 2;
                }
            }
        }

        if i > 0 {
            self.pending.drain(..i);
        }
        (replies, matched)
    }

    pub(super) fn record_answered(&mut self, matched: ScanMatch) {
        self.queries_answered += matched.count;
        self.answered_kinds_mask |= matched.kinds_mask;
    }

    /// Simulates successful delivery of generated replies for unit tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<u8> {
        let (replies, matched) = self.scan(chunk);
        self.record_answered(matched);
        replies
    }

    pub fn summary(&self) -> QuerySummary {
        QuerySummary {
            answered: self.queries_answered,
            kinds_mask: self.answered_kinds_mask,
        }
    }
}

/// Input-side counterpart of [`QueryResponder`]: strips terminal query replies
/// (and any other escape sequence) out of a TUI's raw input stream, leaving
/// only real keystrokes. Reuses the same incremental CSI/OSC boundary rules —
/// `ESC [` / `ESC ]` lead, the first byte in `0x40..=0x7E` (or BEL / `ESC \` for
/// OSC) terminates — so lead and terminator bytes are never confused the way a
/// naive "skip one byte after ESC" filter does. Incomplete sequences are held
/// back until the rest of the input arrives, so callers may chunk input
/// arbitrarily.
#[derive(Default)]
pub struct KeyFilter {
    pending: Vec<u8>,
}

impl KeyFilter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed raw input bytes and return only the keystrokes to handle: complete
    /// escape sequences are dropped whole, an incomplete trailing sequence is
    /// kept for the next call.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.pending.extend_from_slice(chunk);
        let mut keys = Vec::new();
        let mut i = 0;
        while i < self.pending.len() {
            if self.pending[i] != 0x1b {
                keys.push(self.pending[i]);
                i += 1;
                continue;
            }
            let rem = &self.pending[i..];
            if rem.len() < 2 {
                break;
            }
            match rem[1] {
                b'[' => match scan_csi(rem) {
                    CsiScan::Complete(end) => {
                        i += end + 1;
                    }
                    CsiScan::AbortedAt(next_esc) => {
                        i += next_esc;
                    }
                    CsiScan::Incomplete => {
                        if rem.len() <= MAX_INCOMPLETE_QUERY_LEN {
                            break;
                        }
                        i += 2;
                    }
                },
                b']' => match find_ctrl_str_end(rem, true) {
                    Some(end) => {
                        i += end + 1;
                    }
                    None => {
                        if rem.len() <= MAX_INCOMPLETE_QUERY_LEN {
                            break;
                        }
                        i += 2;
                    }
                },
                _ => {
                    i += 2;
                }
            }
        }
        self.pending.drain(..i);
        keys
    }
}

fn scan_csi(seq: &[u8]) -> CsiScan {
    for (idx, &b) in seq.iter().enumerate().skip(2) {
        if b == 0x1b {
            return CsiScan::AbortedAt(idx);
        }
        if (0x40..=0x7E).contains(&b) {
            return CsiScan::Complete(idx);
        }
    }
    CsiScan::Incomplete
}

fn find_ctrl_str_end(seq: &[u8], allow_bel: bool) -> Option<usize> {
    let mut j = 2;
    while j < seq.len() {
        if allow_bel && seq[j] == 0x07 {
            return Some(j);
        }
        if seq[j] == 0x1b && j + 1 < seq.len() && seq[j + 1] == b'\\' {
            return Some(j + 1);
        }
        j += 1;
    }
    None
}

fn csi_query_reply(seq: &[u8]) -> Option<(&'static [u8], u8)> {
    match seq {
        b"\x1b[6n" => Some((b"\x1b[1;1R", QUERY_KIND_CPR)),
        b"\x1b[c" | b"\x1b[0c" => Some((b"\x1b[?62;c", QUERY_KIND_PRIMARY_DA1)),
        b"\x1b[>c" | b"\x1b[>0c" => Some((b"\x1b[>0;0;0c", QUERY_KIND_SECONDARY_DA2)),
        b"\x1b[?u" => Some((b"\x1b[?0u", QUERY_KIND_KITTY_KBD)),
        _ => None,
    }
}

fn osc_query_reply(seq: &[u8]) -> Option<(&'static [u8], u8)> {
    if seq.starts_with(b"\x1b]10;?") {
        Some((b"\x1b]10;rgb:ffff/ffff/ffff\x07", QUERY_KIND_OSC_FG))
    } else if seq.starts_with(b"\x1b]11;?") {
        Some((b"\x1b]11;rgb:0000/0000/0000\x07", QUERY_KIND_OSC_BG))
    } else {
        None
    }
}

/// Append-only incremental ANSI escape & UTF-8 decoder.
///
/// Holds back incomplete trailing ANSI escape sequences and incomplete trailing UTF-8
/// multi-byte runes so committed text in `output()` grows strictly monotonically and
/// byte offsets saved via `output().len()` always remain valid char boundaries.
#[derive(Default)]
pub struct AnsiStream {
    esc_buf: Vec<u8>,
    utf8_buf: Vec<u8>,
    output: String,
}

impl AnsiStream {
    pub fn push(&mut self, chunk: &[u8]) {
        self.esc_buf.extend_from_slice(chunk);
        let mut i = 0;

        while i < self.esc_buf.len() {
            if self.esc_buf[i] != 0x1b {
                self.utf8_buf.push(self.esc_buf[i]);
                i += 1;
                continue;
            }
            let rem = &self.esc_buf[i..];
            if rem.len() < 2 {
                break;
            }
            match rem[1] {
                b'[' => match scan_csi(rem) {
                    CsiScan::Complete(end) => {
                        i += end + 1;
                    }
                    CsiScan::AbortedAt(next_esc) => {
                        i += next_esc;
                    }
                    CsiScan::Incomplete => {
                        if rem.len() <= MAX_INCOMPLETE_CSI_LEN {
                            break;
                        }
                        i += 2;
                    }
                },
                b']' | b'P' | b'_' | b'^' => {
                    let allow_bel = rem[1] == b']';
                    let Some(end) = find_ctrl_str_end(rem, allow_bel) else {
                        if rem.len() <= MAX_INCOMPLETE_OSC_LEN {
                            break;
                        }
                        i += 2;
                        continue;
                    };
                    i += end + 1;
                }
                _ => {
                    i += 2;
                }
            }
        }

        if i > 0 {
            self.esc_buf.drain(..i);
        }
        self.flush_utf8(false);
    }

    pub fn finish(&mut self) {
        self.flush_utf8(true);
    }

    pub fn output(&self) -> &str {
        &self.output
    }

    fn flush_utf8(&mut self, force_eof: bool) {
        let mut pos = 0;
        while pos < self.utf8_buf.len() {
            match std::str::from_utf8(&self.utf8_buf[pos..]) {
                Ok(valid) => {
                    self.output.push_str(valid);
                    pos = self.utf8_buf.len();
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        if let Ok(valid) =
                            std::str::from_utf8(&self.utf8_buf[pos..pos + valid_up_to])
                        {
                            self.output.push_str(valid);
                        }
                        pos += valid_up_to;
                    }
                    match err.error_len() {
                        Some(invalid_len) => {
                            self.output.push('\u{FFFD}');
                            pos += invalid_len;
                        }
                        None => {
                            if force_eof {
                                self.output.push('\u{FFFD}');
                                pos = self.utf8_buf.len();
                            } else {
                                break;
                            }
                        }
                    }
                }
            }
        }
        if pos > 0 {
            self.utf8_buf.drain(..pos);
        }
    }
}

/// Safely slices `text` from `offset`, clamping to the nearest valid char boundary.
pub fn slice_from_offset(text: &str, offset: usize) -> &str {
    let mut start = offset.min(text.len());
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    &text[start..]
}

/// Checks whether `text` contains a maximal contiguous run of `U+2500` (`─`) of exact length `cols`.
/// Maximal contiguous run length of `ch` in `text` (wrap-style width probe).
pub fn max_run_of(text: &str, ch: char) -> usize {
    let mut run = 0usize;
    let mut best = 0usize;
    for c in text.chars() {
        if c == ch {
            run += 1;
            best = best.max(run);
        } else {
            run = 0;
        }
    }
    best
}

pub fn has_exact_rule_width(text: &str, cols: usize) -> bool {
    let mut run = 0usize;
    for ch in text.chars() {
        if ch == '─' {
            run += 1;
        } else {
            if run == cols {
                return true;
            }
            run = 0;
        }
    }
    run == cols
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_run_of_measures_longest_contiguous_run() {
        assert_eq!(max_run_of("", 'x'), 0);
        assert_eq!(max_run_of("abc", 'x'), 0);
        assert_eq!(max_run_of("axxxbxxcxxx", 'x'), 3);
    }

    #[test]
    fn query_responder_handles_split_escape_sequences() {
        let mut r = QueryResponder::default();
        assert!(r.feed(b"hello \x1b").is_empty());
        assert!(r.feed(b"[6").is_empty());
        assert_eq!(r.feed(b"n\x1b[?u"), b"\x1b[1;1R\x1b[?0u");
        assert_eq!(r.queries_answered, 2);

        assert_eq!(r.feed(b"\x1b[c\x1b[>0c"), b"\x1b[?62;c\x1b[>0;0;0c");
        assert_eq!(r.queries_answered, 4);

        assert!(r.feed(b"\x1b]11;").is_empty());
        assert_eq!(r.feed(b"?\x1b\\"), b"\x1b]11;rgb:0000/0000/0000\x07");
        assert_eq!(r.queries_answered, 5);

        // Truncated CSI immediately followed by a fresh ESC[6n query must not swallow '[' (0x5B).
        assert_eq!(r.feed(b"\x1b[32\x1b[6n"), b"\x1b[1;1R");
        assert_eq!(r.queries_answered, 6);
    }

    #[test]
    fn ansi_stream_is_monotonic_across_split_utf8_and_escapes() {
        let mut s = AnsiStream::default();
        // Split 2-byte UTF-8 middle-dot (0xC2 0xB7) + 3-byte rule char (0xE2 0x94 0x80)
        // across chunks along with a split CSI sequence and a long split OSC 8 link (>256 bytes).
        s.push(b"\x1b[32mOK\x1b[0m \xc2");
        let off1 = s.output().len();
        assert_eq!(s.output(), "OK ");

        s.push(b"\xb7\xe2\x94");
        let off2 = s.output().len();
        assert!(off2 >= off1);
        assert_eq!(slice_from_offset(s.output(), off1), "·");

        let long_url = format!("\x1b]8;;file:///workspace/{}", "a".repeat(512));
        s.push(b"\x80");
        s.push(long_url.as_bytes());
        s.push(b"\x07\x1b[?2004hL3_TURN1_ACK\x1b]8;;\x07\x1b[?2004l");
        assert_eq!(slice_from_offset(s.output(), off2), "─L3_TURN1_ACK");
        assert_eq!(s.output(), "OK ·─L3_TURN1_ACK");
    }

    #[test]
    fn exact_rule_width_distinguishes_100_from_120() {
        let r120 = format!("top\n{}\nbottom\n", "─".repeat(120));
        assert!(has_exact_rule_width(&r120, 120));
        assert!(!has_exact_rule_width(&r120, 100));

        let r100 = format!("top\n{}\nbottom\n", "─".repeat(100));
        assert!(has_exact_rule_width(&r100, 100));
        assert!(!has_exact_rule_width(&r100, 120));
    }

    #[test]
    fn ansi_stream_ignores_bel_inside_dcs_apc_pm_until_st() {
        let mut s = AnsiStream::default();
        // DCS (`ESC P`), APC (`ESC _`), and PM (`ESC ^`) must terminate only on ST (`ESC \`),
        // never on an embedded BEL (`0x07`), whereas OSC (`ESC ]`) still accepts BEL.
        s.push(b"A\x1bPtmux;\x07L3_FAKE_DCS\x1b\\B");
        s.push(b"\x1b_Gf=24;\x07L3_FAKE_APC\x1b");
        assert_eq!(s.output(), "AB");
        s.push(b"\\C\x1b^pm\x07L3_FAKE_PM\x1b\\D\x1b]0;title\x07E");
        assert_eq!(s.output(), "ABCDE");
    }
}
