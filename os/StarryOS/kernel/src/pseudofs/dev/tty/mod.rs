mod ptm;
mod session;
mod pts;
mod pty;
mod serial;
mod terminal;
mod usb_serial;

use alloc::{
    format,
    string::String,
    sync::{Arc, Weak},
};
use core::{
    any::Any,
    ops::Deref,
    sync::atomic::{AtomicUsize, Ordering},
};

use axfs_ng_vfs::{DeviceId, Location, NodeFlags, VfsError, VfsResult};
use axpoll::{IoEvents, Pollable};
use starry_signal::{SignalInfo, Signo};

pub(crate) use self::pts::{DevPtsOptions, PtsInstance};
pub(crate) use self::session::{TtyFile, TtyWait};
use self::terminal::{
    Terminal, WindowSize,
    ldisc::{
        LineDiscipline, ProcessMode, TtyConfig, TtyRead, TtyReadPolicy, TtyWrite,
        write_output_bytes,
    },
    termios::{Termios, Termios2},
};
pub use self::{
    ptm::Ptmx,
    pts::PtsDir,
    serial::{arm_console_irq, console_device, serial_tty_entries},
    usb_serial::usb_serial_tty,
};
use crate::{
    StarryError, StarryResult,
    device::DeviceDriver,
    mm::{VmMutPtr, VmPtr},
    sync::{Mutex, RawSpinLock},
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
    if let Some(bound) = term.downcast_ref::<BoundTty<pty::PtyReader, pty::PtyWriter>>() {
        bound.location.clone().map_or_else(
            || {
                Some(TerminalDevice::Path(format!(
                    "/dev/pts/{}",
                    bound.tty.pty_number()
                )))
            },
            |location| Some(TerminalDevice::Location(location)),
        )
    } else if let Some(bound) =
        term.downcast_ref::<BoundTty<usb_serial::UsbSerialReader, usb_serial::UsbSerialWriter>>()
    {
        Some(TerminalDevice::Path(format!(
            "/dev/ttyUSB{}",
            bound.tty.usb_serial_number()
        )))
    } else {
        term.downcast_ref::<BoundTty<serial::SerialReader, serial::SerialWriter>>()
            .map(|bound| TerminalDevice::Path(format!("/dev/ttyS{}", bound.tty.serial_number())))
    }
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

    fn flags(&self) -> NodeFlags {
        // Non-cacheable stream node: no seekable position, and the VFS must
        // not keep positional state for it (review 6462325214; this override
        // was briefly dropped during the session refactor). READ_ONCE is
        // preserved from dev's Linux-alignment change (#3166).
        //
        // NONSEEKABLE is the FMODE_PREAD gate: tty_open calls nonseekable_open
        // (fs/open.c:1560-1563), so pread(2) must report ESPIPE.  It is a
        // separate bit from STREAM -- that one only means the offset is
        // ignored (review 6508366260 / F-001).
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM | NodeFlags::READ_ONCE | NodeFlags::NONSEEKABLE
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

    fn open_file(
        &self,
        _current: &crate::task::UserTaskRef,
        file: ax_fs_ng::File,
        flags: u32,
    ) -> crate::StarryResult<crate::device::DeviceOpenAction> {
        // Per-open session carries the terminal read state machine
        // (review ZR233 6434491303). The generic DeviceDriver interface
        // stays free of TTY read operations.
        let tty = self
            .this
            .upgrade()
            .ok_or(crate::StarryError::BadState)?;
        Ok(crate::device::DeviceOpenAction::Session(
            session::TtyFile::new(tty, file, flags)?,
        ))
    }

    fn read_at(&self, buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        if self.is_ptm || self.terminal.job_control.current_in_foreground() {
            // Serialize the sample-and-copy critical section with termios
            // updates, then release it before the caller can sleep.
            let _serial = self.terminal.termios_serial.lock();
            let mut ldisc = self.ldisc.lock();
            ldisc.drain_source();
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
        if self.is_ptm {
            self.writer.write(buf);
        } else {
            let term = self.terminal.load_termios();
            write_output_bytes(&self.writer, term.as_ref(), buf);
        }
        Ok(buf.len())
    }

    fn ioctl(&self, current: &crate::task::UserTaskRef, cmd: u32, arg: usize) -> VfsResult<usize> {
        let operation = || -> StarryResult<usize> {
            use linux_raw_sys::ioctl::*;
            match cmd {
                TCGETS => {
                    let termios = {
                        let _serial = self.terminal.termios_serial.lock();
                        *self.terminal.termios.lock_irqsave().as_ref().deref()
                    };
                    (arg as *mut Termios).vm_write(current, termios)?;
                }
                TCGETS2 => {
                    let termios = {
                        let _serial = self.terminal.termios_serial.lock();
                        *self.terminal.termios.lock_irqsave().as_ref()
                    };
                    (arg as *mut Termios2).vm_write(current, termios)?;
                }
                TCSETS | TCSETSF | TCSETSW => {
                    // Note: vm_read() must complete before acquiring the terminal lock.
                    // Faultable user memory access inside an atomic context (preemption
                    // disabled) will call might_sleep() in handle_page_fault and panic.
                    let legacy = (arg as *const Termios).vm_read(current)?;
                    let termios = Arc::new(self.terminal.load_termios().with_legacy(legacy));
                    self.apply_termios_command(
                        termios,
                        cmd == TCSETSF,
                        matches!(cmd, TCSETSF | TCSETSW),
                    )?;
                }
                TCSETS2 | TCSETSF2 | TCSETSW2 => {
                    let termios = Arc::new((arg as *const Termios2).vm_read(current)?);
                    self.apply_termios_command(
                        termios,
                        cmd == TCSETSF2,
                        matches!(cmd, TCSETSF2 | TCSETSW2),
                    )?;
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
                TCFLSH => match arg {
                    TCIFLUSH => self.ldisc.lock().drain_input()?,
                    TCOFLUSH => self.ldisc.lock().discard_output(&self.writer)?,
                    TCIOFLUSH => {
                        let mut ldisc = self.ldisc.lock();
                        ldisc.discard_output(&self.writer)?;
                        ldisc.drain_input()?;
                    }
                    _ => return Err(StarryError::InvalidInput),
                },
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
}

impl<R: TtyRead, W: TtyWrite> session::TtyOps for Tty<R, W> {
    fn read_chunk(
        &self,
        buf: &mut [u8],
        snapshot: Option<TtyReadPolicy>,
    ) -> (TtyReadPolicy, crate::StarryResult<(usize, u64)>) {
        // Sample the policy and copy input under the shared termios
        // serialization so a concurrent TCSETS cannot split the two, then
        // release before the caller sleeps. The snapshot keeps this read's
        // VMIN/VTIME values, matching Linux's `n_tty_read`; only the canonical
        // mode tracks the current ldisc. The policy path only exists for the
        // slave's line discipline; the pty master is a raw byte stream.
        let _serial = self.terminal.termios_serial.lock();
        let mut ldisc = self.ldisc.lock();
        ldisc.drain_source();
        let current = ldisc.read_policy();
        let effective = match snapshot {
            Some(snapshot) => TtyReadPolicy {
                canonical: current.canonical,
                vmin: snapshot.vmin,
                vtime: snapshot.vtime,
            },
            None => current,
        };
        let result = if self.is_ptm || !self.terminal.job_control.current_in_foreground() {
            Err(StarryError::from(VfsError::WouldBlock))
        } else {
            // The returned take id owns the peeked chunk until the caller
            // commits it after its user copy; a flush in between discards the
            // chunk and the commit restores nothing.
            ldisc.read_with_policy(buf, effective)
        };
        (current, result)
    }

    fn read_raw_chunk(&self, buf: &mut [u8]) -> Option<crate::StarryResult<session::RawChunk>> {
        // The raw stream exists only on the passive (pty master) side; the
        // slave side uses the policy path. The passive branch of
        // `read_with_policy` ignores the policy and returns the take
        // uncommitted, so the caller can commit only the delivered prefix.
        if !self.is_ptm {
            return None;
        }
        let _serial = self.terminal.termios_serial.lock();
        let mut ldisc = self.ldisc.lock();
        ldisc.drain_source();
        let zero = TtyReadPolicy {
            canonical: false,
            vmin: 0,
            vtime: 0,
        };
        // Packet-mode control bytes first: a pending status has priority
        // over data and reading it clears POLLPRI (dev's read_at ordering).
        match self.writer.packet_mode().and_then(|packet| packet.read_status()) {
            Some(status) if status != 0 => {
                if buf.is_empty() {
                    return Some(Ok(session::RawChunk {
                        staged: 0,
                        take_id: 0,
                        ring: 0,
                    }));
                }
                buf[0] = status;
                return Some(Ok(session::RawChunk {
                    staged: 1,
                    take_id: 0,
                    ring: 0,
                }));
            }
            Some(_) => {
                // Packet mode on, no pending status: frame the payload with
                // a TIOCPKT_DATA header (Linux `pty_read_packet`).
                let result = ldisc.read_with_prefix(
                    buf,
                    Some(linux_raw_sys::general::TIOCPKT_DATA as u8),
                    zero,
                );
                return Some(result.map(|(staged, take_id)| session::RawChunk {
                    staged,
                    take_id,
                    ring: staged.saturating_sub(1),
                }));
            }
            None => {}
        }
        let result = ldisc.read_with_policy(buf, zero);
        Some(result.map(|(staged, take_id)| session::RawChunk {
            staged,
            take_id,
            ring: staged,
        }))
    }

    fn commit_take(&self, take_id: u64, delivered: usize) {
        let mut ldisc = self.ldisc.lock();
        ldisc.commit_take(take_id, delivered);
    }

    fn write_at(&self, buf: &[u8]) -> crate::StarryResult<usize> {
        DeviceDriver::write_at(self, buf, 0).map_err(crate::StarryError::from)
    }

    fn ioctl(
        &self,
        current: &crate::task::UserTaskRef,
        cmd: u32,
        arg: usize,
    ) -> crate::StarryResult<usize> {
        DeviceDriver::ioctl(self, current, cmd, arg).map_err(crate::StarryError::from)
    }

    fn is_raw_stream(&self) -> bool {
        self.is_ptm
    }
}

impl<R: TtyRead, W: TtyWrite> Tty<R, W> {
    /// Run one termios transaction (the body of `TCSETS*`/`TCSETS2*` after
    /// the user struct has been read).
    ///
    /// Ordering follows Linux `tty_set_termios` split at its sleep boundary:
    /// the hardware configuration may sleep (USB control transfers) and runs
    /// WITHOUT `termios_serial`/`ldisc` — readers, input flushes and the USB
    /// RX completion path contend for those, so a sleep under them can
    /// deadlock against a completion that needs `ldisc`. `termios_update`
    /// serializes the whole setter transaction (sample → configure →
    /// publish); only the two ioctl arms take it, so no setter can publish
    /// between another setter's configure and publish. A failed
    /// configuration publishes nothing. The publish tail is one short
    /// non-sleeping critical section that keeps the flush-before-publish
    /// order (TCSAFLUSH: a reader woken by the update never observes input
    /// the call discarded), and afterwards the writer notifies its peers.
    fn apply_termios_command(
        &self,
        new: Arc<Termios2>,
        flush_input: bool,
        drain_tx: bool,
    ) -> StarryResult<()> {
        let _update = self.terminal.termios_update.lock();
        if drain_tx {
            self.writer.drain()?;
        }
        let old = self.terminal.load_termios();
        self.writer.configure_termios(old.as_ref(), new.as_ref())?;
        {
            let _serial = self.terminal.termios_serial.lock();
            let mut ldisc = self.ldisc.lock();
            if flush_input {
                ldisc.drain_input()?;
            }
            *self.terminal.termios.lock_irqsave() = new.clone();
            ldisc.on_termios_updated();
        }
        self.writer.termios_published(old.as_ref(), new.as_ref());
        Ok(())
    }
}

impl<R: TtyRead, W: TtyWrite> Pollable for Tty<R, W> {
    fn poll(&self) -> IoEvents {
        let _ = self.writer.open();
        let mut events = IoEvents::OUT | self.terminal.job_control.poll();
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
        events
    }

    unsafe fn register_shared(
        &self,
        sink: &mut dyn axpoll::SharedRegistrationSink,
        events: IoEvents,
    ) {
        let _ = self.writer.open();
        if !self.is_ptm {
            unsafe { self.terminal.job_control.register_shared(sink, events) };
        }
        let read_events = events & (IoEvents::IN | IoEvents::PRI);
        if !read_events.is_empty() {
            let source = self.ldisc.lock().rx_poll_source();
            // The line discipline owns this source for the full registration.
            unsafe { sink.register_shared(&source, read_events) };
        }
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        let _ = self.writer.open();
        if !self.is_ptm {
            unsafe {
                self.terminal
                    .job_control
                    .register_shared(sink.as_shared(), events)
            };
        }
        let read_events = events & (IoEvents::IN | IoEvents::PRI);
        if !read_events.is_empty() {
            let source = self.ldisc.lock().rx_poll_source();
            // The line discipline owns this source for the full registration.
            unsafe { sink.register_exclusive(&source, read_events) };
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

#[cfg(all(test, axtest))]
mod tests {
    use alloc::{sync::Arc, sync::Weak, vec, vec::Vec};

    use axpoll_set::PollSet;

    use super::{
        DeviceDriver, NodeFlags, ProcessMode, Terminal, Termios2, Tty, TtyConfig, TtyOrigin,
        TtyRead, TtyWrite,
    };
    use crate::{StarryResult, sync::RawSpinLock};

    /// Observes the lock state the termios transaction runs with: the
    /// `termios_serial`/`ldisc` reader locks must be free while the hardware
    /// is configured (that call may sleep), while `termios_update` is
    /// deliberately held to serialize the setter transaction.
    type Observation = (&'static str, bool, bool, bool);

    struct MockReader;

    impl TtyRead for MockReader {
        fn read(&mut self, _buf: &mut [u8]) -> usize {
            0
        }

        fn discard_input(&mut self) -> StarryResult<()> {
            Ok(())
        }
    }

    #[derive(Clone)]
    struct ProbeWriter {
        terminal: Arc<Terminal>,
        ldisc: Arc<RawSpinLock<Option<Weak<Tty<MockReader, ProbeWriter>>>>>,
        observed: Arc<RawSpinLock<Vec<Observation>>>,
        fail_configuration: bool,
    }

    impl ProbeWriter {
        fn record(&self, phase: &'static str) {
            let serial_free = self.terminal.termios_serial.try_lock().is_some();
            let update_free = self.terminal.termios_update.try_lock().is_some();
            let ldisc_free = self
                .ldisc
                .lock_irqsave()
                .as_ref()
                .and_then(Weak::upgrade)
                .map(|tty| tty.ldisc.try_lock().is_some())
                .unwrap_or(true);
            self.observed.lock_irqsave().push((phase, serial_free, update_free, ldisc_free));
        }
    }

    impl TtyWrite for ProbeWriter {
        fn write(&self, _buf: &[u8]) {}

        fn drain(&self) -> StarryResult<()> {
            self.record("drain");
            Ok(())
        }

        fn termios_changed(&self, _old: &Termios2, _new: &Termios2) -> StarryResult<()> {
            self.record("configure");
            if self.fail_configuration {
                return Err(crate::StarryError::InvalidInput);
            }
            Ok(())
        }

        fn termios_published(&self, _old: &Termios2, _new: &Termios2) {
            self.record("published");
        }
    }

    fn probe_tty(
        fail_configuration: bool,
    ) -> (
        Arc<Tty<MockReader, ProbeWriter>>,
        Arc<RawSpinLock<Vec<Observation>>>,
    ) {
        let terminal = Arc::new(Terminal::default());
        let observed = Arc::new(RawSpinLock::new(Vec::new()));
        let ldisc_slot: Arc<RawSpinLock<Option<Weak<Tty<MockReader, ProbeWriter>>>>> =
            Arc::new(RawSpinLock::new(None));
        let writer = ProbeWriter {
            terminal: terminal.clone(),
            ldisc: ldisc_slot.clone(),
            observed: observed.clone(),
            fail_configuration,
        };
        let tty = Tty::new(
            terminal,
            TtyOrigin::Hardware,
            TtyConfig {
                reader: MockReader,
                writer,
                process_mode: ProcessMode::Passive(Arc::new(PollSet::new())),
            },
        );
        *ldisc_slot.lock_irqsave() = Some(Arc::downgrade(&tty));
        (tty, observed)
    }

    /// The hardware configuration may sleep (USB control transfer), so it
    /// must run without the reader locks (`termios_serial`/`ldisc`). The
    /// setter transaction lock (`termios_update`) is deliberately held to
    /// serialize sample -> configure -> publish.
    #[axtest::axtest]
    fn termios_configure_runs_without_reader_locks() {
        let (tty, observed) = probe_tty(false);
        tty.apply_termios_command(Arc::new(Termios2::default_b115200()), false, false)
            .unwrap();
        let events = observed.lock_irqsave();
        let (_, serial_free, update_free, ldisc_free) = events
            .iter()
            .find(|(phase, ..)| *phase == "configure")
            .expect("configure observed");
        assert!(
            *serial_free,
            "termios_serial must not be held during configure"
        );
        assert!(*ldisc_free, "ldisc must not be held during configure");
        assert!(
            !(*update_free),
            "termios_update serializes the setter transaction"
        );
    }

    #[axtest::axtest]
    fn termios_hardware_update_precedes_publication() {
        let (tty, observed) = probe_tty(false);
        tty.apply_termios_command(Arc::new(Termios2::default_b115200()), false, true)
            .unwrap();
        let events = observed.lock_irqsave();
        let phases: Vec<&str> = events.iter().map(|(phase, ..)| *phase).collect();
        assert_eq!(phases, vec!["drain", "configure", "published"]);
        assert_eq!(tty.terminal.load_termios().baudrate(), Some(115_200));
    }

    #[axtest::axtest]
    fn failed_termios_hardware_update_preserves_published_state() {
        let (tty, observed) = probe_tty(true);
        let old_baudrate = tty.terminal.load_termios().baudrate();
        assert!(
            tty.apply_termios_command(Arc::new(Termios2::default_b115200()), false, false)
                .is_err()
        );
        assert_eq!(tty.terminal.load_termios().baudrate(), old_baudrate);
        let events = observed.lock_irqsave();
        assert!(
            events.iter().all(|(phase, ..)| *phase != "published"),
            "a failed configuration must not publish"
        );
    }

    /// The VFS node contract (review 6462325214): a tty is a non-cacheable
    /// stream node — no seekable position, no positional state in the VFS —
    /// and it is nonseekable, matching `tty_open` -> `nonseekable_open`
    /// (review 6508366260 / F-001).
    #[axtest::axtest]
    fn tty_node_flags_mark_non_cacheable_stream() {
        let (tty, _observed) = probe_tty(false);
        assert!(
            DeviceDriver::flags(tty.as_ref()).bits()
                == (NodeFlags::NON_CACHEABLE
                    | NodeFlags::STREAM
                    | NodeFlags::READ_ONCE
                    | NodeFlags::NONSEEKABLE)
                    .bits(),
            "Tty must report NON_CACHEABLE | STREAM | READ_ONCE | NONSEEKABLE to the VFS"
        );
    }
}
