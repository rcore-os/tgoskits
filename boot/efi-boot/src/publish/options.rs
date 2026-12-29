//! LoadedImage pointer installation and rollback.
use alloc::vec::Vec;
use core::{mem, ptr};

use uefi::{Status, boot, proto::loaded_image::LoadedImage};

/// Owns temporary load options and the original LoadedImage fields.
#[must_use]
pub struct InstalledLoadOptions {
    words: Option<Vec<u16>>,
    previous_ptr: *const u8,
    previous_size: u32,
}

impl InstalledLoadOptions {
    /// Replaces the current loaded image's options with owned, NUL-terminated UCS-2.
    ///
    /// # Safety
    /// The previous option storage must remain valid until restoration. The
    /// caller has exclusive ownership of changes to this image's options and
    /// must restore them before dropping the guard. After Boot Services exit,
    /// the caller must retain the guard and its allocation.
    pub unsafe fn install(words: Option<Vec<u16>>) -> Result<Self, Status> {
        let mut image = boot::open_protocol_exclusive::<LoadedImage>(boot::image_handle())
            .map_err(|error| error.status())?;
        let (previous_ptr, previous_size) = image
            .load_options_as_bytes()
            .map(|bytes| {
                (
                    bytes.as_ptr(),
                    u32::try_from(bytes.len()).expect("UEFI load options size is u32"),
                )
            })
            .unwrap_or((ptr::null(), 0));
        let (options, size) = if let Some(words) = &words {
            let size = u32::try_from(size_of_val(words.as_slice()))
                .map_err(|_| Status::BAD_BUFFER_SIZE)?;
            (words.as_ptr().cast::<u8>(), size)
        } else {
            (ptr::null(), 0)
        };
        // SAFETY: `words` moves into the returned guard, so the
        // aligned UCS-2 buffer remains allocated until the EFI entry returns.
        // A missing command line deliberately installs a null, zero-size value.
        unsafe { image.set_load_options(options, size) };
        drop(image);
        Ok(Self {
            words,
            previous_ptr,
            previous_size,
        })
    }

    /// Restores the original options while Boot Services remain active.
    pub fn restore(mut self) -> Result<(), Status> {
        let mut image = match boot::open_protocol_exclusive::<LoadedImage>(boot::image_handle()) {
            Ok(image) => image,
            Err(error) => {
                // The image handle still points at this buffer. Keep it alive
                // rather than leave firmware with a dangling LoadOptions pointer.
                if let Some(words) = self.words.take() {
                    mem::forget(words);
                }
                return Err(error.status());
            }
        };
        // SAFETY: the previous pointer and size were copied from this same
        // LoadedImage protocol before replacement. Its original owner remains
        // responsible for that allocation throughout the child invocation.
        unsafe { image.set_load_options(self.previous_ptr, self.previous_size) };
        Ok(())
    }
}
