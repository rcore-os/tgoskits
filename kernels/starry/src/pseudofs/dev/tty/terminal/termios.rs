#![allow(dead_code)]

use core::ops::{Deref, DerefMut};

use bytemuck::AnyBitPattern;
use linux_raw_sys::general::{
    B0, B50, B75, B110, B134, B150, B200, B300, B600, B1200, B1800, B2400, B4800, B9600, B19200,
    B38400, B57600, B115200, B230400, B460800, B500000, B576000, B921600, B1000000, B1152000,
    B1500000, B2000000, B2500000, B3000000, B3500000, B4000000, BOTHER, CBAUD, CMSPAR, CREAD, CS5,
    CS6, CS7, CS8, CSIZE, CSTOPB, ECHO, ECHOCTL, ECHOE, ECHOK, ECHOKE, IBSHIFT, ICANON, ICRNL,
    IEXTEN, ISIG, IXON, ONLCR, OPOST, PARENB, PARODD, VDISCARD, VEOF, VEOL, VEOL2, VERASE, VINTR,
    VKILL, VLNEXT, VMIN, VQUIT, VREPRINT, VSTART, VSTOP, VSUSP, VWERASE, speed_t, tcflag_t,
};

use crate::signal::Signo;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TermiosParity {
    None,
    Odd,
    Even,
    Mark,
    Space,
}

#[repr(C)]
#[derive(Clone, Copy, AnyBitPattern, bytemuck::NoUninit)]
pub struct Termios {
    c_iflag: tcflag_t,
    c_oflag: tcflag_t,
    c_cflag: tcflag_t,
    c_lflag: tcflag_t,
    c_line: u8,
    c_cc: [u8; 19usize],
}

impl Default for Termios {
    fn default() -> Self {
        let mut result = Self {
            c_iflag: ICRNL | IXON,
            c_oflag: OPOST | ONLCR,
            c_cflag: B38400 | CS8 | CREAD,
            c_lflag: ICANON | ECHO | ISIG | ECHOE | ECHOK | ECHOCTL | ECHOKE | IEXTEN,
            c_line: 0,
            c_cc: [0; 19],
        };

        fn ctl(ch: u8) -> u8 {
            ch - 0x40
        }
        for (i, ch) in [
            (VINTR, ctl(b'C')),
            (VQUIT, ctl(b'\\')),
            (VERASE, b'\x7f'),
            (VKILL, ctl(b'U')),
            (VEOF, ctl(b'D')),
            (VEOL, b'\0'),
            (VREPRINT, ctl(b'R')),
            (VDISCARD, ctl(b'O')),
            (VWERASE, ctl(b'W')),
            (VLNEXT, ctl(b'V')),
            (VEOL2, b'\0'),
            (VSUSP, ctl(b'Z')),
            (VSTART, ctl(b'Q')),
            (VSTOP, ctl(b'S')),
            (VMIN, 1),
        ] {
            result.c_cc[i as usize] = ch;
        }

        result
    }
}

impl Termios {
    pub fn special_char(&self, index: u32) -> u8 {
        self.c_cc[index as usize]
    }

    /// Returns whether `ch` matches the configured `c_cc[index]` control
    /// character. Linux defines `_POSIX_VDISABLE` as `0`, so a zero entry
    /// disables that special character and must never match NUL bytes.
    pub fn matches_special(&self, index: u32, ch: u8) -> bool {
        let cc = self.special_char(index);
        cc != 0 && ch == cc
    }

    pub fn has_iflag(&self, flag: u32) -> bool {
        self.c_iflag & flag != 0
    }

    pub fn has_oflag(&self, flag: u32) -> bool {
        self.c_oflag & flag != 0
    }

    pub fn has_cflag(&self, flag: u32) -> bool {
        self.c_cflag & flag != 0
    }

    pub fn cflag(&self) -> tcflag_t {
        self.c_cflag
    }

    pub fn data_bits(&self) -> u8 {
        match self.c_cflag & CSIZE {
            CS5 => 5,
            CS6 => 6,
            CS7 => 7,
            CS8 => 8,
            _ => 8,
        }
    }

    pub fn stop_bits(&self) -> u8 {
        if self.has_cflag(CSTOPB) { 2 } else { 1 }
    }

    pub fn parity(&self) -> TermiosParity {
        if !self.has_cflag(PARENB) {
            return TermiosParity::None;
        }
        if self.has_cflag(CMSPAR) {
            if self.has_cflag(PARODD) {
                TermiosParity::Mark
            } else {
                TermiosParity::Space
            }
        } else if self.has_cflag(PARODD) {
            TermiosParity::Odd
        } else {
            TermiosParity::Even
        }
    }

    pub fn has_lflag(&self, flag: u32) -> bool {
        self.c_lflag & flag != 0
    }

    pub fn echo(&self) -> bool {
        self.has_lflag(ECHO)
    }

    pub fn canonical(&self) -> bool {
        self.has_lflag(ICANON)
    }

    pub fn contains_iexten(&self) -> bool {
        self.has_lflag(IEXTEN)
    }

    pub fn is_eol(&self, ch: u8) -> bool {
        if ch == b'\n' || self.matches_special(VEOL, ch) {
            return true;
        }

        if self.contains_iexten() && self.matches_special(VEOL2, ch) {
            return true;
        }

        false
    }

    pub fn signo_for(&self, ch: u8) -> Option<Signo> {
        if self.matches_special(VINTR, ch) {
            Some(Signo::SIGINT)
        } else if self.matches_special(VQUIT, ch) {
            Some(Signo::SIGQUIT)
        } else if self.matches_special(VSUSP, ch) {
            Some(Signo::SIGTSTP)
        } else {
            None
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, AnyBitPattern, bytemuck::NoUninit)]
pub struct Termios2 {
    termios: Termios,
    c_ispeed: speed_t,
    c_ospeed: speed_t,
}

impl Default for Termios2 {
    fn default() -> Self {
        Self::default_with_baudrate(38_400)
    }
}

impl Termios2 {
    pub fn default_b115200() -> Self {
        Self::default_with_baudrate(115_200)
    }

    pub(in crate::pseudofs::dev::tty) fn default_with_baudrate(baudrate: u32) -> Self {
        let mut termios = Termios::default();
        let speed = BAUD_RATES
            .iter()
            .find_map(|&(speed, rate)| (rate == baudrate).then_some(speed))
            .unwrap_or(BOTHER);
        termios.c_cflag = (termios.c_cflag & !CBAUD) | speed;
        Self {
            termios,
            c_ispeed: baudrate,
            c_ospeed: baudrate,
        }
    }

    pub(in crate::pseudofs::dev::tty) fn with_legacy(&self, termios: Termios) -> Self {
        // The legacy ABI carries only baud flags. BOTHER uses the numeric
        // speed already stored in termios2.
        let c_ospeed = match termios.c_cflag & CBAUD {
            BOTHER => self.c_ospeed,
            speed => baudrate_from_constant(speed).unwrap_or(0),
        };
        let c_ispeed = match (termios.c_cflag >> IBSHIFT) & CBAUD {
            B0 => c_ospeed,
            BOTHER => self.c_ispeed,
            speed => baudrate_from_constant(speed).unwrap_or(0),
        };
        Self {
            termios,
            c_ispeed,
            c_ospeed,
        }
    }

    pub fn input_speed(&self) -> speed_t {
        self.c_ispeed
    }

    pub fn output_speed(&self) -> speed_t {
        self.c_ospeed
    }

    pub fn baudrate(&self) -> Option<u32> {
        let speed = if self.output_speed() != 0 {
            self.output_speed()
        } else {
            self.input_speed()
        };
        if speed != 0 && self.cflag() & CBAUD == BOTHER {
            return Some(speed);
        }
        baudrate_from_constant(self.cflag() & CBAUD)
    }

    #[cfg(all(test, not(axtest)))]
    pub(crate) fn with_canonical(mut self, enabled: bool) -> Self {
        if enabled {
            self.termios.c_lflag |= ICANON;
        } else {
            self.termios.c_lflag &= !ICANON;
        }
        self
    }

    #[cfg(all(test, not(axtest)))]
    pub(crate) fn with_vmin_vtime(mut self, vmin: u8, vtime: u8) -> Self {
        self.termios.c_cc[linux_raw_sys::general::VMIN as usize] = vmin;
        self.termios.c_cc[linux_raw_sys::general::VTIME as usize] = vtime;
        self
    }

    #[cfg(all(test, not(axtest)))]
    pub(crate) fn with_iflag(mut self, iflag: tcflag_t) -> Self {
        self.termios.c_iflag = iflag;
        self
    }

    #[cfg(all(test, not(axtest)))]
    pub(crate) fn with_lflag(mut self, lflag: tcflag_t) -> Self {
        self.termios.c_lflag = lflag;
        self
    }

    #[cfg(all(test, not(axtest)))]
    pub(crate) fn with_cc(mut self, index: u32, ch: u8) -> Self {
        self.termios.c_cc[index as usize] = ch;
        self
    }
}

const BAUD_RATES: &[(speed_t, u32)] = &[
    (B50, 50),
    (B75, 75),
    (B110, 110),
    (B134, 134),
    (B150, 150),
    (B200, 200),
    (B300, 300),
    (B600, 600),
    (B1200, 1200),
    (B1800, 1800),
    (B2400, 2400),
    (B4800, 4800),
    (B9600, 9600),
    (B19200, 19200),
    (B38400, 38400),
    (B57600, 57600),
    (B115200, 115200),
    (B230400, 230400),
    (B460800, 460800),
    (B500000, 500000),
    (B576000, 576000),
    (B921600, 921600),
    (B1000000, 1000000),
    (B1152000, 1152000),
    (B1500000, 1500000),
    (B2000000, 2000000),
    (B2500000, 2500000),
    (B3000000, 3000000),
    (B3500000, 3500000),
    (B4000000, 4000000),
];

fn baudrate_from_constant(speed: speed_t) -> Option<u32> {
    BAUD_RATES
        .iter()
        .find_map(|&(constant, baudrate)| (constant == speed).then_some(baudrate))
}

impl Deref for Termios2 {
    type Target = Termios;

    fn deref(&self) -> &Self::Target {
        &self.termios
    }
}

impl DerefMut for Termios2 {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.termios
    }
}
