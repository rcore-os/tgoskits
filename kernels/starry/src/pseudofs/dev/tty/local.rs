//! Local virtual terminals share the line discipline with serial ports.
use alloc::{collections::VecDeque, vec::Vec};
use core::{sync::atomic::AtomicUsize, task::Poll};

use ax_lazyinit::OnceLock;
use ax_runtime::local_terminal::{Key, Seat};
use axpoll::Source;

use super::{
    *,
    terminal::ldisc::{TxWindow, TxWriteSession},
};
use crate::{
    sync::Mutex as TaskMutex,
    task::{ProcessData, UserTaskRef, future::block_on_user},
};

const COUNT: usize = 6;
type LocalTty = Tty<Reader, Writer>;
static CONSOLES: OnceLock<Consoles> = OnceLock::new();
static CONSOLES_INIT: TaskMutex<()> = TaskMutex::new(());

struct Consoles {
    seat: Arc<Seat>,
    ttys: Vec<Arc<LocalTty>>,
    change: Mutex<()>,
    switched: Source,
}
struct Port {
    index: usize,
    // Counts open descriptions, not references held by the reader or the seat.
    opens: AtomicUsize,
    bytes: RawSpinLock<VecDeque<u8>>,
    ready: Arc<Source>,
    control: Mutex<Control>,
}

#[derive(Default)]
struct Control {
    mode: Mode,
    controller: Weak<ProcessData>,
    pending: Option<usize>,
    graphics: bool,
    keyboard: Option<i32>,
}

/// Linux uapi linux/vt.h.
#[derive(Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct Mode {
    mode: u8,
    waitv: u8,
    release: i16,
    acquire: i16,
    forced: i16,
}

pub(super) struct Reader(Arc<Port>);
#[derive(Clone)]
pub(super) struct Writer(Arc<Port>);

pub(crate) fn devices() -> Vec<(u32, Arc<dyn DeviceDriver>)> {
    let _init = CONSOLES_INIT.lock();
    if CONSOLES.get().is_none() {
        let Ok(seat) = Seat::start(COUNT) else {
            return Vec::new();
        };
        let (cols, rows) = seat.dimensions();
        let ttys = (0..COUNT)
            .map(|index| {
                let port = Arc::new(Port {
                    index,
                    opens: AtomicUsize::new(0),
                    bytes: RawSpinLock::new(VecDeque::with_capacity(4096)),
                    ready: Arc::new(Source::new()),
                    control: Mutex::new(Control::default()),
                });
                let terminal = Arc::new(Terminal::default());
                *terminal.window_size.lock_irqsave() = WindowSize {
                    ws_row: rows as u16,
                    ws_col: cols as u16,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                };
                Tty::new(
                    terminal,
                    TtyOrigin::Hardware,
                    TtyConfig {
                        reader: Reader(port.clone()),
                        writer: Writer(port.clone()),
                        process_mode: ProcessMode::InterruptDriven {
                            input: port.ready.clone(),
                            output: None,
                        },
                    },
                )
            })
            .collect();
        CONSOLES.call_once(|| Consoles {
            seat,
            ttys,
            change: Mutex::new(()),
            switched: Source::new(),
        });
    }
    let consoles = CONSOLES.get().unwrap();
    let mut result: Vec<(u32, Arc<dyn DeviceDriver>)> = Vec::new();
    result.push((0, Arc::new(Active)));
    for (i, tty) in consoles.ttys.iter().enumerate() {
        result.push((i as u32 + 1, tty.clone()));
    }
    result
}

struct Active;
impl DeviceDriver for Active {
    fn resolve_open(&self) -> Option<Arc<dyn DeviceDriver>> {
        let c = CONSOLES.get()?;
        Some(c.ttys[c.seat.active()].clone())
    }
    fn read_at(&self, _: &mut [u8], _: u64) -> VfsResult<usize> {
        Err(VfsError::BadState)
    }
    fn write_at(&self, _: &[u8], _: u64) -> VfsResult<usize> {
        Err(VfsError::BadState)
    }
}

impl TtyRead for Reader {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        let mut q = self.0.bytes.lock_irqsave();
        let n = q.len().min(buf.len());
        for b in &mut buf[..n] {
            *b = q.pop_front().unwrap();
        }
        n
    }
    fn discard_input(&mut self) -> StarryResult<()> {
        self.0.bytes.lock_irqsave().clear();
        Ok(())
    }
}

impl Writer {
    pub(super) fn number(&self) -> usize {
        self.0.index + 1
    }
}

impl Control {
    fn signal(&mut self, release: bool) -> bool {
        if self.mode.mode != 1 {
            return false;
        }
        let n = if release {
            self.mode.release
        } else {
            self.mode.acquire
        };
        if let Some(owner) = self.controller.upgrade()
            && let Ok(n) = u8::try_from(n)
            && let Some(sig) = Signo::from_repr(n)
            && crate::task::send_signal_to_process_data(&owner, Some(SignalInfo::new_kernel(sig)))
                .is_ok()
        {
            return true;
        }
        *self = Self::default();
        false
    }
}

impl Consoles {
    fn port(&self, index: usize) -> &Port {
        &self.ttys[index].writer.0
    }
    fn activate(&self, index: usize) {
        let _switch = self.change.lock();
        let current = self.seat.active();
        if current == index {
            return;
        }
        let mut control = self.port(current).control.lock();
        if control.signal(true) {
            control.pending = Some(index);
            return;
        }
        if control.graphics {
            return;
        }
        drop(control);
        self.commit(index);
        drop(_switch);
        self.switched.notify(IoEvents::IN);
    }

    fn commit(&self, index: usize) {
        let mut control = self.port(index).control.lock();
        control.signal(false);
        self.seat.select(index);
    }
}

pub(crate) fn input(key: Key) {
    let Some(c) = CONSOLES.get() else { return };
    let bytes = match &key {
        Key::Switch(n) => {
            c.activate(usize::from(*n) - 1);
            return;
        }
        Key::Sequence(seq) => *seq,
        Key::Byte(b) => core::slice::from_ref(b),
    };
    let _switch = c.change.lock();
    let port = c.port(c.seat.active());
    let control = port.control.lock();
    if !c.seat.visible() || control.graphics || control.keyboard == Some(4) {
        return;
    }
    drop(control);
    let mut q = port.bytes.lock_irqsave();
    if q.capacity() - q.len() < bytes.len() {
        return;
    }
    q.extend(bytes);
    drop(q);
    drop(_switch);
    port.ready.notify(IoEvents::IN);
}

const LOCAL_TX_BATCH_SIZE: usize = 512;

struct LocalTxWindow {
    index: usize,
    buf: [u8; LOCAL_TX_BATCH_SIZE],
    len: usize,
}

impl LocalTxWindow {
    fn flush(&mut self) {
        if self.len > 0 {
            if let Some(c) = CONSOLES.get() {
                c.seat.write(self.index, &self.buf[..self.len]);
            }
            self.len = 0;
        }
    }
}

impl TxWindow for LocalTxWindow {
    fn room(&self) -> usize {
        usize::MAX
    }

    fn append_exact(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if bytes.len() <= self.buf.len() - self.len {
            let end = self.len + bytes.len();
            self.buf[self.len..end].copy_from_slice(bytes);
            self.len = end;
            return;
        }
        self.flush();
        if bytes.len() >= self.buf.len() {
            if let Some(c) = CONSOLES.get() {
                c.seat.write(self.index, bytes);
            }
        } else {
            self.buf[..bytes.len()].copy_from_slice(bytes);
            self.len = bytes.len();
        }
    }
}

impl TtyWrite for Writer {
    fn opened(&self) -> StarryResult<()> {
        // VT ioctls only sample occupancy; the count publishes no other state.
        self.0.opens.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn closing(&self) {
        self.0.opens.fetch_sub(1, Ordering::Relaxed);
    }
    fn with_tx<R>(
        &self,
        _session: TxWriteSession,
        f: impl FnOnce(&mut dyn TxWindow) -> R,
    ) -> StarryResult<R>
    where
        Self: Sized,
    {
        let mut window = LocalTxWindow {
            index: self.0.index,
            buf: [0; LOCAL_TX_BATCH_SIZE],
            len: 0,
        };
        let result = f(&mut window);
        window.flush();
        Ok(result)
    }
    fn discard_output(&self) -> StarryResult<()> {
        Ok(())
    }

    fn device_ioctl(&self, current: &UserTaskRef, cmd: u32, arg: usize) -> StarryResult<usize> {
        use linux_raw_sys::ioctl::*;
        let c = CONSOLES.get().ok_or(StarryError::BadState)?;
        let proc = &current.as_thread().proc_data;
        if matches!(
            cmd,
            VT_ACTIVATE | VT_WAITACTIVE | VT_SETMODE | VT_RELDISP | KDSETMODE | KDSKBMODE
        ) && !current
            .as_thread()
            .cred()
            .has_cap(linux_raw_sys::general::CAP_SYS_TTY_CONFIG)
            && !proc.controlling_terminal().is_some_and(|term| {
                term.downcast_ref::<BoundTty<Reader, Writer>>()
                    .is_some_and(|t| Arc::ptr_eq(&t.tty.writer.0, &self.0))
            })
        {
            return Err(StarryError::OperationNotPermitted);
        }
        match cmd {
            VT_GETSTATE => {
                (arg as *mut u16).vm_write(current, c.seat.active() as u16 + 1)?;
                let mut opened = 1u16;
                for (i, tty) in c.ttys.iter().enumerate() {
                    if tty.writer.in_use() {
                        opened |= 2 << i;
                    }
                }
                (arg as *mut u16)
                    .wrapping_add(2)
                    .vm_write(current, opened)?;
            }
            VT_OPENQRY => {
                let free = c
                    .ttys
                    .iter()
                    .position(|tty| !tty.writer.in_use())
                    .map_or(-1, |i| i as i32 + 1);
                (arg as *mut i32).vm_write(current, free)?;
            }
            VT_ACTIVATE | VT_WAITACTIVE => {
                if !(1..=COUNT).contains(&arg) {
                    return Err(StarryError::NoSuchDeviceOrAddress);
                }
                if cmd == VT_ACTIVATE {
                    c.activate(arg - 1)
                } else {
                    block_on_user(
                        current,
                        crate::task::future::try_poll_shared(
                            || {
                                if c.seat.active() == arg - 1 {
                                    Poll::Ready(())
                                } else {
                                    Poll::Pending
                                }
                            },
                            |q| q.watch(&c.switched, IoEvents::IN),
                        ),
                    )
                    .into_result()
                    .map_err(|_| StarryError::Interrupted)??;
                }
            }
            VT_GETMODE => {
                let mode = self.0.control.lock().mode;
                (arg as *mut Mode).vm_write(current, mode)?;
            }
            VT_SETMODE => {
                let mut mode = (arg as *const Mode).vm_read(current)?;
                if mode.mode > 1 {
                    return Err(StarryError::InvalidInput);
                }
                mode.forced = 0;
                let mut state = self.0.control.lock();
                state.mode = mode;
                state.pending = None;
                state.controller = Arc::downgrade(proc);
            }
            VT_RELDISP => {
                let _switch = c.change.lock();
                let mut state = self.0.control.lock();
                if state.mode.mode != 1 {
                    return Err(StarryError::InvalidInput);
                }
                if let Some(next) = state.pending.take() {
                    drop(state);
                    if arg != 0 {
                        c.commit(next);
                        drop(_switch);
                        c.switched.notify(IoEvents::IN);
                    }
                } else if arg != 2 {
                    return Err(StarryError::InvalidInput);
                }
            }
            KDGKBTYPE => {
                // Linux reports KB_101 as a single byte on virtual consoles.
                (arg as *mut u8).vm_write(current, 0x02)?;
            }
            KDGKBMODE => {
                let mode = self.0.control.lock().keyboard.unwrap_or(3);
                (arg as *mut i32).vm_write(current, mode)?;
            }
            KDSKBMODE => {
                // K_XLATE, K_UNICODE and K_OFF. Do not claim raw scancode support.
                if !matches!(arg, 1 | 3 | 4) {
                    return Err(StarryError::InvalidInput);
                }
                let _switch = c.change.lock();
                c.ttys[self.0.index].ldisc.lock().drain_input()?;
                self.0.control.lock().keyboard = Some(arg as i32);
            }
            KDGETMODE => {
                let mode = i32::from(self.0.control.lock().graphics);
                (arg as *mut i32).vm_write(current, mode)?;
            }
            KDSETMODE => {
                if arg > 1 {
                    return Err(StarryError::InvalidInput);
                }
                self.0.control.lock().graphics = arg == 1;
                if arg == 0 && c.seat.active() == self.0.index {
                    c.seat.restore()
                }
            }
            _ => return Err(StarryError::NotATty),
        }
        Ok(0)
    }
}

impl Writer {
    fn in_use(&self) -> bool {
        self.0.opens.load(Ordering::Relaxed) != 0
    }
}
