use alloc::vec::Vec;
use core::mem::{self, MaybeUninit};

use ax_io::{IoError, IoResult, prelude::*};
use bytemuck::{AnyBitPattern, NoUninit};
use starry_vm::VmError;

use super::{VmPtr, vm_read_slice, vm_write_slice_partial};
use crate::{StarryError, StarryResult, task::UserTaskRef};

#[repr(C)]
#[derive(Debug, Copy, Clone, AnyBitPattern, NoUninit)]
pub struct IoVec {
    pub iov_base: *mut u8,
    pub iov_len: isize,
}

pub struct IoVectorBuf<'task> {
    task: &'task UserTaskRef,
    iovs: Vec<IoVec>,
    len: usize,
}

impl<'task> IoVectorBuf<'task> {
    pub fn new(task: &'task UserTaskRef, iovs: *const IoVec, iovcnt: usize) -> StarryResult<Self> {
        Self::new_with_len_validator(task, iovs, iovcnt, |_| Ok(()))
    }

    /// Imports one stable descriptor snapshot. Descriptor-specific length
    /// checks run before payload address checks, as required by eventfd writes.
    pub(crate) fn new_with_len_validator(
        task: &'task UserTaskRef,
        iovs: *const IoVec,
        iovcnt: usize,
        validate_len: impl FnOnce(usize) -> StarryResult,
    ) -> StarryResult<Self> {
        if iovcnt > 1024 {
            return Err(StarryError::InvalidInput);
        }
        let mut owned_iovs = Vec::new();
        owned_iovs
            .try_reserve_exact(iovcnt)
            .map_err(|_| StarryError::NoMemory)?;
        let mut len = 0usize;
        for i in 0..iovcnt {
            let iov = iovs.wrapping_add(i).vm_read(task)?;
            if iov.iov_len < 0 {
                return Err(StarryError::InvalidInput);
            }
            let iov_len = iov.iov_len as usize;
            len = len
                .checked_add(iov_len)
                .filter(|len| *len <= isize::MAX as usize)
                .ok_or(StarryError::InvalidInput)?;
            owned_iovs.push(iov);
        }
        validate_len(len)?;
        let aspace_pin = task.as_thread().proc_data.pin_aspace()?;
        let task_size = aspace_pin.lock().end().as_usize();
        for iov in &owned_iovs {
            if iov.iov_len > 0 {
                validate_iovec_address_range(
                    iov.iov_base as usize,
                    iov.iov_len as usize,
                    task_size,
                )?;
            }
        }
        Ok(Self {
            task,
            iovs: owned_iovs,
            len,
        })
    }

    pub(crate) const fn byte_len(&self) -> usize {
        self.len
    }

    /// Faults the captured source ranges before allocating their owned copy.
    /// Subsequent copy-in still revalidates accesses; no user reference escapes.
    pub(crate) fn prepare_read(&self) -> StarryResult {
        for iov in &self.iovs {
            if iov.iov_len != 0 {
                super::prepare_user_read(self.task, iov.iov_base as usize, iov.iov_len as usize)?;
            }
        }
        Ok(())
    }

    pub fn into_io(self) -> IoVectorBufIo<'task> {
        IoVectorBufIo {
            inner: self,
            start: 0,
            offset: 0,
        }
    }
}

fn validate_iovec_address_range(start: usize, len: usize, task_size: usize) -> StarryResult<()> {
    // Linux import_iovec() performs access_ok(), which rejects addresses past
    // the user limit but does not require the pages to be mapped. Page faults
    // are therefore reported only if the file operation reaches this segment.
    if start < task_size && len <= task_size - start {
        Ok(())
    } else {
        Err(StarryError::BadAddress)
    }
}

pub struct IoVectorBufIo<'task> {
    inner: IoVectorBuf<'task>,
    start: usize,
    offset: usize,
}

impl IoVectorBufIo<'_> {
    fn skip_empty(&mut self) -> IoResult<()> {
        while self.start < self.inner.iovs.len() {
            let iov = self.inner.iovs[self.start];
            if iov.iov_len as usize > self.offset {
                break;
            }
            self.offset = 0;
            self.start += 1;
        }
        Ok(())
    }
}

impl Read for IoVectorBufIo<'_> {
    fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        let mut count = 0;
        loop {
            self.skip_empty()?;
            if self.start >= self.inner.iovs.len() {
                break;
            }
            let iov = self.inner.iovs[self.start];
            let len = (iov.iov_len as usize - self.offset).min(buf.len() - count);
            if len == 0 {
                break;
            }
            vm_read_slice(
                self.inner.task,
                iov.iov_base.wrapping_add(self.offset),
                unsafe {
                    mem::transmute::<&mut [u8], &mut [MaybeUninit<u8>]>(
                        &mut buf[count..count + len],
                    )
                },
            )
            .map_err(vm_error_to_io_error)?;
            self.offset += len;
            self.inner.len -= len;
            count += len;
        }
        Ok(count)
    }
}

impl Write for IoVectorBufIo<'_> {
    /// Writes bytes into the iovec segments with Linux's all-or-error copy
    /// discipline: the whole `min(remaining_mut(), buf.len())` range reaches
    /// user memory or the call fails with [`IoError::BadAddress`].  A fault
    /// leaves any copied prefix visible in user memory (like `copy_to_user`)
    /// but advances nothing here.  Stream-like readers that must commit the
    /// delivered prefix use [`crate::file::WriteBuf::write_partial`].
    fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
        let mut count = 0;
        loop {
            self.skip_empty()?;
            if self.start >= self.inner.iovs.len() {
                break;
            }
            let iov = self.inner.iovs[self.start];
            let len = (iov.iov_len as usize - self.offset).min(buf.len() - count);
            if len == 0 {
                break;
            }
            let copied = vm_write_slice_partial(
                self.inner.task,
                iov.iov_base.wrapping_add(self.offset),
                &buf[count..count + len],
            )
            .map_err(vm_error_to_io_error)?;
            if copied < len {
                return Err(IoError::BadAddress);
            }
            self.offset += len;
            self.inner.len -= len;
            count += len;
        }
        Ok(count)
    }

    fn flush(&mut self) -> IoResult {
        Ok(())
    }
}

impl crate::file::WriteBuf for IoVectorBufIo<'_> {
    /// Writes bytes into the iovec segments, stopping at the first
    /// unresolvable user-copy fault.
    ///
    /// A partial segment copy stops at the fault point and its copied prefix
    /// is returned as a short write, advancing the cursor only past the bytes
    /// that reached user memory.  A fault before the first byte of the whole
    /// buffer is [`IoError::BadAddress`].
    fn write_partial(&mut self, buf: &[u8]) -> IoResult<usize> {
        let mut count = 0;
        loop {
            self.skip_empty()?;
            if self.start >= self.inner.iovs.len() {
                break;
            }
            let iov = self.inner.iovs[self.start];
            let len = (iov.iov_len as usize - self.offset).min(buf.len() - count);
            if len == 0 {
                break;
            }
            let copied = match vm_write_slice_partial(
                self.inner.task,
                iov.iov_base.wrapping_add(self.offset),
                &buf[count..count + len],
            ) {
                Ok(copied) => copied,
                // Only a fault before the first byte of the buffer is an
                // error; a later fault stops the transfer at the fault point
                // and reports the copied prefix.
                Err(err) if count == 0 => return Err(vm_error_to_io_error(err)),
                Err(_) => break,
            };
            self.offset += copied;
            self.inner.len -= copied;
            count += copied;
            if copied < len {
                break;
            }
        }
        Ok(count)
    }
}

pub(super) fn vm_error_to_io_error(error: VmError) -> IoError {
    match error {
        VmError::BadAddress | VmError::AccessDenied => IoError::BadAddress,
        VmError::TooLong => IoError::NameTooLong,
    }
}

/// Copies one datagram/record to a user destination with Linux record
/// semantics: exactly `min(record.len(), remaining_mut())` bytes, or an error.
///
/// A user-copy fault is [`IoError::BadAddress`] even when a prefix already
/// reached user memory — Linux's `skb_copy_datagram_msg` faults propagate as
/// `-EFAULT` — so a short return can only mean the declared capacity was
/// smaller than the record (truncation). Stream-like readers keep the plain
/// [`Write::write`] short-write semantics instead.
pub fn write_record<D: Write + IoBufMut + ?Sized>(dst: &mut D, record: &[u8]) -> IoResult<usize> {
    let want = record.len().min(dst.remaining_mut());
    let copied = dst.write(&record[..want])?;
    if copied < want {
        // The transfer stopped short of the requested copy: the destination
        // still had capacity, so a user-copy fault tore it, and Linux reports
        // that as EFAULT instead of a truncated datagram.
        return Err(IoError::BadAddress);
    }
    Ok(copied)
}

impl IoBuf for IoVectorBufIo<'_> {
    fn remaining(&self) -> usize {
        self.inner.len
    }
}

impl IoBufMut for IoVectorBufIo<'_> {
    fn remaining_mut(&self) -> usize {
        self.inner.len
    }
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::*;

    #[test]
    fn vm_length_error_remains_name_too_long() {
        assert_eq!(vm_error_to_io_error(VmError::TooLong), IoError::NameTooLong);
    }
}
