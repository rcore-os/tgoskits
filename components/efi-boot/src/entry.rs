//! Invocation of a UEFI image through its firmware entry ABI.

use core::{ffi::c_void, ptr::NonNull};

use uefi::{Handle, Status};
use uefi_raw::table::system::SystemTable;

/// Calls an image entry with the supplied firmware arguments.
///
/// # Safety
/// The address must point to a live executable EFI entry and both firmware
/// arguments must remain valid throughout the call.
pub unsafe fn enter(address: usize, image: Handle, system: NonNull<SystemTable>) -> Status {
    // SAFETY: the caller guarantees the entry address and ABI.
    let entry: extern "efiapi" fn(Handle, *const c_void) -> Status =
        unsafe { core::mem::transmute(address) };
    entry(image, system.as_ptr().cast())
}
