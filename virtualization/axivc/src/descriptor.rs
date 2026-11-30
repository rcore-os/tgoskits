use thiserror::Error;

/// A checked, nonempty byte range in one lane's payload window.
///
/// Offsets are relative to the payload window start. This type never contains a
/// guest physical address. A descriptor is tied to the session and payload
/// window against which its range was validated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IvshmemPayloadDescriptor {
    offset: u32,
    len: u32,
}

impl IvshmemPayloadDescriptor {
    /// Constructs a nonempty descriptor whose range is checked later against
    /// the actual payload window.
    pub const fn new(offset: u32, len: u32) -> Result<Self, IvshmemPayloadDescriptorError> {
        if len == 0 {
            return Err(IvshmemPayloadDescriptorError::EmptyPayload);
        }
        Ok(Self { offset, len })
    }

    /// Returns the payload-window-relative byte offset.
    pub const fn offset(&self) -> u32 {
        self.offset
    }

    /// Returns the nonempty payload length in bytes.
    pub const fn len(&self) -> u32 {
        self.len
    }

    /// Payload descriptors are always nonempty.
    pub const fn is_empty(&self) -> bool {
        false
    }

    /// Checks that this descriptor fits entirely in the actual payload window.
    pub fn validate_in_window(
        self,
        payload_window_size: usize,
    ) -> Result<(), IvshmemPayloadDescriptorError> {
        if self.len == 0 {
            return Err(IvshmemPayloadDescriptorError::EmptyPayload);
        }
        let end = u64::from(self.offset)
            .checked_add(u64::from(self.len))
            .ok_or(IvshmemPayloadDescriptorError::RangeOverflow {
                offset: self.offset,
                len: self.len,
            })?;
        let end =
            usize::try_from(end).map_err(|_| IvshmemPayloadDescriptorError::RangeOverflow {
                offset: self.offset,
                len: self.len,
            })?;
        if end > payload_window_size {
            return Err(IvshmemPayloadDescriptorError::OutOfBounds {
                offset: self.offset,
                len: self.len,
                payload_window_size,
            });
        }
        Ok(())
    }
}

/// Errors returned when a payload descriptor cannot represent a valid range.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum IvshmemPayloadDescriptorError {
    /// A zero-length payload is not a valid descriptor.
    #[error("payload descriptor has an empty payload")]
    EmptyPayload,
    /// The descriptor range cannot be represented by the target address space.
    #[error("payload descriptor range overflows: offset={offset}, len={len}")]
    RangeOverflow {
        /// Payload-window-relative offset.
        offset: u32,
        /// Payload length.
        len: u32,
    },
    /// The descriptor range exceeds the actual payload window.
    #[error(
        "payload descriptor range offset={offset}, len={len} exceeds payload window \
         {payload_window_size}"
    )]
    OutOfBounds {
        /// Payload-window-relative offset.
        offset: u32,
        /// Payload length.
        len: u32,
        /// Actual payload-window size.
        payload_window_size: usize,
    },
}
