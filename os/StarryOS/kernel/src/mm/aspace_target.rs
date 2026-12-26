//! `CopyTarget` backed by a captured address space (AIO).
//!
//! AIO holds a process address space pin instead of the worker's current
//! task. The walk and the two commit policies live in
//! [`super::copy_cursor::CopyCursor`]; this module only adapts the access
//! backend, which is exactly the split the #3284 review asked for.

use ax_memory_addr::{VirtAddr, PAGE_SIZE_4K};
use ax_runtime::hal::paging::MappingFlags;

use super::copy_cursor::CopyTarget;
use super::MmPin;
use starry_vm::VmError;

/// Writes into a pinned address space. Faults are page-granular (mprotect
/// level), so a copy stops at the faulting page and reports the prefix that
/// landed.
pub struct AspaceCopyTarget<'a> {
    pub aspace: &'a MmPin,
    pub access: MappingFlags,
}

impl AspaceCopyTarget<'_> {
    /// Copies one contiguous run into the pinned space, stopping at the first
    /// inaccessible page. Returns how many bytes landed.
    ///
    /// A non-empty buffer that lands zero bytes is a fault at the first byte
    /// and is reported as `BadAddress`, never `Ok(0)`: Linux `filemap_read`
    /// returns `already_read ? already_read : error`, so zero delivery with
    /// data available is `-EFAULT` (probe Z1/Z2). An empty buffer is the
    /// zero-length request case and stays a successful `Ok(0)` (probe Z4/Z5).
    pub fn copy_out_len(&self, addr: VirtAddr, buf: &[u8]) -> Result<usize, VmError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut guard = self.aspace.lock();
        let mut copied = 0usize;
        while copied < buf.len() {
            let cursor = VirtAddr::from_usize(addr.as_usize() + copied);
            // Page-granular probe keeps the partial boundary at the faulting
            // page, matching how mprotect-level faults present.
            let page_room = PAGE_SIZE_4K - (cursor.as_usize() & (PAGE_SIZE_4K - 1));
            let step = page_room.min(buf.len() - copied);
            if !guard.can_access_range(cursor, step, self.access) {
                break;
            }
            guard
                .write(cursor, &buf[copied..copied + step])
                .map_err(|_| VmError::BadAddress)?;
            copied += step;
        }
        if copied == 0 {
            return Err(VmError::BadAddress);
        }
        Ok(copied)
    }
}

impl CopyTarget for AspaceCopyTarget<'_> {
    fn copy_out(&mut self, addr: VirtAddr, buf: &[u8]) -> Result<usize, VmError> {
        self.copy_out_len(addr, buf)
    }
}

#[cfg(all(test, axtest))]
mod tests {
    use alloc::sync::Arc;

    use super::*;
    use crate::mm::{AddrSpace, MmHandle};
    use crate::sync::Mutex;

    /// The real target's zero-delivery contract (review 6478772524): a
    /// non-empty copy that lands nothing on a real address space is
    /// `BadAddress`, not `Ok(0)` — otherwise an AIO read reports `res = 0`
    /// and EOF becomes indistinguishable (probe Z1/Z2).
    #[axtest::axtest]
    fn aspace_copy_target_zero_delivery_is_bad_address() {
        let aspace = Arc::new(Mutex::new(
            AddrSpace::new_empty(VirtAddr::from_usize(0x1000), 0x1000).unwrap(),
        ));
        let handle = MmHandle::from_arc(aspace).unwrap();
        let pin = handle.pin().unwrap();
        let target = AspaceCopyTarget {
            aspace: &pin,
            access: MappingFlags::WRITE,
        };
        // Nothing is mapped at 0x2000: the copy lands zero bytes.
        assert!(matches!(
            target.copy_out_len(VirtAddr::from_usize(0x2000), &[1u8, 2, 3]),
            Err(VmError::BadAddress)
        ));
        // The zero-length request stays a success (probe Z4/Z5).
        assert_eq!(
            target
                .copy_out_len(VirtAddr::from_usize(0x2000), &[])
                .unwrap(),
            0
        );
    }
}
