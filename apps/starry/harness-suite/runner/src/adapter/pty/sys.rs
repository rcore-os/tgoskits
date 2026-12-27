//! Low-level Linux PTY file-descriptor and `ioctl`/`poll`/`termios` FFI wrappers.
//!
//! Adapted from PR #3205 (`apps/starry/claude-code/runner/src/pty/sys.rs`) with
//! attribution, plus `termios`/`SIGWINCH` helpers for TUI-side raw mode.

use std::{ffi::c_short, io};

pub(super) const POLLIN: c_short = 0x001;
pub(super) const POLLOUT: c_short = 0x004;
pub(super) const POLLERR: c_short = 0x008;
pub(super) const POLLHUP: c_short = 0x010;

const EIO_ERRNO: i32 = 5;

/// Returns `true` when a PTY master read/write error indicates the slave side closed.
pub(super) fn is_pty_hangup(err: &io::Error) -> bool {
    err.raw_os_error() == Some(EIO_ERRNO) || err.kind() == io::ErrorKind::BrokenPipe
}

#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "loongarch64"
    )
))]
mod imp {
    use std::{
        ffi::{CStr, CString, c_char, c_int, c_short, c_ulong, c_void},
        fs::File,
        io,
        os::unix::{
            io::{AsRawFd, FromRawFd},
            process::CommandExt,
        },
        process::Command,
    };

    #[cfg(target_env = "musl")]
    type IoctlReq = c_int;
    #[cfg(not(target_env = "musl"))]
    type IoctlReq = c_ulong;

    const O_RDWR: c_int = 0x2;
    const O_NOCTTY: c_int = 0x100;
    const O_NONBLOCK: c_int = 0x800;
    const O_CLOEXEC: c_int = 0x80000;
    const F_GETFL: c_int = 3;
    const F_SETFL: c_int = 4;

    const TIOCSCTTY: IoctlReq = 0x540E as IoctlReq;
    const TIOCGWINSZ: IoctlReq = 0x5413 as IoctlReq;
    const TIOCSWINSZ: IoctlReq = 0x5414 as IoctlReq;
    const TIOCSPTLCK: IoctlReq = 0x4004_5431u32 as IoctlReq;
    const TIOCGPTN: IoctlReq = 0x8004_5430u32 as IoctlReq;

    const SIGWINCH: c_int = 28;

    // glibc/musl agree on this x86_64/aarch64/riscv64 `termios` layout (NCCS = 32).
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(in crate::adapter::pty) struct Termios {
        c_iflag: u32,
        c_oflag: u32,
        c_cflag: u32,
        c_lflag: u32,
        c_line: u8,
        c_cc: [u8; 32],
        c_ispeed: u32,
        c_ospeed: u32,
    }

    #[repr(C)]
    struct Winsize {
        ws_row: u16,
        ws_col: u16,
        ws_xpixel: u16,
        ws_ypixel: u16,
    }

    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: c_short,
        revents: c_short,
    }

    // SAFETY: Standard POSIX / Linux libc C-ABI declarations matching musl and glibc on Linux.
    unsafe extern "C" {
        fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
        fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
        fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
        fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        fn ioctl(fd: c_int, request: IoctlReq, ...) -> c_int;
        fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
        fn setsid() -> c_int;
        fn kill(pid: c_int, sig: c_int) -> c_int;
        fn tcgetattr(fd: c_int, termios: *mut Termios) -> c_int;
        fn tcsetattr(fd: c_int, optional_actions: c_int, termios: *const Termios) -> c_int;
        fn signal(sig: c_int, handler: usize) -> usize;
    }

    const TCSANOW: c_int = 0;

    // c_iflag
    const IGNBRK: u32 = 0o1;
    const BRKINT: u32 = 0o2;
    const PARMRK: u32 = 0o10;
    const ISTRIP: u32 = 0o40;
    const INLCR: u32 = 0o100;
    const IGNCR: u32 = 0o200;
    const ICRNL: u32 = 0o400;
    const IXON: u32 = 0o2000;
    // c_oflag
    const OPOST: u32 = 0o1;
    // c_lflag
    const ECHO: u32 = 0o10;
    const ECHONL: u32 = 0o100;
    const ICANON: u32 = 0o2;
    const ISIG: u32 = 0o1;
    const IEXTEN: u32 = 0o100000;

    /// Opens an existing PTY device path with `O_RDWR | O_NOCTTY | O_CLOEXEC` and owns the fd.
    fn open_pty_device(path: &CStr) -> io::Result<File> {
        // SAFETY: `path` is a valid NUL-terminated C string alive across the call; the fixed flags
        // `O_RDWR | O_NOCTTY | O_CLOEXEC` omit `O_CREAT`/`O_TMPFILE`, so `open` reads no variadic
        // `mode_t` argument.
        let fd = unsafe { open(path.as_ptr(), O_RDWR | O_NOCTTY | O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `open` just returned a fresh, valid, non-negative descriptor with unique ownership.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// Unlocks the slave PTY associated with `master` via `TIOCSPTLCK`.
    fn unlock_ptmx(master: &File) -> io::Result<()> {
        let unlock: c_int = 0;
        // SAFETY: `master` owns a live fd for `&File`; Linux `TIOCSPTLCK` expects a single variadic
        // pointer to an initialized, aligned `c_int` readable for the duration of the ioctl.
        if unsafe { ioctl(master.as_raw_fd(), TIOCSPTLCK, &unlock as *const c_int) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Queries the allocated `/dev/pts/<n>` index for `master` via `TIOCGPTN`.
    fn pts_number(master: &File) -> io::Result<u32> {
        let mut ptn: u32 = 0;
        // SAFETY: `master` owns a live fd for `&File`; Linux `TIOCGPTN` expects a single variadic
        // pointer to writable, aligned `u32` storage alive for the duration of the ioctl.
        if unsafe { ioctl(master.as_raw_fd(), TIOCGPTN, &mut ptn as *mut u32) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(ptn)
    }

    /// Updates the terminal window size on `master` via `TIOCSWINSZ`.
    pub(in crate::adapter::pty) fn set_winsize(master: &File, rows: u16, cols: u16) -> io::Result<()> {
        let ws = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: `master` owns a live fd for `&File`; Linux `TIOCSWINSZ` expects a single variadic
        // pointer to an initialized, `#[repr(C)]`-aligned `Winsize` readable across the ioctl.
        if unsafe { ioctl(master.as_raw_fd(), TIOCSWINSZ, &ws as *const Winsize) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Reads the terminal window size from `tty` via `TIOCGWINSZ`.
    pub(in crate::adapter::pty) fn get_winsize(tty: &File) -> io::Result<(u16, u16)> {
        let mut ws = Winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: `tty` owns a live fd; `TIOCGWINSZ` writes one aligned `Winsize`.
        if unsafe { ioctl(tty.as_raw_fd(), TIOCGWINSZ, &mut ws as *mut Winsize) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((ws.ws_row, ws.ws_col))
    }

    pub(in crate::adapter::pty) fn raw_fd(file: &File) -> i32 {
        file.as_raw_fd()
    }

    pub(in crate::adapter::pty) fn get_termios(tty: &File) -> io::Result<Termios> {
        let mut t = Termios {
            c_iflag: 0,
            c_oflag: 0,
            c_cflag: 0,
            c_lflag: 0,
            c_line: 0,
            c_cc: [0; 32],
            c_ispeed: 0,
            c_ospeed: 0,
        };
        // SAFETY: `tty` owns a live fd; `tcgetattr` writes one initialized `Termios`.
        if unsafe { tcgetattr(tty.as_raw_fd(), &mut t as *mut Termios) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(t)
    }

    pub(in crate::adapter::pty) fn set_termios(tty: &File, t: &Termios) -> io::Result<()> {
        set_termios_fd(tty.as_raw_fd(), t)
    }

    pub(in crate::adapter::pty) fn set_termios_fd(fd: i32, t: &Termios) -> io::Result<()> {
        // SAFETY: `t` is a valid, initialized `Termios` readable for the call.
        if unsafe { tcsetattr(fd, TCSANOW, t as *const Termios) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Clears the canonical/echo/signal/translate bits of `t` (a `cfmakeraw`).
    pub(in crate::adapter::pty) fn make_raw(t: &mut Termios) {
        t.c_iflag &= !(IGNBRK | BRKINT | PARMRK | ISTRIP | INLCR | IGNCR | ICRNL | IXON);
        t.c_oflag &= !OPOST;
        t.c_lflag &= !(ECHO | ECHONL | ICANON | ISIG | IEXTEN);
    }

    /// Installs `handler` for `SIGWINCH`; returns `false` when unsupported.
    pub(in crate::adapter::pty) fn install_signal_handler(handler: extern "C" fn(i32)) -> bool {
        // SAFETY: `signal` takes plain integers/function pointers; the handler only touches
        // one atomic pointer slot and is therefore async-signal-safe.
        let prev = unsafe { signal(SIGWINCH, handler as usize) };
        prev != usize::MAX
    }

    /// Enables `O_NONBLOCK` on `file` via `fcntl(F_GETFL)` / `fcntl(F_SETFL)`.
    fn set_nonblocking(file: &File) -> io::Result<()> {
        // SAFETY: `file` owns a live fd for `&File`; `F_GETFL` takes no variadic argument.
        let flags = unsafe { fcntl(file.as_raw_fd(), F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `file` owns a live fd for `&File`; `F_SETFL` takes one variadic `c_int` flag mask.
        if unsafe { fcntl(file.as_raw_fd(), F_SETFL, flags | O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Polls a single owned file descriptor for `events` up to `timeout_ms`, returning `revents`.
    pub(in crate::adapter::pty) fn poll_single_fd(
        file: &File,
        events: c_short,
        timeout_ms: c_int,
    ) -> io::Result<Option<c_short>> {
        let mut pfd = PollFd {
            fd: file.as_raw_fd(),
            events,
            revents: 0,
        };
        // SAFETY: `&mut pfd` points to one valid, aligned `PollFd` alive for the call, matching
        // `nfds = 1`, and `file` remains open for `&File`.
        let ready = unsafe { poll(&mut pfd as *mut PollFd, 1, timeout_ms) };
        if ready < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((ready > 0).then_some(pfd.revents))
    }

    /// Waits up to `timeout_ms` via `poll` with `nfds = 0`.
    pub(in crate::adapter::pty) fn poll_timeout_only(timeout_ms: c_int) {
        let mut dummy = PollFd {
            fd: -1,
            events: 0,
            revents: 0,
        };
        // SAFETY: `nfds = 0` tells `poll` not to access any `PollFd` entries while `&mut dummy`
        // stays non-null and properly aligned for strict C ABI pointer checks.
        let _ = unsafe { poll(&mut dummy as *mut PollFd, 0, timeout_ms) };
    }

    /// Performs one non-blocking POSIX `write` to an owned file descriptor.
    pub(in crate::adapter::pty) fn write_fd(file: &File, buf: &[u8]) -> io::Result<usize> {
        // SAFETY: `file` owns a live fd for `&File`, and `buf.as_ptr()` is valid for `buf.len()`
        // readable bytes across the call.
        let n = unsafe { write(file.as_raw_fd(), buf.as_ptr().cast::<c_void>(), buf.len()) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n as usize)
    }

    /// Performs one non-blocking POSIX `read` from an owned file descriptor.
    pub(in crate::adapter::pty) fn read_fd(file: &File, buf: &mut [u8]) -> io::Result<usize> {
        // SAFETY: `file` owns a live fd for `&File`, and `buf.as_mut_ptr()` is valid for `buf.len()`
        // writable bytes across the call.
        let n = unsafe {
            read(
                file.as_raw_fd(),
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len(),
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n as usize)
    }

    pub(in crate::adapter::pty) fn open_pty_pair(rows: u16, cols: u16) -> Result<(File, File), String> {
        let master = open_pty_device(c"/dev/ptmx").map_err(|e| format!("open /dev/ptmx: {e}"))?;

        unlock_ptmx(&master).map_err(|e| format!("ioctl TIOCSPTLCK: {e}"))?;
        let ptn = pts_number(&master).map_err(|e| format!("ioctl TIOCGPTN: {e}"))?;
        set_winsize(&master, rows, cols).map_err(|e| format!("ioctl TIOCSWINSZ: {e}"))?;
        set_nonblocking(&master).map_err(|e| format!("fcntl O_NONBLOCK: {e}"))?;

        let slave_path = CString::new(format!("/dev/pts/{ptn}"))
            .map_err(|e| format!("invalid pts path: {e}"))?;
        // Open slave with O_CLOEXEC: Command::spawn dup2's onto fds 0/1/2 (clearing CLOEXEC on
        // 0/1/2) while keeping the original descriptor closed across exec.
        let slave =
            open_pty_device(&slave_path).map_err(|e| format!("open /dev/pts/{ptn}: {e}"))?;
        Ok((master, slave))
    }

    /// Registers `setsid()` + `ioctl(0, TIOCSCTTY, 0)` on `cmd` right before `exec` in the child.
    pub(in crate::adapter::pty) fn configure_child_ctty(cmd: &mut Command) {
        // SAFETY: The closure runs in the forked child right before `exec` and invokes only
        // async-signal-safe syscalls: `setsid()` takes no arguments, and `ioctl(0, TIOCSCTTY, 0)`
        // targets fd 0 (already dup2'd to the PTY slave by `Command::stdin`) with a pointer-width
        // `0` argument (do not steal an existing controlling terminal).
        unsafe {
            cmd.pre_exec(|| {
                if setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if ioctl(0, TIOCSCTTY, 0 as c_ulong) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    /// Sends `SIGKILL` to the entire process group led by `pgid` (`pgid > 1`).
    pub(in crate::adapter::pty) fn kill_process_group(pgid: u32) {
        const SIGKILL: c_int = 9;
        let Ok(pgid) = c_int::try_from(pgid) else {
            return;
        };
        if pgid <= 1 {
            return;
        }
        // SAFETY: `kill` is an FFI syscall taking plain integers with no pointers.
        // Since `pgid >= 2` fits in positive `c_int`, `-pgid` cannot overflow and
        // never equals `-1`, `0`, or `1`, targeting only process group `pgid`.
        unsafe {
            let _ = kill(-pgid, SIGKILL);
        }
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "loongarch64"
    )
)))]
mod imp {
    use std::{
        ffi::{c_int, c_short},
        fs::File,
        io,
        process::Command,
        thread,
        time::Duration,
    };

    #[derive(Clone, Copy)]
    pub(in crate::adapter::pty) struct Termios {
        _private: (),
    }

    fn unsupported() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "Linux PTY requires a supported Linux target",
        )
    }

    pub(in crate::adapter::pty) fn set_winsize(_master: &File, _rows: u16, _cols: u16) -> io::Result<()> {
        Err(unsupported())
    }

    pub(in crate::adapter::pty) fn get_winsize(_tty: &File) -> io::Result<(u16, u16)> {
        Err(unsupported())
    }

    pub(in crate::adapter::pty) fn raw_fd(file: &File) -> i32 {
        use std::os::fd::AsRawFd;
        file.as_raw_fd()
    }

    pub(in crate::adapter::pty) fn get_termios(_tty: &File) -> io::Result<Termios> {
        Err(unsupported())
    }

    pub(in crate::adapter::pty) fn set_termios(_tty: &File, _t: &Termios) -> io::Result<()> {
        Err(unsupported())
    }

    pub(in crate::adapter::pty) fn set_termios_fd(_fd: i32, _t: &Termios) -> io::Result<()> {
        Err(unsupported())
    }

    pub(in crate::adapter::pty) fn make_raw(_t: &mut Termios) {}

    pub(in crate::adapter::pty) fn install_signal_handler(_handler: extern "C" fn(i32)) -> bool {
        false
    }

    pub(in crate::adapter::pty) fn poll_single_fd(
        _file: &File,
        _events: c_short,
        _timeout_ms: c_int,
    ) -> io::Result<Option<c_short>> {
        Err(unsupported())
    }

    pub(in crate::adapter::pty) fn poll_timeout_only(timeout_ms: c_int) {
        if timeout_ms > 0 {
            thread::sleep(Duration::from_millis(timeout_ms as u64));
        }
    }

    pub(in crate::adapter::pty) fn write_fd(_file: &File, _buf: &[u8]) -> io::Result<usize> {
        Err(unsupported())
    }

    pub(in crate::adapter::pty) fn read_fd(_file: &File, _buf: &mut [u8]) -> io::Result<usize> {
        Err(unsupported())
    }

    pub(in crate::adapter::pty) fn open_pty_pair(_rows: u16, _cols: u16) -> Result<(File, File), String> {
        Err(unsupported().to_string())
    }

    pub(in crate::adapter::pty) fn configure_child_ctty(_cmd: &mut Command) {}

    pub(in crate::adapter::pty) fn kill_process_group(_pgid: u32) {}
}

pub(super) use imp::{
    Termios, configure_child_ctty, get_termios, get_winsize, install_signal_handler,
    kill_process_group, make_raw, open_pty_pair, poll_single_fd, poll_timeout_only, raw_fd, read_fd,
    set_termios, set_termios_fd, set_winsize, write_fd,
};
