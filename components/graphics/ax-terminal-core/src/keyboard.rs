//! Convert Linux EV_KEY codes on a US keyboard to terminal bytes.
/// US keyboard translator that tracks modifier keys and Caps Lock.
#[derive(Default)]
pub struct Keyboard {
    modifiers: u8,
    caps: bool,
}

/// Terminal action produced by a keyboard event.
#[derive(Debug, PartialEq, Eq)]
pub enum Key {
    /// Send a single character or control byte.
    Byte(u8),
    /// Send an escape sequence for a navigation or editing key.
    Sequence(&'static [u8]),
    /// Select virtual terminal 1 through 6 with Ctrl+Alt+F1 through F6.
    Switch(u8),
}

impl Keyboard {
    /// Apply a Linux `EV_KEY` release (0), press (1), or repeat (2).
    /// Return `None` for releases, modifier changes, and unsupported input.
    pub fn event(&mut self, code: u16, value: i32) -> Option<Key> {
        let bit = match code {
            42 => 1,
            54 => 2,
            29 => 4,
            97 => 8,
            56 => 16,
            100 => 32,
            _ => 0,
        };
        if value == 0 {
            self.modifiers &= !bit;
            return None;
        }
        if !matches!(value, 1 | 2) {
            return None;
        }
        self.modifiers |= bit;
        let ctrl = self.modifiers & 12 != 0;
        let alt = self.modifiers & 48 != 0;
        let shift = self.modifiers & 3 != 0;
        let key = match code {
            58 => {
                if value == 1 {
                    self.caps = !self.caps
                }
                return None;
            }
            59..=64 if ctrl && alt => return Some(Key::Switch((code - 58) as u8)),
            1 => 27,
            14 => 127,
            15 => 9,
            28 | 96 => 13,
            57 => 32,
            103 => return Some(Key::Sequence(b"\x1b[A")),
            108 => return Some(Key::Sequence(b"\x1b[B")),
            106 => return Some(Key::Sequence(b"\x1b[C")),
            105 => return Some(Key::Sequence(b"\x1b[D")),
            111 => return Some(Key::Sequence(b"\x1b[3~")),
            102 => return Some(Key::Sequence(b"\x1b[H")),
            107 => return Some(Key::Sequence(b"\x1b[F")),
            _ => {
                let row = match code {
                    2..=13 => (2, &b"1234567890-="[..], &b"!@#$%^&*()_+"[..]),
                    16..=27 => (16, &b"qwertyuiop[]"[..], &b"QWERTYUIOP{}"[..]),
                    30..=41 => (30, &b"asdfghjkl;'\x60"[..], &b"ASDFGHJKL:\"~"[..]),
                    43..=53 => (43, &b"\\zxcvbnm,./"[..], &b"|ZXCVBNM<>?"[..]),
                    _ => return None,
                };
                let i = usize::from(code - row.0);
                if shift ^ (self.caps && row.1[i].is_ascii_alphabetic()) {
                    row.2[i]
                } else {
                    row.1[i]
                }
            }
        };
        Some(Key::Byte(if ctrl && key.is_ascii_alphabetic() {
            key & 31
        } else {
            key
        }))
    }
}
