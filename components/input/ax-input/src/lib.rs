//! [ArceOS](https://github.com/arceos-org/arceos) input module.

#![no_std]

extern crate alloc;

mod device;
mod event;
mod id;
/// Adapter between the portable RDIF input interface and `ax_input` devices.
pub mod rdif;

use alloc::vec::Vec;
use core::mem;

use ax_lazyinit::LazyInit;
use ax_task::sync::RawSpinLock;
pub use device::{ErasedInputDevice, InputDevice, InputError, InputResult};
pub use event::{AbsInfo, Event, EventType};
pub use id::InputDeviceId;
pub use rdif_input::{Event as InputIrqEvent, HardIrqHandler as InputIrqHandler};

static DEVICES: LazyInit<RawSpinLock<Vec<ErasedInputDevice>>> = LazyInit::new();

/// Initializes the input subsystem by underlayer devices.
pub fn init_input(input_devs: impl IntoIterator<Item = ErasedInputDevice>) {
    log::info!("Initialize input subsystem...");

    let mut devices = Vec::new();
    for dev in input_devs {
        log::info!("  registered a new input device: {}", dev.name());
        devices.push(dev);
    }
    DEVICES.init_once(RawSpinLock::new(devices));
}

/// Takes the initialized input devices.
pub fn take_inputs() -> Vec<ErasedInputDevice> {
    mem::take(&mut DEVICES.lock())
}

/// Temporary ownership for an application that may later transfer its devices
/// to another consumer. Devices return to discovery when the lease is dropped.
pub struct InputLease(Vec<ErasedInputDevice>);

impl InputLease {
    /// Take the current device set without duplicating any event reader.
    pub fn acquire() -> Option<Self> {
        let devices = take_inputs();
        if devices.is_empty() {
            None
        } else {
            Some(Self(devices))
        }
    }

    /// Borrow the devices for one polling pass.
    pub fn devices(&mut self) -> &mut [ErasedInputDevice] {
        &mut self.0
    }
}

impl Drop for InputLease {
    fn drop(&mut self) {
        // Initial discovery runs once. No second non-empty lease can exist
        // until this one publishes its devices again.
        *DEVICES.lock() = mem::take(&mut self.0);
    }
}
