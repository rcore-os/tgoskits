//! Text output through a live EFI console protocol.

use core::fmt::Write;

use uefi::proto::console::text::Output;
use uefi_raw::protocol::console::SimpleTextOutputProtocol;

/// Writes text to a firmware console when one is present.
///
/// # Safety
/// A non-null pointer must address a live console protocol, exclusively
/// available to this call. Boot Services must still be active.
pub unsafe fn write(output: *mut SimpleTextOutputProtocol, text: &str) {
    // SAFETY: the caller supplies the firmware protocol pointer and owns access.
    if let Some(output) = unsafe { output.cast::<Output>().as_mut() } {
        let _ = output.write_str(text);
    }
}
