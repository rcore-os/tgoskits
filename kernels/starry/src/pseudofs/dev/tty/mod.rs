#[cfg(feature = "local-terminal")]
pub(crate) mod local;
mod ptm;
mod pts;
mod pty;
mod serial;
mod terminal;
#[cfg(feature = "usb")]
mod usb_serial;
#[cfg(all(test, not(axtest)))]
mod contract_tests;

use alloc::{
    format,
    string::String,
    sync::{Arc, Weak},
};
use core::{
    any::Any,
    ops::Deref,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

use axfs_ng_vfs::{DeviceId, Location, NodeFlags, VfsError, VfsResult};
use axpoll::{IoEvents, Pollable};

pub(crate) use self::pts::{DevPtsOptions, PtsInstance};
use self::terminal::{
    Terminal, WindowSize,
    ldisc::{
        LineDiscipline, ProcessMode, TtyConfig, TtyRead, TtyWrite, TxWriteSession,
        output_newline_bytes, write_tty_output_in_session,
    },
    termios::{Termios, Termios2},
};
#[cfg(feature = "usb")]
pub use self::usb_serial::usb_serial_tty;
pub use self::{
    ptm::Ptmx,
    pts::PtsDir,
    serial::{arm_console_irq, console_device, serial_tty_entries},
};
use crate::{
    StarryError, StarryResult,
    device::{DeviceDriver, StreamWrite},
    mm::{VmMutPtr, VmPtr},
    signal::{SignalInfo, Signo},
    sync::{Mutex, MutexGuard, RawSpinLock},
    task::{
        PgidNumber, PidView, Process, current_user_task, send_signal_to_process_group,
        send_signal_to_process_group_ref,
    },
};

const TCIFLUSH: usize = 0;
const TCOFLUSH: usize = 1;
const TCIOFLUSH: usize = 2;

pub(crate) enum TerminalDevice {
    Location(Location),
    Path(String),
}

struct BoundTty<R, W> {
    tty: Arc<Tty<R, W>>,
    location: Option<Location>,
}

pub(crate) fn terminal_device(term: &(dyn Any + Send + Sync)) -> Option<TerminalDevice> {
    #[cfg(feature = "local-terminal")]
    if let Some(bound) = term.downcast_ref::<BoundTty<local::Reader, local::Writer>>() {
        return Some(TerminalDevice::Path(format!(
            "/dev/tty{}",
            bound.tty.writer.number()
        )));
    }
    if let Some(bound) = term.downcast_ref::<BoundTty<pty::PtyReader, pty::PtyWriter>>() {
        return bound.location.clone().map_or_else(
            || {
                Some(TerminalDevice::Path(format!(
                    "/dev/pts/{}",
                    bound.tty.pty_number()
                )))
            },
            |location| Some(TerminalDevice::Location(location)),
        );
    }
    #[cfg(feature = "usb")]
    if let Some(bound) =
        term.downcast_ref::<BoundTty<usb_serial::UsbSerialReader, usb_serial::UsbSerialWriter>>()
    {
        return Some(TerminalDevice::Path(format!(
            "/dev/ttyUSB{}",
            bound.tty.usb_serial_number()
        )));
    }
    term.downcast_ref::<BoundTty<serial::SerialReader, serial::SerialWriter>>()
        .map(|bound| TerminalDevice::Path(format!("/dev/ttyS{}", bound.tty.serial_number())))
}

#[derive(Clone, Copy)]
enum TtyOrigin {
    Pty,
    Hardware,
}

/// Tty device
pub struct Tty<R, W> {
    this: Weak<Self>,
    terminal: Arc<Terminal>,
    ldisc: Mutex<LineDiscipline<R, W>>,
    writer: W,
    write_lock: Mutex<()>,
    active_write_session: AtomicU64,
    is_ptm: bool,
    origin: TtyOrigin,
    open_count: AtomicUsize,
    binding: RawSpinLock<Option<Weak<dyn Any + Send + Sync>>>,
}

impl<R: TtyRead, W: TtyWrite + Clone> Tty<R, W> {
    fn new(terminal: Arc<Terminal>, origin: TtyOrigin, config: TtyConfig<R, W>) -> Arc<Self> {
        let writer = config.writer.clone();
        let is_ptm = matches!(&config.process_mode, ProcessMode::Passive(_));
        let ldisc = Mutex::new(LineDiscipline::new(terminal.clone(), config));
        Arc::new_cyclic(|this| Self {
            this: this.clone(),
            terminal,
            ldisc,
            writer,
            write_lock: Mutex::new(()),
            active_write_session: AtomicU64::new(TxWriteSession::ANY.to_raw()),
            is_ptm,
            origin,
            open_count: AtomicUsize::new(0),
            binding: RawSpinLock::new(None),
        })
    }
}

impl<R: TtyRead, W: TtyWrite> Tty<R, W> {
    pub fn bind_to(self: &Arc<Self>, proc: &Process) -> StarryResult<()> {
        self.bind_to_at(proc, None)
    }

    fn bind_to_at(
        self: &Arc<Self>,
        proc: &Process,
        location: Option<Location>,
    ) -> StarryResult<()> {
        let pg = proc.group();
        if pg.session().sid().pid_number() != proc.pid().pid_number() {
            return Err(StarryError::OperationNotPermitted);
        }
        let binding: Arc<dyn Any + Send + Sync> = Arc::new(BoundTty {
            tty: self.clone(),
            location,
        });
        let session = pg.session();
        let mut foreground_changed = false;
        if !session.try_acquire_terminal_with(
            |existing| {
                existing
                    .downcast_ref::<BoundTty<R, W>>()
                    .is_some_and(|bound| Arc::ptr_eq(&bound.tty.terminal, &self.terminal))
            },
            || {
                self.terminal
                    .job_control
                    .set_session(&session)
                    .map_err(|error| match error {
                        StarryError::ResourceBusy => StarryError::OperationNotPermitted,
                        other => other,
                    })?;
                foreground_changed = self.terminal.job_control.publish_foreground(&pg)?;
                *self.binding.lock_irqsave() = Some(Arc::downgrade(&binding));
                if let Some(proc_data) = proc.identity().live_data() {
                    proc_data.set_controlling_terminal(binding.clone());
                }
                Ok::<_, StarryError>(binding.clone())
            },
        )? {
            return Err(StarryError::OperationNotPermitted);
        }
        if foreground_changed {
            self.terminal.job_control.notify_foreground();
        }
        Ok(())
    }

    pub fn pty_number(&self) -> u32 {
        self.terminal.pty_number.load(Ordering::Acquire)
    }

    /// Every refusal is silent, as in Linux `tty_open_proc_set_tty()`: the
    /// caller must lead a session that has no terminal, and no other session
    /// may own this one.
    fn acquire_on_open(&self, proc: &Process, location: Option<Location>) {
        if !self.is_ptm
            && let Some(this) = self.this.upgrade()
        {
            let _ = this.bind_to_at(proc, location);
        }
    }

    fn bind_current_to_at(&self, location: Location) -> StarryResult<()> {
        self.this.upgrade().unwrap().bind_to_at(
            &current_user_task().as_thread().proc_data.proc,
            Some(location),
        )
    }

    /// Implements Linux `tiocgsid()`: slave/hardware TTYs must be the caller's
    /// controlling terminal, whereas PTY masters query the slave's owning
    /// session directly and format the result in the caller's PID namespace.
    fn query_session_id(&self, current: &crate::task::UserTaskRef) -> StarryResult<u32> {
        if !self.is_ptm {
            let binding = current
                .as_thread()
                .proc_data
                .controlling_terminal()
                .ok_or(StarryError::NotATty)?;
            let Some(bound) = binding.downcast_ref::<BoundTty<R, W>>() else {
                return Err(StarryError::NotATty);
            };
            if !Arc::ptr_eq(&bound.tty.terminal, &self.terminal) {
                return Err(StarryError::NotATty);
            }
        }
        let session = self
            .terminal
            .job_control
            .session()
            .ok_or(StarryError::NotATty)?;
        Ok(caller_view(current)
            .visible_session_number(&session.identity())
            .map_or(0, |sid| sid.get()))
    }
}

pub(crate) fn bind_pty_at_location(location: Location) -> Option<StarryResult<usize>> {
    let device = crate::device::driver_at(&location).ok()?;
    device.bind_pty_terminal(location)
}

/// Linux `tty_open()` makes a tty opened for reading without `O_NOCTTY` the
/// caller's controlling terminal. Pty masters and `/dev/console` never are.
pub(crate) fn set_controlling_terminal_on_open(
    current: &crate::task::UserTaskRef,
    location: &Location,
) {
    let Ok(device) = crate::device::driver_at(location) else {
        return;
    };
    if location
        .metadata()
        .is_ok_and(|metadata| metadata.rdev == DeviceId::new(5, 1))
    {
        return;
    }
    device.acquire_controlling_terminal(&current.as_thread().proc_data.proc, location);
}

/// The PID namespace the caller sees; Linux resolves job control ids in it.
fn caller_view(current: &crate::task::UserTaskRef) -> PidView {
    PidView::new(current.as_thread().active_pid_namespace())
}

impl<R: TtyRead, W: TtyWrite> DeviceDriver for Tty<R, W> {
    fn supports_positioned_io(&self) -> bool {
        false
    }

    fn open(&self, _exclusive: bool) -> VfsResult<()> {
        // The writer accounts for the open before the count moves: a pty refuses
        // an open whose peer is already gone, and a refused open must not count.
        self.writer.opened().map_err(VfsError::from)?;
        self.open_count.fetch_add(1, Ordering::AcqRel);
        if let Err(error) = self.writer.open() {
            self.open_count.fetch_sub(1, Ordering::AcqRel);
            self.writer.closing();
            return Err(error.into());
        }
        Ok(())
    }

    fn close(&self, _exclusive: bool) {
        self.writer.closing();
        // On the last fd close, notify the writer side so the peer reader can
        // observe POLLHUP / EOF. Without this, a PTY master/slave close never
        // wakes the peer and poll()/read() hang.
        if self
            .open_count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                count.checked_sub(1)
            })
            .is_ok_and(|old| old == 1)
        {
            self.writer.close();
        }
    }

    fn read_at(&self, buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        if self.is_ptm || self.terminal.job_control.current_in_foreground() {
            let mut ldisc = self.ldisc.lock();
            if buf.is_empty() {
                return Ok(0);
            }
            match self
                .writer
                .packet_mode()
                .and_then(|packet| packet.read_status())
            {
                Some(0) => ldisc.read_packet(buf).map_err(VfsError::from),
                Some(status) => {
                    buf[0] = status;
                    Ok(1)
                }
                None => ldisc.read(buf).map_err(VfsError::from),
            }
        } else {
            Err(VfsError::WouldBlock)
        }
    }

    fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        let term = (!self.is_ptm).then(|| self.terminal.load_termios());
        let session = TxWriteSession::from_raw(self.active_write_session.load(Ordering::Acquire));
        write_tty_output_in_session(&self.writer, session, term.as_deref(), buf)
            .map_err(VfsError::from)
    }

    fn ioctl(&self, current: &crate::task::UserTaskRef, cmd: u32, arg: usize) -> VfsResult<usize> {
        let operation = || -> StarryResult<usize> {
            use linux_raw_sys::ioctl::*;
            match cmd {
                TCGETS => {
                    let termios = *self.terminal.termios.lock_irqsave().as_ref().deref();
                    (arg as *mut Termios).vm_write(current, termios)?;
                }
                TCGETS2 => {
                    let termios = *self.terminal.termios.lock_irqsave().as_ref();
                    (arg as *mut Termios2).vm_write(current, termios)?;
                }
                TCSETS | TCSETSF | TCSETSW => {
                    // Note: vm_read() must complete before acquiring the terminal lock.
                    // Faultable user memory access inside an atomic context (preemption
                    // disabled) will call might_sleep() in handle_page_fault and panic.
                    let legacy = (arg as *const Termios).vm_read(current)?;
                    let _update = self.terminal.termios_update.lock();
                    let termios = Arc::new(self.terminal.load_termios().with_legacy(legacy));
                    apply_termios_update(
                        &self.writer,
                        &self.terminal,
                        termios,
                        matches!(cmd, TCSETSF | TCSETSW),
                    )?;
                    let mut ldisc = self.ldisc.lock();
                    if cmd == TCSETSF {
                        ldisc.drain_input()?;
                    }
                    ldisc.on_termios_updated();
                }
                TCSETS2 | TCSETSF2 | TCSETSW2 => {
                    let termios = Arc::new((arg as *const Termios2).vm_read(current)?);
                    let _update = self.terminal.termios_update.lock();
                    apply_termios_update(
                        &self.writer,
                        &self.terminal,
                        termios,
                        matches!(cmd, TCSETSF2 | TCSETSW2),
                    )?;
                    let mut ldisc = self.ldisc.lock();
                    if cmd == TCSETSF2 {
                        ldisc.drain_input()?;
                    }
                    ldisc.on_termios_updated();
                }
                TIOCGPGRP => {
                    let foreground = self
                        .terminal
                        .job_control
                        .foreground()
                        .ok_or(StarryError::NoSuchProcess)?;
                    // Linux tiocgpgrp() answers with pid_vnr(): the number the
                    // caller's PID namespace shows, and 0 when that namespace
                    // cannot name the group at all.
                    let pgid = caller_view(current)
                        .visible_group_number(&foreground.identity())
                        .map_or(0, |pgid| pgid.get());
                    (arg as *mut u32).vm_write(current, pgid)?;
                }
                TIOCSPGRP => {
                    let pgid: u32 = (arg as *const u32).vm_read(current)?;
                    let pg = caller_view(current).resolve_group(PgidNumber::try_from(pgid)?)?;
                    self.terminal.job_control.set_foreground(&pg)?;
                }
                TIOCGWINSZ => {
                    let window_size = *self.terminal.window_size.lock_irqsave();
                    (arg as *mut WindowSize).vm_write(current, window_size)?;
                }
                TIOCSWINSZ => {
                    let window_size = (arg as *const WindowSize).vm_read(current)?;
                    let old = {
                        let mut guard = self.terminal.window_size.lock_irqsave();
                        let old = *guard;
                        *guard = window_size;
                        old
                    };
                    // Match Linux tty_do_resize(): notify the foreground process
                    // group via SIGWINCH so TUI applications (e.g. ratatui) can
                    // re-layout when the user resizes the host terminal.
                    let changed =
                        old.ws_row != window_size.ws_row || old.ws_col != window_size.ws_col;
                    if changed && let Some(pg) = self.terminal.job_control.foreground() {
                        let _ = send_signal_to_process_group(
                            pg.pgid_number(),
                            Some(SignalInfo::new_kernel(Signo::SIGWINCH)),
                        );
                    }
                }
                TCSBRK => {
                    self.writer.drain()?;
                    if arg == 0 {
                        return Err(StarryError::Unsupported);
                    }
                }
                TCSBRKP => {
                    self.writer.drain()?;
                    return Err(StarryError::Unsupported);
                }
                TCFLSH => {
                    let wake_tx = match arg {
                        TCIFLUSH => {
                            self.ldisc.lock().drain_input()?;
                            false
                        }
                        TCOFLUSH => {
                            // Synchronize pending echo before dropping `ldisc`
                            // so `writer.discard_output()` runs without holding
                            // `ldisc` across backend flush or TX wakes.
                            self.ldisc.lock().discard_pending_echo();
                            self.writer.discard_output()?;
                            true
                        }
                        TCIOFLUSH => {
                            self.ldisc.lock().discard_pending_echo();
                            self.writer.discard_output()?;
                            self.ldisc.lock().drain_input()?;
                            true
                        }
                        _ => return Err(StarryError::InvalidInput),
                    };
                    if wake_tx && let Some(source) = self.writer.tx_poll_source() {
                        // SAFETY: Neither `ldisc` nor any backend output lock
                        // is held, satisfying `PollSet::wake`'s re-entrancy
                        // safety contract.
                        unsafe { source.wake(IoEvents::OUT) };
                    }
                }
                TIOCPKT => {
                    let packet = self.writer.packet_mode().ok_or(StarryError::NotATty)?;
                    let enabled = (arg as *const i32).vm_read(current)?;
                    packet.set_enabled(enabled != 0);
                }
                TIOCGPKT => {
                    let packet = self.writer.packet_mode().ok_or(StarryError::NotATty)?;
                    (arg as *mut i32).vm_write(current, i32::from(packet.enabled()))?;
                }
                TIOCSPTLCK => {
                    if !self.is_ptm {
                        return Err(StarryError::NotATty);
                    }
                    let locked: i32 = (arg as *const i32).vm_read(current)?;
                    self.writer.set_pty_lock(locked != 0)?;
                }
                TIOCGPTLCK => {
                    if !self.is_ptm {
                        return Err(StarryError::NotATty);
                    }
                    let locked = i32::from(self.writer.pty_lock()?);
                    (arg as *mut i32).vm_write(current, locked)?;
                }
                TIOCGPTN => {
                    if !self.is_ptm {
                        return Err(StarryError::NotATty);
                    }
                    (arg as *mut u32).vm_write(current, self.pty_number())?;
                }
                TIOCGSID => {
                    let sid = self.query_session_id(current)?;
                    (arg as *mut u32).vm_write(current, sid)?;
                }
                TIOCSCTTY => {
                    self.this
                        .upgrade()
                        .unwrap()
                        .bind_to(&current.as_thread().proc_data.proc)?;
                }
                TIOCNOTTY => {
                    let proc_data = &current.as_thread().proc_data;
                    let binding = proc_data
                        .controlling_terminal()
                        .ok_or(StarryError::NotATty)?;
                    let this = self.this.upgrade().ok_or(StarryError::BadState)?;
                    let Some(bound) = binding.downcast_ref::<BoundTty<R, W>>() else {
                        return Err(StarryError::NotATty);
                    };
                    if !Arc::ptr_eq(&bound.tty, &this) {
                        return Err(StarryError::NotATty);
                    }
                    if !proc_data.clear_controlling_terminal_if(&binding) {
                        return Err(StarryError::NotATty);
                    }

                    let proc = proc_data.proc.clone();
                    let session = proc.group().session();
                    let is_session_leader = session.sid().pid_number() == proc.pid().pid_number();
                    if is_session_leader {
                        if let Some(foreground) = self.terminal.job_control.foreground() {
                            let _ = send_signal_to_process_group_ref(
                                &foreground,
                                Some(SignalInfo::new_kernel(Signo::SIGHUP)),
                            );
                            let _ = send_signal_to_process_group_ref(
                                &foreground,
                                Some(SignalInfo::new_kernel(Signo::SIGCONT)),
                            );
                        }
                        session.clear_terminal_from_processes(&binding);
                        if session.unset_terminal(&binding) {
                            *self.binding.lock_irqsave() = None;
                            self.terminal.job_control.clear_session(&session);
                        }
                    }
                }
                #[cfg(feature = "local-terminal")]
                _ => return self.writer.device_ioctl(current, cmd, arg),
                #[cfg(not(feature = "local-terminal"))]
                _ => return Err(StarryError::NotATty),
            }
            Ok(0)
        };
        operation().map_err(VfsError::from)
    }

    fn as_pollable(&self) -> Option<&dyn Pollable> {
        Some(self)
    }

    /// Casts the device operations to a dynamic type.
    fn acquire_controlling_terminal(&self, process: &Process, location: &Location) {
        let location = matches!(self.origin, TtyOrigin::Pty).then(|| location.clone());
        self.acquire_on_open(process, location);
    }

    fn bind_pty_terminal(&self, location: Location) -> Option<StarryResult<usize>> {
        matches!(self.origin, TtyOrigin::Pty).then(|| self.bind_current_to_at(location).map(|()| 0))
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM | NodeFlags::READ_ONCE
    }

    fn stream_writer(&self) -> Option<&dyn StreamWrite> {
        Some(self)
    }
}

/// Scoped guard for `Tty::write_lock` that guarantees unlock-then-notify on
/// every exit path (success, short write, error, or signal interruption).
struct TtyWriteGuard<'a, R: TtyRead, W: TtyWrite> {
    tty: &'a Tty<R, W>,
    guard: Option<MutexGuard<'a, ()>>,
}

impl<R: TtyRead, W: TtyWrite> Drop for TtyWriteGuard<'_, R, W> {
    fn drop(&mut self) {
        drop(self.guard.take());
        self.tty.notify_write_unlocked();
    }
}

/// Scoped guard that clears `Tty::active_write_session` on every exit path.
struct TtyWriteSessionGuard<'a, R: TtyRead, W: TtyWrite> {
    tty: &'a Tty<R, W>,
}

impl<R: TtyRead, W: TtyWrite> Drop for TtyWriteSessionGuard<'_, R, W> {
    fn drop(&mut self) {
        self.tty
            .active_write_session
            .store(TxWriteSession::ANY.to_raw(), Ordering::Release);
    }
}

impl<R: TtyRead, W: TtyWrite> Tty<R, W> {
    #[cfg(all(test, not(axtest), feature = "usb"))]
    pub(super) fn run_write_session_for_test(
        &self,
        run: &mut dyn FnMut() -> StarryResult<usize>,
    ) -> StarryResult<usize> {
        // Host unit tests run without the bare-metal `ax-task` scheduler
        // runtime that `crate::sync::Mutex` validates; exercise the exact
        // session-pinning lifecycle without acquiring the sleeping mutex.
        self.run_write_session(|| Ok(()), run)
    }

    #[cfg(all(test, not(axtest), feature = "usb"))]
    pub(super) fn run_write_session_with_lock_for_test<G>(
        &self,
        acquire_lock: impl FnOnce() -> StarryResult<G>,
        run: &mut dyn FnMut() -> StarryResult<usize>,
    ) -> StarryResult<usize> {
        self.run_write_session(acquire_lock, run)
    }

    #[cfg(all(test, not(axtest), feature = "usb"))]
    pub(super) fn active_write_session_for_test(&self) -> TxWriteSession {
        TxWriteSession::from_raw(self.active_write_session.load(Ordering::Acquire))
    }

    fn run_write_session<G>(
        &self,
        acquire_lock: impl FnOnce() -> StarryResult<G>,
        run: &mut dyn FnMut() -> StarryResult<usize>,
    ) -> StarryResult<usize> {
        // Capture the backend write session BEFORE sleeping on `write_lock`:
        // `capture_write_session()` drops its backend queue lock immediately,
        // and only after acquiring `write_lock` do we publish that pre-lock
        // snapshot. If G1 disconnects and another open installs G2 while this
        // caller was waiting for `write_lock`, the first commit under G2 sees
        // the stale G1 snapshot and fails with `EIO` instead of leaking G1's
        // payload into G2.
        let session = self.writer.capture_write_session();
        let _guard = acquire_lock()?;
        self.with_pinned_write_session(session, run)
    }

    fn with_pinned_write_session(
        &self,
        session: TxWriteSession,
        run: &mut dyn FnMut() -> StarryResult<usize>,
    ) -> StarryResult<usize> {
        self.active_write_session
            .store(session.to_raw(), Ordering::Release);
        let _session = TtyWriteSessionGuard { tty: self };
        run()
    }

    fn notify_write_unlocked(&self) {
        if self.writer.poll_write()
            && let Some(source) = self.writer.tx_poll_source()
        {
            // `write_lock` has already been released; wake `poll`/`epoll`
            // observers that saw `!OUT` while another write held the lock.
            unsafe { source.wake(IoEvents::OUT) };
        }
    }
}

impl<R: TtyRead, W: TtyWrite> StreamWrite for Tty<R, W> {
    fn with_write(
        &self,
        task: &crate::task::UserTaskRef,
        nonblocking: bool,
        run: &mut dyn FnMut() -> StarryResult<usize>,
    ) -> StarryResult<usize> {
        self.run_write_session(
            || {
                let guard = crate::sync::lock_mutex_for_user(&self.write_lock, task, nonblocking)?;
                Ok(TtyWriteGuard {
                    tty: self,
                    guard: Some(guard),
                })
            },
            run,
        )
    }
}

fn apply_termios_update<W: TtyWrite>(
    writer: &W,
    terminal: &Terminal,
    termios: Arc<Termios2>,
    drain: bool,
) -> StarryResult<()> {
    let old = terminal.load_termios();
    writer.update_termios(old.as_ref(), termios.as_ref(), drain, &mut || {
        *terminal.termios.lock_irqsave() = termios.clone();
    })?;
    if output_newline_bytes(termios.as_ref()) < output_newline_bytes(old.as_ref()) {
        writer.notify_output_threshold_relaxed();
    }
    Ok(())
}

impl<R: TtyRead, W: TtyWrite> Pollable for Tty<R, W> {
    fn poll(&self) -> IoEvents {
        let mut events = self.terminal.job_control.poll();
        // Match Linux `n_tty_poll()` (`tty_write_room() > 0 && !tty_is_writelocked()`):
        // suppress `OUT` while a staged write holds `write_lock` so an event loop
        // polling `POLLOUT` does not busy-spin on `EAGAIN` (for example when a
        // blocked `OPOST|ONLCR` newline write waits with 1 byte free). Releasing
        // `write_lock` wakes TX observers via `TtyWriteGuard::drop()`.
        events.set(
            IoEvents::OUT,
            self.writer.poll_write() && !self.write_lock.is_locked(),
        );
        if self.is_ptm || events.contains(IoEvents::IN) {
            events.set(IoEvents::IN, self.ldisc.lock().poll_read());
        }
        if self
            .writer
            .packet_mode()
            .is_some_and(|packet| packet.status_ready())
        {
            events |= IoEvents::IN | IoEvents::PRI;
        }
        if self.writer.peer_closed() {
            events.insert(IoEvents::HUP);
        }
        if self.writer.tx_faulted() {
            events.insert(IoEvents::ERR | IoEvents::HUP);
        }
        events
    }

    unsafe fn register_shared(
        &self,
        sink: &mut dyn axpoll::SharedRegistrationSink,
        events: IoEvents,
    ) {
        if !self.is_ptm {
            // SAFETY: Caller upholds `Pollable::register_shared`'s task/deferred-context
            // precondition; no TTY lock is held across registration.
            unsafe { self.terminal.job_control.register_shared(sink, events) };
        }
        let rx_events = events & (IoEvents::IN | IoEvents::PRI | IoEvents::HUP | IoEvents::ERR);
        if !rx_events.is_empty() {
            let source = self.ldisc.lock().rx_poll_source();
            // SAFETY: Caller upholds task/deferred-context registration; `ldisc` lock
            // has been released, `source` is an `Arc<PollSet>` owned by the TTY reader,
            // and readiness is recomputed by `Tty::poll()` after wakeup.
            unsafe { sink.register_shared(&source, rx_events | IoEvents::HUP | IoEvents::ERR) };
        }
        let tx_events = events & (IoEvents::OUT | IoEvents::HUP | IoEvents::ERR);
        if !tx_events.is_empty()
            && let Some(source) = self.writer.tx_poll_source()
        {
            // SAFETY: Caller upholds task/deferred-context registration; no TTY lock is
            // held, `source` is an `Arc<PollSet>` owned by the TTY writer, and readiness
            // is recomputed by `Tty::poll()` after wakeup.
            unsafe { sink.register_shared(&source, tx_events | IoEvents::HUP | IoEvents::ERR) };
        }
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        if !self.is_ptm {
            // SAFETY: Caller upholds `Pollable::register_exclusive`'s task/deferred-context
            // precondition; no TTY lock is held across registration.
            unsafe {
                self.terminal
                    .job_control
                    .register_shared(sink.as_shared(), events)
            };
        }
        let rx_events = events & (IoEvents::IN | IoEvents::PRI | IoEvents::HUP | IoEvents::ERR);
        if !rx_events.is_empty() {
            let source = self.ldisc.lock().rx_poll_source();
            // SAFETY: Caller upholds task/deferred-context registration; `ldisc` lock
            // has been released, `source` is an `Arc<PollSet>` owned by the TTY reader,
            // and readiness is recomputed by `Tty::poll()` after wakeup.
            unsafe { sink.register_exclusive(&source, rx_events | IoEvents::HUP | IoEvents::ERR) };
        }
        let tx_events = events & (IoEvents::OUT | IoEvents::HUP | IoEvents::ERR);
        if !tx_events.is_empty()
            && let Some(source) = self.writer.tx_poll_source()
        {
            // Register TX waiters non-exclusively (matching Linux `n_tty_write`'s
            // shared `write_wait` queue) so a wake is never lost if one woken
            // waiter needs 2 bytes under `OPOST|ONLCR` or is cancelled by signal.
            //
            // SAFETY: Caller upholds task/deferred-context registration; no TTY lock is
            // held, `source` is an `Arc<PollSet>` owned by the TTY writer, and readiness
            // is recomputed by `Tty::poll()` after wakeup.
            unsafe {
                sink.as_shared()
                    .register_shared(&source, tx_events | IoEvents::HUP | IoEvents::ERR)
            };
        }
    }
}

pub struct CurrentTty;
impl DeviceDriver for CurrentTty {
    fn open_file(
        &self,
        current: &crate::task::UserTaskRef,
        file: ax_fs_ng::File,
        _flags: u32,
    ) -> crate::StarryResult<crate::device::DeviceOpenAction> {
        let terminal = current
            .as_thread()
            .proc_data
            .controlling_terminal()
            .ok_or(StarryError::NoSuchDeviceOrAddress)?;
        let target = terminal_device(terminal.as_ref()).ok_or(StarryError::BadState)?;
        let location = match target {
            TerminalDevice::Location(location) => location,
            TerminalDevice::Path(path) => {
                crate::file::fs_snapshot(linux_raw_sys::general::AT_FDCWD)?.resolve(&path)?
            }
        };
        Ok(crate::device::DeviceOpenAction::Redirect(
            ax_fs_ng::File::new(ax_fs_ng::vfs::FileBackend::Direct(location), file.flags()),
        ))
    }

    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        unreachable!()
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Ok(0)
    }

    fn ioctl(
        &self,
        _current: &crate::task::UserTaskRef,
        _cmd: u32,
        _arg: usize,
    ) -> VfsResult<usize> {
        unreachable!()
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use alloc::{sync::Arc, vec, vec::Vec};
    use std::sync::Mutex;

    use super::{Terminal, Termios2, TtyWrite, apply_termios_update};
    use crate::StarryResult;

    struct TermiosOrderWriter {
        terminal: Arc<Terminal>,
        events: Arc<Mutex<Vec<&'static str>>>,
        fail_configuration: bool,
    }

    impl TtyWrite for TermiosOrderWriter {
        fn with_tx<R>(
            &self,
            _session: super::terminal::ldisc::TxWriteSession,
            f: impl FnOnce(&mut dyn super::terminal::ldisc::TxWindow) -> R,
        ) -> StarryResult<R> {
            struct SinkWindow;
            impl super::terminal::ldisc::TxWindow for SinkWindow {
                fn room(&self) -> usize {
                    usize::MAX
                }
                fn append_exact(&mut self, _bytes: &[u8]) {}
            }
            let mut win = SinkWindow;
            Ok(f(&mut win))
        }

        fn drain(&self) -> StarryResult<()> {
            self.events
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push("drain");
            Ok(())
        }

        fn termios_changed(&self, _old: &Termios2, new: &Termios2) -> StarryResult<()> {
            let event = if self.terminal.load_termios().baudrate() == new.baudrate() {
                "configure_after_publish"
            } else {
                "configure_before_publish"
            };
            self.events
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(event);
            if self.fail_configuration {
                return Err(crate::StarryError::InvalidInput);
            }
            Ok(())
        }
    }

    #[test]
    fn termios_hardware_update_precedes_publication() {
        let terminal = Arc::new(Terminal::default());
        let events = Arc::new(Mutex::new(Vec::new()));
        let writer = TermiosOrderWriter {
            terminal: terminal.clone(),
            events: events.clone(),
            fail_configuration: false,
        };

        apply_termios_update(
            &writer,
            &terminal,
            Arc::new(Termios2::default_b115200()),
            true,
        )
        .unwrap();

        assert_eq!(
            *events.lock().unwrap_or_else(|error| error.into_inner()),
            vec!["drain", "configure_before_publish"]
        );
        assert_eq!(terminal.load_termios().baudrate(), Some(115_200));
    }

    #[test]
    fn failed_termios_hardware_update_preserves_published_state() {
        let terminal = Arc::new(Terminal::default());
        let old_baudrate = terminal.load_termios().baudrate();
        let events = Arc::new(Mutex::new(Vec::new()));
        let writer = TermiosOrderWriter {
            terminal: terminal.clone(),
            events,
            fail_configuration: true,
        };

        assert!(
            apply_termios_update(
                &writer,
                &terminal,
                Arc::new(Termios2::default_b115200()),
                false,
            )
            .is_err()
        );
        assert_eq!(terminal.load_termios().baudrate(), old_baudrate);
    }
}
