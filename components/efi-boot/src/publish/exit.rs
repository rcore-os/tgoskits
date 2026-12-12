use alloc::boxed::Box;
use core::{cell::UnsafeCell, ffi::c_void, mem, ptr::NonNull};

use uefi::{
    Event, Status,
    boot::{self, EventType, Tpl},
};

/// Notification flag for a child image's ExitBootServices transition.
#[must_use]
pub struct ExitWatch {
    event: Event,
    exited: Box<UnsafeCell<bool>>,
}

impl ExitWatch {
    /// Registers an ExitBootServices notification.
    ///
    /// # Safety
    /// Call from the single firmware execution context. The caller must close
    /// the event before dropping the watch, or retain it after Boot Services exit.
    pub unsafe fn install() -> Result<Self, Status> {
        let exited = Box::new(UnsafeCell::new(false));
        let context = NonNull::new(exited.get().cast());
        // SAFETY: the boxed flag remains valid until the event is closed.
        // The callback only records the transition and makes no firmware calls.
        let event = unsafe {
            boot::create_event(
                EventType::SIGNAL_EXIT_BOOT_SERVICES,
                Tpl::NOTIFY,
                Some(boot_services_exited),
                context,
            )
        }
        .map_err(|error| error.status())?;
        Ok(Self { event, exited })
    }

    /// Reports whether the firmware delivered the notification.
    pub fn exited(&self) -> bool {
        // SAFETY: the single firmware execution context owns the flag. The
        // notification uses the same context and only accesses it via a pointer.
        unsafe { self.exited.get().read_volatile() }
    }

    /// Closes the event while Boot Services remain active.
    pub fn close(self) -> Result<(), Status> {
        if let Err(error) = boot::close_event(self.event) {
            mem::forget(self.exited);
            return Err(error.status());
        }
        Ok(())
    }
}

unsafe extern "efiapi" fn boot_services_exited(_event: Event, context: Option<NonNull<c_void>>) {
    if let Some(flag) = context {
        // SAFETY: installation retains the initialized flag for the lifetime
        // of the event. EFI delivers this callback on the boot execution context.
        unsafe { flag.as_ptr().cast::<bool>().write_volatile(true) };
    }
}
