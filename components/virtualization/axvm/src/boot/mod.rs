//! Guest boot image and platform planning.

use crate::ax_err_type;

pub mod fdt;
pub mod images;
mod policy;
mod prepared;

pub use images::*;
pub use policy::{
    GuestAcpiTables, GuestBootDescription, GuestDeviceTree, GuestFdtBuilder,
    boot_firmware_load_gpa, guest_boot_policy,
};
pub use prepared::{PreparedGuestBoot, prepare_guest_boot, prepare_guest_cpu_placement};

/// Initializes architecture-owned guest firmware resources.
pub fn init_guest_boot_resources() {
    crate::arch::current::init_guest_boot_resources();
}

/// Application-owned access to guest boot files.
///
/// AxVM owns architecture boot planning, while Axvisor or another monitor owns
/// where bytes come from.
pub trait BootImageProvider {
    /// Reads the complete contents of `file_name` into memory.
    ///
    /// # Errors
    ///
    /// Returns an error when the provider cannot locate, read, or allocate the
    /// requested file.
    fn read_file(&self, file_name: &str) -> crate::AxVmResult<std::vec::Vec<u8>>;

    /// Reads exactly `read_size` bytes from the start of `file_name`.
    ///
    /// The default implementation delegates to [`read_file`](Self::read_file)
    /// and discards bytes after `read_size`.
    ///
    /// # Errors
    ///
    /// Returns `AxVmError::InvalidConfig` when the file is shorter than
    /// `read_size`, or any provider error from `read_file`.
    fn read_file_exact(
        &self,
        file_name: &str,
        read_size: usize,
    ) -> crate::AxVmResult<std::vec::Vec<u8>> {
        let buffer = self.read_file(file_name)?;
        if buffer.len() < read_size {
            return Err(ax_err_type!(
                InvalidData,
                "file is shorter than the requested read size"
            ));
        }
        Ok(buffer[..read_size].to_vec())
    }

    /// Returns the total byte length of `file_name`.
    ///
    /// The default implementation delegates to [`read_file`](Self::read_file)
    /// and measures the returned buffer. Providers should override this when
    /// metadata is available without reading the whole file.
    ///
    /// # Errors
    ///
    /// Propagates errors from the underlying file lookup or read.
    fn file_size(&self, file_name: &str) -> crate::AxVmResult<usize> {
        self.read_file(file_name).map(|buffer| buffer.len())
    }

    /// Reads a bounded byte range from a host file.
    ///
    /// The default implementation adapts the whole-file `read_file` hook so
    /// existing providers keep working, but providers that can serve a real
    /// range should override this to avoid reading the entire image per chunk.
    fn read_file_range(
        &self,
        file_name: &str,
        offset: usize,
        read_size: usize,
    ) -> crate::AxVmResult<std::vec::Vec<u8>> {
        let buffer = self.read_file(file_name)?;
        let end = offset
            .checked_add(read_size)
            .ok_or_else(|| ax_err_type!(InvalidData, "requested file range overflows"))?;
        buffer
            .get(offset..end)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| ax_err_type!(InvalidData, "requested file range exceeds file size"))
    }
}
#[cfg(any(target_arch = "x86_64", target_arch = "loongarch64", test))]
pub(crate) mod acpi;
