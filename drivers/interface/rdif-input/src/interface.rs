use crate::{AbsInfo, DriverGeneric, EventType, InputDeviceId, InputError, InputEvent};

/// Indicates how the runtime should process an input interrupt.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Event {
    /// Whether the driver acknowledged and handled the interrupt.
    pub handled: bool,
    /// Whether the interrupt makes queued input events available.
    pub input_ready: bool,
}

impl Event {
    /// Creates an event indicating neither handled nor input-ready.
    pub const fn none() -> Self {
        Self {
            handled: false,
            input_ready: false,
        }
    }
}

/// Task-context interface for an evdev-style input device.
pub trait Interface: DriverGeneric {
    /// Returns the bus, vendor, product, and version identifier for the device.
    fn device_id(&self) -> InputDeviceId;

    /// Returns the device's physical connection location as reported to users
    /// such as evdev.
    fn physical_location(&self) -> &str;

    /// Returns a stable unique identifier for the device.
    fn unique_id(&self) -> &str;

    /// Returns the platform interrupt number used by the device, if any.
    fn irq_num(&self) -> Option<usize> {
        None
    }

    /// Writes up to `out.len()` bytes of the capability bitmap for event type
    /// `ty` and returns whether the device reported a non-empty bitmap.
    fn get_event_bits(&mut self, ty: EventType, out: &mut [u8]) -> Result<bool, InputError>;

    /// Reads and dequeues the next input event for this device.
    ///
    /// Returns [`InputError::Again`] when no event is currently available.
    fn read_event(&mut self) -> Result<InputEvent, InputError>;

    /// Copies the device property bitmap into `out` and returns the number of
    /// bytes written.
    ///
    /// The default implementation returns zero and leaves `out` unchanged.
    fn get_prop_bits(&mut self, _out: &mut [u8]) -> Result<usize, InputError> {
        Ok(0)
    }

    /// Returns metadata for absolute axis `axis`.
    ///
    /// The default implementation returns [`InputError::NotSupported`].
    fn get_abs_info(&mut self, _axis: u8) -> Result<AbsInfo, InputError> {
        Err(InputError::NotSupported)
    }

    /// Enables interrupt delivery for this device.
    fn enable_irq(&mut self) {}

    /// Disables interrupt delivery for this device.
    fn disable_irq(&mut self) {}

    /// Reports whether interrupt delivery is enabled.
    fn is_irq_enabled(&self) -> bool {
        false
    }

    /// Acknowledges an interrupt and reports whether it was handled or made
    /// input available.
    fn handle_irq(&mut self) -> Event {
        Event::none()
    }
}
