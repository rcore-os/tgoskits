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
use crate::StarryResult;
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
        Ok(copied)
    }
}

impl CopyTarget for AspaceCopyTarget<'_> {
    fn copy_out(&mut self, addr: VirtAddr, buf: &[u8]) -> Result<usize, VmError> {
        self.copy_out_len(addr, buf)
    }
}

/// Reads from a pinned address space into a kernel buffer (AIO write source).
pub fn read_aspace(
    aspace: &MmPin,
    addr: VirtAddr,
    buf: &mut [u8],
) -> StarryResult<usize> {
    let guard = aspace.lock();
    let mut copied = 0usize;
    while copied < buf.len() {
        let cursor = VirtAddr::from_usize(addr.as_usize() + copied);
        let page_room = PAGE_SIZE_4K - (cursor.as_usize() & (PAGE_SIZE_4K - 1));
        let step = page_room.min(buf.len() - copied);
        if !guard.can_access_range(cursor, step, MappingFlags::READ) {
            break;
        }
        guard.read(cursor, &mut buf[copied..copied + step])?;
        copied += step;
    }
    Ok(copied)
}
