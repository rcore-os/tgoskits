use alloc::boxed::Box;
use core::{
    fmt,
    num::{NonZeroU16, NonZeroU32},
};

use dma_api::{DmaDirection, PreparedDma};

use crate::bus::Error;

/// Direction of a data phase on DAT lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DataDirection {
    /// Data moves from the card to host memory.
    Read,
    /// Data moves from host memory to the card.
    Write,
}

/// Caller-owned data buffer tied to an in-flight transaction lifetime.
pub enum DataBuffer<'a> {
    /// Borrowed destination slice for card-to-host data.
    Read(&'a mut [u8]),
    /// Borrowed source slice for host-to-card data.
    Write(&'a [u8]),
    /// Caller-prepared DMA mapping whose direction constrains the phase.
    Dma(PreparedDma),
}

impl DataBuffer<'_> {
    /// Returns the buffer length in bytes.
    pub fn len(&self) -> usize {
        match self {
            Self::Read(buf) => buf.len(),
            Self::Write(buf) => buf.len(),
            Self::Dma(buffer) => buffer.len().get(),
        }
    }

    /// Returns whether the buffer contains zero bytes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns whether this buffer kind and DMA direction can carry `direction`.
    pub fn matches_direction(&self, direction: DataDirection) -> bool {
        match self {
            Self::Read(_) => direction == DataDirection::Read,
            Self::Write(_) => direction == DataDirection::Write,
            Self::Dma(buffer) => matches!(
                (buffer.direction(), direction),
                (DmaDirection::FromDevice, DataDirection::Read)
                    | (DmaDirection::ToDevice, DataDirection::Write)
                    | (DmaDirection::Bidirectional, _)
            ),
        }
    }
}

/// Alternative name for a caller-owned transaction data buffer.
pub type DataTransfer<'a> = DataBuffer<'a>;

/// Error returned while constructing an owned-DMA data phase.
pub struct DmaPhaseError {
    error: Error,
    buffer: Box<PreparedDma>,
}

impl DmaPhaseError {
    fn new(error: Error, buffer: PreparedDma) -> Self {
        Self {
            error,
            buffer: Box::new(buffer),
        }
    }

    /// Returns the validation error that rejected the DMA phase.
    pub const fn error(&self) -> Error {
        self.error
    }

    /// Returns the original prepared DMA buffer without the error.
    pub fn into_buffer(self) -> PreparedDma {
        *self.buffer
    }

    /// Splits this error into its failure reason and original DMA buffer.
    pub fn into_parts(self) -> (Error, PreparedDma) {
        (self.error, *self.buffer)
    }
}

impl fmt::Debug for DmaPhaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DmaPhaseError")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl fmt::Display for DmaPhaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl core::error::Error for DmaPhaseError {}

/// Optional data phase associated with a command.
pub struct DataPhase<'a> {
    /// Direction of data movement on the DAT lines.
    pub direction: DataDirection,
    /// Size of each logical block in bytes.
    pub block_size: NonZeroU16,
    /// Number of logical blocks in this phase.
    pub block_count: NonZeroU32,
    /// Caller-owned buffer or prepared DMA mapping for the payload.
    pub buffer: DataBuffer<'a>,
}

impl<'a> DataPhase<'a> {
    /// Creates a validated read phase over a borrowed buffer.
    ///
    /// The buffer length must equal `block_size * block_count`; returns
    /// [`Error::InvalidArgument`] otherwise.
    pub fn read(
        block_size: NonZeroU16,
        block_count: NonZeroU32,
        buffer: &'a mut [u8],
    ) -> Result<Self, Error> {
        let phase = Self {
            direction: DataDirection::Read,
            block_size,
            block_count,
            buffer: DataBuffer::Read(buffer),
        };
        phase.validate()?;
        Ok(phase)
    }

    /// Creates a validated write phase over a borrowed buffer.
    ///
    /// The buffer length must equal `block_size * block_count`; returns
    /// [`Error::InvalidArgument`] otherwise.
    pub fn write(
        block_size: NonZeroU16,
        block_count: NonZeroU32,
        buffer: &'a [u8],
    ) -> Result<Self, Error> {
        let phase = Self {
            direction: DataDirection::Write,
            block_size,
            block_count,
            buffer: DataBuffer::Write(buffer),
        };
        phase.validate()?;
        Ok(phase)
    }

    /// Creates a validated data phase over a prepared DMA mapping.
    ///
    /// On mismatch, returns an error that retains the prepared mapping so the
    /// caller can recover it.
    pub fn dma(
        direction: DataDirection,
        block_size: NonZeroU16,
        block_count: NonZeroU32,
        buffer: PreparedDma,
    ) -> Result<Self, DmaPhaseError> {
        let phase = Self {
            direction,
            block_size,
            block_count,
            buffer: DataBuffer::Dma(buffer),
        };
        match phase.validate() {
            Ok(()) => Ok(phase),
            Err(err) => {
                let DataBuffer::Dma(buffer) = phase.buffer else {
                    unreachable!("DataPhase::dma always stores a DMA buffer")
                };
                Err(DmaPhaseError::new(err, buffer))
            }
        }
    }

    /// Validates payload length and direction compatibility.
    ///
    /// Returns [`Error::InvalidArgument`] if the size calculation overflows, the
    /// buffer length differs from `block_size * block_count`, or the buffer
    /// direction does not match the requested data direction.
    pub fn validate(&self) -> Result<(), Error> {
        let expected = usize::from(self.block_size.get())
            .checked_mul(
                usize::try_from(self.block_count.get()).map_err(|_| Error::InvalidArgument)?,
            )
            .ok_or(Error::InvalidArgument)?;
        if self.buffer.len() != expected {
            return Err(Error::InvalidArgument);
        }
        if !self.buffer.matches_direction(self.direction) {
            return Err(Error::InvalidArgument);
        }
        if matches!(&self.buffer, DataBuffer::Dma(buffer) if buffer.single_segment().is_none()) {
            return Err(Error::InvalidArgument);
        }
        Ok(())
    }
}
