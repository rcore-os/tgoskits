mod ptm;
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
use linux_raw_sys::general::{VMIN, VTIME};
use starry_signal::{SignalInfo, Signo};

pub(crate) use self::pts::{DevPtsOptions, PtsInstance};
use self::terminal::{
    Terminal, WindowSize,
    ldisc::{LineDiscipline, ProcessMode, TtyConfig, TtyRead, TtyWrite, write_output_bytes},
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
    device::{DeviceDriver, TtyReadPolicy},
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
            // Serialize the sample-and-copy critical section with termios
            // updates, then release it before the caller can sleep.
            let _serial = self.terminal.termios_serial.lock();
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
                    // Linux drains TX (`tty_wait_until_sent`) before taking the
                    // termios rwsem. A hardware serial drain sleeps in
                    // `wait_idle`, so it must run before the three lock guards,
                    // never while they are held (锁绝不跨睡眠); only TCSETSF and
                    // TCSETSW drain, as before.
                    if matches!(cmd, TCSETSF | TCSETSW) {
                        self.writer.drain()?;
                    }
                    // Linux's `tty_set_termios` holds `termios_rwsem` for
                    // writing while it applies the update and wakes readers.
                    // `termios_serial` is that writer lock; readers hold it
                    // only for one non-blocking sample and copy, never across
                    // a blocking wait, so a sleeping read cannot pin it.
                    let _serial = self.terminal.termios_serial.lock();
                    let mut ldisc = self.ldisc.lock();
                    let _update = self.terminal.termios_update.lock();
                    let termios = Arc::new(self.terminal.load_termios().with_legacy(legacy));
                    // The TX drain already happened outside the guards above.
                    // Linux's set_termios discards unread input (TCSAFLUSH)
                    // before publishing the new termios, so a reader woken by
                    // the update never observes input the call discarded.
                    if cmd == TCSETSF {
                        ldisc.drain_input()?;
                    }
                    apply_termios_update(&self.writer, &self.terminal, termios, false)?;
                    ldisc.on_termios_updated();
                }
                TCSETS2 | TCSETSF2 | TCSETSW2 => {
                    let termios = Arc::new((arg as *const Termios2).vm_read(current)?);
                    // Same drain-outside-locks ordering as the legacy arm.
                    if matches!(cmd, TCSETSF2 | TCSETSW2) {
                        self.writer.drain()?;
                    }
                    // Same writer ordering as the legacy TCSETS arm.
                    let _serial = self.terminal.termios_serial.lock();
                    let mut ldisc = self.ldisc.lock();
                    let _update = self.terminal.termios_update.lock();
                    // The TX drain already happened outside the guards above.
                    // Same flush-before-publish ordering as the legacy arm.
                    if cmd == TCSETSF2 {
                        ldisc.drain_input()?;
                    }
                    apply_termios_update(&self.writer, &self.terminal, termios, false)?;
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

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM | NodeFlags::READ_ONCE
    }

    // Both pty sides and hardware ttys are ttys: positional reads on any of
    // them must run through the same blocking read path as read(2), even
    // though only the slave carries termios.
    fn is_tty(&self) -> bool {
        true
    }

    fn tty_read_policy(&self) -> Option<TtyReadPolicy> {
        // The pty master side is a raw byte stream; termios applies to the
        // slave's line discipline.
        if self.is_ptm {
            return None;
        }
        let term = self.terminal.load_termios();
        Some(TtyReadPolicy {
            canonical: term.canonical(),
            vmin: term.special_char(VMIN) as usize,
            vtime: term.special_char(VTIME) as u64,
        })
    }

    fn read_tty_policy_at(
        &self,
        buf: &mut [u8],
        snapshot: Option<TtyReadPolicy>,
    ) -> Option<(TtyReadPolicy, VfsResult<(usize, u64)>)> {
        // Sample the policy and copy input under the shared termios
        // serialization so a concurrent TCSETS cannot split the two, then
        // release before the caller sleeps. The snapshot keeps this read's
        // VMIN/VTIME values, matching Linux's `n_tty_read`; only the canonical
        // mode tracks the current ldisc.
        let _serial = self.terminal.termios_serial.lock();
        let mut ldisc = self.ldisc.lock();
        let current = ldisc.read_policy();
        let effective = match snapshot {
            Some(snapshot) => TtyReadPolicy {
                canonical: current.canonical,
                vmin: snapshot.vmin,
                vtime: snapshot.vtime,
            },
            None => current,
        };
        // The policy path only exists for the slave's line discipline; the pty
        // master is a raw byte stream with no termios.
        let result = if self.is_ptm || !self.terminal.job_control.current_in_foreground() {
            Err(VfsError::WouldBlock)
        } else {
            // The flush generation is sampled with the take, under the same
            // lock: no discard can slip between the two, so a later pushback
            // detects every flush that happened after this chunk left the
            // queue.
            let flush_gen = ldisc.flush_gen();
            ldisc.read_with_policy(buf, effective)
                .map(|taken| (taken, flush_gen))
                .map_err(VfsError::from)
        };
        Some((current, result))
    }

    fn push_back_tty_bytes(&self, bytes: &[u8], flush_gen: u64) {
        let mut ldisc = self.ldisc.lock();
        ldisc.push_back_rx(bytes, flush_gen);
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
    })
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
        fn write(&self, _buf: &[u8]) {}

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
