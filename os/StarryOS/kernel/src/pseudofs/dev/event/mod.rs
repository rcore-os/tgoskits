use alloc::{
    format,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicU8, AtomicU32, Ordering};

/// Number of registered `/dev/input/event*` nodes. Populated by
/// [`input_devices`] at boot and read by sysfs so
/// `/sys/class/input/event<N>` matches reality.
static EVENT_DEVICE_COUNT: AtomicU32 = AtomicU32::new(0);

/// Returns the number of `/dev/input/event*` devices currently exposed.
pub fn input_device_count() -> u32 {
    EVENT_DEVICE_COUNT.load(Ordering::Acquire)
}

use ax_input::{ErasedInputDevice, EventType, InputDevice, InputError};
use ax_lazyinit::OnceLock;
use ax_runtime::hal::irq::IrqId;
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
mod ioctl;
use client::{EventClient, EventTimes};

const IRQ_SERVICE_STOPPED: u8 = 0;
const IRQ_SERVICE_STARTING: u8 = 1;
const IRQ_SERVICE_STARTED: u8 = 2;

struct Inner {
    device: ErasedInputDevice,
    key_state: Bitmap<KEY_CNT>,
    clients: Vec<Weak<EventClient>>,
    grabbed: Weak<EventClient>,
}

impl Inner {
    /// Device -> client is the only nested lock order. User copies and wakes
    /// happen after these locks have been released.
    fn drain_into_clients(&mut self) -> Vec<Arc<EventClient>> {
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

/// Linux `INPUT_PROP_CNT` — the property bitmap is 4 bytes (32 properties).
const INPUT_PROP_CNT: usize = 0x20;
/// Linux `INPUT_PROP_POINTER` — emulates a relative pointer or maps absolute
/// coordinates to screen space. libinput hides the cursor on absolute-axis
/// devices that do not advertise this until proximity is reported.
const INPUT_PROP_POINTER: usize = 0x00;
/// Linux `INPUT_PROP_DIRECT` — direct-mapped axes (touchscreens).
const INPUT_PROP_DIRECT: usize = 0x01;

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

/// Maximum number of absolute axes Linux's EVIOCGABS encodes (0..0x3F).
const ABS_MAX: usize = 0x40;

struct EventDevice {
    inner: RawSpinLock<Inner>,
    /// IRQ domain id the runtime resolved for the underlying driver.
    irq: Option<IrqId>,
    irq_handle: OnceLock<ax_runtime::hal::irq::IrqHandle>,
    irq_notify: IrqWaitCell,
    irq_service_park: WaitQueue,
    irq_service_state: AtomicU8,
    ev_bits: Bitmap<{ EventType::COUNT as usize }>,
    /// Cached `EVIOCGPROP` bitmap. Computed once at probe from the driver's
    /// raw bits with a synthesized `INPUT_PROP_POINTER` for absolute or
    /// relative pointing devices that aren't touchscreens. QEMU's
    /// virtio-mouse / virtio-tablet do not set the bit themselves, so
    /// libinput would otherwise classify the tablet as a graphics tablet
    /// and suppress the cursor pending a never-firing `BTN_TOOL_PEN`.
    prop_bits: [u8; INPUT_PROP_CNT.div_ceil(8)],
    /// Cached `EV_ABS` bitmap. Used by `EVIOCGABS` to refuse axes the
    /// device doesn't advertise with `EINVAL`, matching Linux's
    /// `evdev_handle_get_val` behavior. virtio-drivers reports the
    /// underlying `Error::IoError` when the AbsInfo selector has size 0,
    /// which would otherwise surface as EIO and confuse libinput.
    abs_bits: [u8; ABS_MAX.div_ceil(8)],
}

impl EventDevice {
    pub fn new(mut device: ErasedInputDevice) -> Self {
        let mut ev_bits = Bitmap::new();
        for i in 0..EventType::COUNT {
            let Some(ty) = EventType::from_repr(i) else {
                continue;
            };
            if device
                .get_event_bits(ty, &mut [])
                .is_ok_and(|success| success)
            {
                ev_bits.set(i as usize, true);
            }
        }

        let mut prop_bits = [0u8; INPUT_PROP_CNT.div_ceil(8)];
        let prop_bits_reliable = match device.get_prop_bits(&mut prop_bits) {
            Ok(_) => true,
            Err(err) => {
                warn!("Failed to get input property bits: {err:?}");
                false
            }
        };
        let is_touchscreen = prop_bits[INPUT_PROP_DIRECT / 8] & (1 << (INPUT_PROP_DIRECT % 8)) != 0;
        let has_axes =
            ev_bits.get(EventType::Relative as usize) || ev_bits.get(EventType::Absolute as usize);
        if prop_bits_reliable && has_axes && !is_touchscreen {
            prop_bits[INPUT_PROP_POINTER / 8] |= 1 << (INPUT_PROP_POINTER % 8);
        }

        let mut abs_bits = [0u8; ABS_MAX.div_ceil(8)];
        if ev_bits.get(EventType::Absolute as usize) {
            let _ = device.get_event_bits(EventType::Absolute, &mut abs_bits);
        }

        let irq = device.irq_id();
        Self {
            inner: RawSpinLock::new(Inner {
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
            ev_bits,
            prop_bits,
            abs_bits,
        }
    }

    fn axis_supported(&self, axis: u8) -> bool {
        let bit = axis as usize;
        if bit >= ABS_MAX {
            return false;
        }
        self.abs_bits[bit / 8] & (1 << (bit % 8)) != 0
    }

    fn register_irq(self: &Arc<Self>) {
        let Some(irq) = self.irq else {
            return;
        };
        let event_dev = Arc::clone(self);
        let request = ax_runtime::hal::irq::IrqRequest::new(move |_| event_dev.handle_irq())
            .share_mode(ax_runtime::hal::irq::ShareMode::Shared)
            .auto_enable(ax_runtime::hal::irq::AutoEnable::No);
        match ax_runtime::hal::irq::request_irq(irq, request) {
            Ok(handle) => {
                if !self.start_irq_service() {
                    warn!("failed to start evdev IRQ service for irq {irq:?}");
                    return;
                }
                self.irq_handle.call_once(|| handle);
                // Keep shared IRQ callbacks from acknowledging queued input
                // before the device's software and hardware gates are enabled.
                let mut inner = self.inner.lock_irqsave();
                if let Err(err) = ax_runtime::hal::irq::enable_irq(handle) {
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
        let clients = self.inner.lock_irqsave().drain_into_clients();
        for client in clients {
            client.wake_readers();
        }
    }

    fn handle_irq(&self) -> ax_runtime::hal::irq::IrqReturn {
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
            return ax_runtime::hal::irq::IrqReturn::Wake;
        }
        if event.handled {
            ax_runtime::hal::irq::IrqReturn::Handled
        } else {
            ax_runtime::hal::irq::IrqReturn::Unhandled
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

pub fn input_devices(fs: Arc<SimpleFs>) -> DirSchema {
    let mut inputs = DirSchema::new();
    let mut mice_alias: Option<Arc<EventDevice>> = None;
    let mut input_id: u32 = 0;
    let input_devices = ax_input::take_inputs();
    for mut device in input_devices.into_iter() {
        let mut keys = [0; 0x300usize.div_ceil(8)];
        assert!(device.get_event_bits(EventType::Key, &mut keys).unwrap());

        const BTN_MOUSE: usize = 0x110;
        let is_mouse = keys[BTN_MOUSE / 8] & (1 << (BTN_MOUSE % 8)) != 0;

        let event_dev = Arc::new(EventDevice::new(device));
        event_dev.register_irq();
        let dev = DeviceNode::new(
            fs.clone(),
            SpecialNodeKind::CharacterDevice,
            INPUT_FAMILY.register().device_id(64 + input_id),
            Arc::new(EventDev {
                device: event_dev.clone(),
            }),
        );
        inputs.add(format!("event{input_id}"), dev.into_ops());
        input_id += 1;

        if is_mouse && mice_alias.is_none() {
            mice_alias = Some(event_dev);
        }
    }

    if let Some(event_dev) = mice_alias {
        inputs.add(
            "mice",
            DeviceNode::new(
                fs,
                SpecialNodeKind::CharacterDevice,
                INPUT_FAMILY.register().device_id(63),
                Arc::new(EventDev { device: event_dev }),
            )
            .into_ops(),
        );
    }

    EVENT_DEVICE_COUNT.store(input_id, Ordering::Release);
    inputs
}
