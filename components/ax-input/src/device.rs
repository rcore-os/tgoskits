use alloc::{boxed::Box, string::String};

use irq_framework::IrqId;

use crate::{AbsInfo, Event, EventType, InputDeviceId};

/// Result type for input-device operations, defaulting to unit on success.
pub type InputResult<T = ()> = Result<T, InputError>;

/// Errors reported by input-device implementations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InputError {
    /// A device with the same identity is already registered.
    #[error("input device already exists")]
    AlreadyExists,
    /// No event is available now; the caller may retry.
    #[error("input device operation should be retried")]
    Again,
    /// The device is not in a state that permits the request.
    #[error("input device is in an invalid state")]
    BadState,
    /// The request contained an invalid code, axis, or argument.
    #[error("invalid input device argument")]
    InvalidInput,
    /// The underlying device reported an I/O failure.
    #[error("input device I/O failed")]
    Io,
    /// The device could not allocate required memory.
    #[error("input device memory allocation failed")]
    NoMemory,
    /// The requested resource is currently busy.
    #[error("input device resource is busy")]
    ResourceBusy,
    /// The device does not support the requested operation.
    #[error("input device operation is not supported")]
    Unsupported,
}

/// Outcome of servicing one input-device interrupt.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct InputIrqEvent {
    /// Whether the interrupt belonged to this device and was serviced.
    pub handled: bool,
    /// Whether at least one input event is ready to be read.
    pub input_ready: bool,
}

impl InputIrqEvent {
    /// Returns an event indicating an unhandled interrupt and no input.
    pub const fn none() -> Self {
        Self {
            handled: false,
            input_ready: false,
        }
    }
}

/// Domain boundary consumed by evdev and upper input services.
pub trait InputDevice: Send {
    /// Returns the human-readable device name.
    fn name(&self) -> &str;

    /// Returns the bus, vendor, product, and version identifiers.
    fn device_id(&self) -> InputDeviceId;

    /// Returns the device's physical bus or port location string.
    fn physical_location(&self) -> &str;

    /// Returns a stable unique identifier, or an empty string if unavailable.
    fn unique_id(&self) -> &str;

    /// Returns the runtime IRQ identifier used for event notifications.
    fn irq_id(&self) -> Option<IrqId> {
        None
    }

    /// Writes the capability bitmap for `ty` into `out`.
    ///
    /// Returns whether `ty` is supported by the device. An empty `out` slice
    /// is a valid support query.
    fn get_event_bits(&mut self, ty: EventType, out: &mut [u8]) -> InputResult<bool>;

    /// Pops the next queued event, returning [`InputError::Again`] if none is
    /// currently available.
    fn read_event(&mut self) -> InputResult<Event>;

    /// Writes device property bits into `out` and returns the number of bytes
    /// populated.
    ///
    /// Devices without properties return `0`.
    fn get_prop_bits(&mut self, _out: &mut [u8]) -> InputResult<usize> {
        Ok(0)
    }

    /// Returns metadata for absolute axis `axis`.
    ///
    /// The default implementation reports [`InputError::Unsupported`].
    fn get_abs_info(&mut self, _axis: u8) -> InputResult<AbsInfo> {
        Err(InputError::Unsupported)
    }

    /// Enables device interrupt delivery.
    fn enable_irq(&mut self) {}

    /// Disables device interrupt delivery.
    fn disable_irq(&mut self) {}

    /// Returns whether device interrupt delivery is enabled.
    fn is_irq_enabled(&self) -> bool {
        false
    }

    /// Services the device interrupt and reports whether input became ready.
    fn handle_irq(&mut self) -> InputIrqEvent {
        InputIrqEvent::none()
    }
}

/// Input device with erasure of its concrete driver type.
///
/// The device name is cached at construction so callers can inspect it without
/// borrowing the erased trait object.
pub struct ErasedInputDevice {
    name: String,
    inner: Box<dyn InputDevice>,
}

impl ErasedInputDevice {
    /// Wraps `device`, caching its reported name for later inspection.
    pub fn new(device: impl InputDevice + 'static) -> Self {
        let name = device.name().into();
        Self {
            name,
            inner: Box::new(device),
        }
    }

    /// Returns the device name cached when this wrapper was created.
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl InputDevice for ErasedInputDevice {
    fn name(&self) -> &str {
        &self.name
    }

    fn device_id(&self) -> InputDeviceId {
        self.inner.device_id()
    }

    fn physical_location(&self) -> &str {
        self.inner.physical_location()
    }

    fn unique_id(&self) -> &str {
        self.inner.unique_id()
    }

    fn irq_id(&self) -> Option<IrqId> {
        self.inner.irq_id()
    }

    fn get_event_bits(&mut self, ty: EventType, out: &mut [u8]) -> InputResult<bool> {
        self.inner.get_event_bits(ty, out)
    }

    fn read_event(&mut self) -> InputResult<Event> {
        self.inner.read_event()
    }

    fn get_prop_bits(&mut self, out: &mut [u8]) -> InputResult<usize> {
        self.inner.get_prop_bits(out)
    }

    fn get_abs_info(&mut self, axis: u8) -> InputResult<AbsInfo> {
        self.inner.get_abs_info(axis)
    }

    fn enable_irq(&mut self) {
        self.inner.enable_irq();
    }

    fn disable_irq(&mut self) {
        self.inner.disable_irq();
    }

    fn is_irq_enabled(&self) -> bool {
        self.inner.is_irq_enabled()
    }

    fn handle_irq(&mut self) -> InputIrqEvent {
        self.inner.handle_irq()
    }
}
