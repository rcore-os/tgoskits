#[cfg(feature = "alloc")]
use alloc::{collections::vec_deque::VecDeque, vec::Vec};
use core::{
    io::{BorrowedBuf, BorrowedCursor},
    mem::MaybeUninit,
};

use crate::{BufReader, BufWriter, DEFAULT_BUF_SIZE, IoBuf, IoBufMut, Read, Result, Write};

/// Extension methods for [`IoBuf`].
pub trait IoBufExt: Read + IoBuf {
    /// Consumes up to `limit` bytes when they can be borrowed directly.
    ///
    /// The returned slice stays valid for this mutable borrow. `None` leaves
    /// the input untouched, so a streaming source can use [`Read::read`].
    /// An empty slice means the limit is zero or no bytes remain.
    #[inline]
    fn try_take_slice(&mut self, limit: usize) -> Option<&[u8]> {
        BorrowedInput::take_slice(self, limit)
    }

    /// Reads some bytes from this buffer and writes them into `writer`.
    #[inline]
    fn write_to<W: Write + ?Sized>(&mut self, writer: &mut W) -> Result<usize> {
        IoBufSpec::write_to(self, writer)
    }
}

impl<T: Read + IoBuf + ?Sized> IoBufExt for T {}

/// Extension methods for [`IoBufMut`].
pub trait IoBufMutExt: Write + IoBufMut {
    /// Reads some bytes from `reader` and writes them into this buffer.
    #[inline]
    fn read_from<R: Read + ?Sized>(&mut self, reader: &mut R) -> Result<usize> {
        IoBufMutSpec::read_from(self, reader)
    }
}

impl<T: Write + IoBufMut + ?Sized> IoBufMutExt for T {}

fn stack_buffer_transfer<R, W>(reader: &mut R, writer: &mut W, size_limit: usize) -> Result<usize>
where
    R: Read + ?Sized,
    W: Write + ?Sized,
{
    let mut read_buf = [MaybeUninit::uninit(); DEFAULT_BUF_SIZE];

    let limit = read_buf.len().min(size_limit);
    let mut buf: BorrowedBuf<'_, u8> = (&mut read_buf[..limit]).into();

    reader.read_buf(buf.unfilled())?;

    if buf.len() == 0 {
        return Ok(0);
    }

    writer.write(buf.filled())
}

trait BorrowedInput {
    fn take_slice(&mut self, limit: usize) -> Option<&[u8]>;
}

impl<R: Read + IoBuf + ?Sized> BorrowedInput for R {
    default fn take_slice(&mut self, _limit: usize) -> Option<&[u8]> {
        None
    }
}

impl BorrowedInput for &[u8] {
    fn take_slice(&mut self, limit: usize) -> Option<&[u8]> {
        let (chunk, rest) = self.split_at(limit.min(self.len()));
        *self = rest;
        Some(chunk)
    }
}

trait IoBufSpec {
    fn write_to<W: Write + ?Sized>(&mut self, writer: &mut W) -> Result<usize>;
}

impl<R: Read + IoBuf + ?Sized> IoBufSpec for R {
    default fn write_to<W: Write + ?Sized>(&mut self, writer: &mut W) -> Result<usize> {
        stack_buffer_transfer(self, writer, self.remaining())
    }
}

impl IoBufSpec for &[u8] {
    fn write_to<W: Write + ?Sized>(&mut self, writer: &mut W) -> Result<usize> {
        let written = writer.write(self)?;
        *self = &self[written..];
        Ok(written)
    }
}

#[cfg(feature = "alloc")]
impl IoBufSpec for VecDeque<u8> {
    fn write_to<W: Write + ?Sized>(&mut self, writer: &mut W) -> Result<usize> {
        let (front, _back) = self.as_slices();
        let written = writer.write(front)?;
        self.drain(..written);
        Ok(written)
    }
}

impl<I: ?Sized> IoBufSpec for BufReader<I>
where
    Self: Read + IoBuf,
{
    fn write_to<W: Write + ?Sized>(&mut self, writer: &mut W) -> Result<usize> {
        // Hack: this relies on `impl Read for BufReader` always calling fill_buf
        // if the buffer is empty, even for empty slices.
        // It can't be called directly here since specialization prevents us
        // from adding I: Read
        self.read(&mut [])?;

        let buf = self.buffer();
        if buf.is_empty() {
            return Ok(0);
        }

        let written = writer.write(buf)?;
        self.consume(written);
        Ok(written)
    }
}

trait IoBufMutSpec {
    fn read_from<R: Read + ?Sized>(&mut self, reader: &mut R) -> Result<usize>;
}

impl<W: Write + IoBufMut + ?Sized> IoBufMutSpec for W {
    default fn read_from<R: Read + ?Sized>(&mut self, reader: &mut R) -> Result<usize> {
        stack_buffer_transfer(reader, self, self.remaining_mut())
    }
}

impl IoBufMutSpec for &mut [u8] {
    fn read_from<R: Read + ?Sized>(&mut self, reader: &mut R) -> Result<usize> {
        let read = reader.read(self)?;
        *self = core::mem::take(self).split_at_mut(read).1;
        Ok(read)
    }
}

macro_rules! read_from_vec_impl {
    ($buf:ident, $reader:ident) => {{
        let mut read_buf: BorrowedBuf<'_, u8> = $buf.spare_capacity_mut().into();
        let result = $reader.read_buf(read_buf.unfilled());
        let bytes_read = read_buf.len();
        unsafe {
            $buf.set_len($buf.len() + bytes_read);
        }
        result.map(|()| bytes_read)
    }};
}

#[cfg(feature = "alloc")]
impl IoBufMutSpec for Vec<u8> {
    #[inline]
    fn read_from<R: Read + ?Sized>(&mut self, reader: &mut R) -> Result<usize> {
        read_from_vec_impl!(self, reader)
    }
}

impl IoBufMutSpec for BorrowedCursor<'_, u8> {
    fn read_from<R: Read + ?Sized>(&mut self, reader: &mut R) -> Result<usize> {
        let before = self.written();
        reader.read_buf(self.reborrow())?;
        Ok(self.written() - before)
    }
}

impl<I: Write + ?Sized> IoBufMutSpec for BufWriter<I>
where
    Self: IoBufMut,
{
    fn read_from<R: Read + ?Sized>(&mut self, reader: &mut R) -> Result<usize> {
        let buf = self.buffer_mut();
        read_from_vec_impl!(buf, reader)
    }
}
