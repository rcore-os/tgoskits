use alloc::{
    format,
    sync::{Arc, Weak},
    vec::Vec,
};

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

use client::{EventClient, EventTimes};
pub(crate) use info::InputDeviceInfo;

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
    irq_notify: Arc<IrqWaitCell>,
    irq_service_park: WaitQueue,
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
            irq_notify: Arc::new(IrqWaitCell::new()),
            irq_service_park: WaitQueue::new(),
            info,
        }
    }

    fn register_irq(self: &Arc<Self>) {
        let Some(irq) = self.irq else {
            return;
        };
        let Some(mut acknowledge) = self.inner.lock_irqsave().device.take_irq_handler() else {
            warn!("evdev device has no IRQ endpoint for {irq:?}");
            return;
        };
        let notify = Arc::clone(&self.irq_notify);
        // The non-reentrant action owns the only destructive status reader.
        // It never borrows the device, the client list or the task's queue.
        let request = ax_irq::IrqRequest::new(move |_| {
            let event = acknowledge();
            if event.input_ready {
                let _ = notify.notify();
                ax_irq::IrqReturn::Wake
            } else if event.handled {
                ax_irq::IrqReturn::Handled
            } else {
                ax_irq::IrqReturn::Unhandled
            }
        })
        .share_mode(ax_irq::ShareMode::Shared)
        .auto_enable(ax_irq::AutoEnable::No);
        let handle = match ax_irq::request_irq(irq, request) {
            Ok(handle) => handle,
            Err(err) => {
                warn!("failed to register evdev irq handler for irq {irq:?}: {err:?}");
                return;
            }
        };
        if !self.start_irq_service(handle) {
            if let Err(err) = ax_irq::retire_irq(handle) {
                warn!("failed to retire evdev irq handler for irq {irq:?}: {err:?}");
            }
            return;
        }
        self.irq_handle.call_once(|| handle);
        // An input completion or config change may have preceded INTx unmask.
        // Recheck once in task context; later passes are interrupt driven.
        self.inner.lock_irqsave().device.enable_irq();
        let _ = self.irq_notify.notify();
    }

    fn start_irq_service(self: &Arc<Self>, handle: ax_irq::IrqHandle) -> bool {
        // Delivery at the device is still gated. Publish the shared action
        // before unmasking the function, even if the line is already live.
        if let Err(err) = ax_irq::enable_irq(handle) {
            warn!("failed to enable evdev irq handler: {err:?}");
            return false;
        }
        let event_dev = Arc::clone(self);
        match crate::task::kernel_thread_builder("evdev-irq-service".into())
            .spawn(move || event_dev.run_irq_service())
        {
            Ok(_) => true,
            Err(error) => {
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
    for mut device in ax_input::take_inputs() {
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
