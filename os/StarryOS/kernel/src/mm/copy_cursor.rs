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
        let want = buf.len().min(self.remaining_mut());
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
    ///
    /// Zero delivery of a non-empty request is always that first-byte fault,
    /// even when the backend reports it as `Ok(0)` rather than `Err` — Linux
    /// `filemap_read` returns `already_read ? already_read : error`, so zero
    /// delivery with data available is `-EFAULT`, never a silent `0`.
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
            if copied == 0 {
                // A non-empty step landed nothing: a fault at the first byte
                // (probe Z1/Z2: zero delivery with data available is
                // -EFAULT). Normalize `Ok(0)` to the same BadAddress the
                // `Err` path reports.
                if count == 0 {
                    return Err(VmError::BadAddress);
                }
                break;
            }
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
pub fn write_record<D: ax_io::Write + ax_io::IoBufMut + ?Sized>(
    dst: &mut D,
    record: &[u8],
) -> ax_io::Result<usize> {
    use ax_io::prelude::IoBufMut;
    let want = record.len().min(dst.remaining_mut());
    let copied = dst.write(&record[..want])?;
    if copied < want {
        // The transfer stopped short of the requested copy: the destination
        // still had capacity, so a user-copy fault tore it, and Linux reports
        // that as EFAULT instead of a truncated datagram.
        return Err(ax_io::IoError::BadAddress);
    }
    Ok(copied)
}

/// In-memory destination used by the mm-layer tests.
#[cfg(all(test, not(axtest)))]
#[derive(Default)]
pub struct MemoryTarget<'a> {
    pub buf: &'a mut [u8],
}

#[cfg(all(test, not(axtest)))]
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

impl<T: CopyTarget> ax_io::Write for CopyCursor<'_, T> {
    /// The all-or-error destination discipline: `Write::write` never commits
    /// a torn copy. Stream readers use the inherent
    /// [`CopyCursor::write_partial`] instead.
    fn write(&mut self, buf: &[u8]) -> ax_io::Result<usize> {
        self.write_all(buf)
            .map_err(super::io::vm_error_to_io_error)
    }

    fn flush(&mut self) -> ax_io::Result {
        Ok(())
    }
}

impl<T: CopyTarget> ax_io::IoBufMut for CopyCursor<'_, T> {
    fn remaining_mut(&self) -> usize {
        self.remaining
    }
}
