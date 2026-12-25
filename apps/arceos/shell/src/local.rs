//! Run a second command loop with independent input and output. The two
//! loops share this application's filesystem and process lifetime.
use std::{
    io::{self, Read, Write},
    sync::OnceLock,
    thread::{self, ThreadId},
    time::Duration,
};

use ax_std::os::arceos::local_terminal::LocalConsole;

static LOCAL: OnceLock<(ThreadId, LocalConsole)> = OnceLock::new();

pub fn start() {
    if let Ok(console) = LocalConsole::open() {
        thread::spawn(move || {
            let _ = LOCAL.set((thread::current().id(), console));
            super::shell(Endpoint, Endpoint);
        });
    }
}

pub fn current() -> Option<&'static LocalConsole> {
    LOCAL
        .get()
        .filter(|(id, _)| *id == thread::current().id())
        .map(|(_, console)| console)
}

pub fn line(console: &LocalConsole, args: std::fmt::Arguments<'_>) {
    let text = format!("{args}\n").replace('\n', "\r\n");
    console.write(text.as_bytes());
}

struct Endpoint;
impl Read for Endpoint {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(out) = buf.first_mut() else {
            return Ok(0);
        };
        let console = current().unwrap();
        loop {
            if let Some(b) = console.read() {
                *out = b;
                return Ok(1);
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}
impl Write for Endpoint {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        current().unwrap().write(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
