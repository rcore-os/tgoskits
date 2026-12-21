//! One segmented destination cursor, two commit policies.
//!
//! Review (ZR233 on #3284) called out that sync and AIO each grew their own
//! iovec walk and progress bookkeeping. This module is the shared base:
//! [`CopyCursor`] walks user destination segments once and offers exactly two
//! return policies —
//!
//! * [`CopyCursor::write_all`] — Linux `copy_to_iter` all-or-error: the whole
//!   `min(remaining_mut(), buf.len())` range lands or the call is `BadAddress`.
//! * [`CopyCursor::write_partial`] — prefix commit: stop at the first fault
//!   and report the bytes that reached user memory; a fault before the first
//!   byte is `BadAddress`.
//!
//! Invariant for both: **a successful return of `n` advances the cursor by
//! exactly `n`**. A failed `write_all` advances nothing (any prefix already
//! visible in user memory is ignored, as Linux's `copy_to_user` does).
//!
//! The access backend is pluggable ([`CopyTarget`]): sync paths use the
//! current task, AIO uses a captured address space. Only the backend differs;
//! the walk and the two policies are the same.

use alloc::vec::Vec;

use ax_memory_addr::VirtAddr;
use starry_vm::VmError;

/// A user destination the cursor can copy into.
pub trait CopyTarget {
    /// Copies `buf` to `addr`, returning how many bytes actually landed.
    ///
    /// Returning `Ok(n)` with `n < buf.len()` means a fault tore the copy at
    /// the `n`-th byte; those `n` bytes are already visible in user memory.
    fn copy_out(&mut self, addr: VirtAddr, buf: &[u8]) -> Result<usize, VmError>;
}

/// One destination segment: a user virtual range.
#[derive(Clone, Copy, Debug)]
pub struct CopySegment {
    pub addr: VirtAddr,
    pub len: usize,
}

/// Segmented user-destination cursor.
pub struct CopyCursor<'s, T> {
    segments: &'s [CopySegment],
    seg_idx: usize,
    seg_off: usize,
    remaining: usize,
    target: T,
}

impl<'s, T: CopyTarget> CopyCursor<'s, T> {
    pub fn new(segments: &'s [CopySegment], target: T) -> Self {
        let remaining = segments.iter().map(|s| s.len).sum();
        Self {
            segments,
            seg_idx: 0,
            seg_off: 0,
            remaining,
            target,
        }
    }

    /// Bytes still available in the destination.
    pub fn remaining_mut(&self) -> usize {
        self.remaining
    }

    /// All-or-error: the whole `min(remaining, buf.len())` prefix lands or
    /// the call fails with `BadAddress` and the cursor does not move.
    pub fn write_all(&mut self, buf: &[u8]) -> Result<usize, VmError> {
        let want = buf.len().min(self.remaining);
        if want == 0 {
            return Ok(0);
        }
        // Snapshot so a torn copy leaves the cursor unmoved (Linux
        // `copy_to_iter` does not commit on failure).
        let saved = (self.seg_idx, self.seg_off, self.remaining);
        match self.write_partial(&buf[..want]) {
            Ok(copied) if copied == want => Ok(copied),
            // Destination capacity ran out (`remaining` is now 0): that is a
            // short write of the whole destination, not a fault. Keep it.
            Ok(copied) if self.remaining == 0 => Ok(copied),
            // A fault tore the copy mid-range: ignore the copied prefix's
            // cursor progress and report EFAULT, as Linux `copy_to_user`.
            Ok(_) | Err(_) => {
                self.seg_idx = saved.0;
                self.seg_off = saved.1;
                self.remaining = saved.2;
                Err(VmError::BadAddress)
            }
        }
    }

    /// Prefix commit: stop at the first fault and report what landed.
    ///
    /// A fault before the first byte is `BadAddress`; a later fault returns
    /// the copied prefix. The cursor advances by exactly the returned count.
    pub fn write_partial(&mut self, buf: &[u8]) -> Result<usize, VmError> {
        let want = buf.len().min(self.remaining);
        let mut count = 0usize;
        while count < want {
            let Some(seg) = self.segments.get(self.seg_idx) else {
                break;
            };
            let room = seg.len.saturating_sub(self.seg_off);
            if room == 0 {
                self.seg_idx += 1;
                self.seg_off = 0;
                continue;
            }
            let step = room.min(want - count);
            let addr = VirtAddr::from_usize(seg.addr.as_usize() + self.seg_off);
            let copied = match self.target.copy_out(addr, &buf[count..count + step]) {
                Ok(copied) => copied,
                // Only a fault before the first byte of this call is an
                // error; a later fault stops the transfer at the fault point.
                Err(err) if count == 0 => return Err(err),
                Err(_) => break,
            };
            self.seg_off += copied;
            if self.seg_off == seg.len {
                self.seg_idx += 1;
                self.seg_off = 0;
            }
            self.remaining -= copied;
            count += copied;
            if copied < step {
                break;
            }
        }
        Ok(count)
    }
}

/// Copies one datagram/record with Linux record semantics.
///
/// Exactly `min(record.len(), dst.remaining_mut())` bytes land, or the call
/// is `BadAddress` — even when a prefix already reached user memory, matching
/// `skb_copy_datagram_msg` where faults propagate as `-EFAULT`. A short
/// return therefore always means capacity truncation, never a torn copy.
pub fn write_record<T: CopyTarget>(
    cursor: &mut CopyCursor<'_, T>,
    record: &[u8],
) -> Result<usize, VmError> {
    let want = record.len().min(cursor.remaining_mut());
    let copied = cursor.write_all(&record[..want])?;
    if copied < want {
        return Err(VmError::BadAddress);
    }
    Ok(copied)
}

/// Destination that writes through the current task's user memory.
///
/// Used by sync paths (`read`, `readv`, stream readers). AIO supplies its own
/// target that writes through a captured address space instead.
pub struct TaskCopyTarget<'a> {
    pub task: &'a crate::task::UserTaskRef,
}

impl CopyTarget for TaskCopyTarget<'_> {
    fn copy_out(&mut self, addr: VirtAddr, buf: &[u8]) -> Result<usize, VmError> {
        super::access::vm_write_slice_partial(self.task, addr.as_mut_ptr(), buf)
    }
}

/// In-memory destination used by the mm-layer tests and by callers that keep
/// the destination in a kernel buffer.
#[derive(Default)]
pub struct MemoryTarget<'a> {
    pub buf: &'a mut [u8],
}

impl CopyTarget for MemoryTarget<'_> {
    fn copy_out(&mut self, addr: VirtAddr, buf: &[u8]) -> Result<usize, VmError> {
        // `addr` is the offset into `buf` for the in-memory target.
        let start = addr.as_usize();
        let dst = self.buf.get_mut(start..).ok_or(VmError::BadAddress)?;
        let n = dst.len().min(buf.len());
        dst[..n].copy_from_slice(&buf[..n]);
        Ok(n)
    }
}

/// Helper to build a segment list from `(addr, len)` pairs.
pub fn segments_from_pairs(pairs: &[(usize, usize)]) -> Vec<CopySegment> {
    pairs
        .iter()
        .map(|&(addr, len)| CopySegment {
            addr: VirtAddr::from_usize(addr),
            len,
        })
        .collect()
}
