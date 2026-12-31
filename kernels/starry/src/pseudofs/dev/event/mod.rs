use alloc::{
    format,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicU8, Ordering};

use ax_input::{ErasedInputDevice, EventType, InputDevice, InputError};
use ax_irq::IrqId;
use ax_lazyinit::OnceLock;
use ax_std::os::arceos::{
    task as scheduler,
    task::sync::{
        WaitQueue,
        irq::{IrqWaitCell, IrqWaitRegistration},
    },
};
use axfs_ng_vfs::{NodeFlags, SpecialNodeKind, VfsError, VfsResult};
use bitmaps::Bitmap;
use zerocopy::{FromBytes, Immutable, IntoBytes};

use crate::{
    device::{DeviceDriver, DeviceFamily, DeviceNode, DeviceOpenAction},
    pseudofs::{DirSchema, SimpleFs, dev::irq_service::complete_irq_service_cycle},
    sync::RawSpinLock,
};
const INPUT_FAMILY: DeviceFamily = DeviceFamily::character(13, "input");

const KEY_CNT: usize = EventType::Key.bits_count();

/// Bound both hardware draining and each client's event ring.
const READ_AHEAD_CAP: usize = 256;

mod client;
mod info;
mod ioctl;
#[cfg(feature = "linkr-input")]
mod linkr;

use client::{EventClient, EventTimes};
pub(crate) use info::InputDeviceInfo;

const IRQ_SERVICE_STOPPED: u8 = 0;
const IRQ_SERVICE_STARTING: u8 = 1;
const IRQ_SERVICE_STARTED: u8 = 2;

struct Inner {
    #[cfg(feature = "local-terminal")]
    keyboard: ax_runtime::local_terminal::Keyboard,
    device: ErasedInputDevice,
    key_state: Bitmap<KEY_CNT>,
    clients: Vec<Weak<EventClient>>,
    grabbed: Weak<EventClient>,
}

impl Inner {
    /// Device -> client is the only nested lock order. User copies and wakes
    /// happen after these locks have been released.
    fn drain_into_clients(
        &mut self,
        #[cfg(feature = "local-terminal")] keys: &mut Vec<ax_runtime::local_terminal::Key>,
    ) -> Vec<Arc<EventClient>> {
        let mut clients = None;
        for _ in 0..READ_AHEAD_CAP {
            match self.device.read_event() {
                Ok(event) => {
                    let recipients = clients.get_or_insert_with(|| {
                        self.clients.retain(|client| client.strong_count() != 0);
                        if let Some(grabbed) = self.grabbed.upgrade() {
                            alloc::vec![grabbed]
                        } else {
                            self.clients
                                .iter()
                                .filter_map(Weak::upgrade)
                                .collect::<Vec<_>>()
                        }
                    });
                    if event.event_type == EventType::Key as u16
                        && (event.code as usize) < KEY_CNT
                        && matches!(event.value, 0 | 1)
                    {
                        self.key_state.set(event.code as usize, event.value != 0);
                    }
                    #[cfg(feature = "local-terminal")]
                    if event.event_type == EventType::Key as u16 {
                        if self.grabbed.strong_count() != 0 {
                            self.keyboard = Default::default();
                        } else if let Some(key) = self.keyboard.event(event.code, event.value) {
                            keys.push(key);
                        }
                    }
                    let time = EventTimes::capture();
                    for client in recipients {
                        client.enqueue(time, event);
                    }
                }
                Err(InputError::Again) => break,
                Err(err) => {
                    warn!("Failed to read event: {err:?}");
                    break;
                }
            }
        }
        clients.unwrap_or_default()
    }
}

/// Linux uapi `struct input_absinfo` — six `i32`s returned by
/// `EVIOCGABS(axis)`.
#[repr(C)]
#[derive(Default, Clone, Copy, FromBytes, IntoBytes, Immutable)]
struct InputAbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

struct EventDevice {
    inner: RawSpinLock<Inner>,
    /// IRQ domain id the runtime resolved for the underlying driver.
    irq: Option<IrqId>,
    irq_handle: OnceLock<ax_irq::IrqHandle>,
    irq_notify: IrqWaitCell,
    irq_service_park: WaitQueue,
    irq_service_state: AtomicU8,
    info: Arc<InputDeviceInfo>,
}

impl EventDevice {
    fn new(device: ErasedInputDevice, info: Arc<InputDeviceInfo>) -> Self {
        let irq = device.irq_id();
        Self {
            inner: RawSpinLock::new(Inner {
                #[cfg(feature = "local-terminal")]
                keyboard: Default::default(),
                device,
                clients: Vec::new(),
                grabbed: Weak::new(),
                key_state: Bitmap::new(),
            }),
            irq,
            irq_handle: OnceLock::new(),
            irq_notify: IrqWaitCell::new(),
            irq_service_park: WaitQueue::new(),
            irq_service_state: AtomicU8::new(IRQ_SERVICE_STOPPED),
            info,
        }
    }

    fn register_irq(self: &Arc<Self>) {
        let Some(irq) = self.irq else {
            return;
        };
        let event_dev = Arc::clone(self);
        let request = ax_irq::IrqRequest::new(move |_| event_dev.handle_irq())
            .share_mode(ax_irq::ShareMode::Shared)
            .auto_enable(ax_irq::AutoEnable::No);
        match ax_irq::request_irq(irq, request) {
            Ok(handle) => {
                if !self.start_irq_service() {
                    warn!("failed to start evdev IRQ service for irq {irq:?}");
                    return;
                }
                self.irq_handle.call_once(|| handle);
                // Keep shared IRQ callbacks from acknowledging queued input
                // before the device's software and hardware gates are enabled.
                let mut inner = self.inner.lock_irqsave();
                if let Err(err) = ax_irq::enable_irq(handle) {
                    warn!("failed to enable evdev irq handler for irq {irq:?}: {err:?}");
                    return;
                }
                // A configuration query can leave a pending PCI INTx. Publish
                // the enabled action before unmasking the device, including
                // when another device already enabled the shared IRQ line.
                inner.device.enable_irq();
            }
            Err(err) => {
                warn!("failed to register evdev irq handler for irq {irq:?}: {err:?}");
                self.inner.lock_irqsave().device.disable_irq();
            }
        }
    }

    fn start_irq_service(self: &Arc<Self>) -> bool {
        if self
            .irq_service_state
            .compare_exchange(
                IRQ_SERVICE_STOPPED,
                IRQ_SERVICE_STARTING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return self.irq_service_state.load(Ordering::Acquire) == IRQ_SERVICE_STARTED;
        }

        let event_dev = Arc::clone(self);
        match crate::task::kernel_thread_builder("evdev-irq-service".into())
            .spawn(move || event_dev.run_irq_service())
        {
            Ok(_service) => {
                self.irq_service_state
                    .store(IRQ_SERVICE_STARTED, Ordering::Release);
                true
            }
            Err(error) => {
                self.irq_service_state
                    .store(IRQ_SERVICE_STOPPED, Ordering::Release);
                warn!("failed to spawn evdev IRQ service: {error}");
                false
            }
        }
    }

    fn run_irq_service(self: Arc<Self>) {
        let current = scheduler::thread::current::current_thread_handle()
            .unwrap_or_else(|error| panic!("evdev IRQ service has no scheduler thread: {error}"));
        let waiter = EventIrqWaiter::new(&current);

        loop {
            let registration = self.irq_notify.register(&waiter.registration);
            let completed = complete_irq_service_cycle(
                registration,
                |token| self.irq_service_park.wait_until(|| !token.is_attached()),
                || self.drain_irq_events(),
            )
            .unwrap_or_else(|error| panic!("evdev IRQ waiter could not quiesce: {error}"));
            if !completed {
                panic!("evdev IRQ service registration was occupied concurrently");
            }
        }
    }

    fn drain_irq_events(&self) {
        #[cfg(feature = "local-terminal")]
        let mut keys = Vec::with_capacity(READ_AHEAD_CAP);
        let clients = self.inner.lock_irqsave().drain_into_clients(
            #[cfg(feature = "local-terminal")]
            &mut keys,
        );
        #[cfg(feature = "local-terminal")]
        for key in keys {
            super::tty::local::input(key);
        }
        for client in clients {
            client.wake_readers();
        }
    }

    fn handle_irq(&self) -> ax_irq::IrqReturn {
        // Use `lock()` rather than `try_lock()` so the virtio ISR is always
        // acknowledged. `RawSpinLock` guarantees the holder has local IRQs
        // disabled, so this IRQ can only fire on a different CPU. Without the
        // ack, a level-triggered shared IRQ line stays asserted and can starve
        // other devices on the same line.
        let mut inner = self.inner.lock_irqsave();
        let event = inner.device.handle_irq();
        drop(inner);
        if event.input_ready {
            let _result = self.irq_notify.notify();
            return ax_irq::IrqReturn::Wake;
        }
        if event.handled {
            ax_irq::IrqReturn::Handled
        } else {
            ax_irq::IrqReturn::Unhandled
        }
    }
}

struct EventIrqWaiter {
    registration: IrqWaitRegistration,
}

impl EventIrqWaiter {
    fn new(current: &scheduler::thread::ThreadHandle) -> Self {
        Self {
            registration: IrqWaitRegistration::new(current.wake_handle()),
        }
    }
}

fn input_error_to_vfs_error(err: InputError) -> VfsError {
    match err {
        InputError::AlreadyExists => VfsError::AlreadyExists,
        InputError::Again => VfsError::WouldBlock,
        InputError::BadState => VfsError::BadState,
        InputError::InvalidInput | InputError::Unsupported => VfsError::InvalidInput,
        InputError::Io => VfsError::Io,
        InputError::NoMemory => VfsError::NoMemory,
        InputError::ResourceBusy => VfsError::ResourceBusy,
    }
}

struct EventDev {
    device: Arc<EventDevice>,
}

impl DeviceDriver for EventDev {
    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::BadFileDescriptor)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::InvalidInput)
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM
    }

    fn open_file(
        &self,
        _current: &crate::task::UserTaskRef,
        file: ax_fs_ng::File,
        flags: u32,
    ) -> crate::StarryResult<DeviceOpenAction> {
        client::open_event_file(self, file, flags).map(DeviceOpenAction::Session)
    }
}

static INPUTS: OnceLock<Vec<Arc<InputDeviceInfo>>> = OnceLock::new();

pub(crate) fn registered_inputs() -> &'static [Arc<InputDeviceInfo>] {
    INPUTS.get().map(Vec::as_slice).unwrap_or_default()
}

pub fn input_devices(fs: Arc<SimpleFs>) -> DirSchema {
    let mut inputs = DirSchema::new();
    let mut mice_alias = None;
    let mut registered = Vec::new();
    let family = INPUT_FAMILY.register();
    let devices = ax_input::take_inputs();
    #[cfg(feature = "linkr-input")]
    let devices = devices
        .into_iter()
        .map(|d| (d, None))
        .chain(linkr::devices());
    for entry in devices {
        #[cfg(feature = "linkr-input")]
        let (mut device, reader) = entry;
        #[cfg(not(feature = "linkr-input"))]
        let mut device = entry;
        let index = registered.len();
        let dev_id = family.device_id(64 + index as u32);
        let info = match InputDeviceInfo::probe(&mut device, dev_id) {
            Ok(info) => Arc::new(info),
            Err(err) => {
                warn!(
                    "Cannot probe input capabilities for {}: {err:?}",
                    device.name()
                );
                continue;
            }
        };
        let event = Arc::new(EventDevice::new(device, info.clone()));
        event.register_irq();
        #[cfg(feature = "linkr-input")]
        if let Some(reader) = reader {
            reader.start(event.clone());
        }
        if info.is_mouse() && mice_alias.is_none() {
            mice_alias = Some(event.clone());
        }
        inputs.add(
            format!("event{index}"),
            input_node(fs.clone(), dev_id, event),
        );
        registered.push(info);
    }
    if let Some(event) = mice_alias {
        inputs.add("mice", input_node(fs, family.device_id(63), event));
    }
    INPUTS.call_once(|| registered);
    inputs
}

fn input_node(
    fs: Arc<SimpleFs>,
    dev_id: axfs_ng_vfs::DeviceId,
    device: Arc<EventDevice>,
) -> crate::pseudofs::NodeOpsMux {
    DeviceNode::new(
        fs,
        SpecialNodeKind::CharacterDevice,
        dev_id,
        Arc::new(EventDev { device }),
    )
    .into_ops()
}
