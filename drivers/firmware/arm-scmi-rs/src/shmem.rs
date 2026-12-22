use core::ptr::NonNull;

use mbarrier::{rmb, wmb};
use tock_registers::{interfaces::*, registers::*};

use crate::{Xfer, err::ScmiError};

tock_registers::register_structs! {
    pub ShmemHeader {
        (0x00 => reserved: u32),
        (0x04 => channel_status: ReadWrite<u32,  ChannelStatus::Register>),
        (0x08 => reserved1: [u32; 2]),
        (0x10 => flags: ReadWrite<u32, ShmemFlags::Register>),
        (0x14 => pub length: ReadWrite<u32>),
        (0x18 => pub msg_header: ReadWrite<u32>),
        (0x1C => @END),
    }
}

tock_registers::register_bitfields![
    u32,
    ChannelStatus [
        STATUS OFFSET(0) NUMBITS(2) [
            FREE = 0b01,
            ERROR = 0b10,
        ]
    ],
    ShmemFlags [
        INTR_ENABLED OFFSET(0) NUMBITS(1) [],
    ],
];

/// SCMI shared-memory transport window.
///
/// Maps a region of memory shared between the SCMI agent (OS) and the
/// SCMI platform (secure monitor / SCP). All reads/writes use volatile
/// access with the appropriate memory barriers.
///
/// # Safety
///
/// The caller must ensure that `address` points to a valid, mapped
/// shared-memory region whose lifetime exceeds that of this `Shmem`.
pub struct Shmem {
    /// Virtual address of the shared-memory window.
    pub address: NonNull<u8>,
    /// Bus (physical) address of the window, for DMA or device-tree use.
    pub bus_address: usize,
    /// Size of the window in bytes.
    pub size: usize,
}

// The mapped SCMI shared-memory window is accessed through volatile operations
// and external synchronization supplied by the owning SCMI instance.
unsafe impl Send for Shmem {}

impl Shmem {
    const PAYLOAD_OFFSET: usize = size_of::<ShmemHeader>();

    /// Create a new shared-memory handle.
    ///
    /// # Safety
    ///
    /// `address` must point to a valid mapped region of at least `size` bytes.
    pub unsafe fn new(address: NonNull<u8>, bus_address: usize, size: usize) -> Self {
        Self {
            address,
            bus_address,
            size,
        }
    }

    /// Resets the shared-memory header to its free, empty state.
    ///
    /// Payload bytes are left unchanged; only channel status, flags, length,
    /// and message header are cleared.
    pub fn reset(&mut self) {
        trace!("Reset SHMEM at {:p}", self.address);
        self.header()
            .channel_status
            .write(ChannelStatus::STATUS::FREE);
        self.header().flags.set(0);
        self.header().length.set(0);
        self.header().msg_header.set(0);
    }

    pub(crate) fn header(&mut self) -> &mut ShmemHeader {
        unsafe { &mut *(self.address.as_ptr() as *mut ShmemHeader) }
    }
    /// Prepares the shared-memory header and payload for transmittal of `xfer`.
    ///
    /// Programs the total length and message header, then copies any TX
    /// payload. Returns [`ScmiError::ProtocolError`] when the payload does not
    /// fit in the mapped window.
    pub fn tx_prepare(&mut self, xfer: &Xfer) -> Result<(), ScmiError> {
        self.header().channel_status.set(0);
        self.header().flags.set(0);
        let len = size_of::<u32>() as u32 + xfer.tx.len() as u32;
        self.header().length.set(len);
        self.header().msg_header.set(xfer.hdr.pack());

        trace!(
            "Preparing TX: hdr={:?}, tx_len={}, all_len={len}",
            xfer.hdr,
            xfer.tx.len()
        );
        // Copy TX payload
        if !xfer.tx.is_empty() {
            self.write_payload(&xfer.tx)?;
        }
        Ok(())
    }

    /// Programs a raw message header while marking the request channel busy.
    pub(crate) fn prepare_request(
        &mut self,
        header: u32,
        payload_len: u32,
    ) -> Result<(), ScmiError> {
        let len = size_of::<u32>()
            .checked_add(payload_len as usize)
            .ok_or(ScmiError::ProtocolError)?;
        if len > self.size {
            return Err(ScmiError::ProtocolError);
        }
        self.header().channel_status.set(0);
        self.header().flags.set(0);
        self.header().length.set(len as u32);
        self.header().msg_header.set(header);
        Ok(())
    }

    pub(crate) fn write_message_header(
        &mut self,
        protocol_id: u32,
        message_id: u8,
        payload_len: u32,
    ) -> Result<(), ScmiError> {
        let len = size_of::<u32>()
            .checked_add(payload_len as usize)
            .ok_or(ScmiError::ProtocolError)?;
        if len > self.size {
            return Err(ScmiError::ProtocolError);
        }
        self.check_payload_range(0, payload_len as usize)?;

        self.header().channel_status.set(0);
        self.header().flags.set(0);
        self.header().length.set(len as u32);
        self.header()
            .msg_header
            .set(encode_message_header(protocol_id, message_id));
        Ok(())
    }

    pub(crate) fn write_payload_u32(&mut self, offset: usize, value: u32) -> Result<(), ScmiError> {
        if !offset.is_multiple_of(align_of::<u32>()) {
            return Err(ScmiError::ProtocolError);
        }
        self.check_payload_range(offset, size_of::<u32>())?;
        self.write_u32(Self::PAYLOAD_OFFSET + offset, value);
        Ok(())
    }

    pub(crate) fn read_payload_u32(&self, offset: usize) -> Result<u32, ScmiError> {
        if !offset.is_multiple_of(align_of::<u32>()) {
            return Err(ScmiError::ProtocolError);
        }
        self.check_payload_range(offset, size_of::<u32>())?;
        Ok(self.read_u32(Self::PAYLOAD_OFFSET + offset))
    }

    pub(crate) fn read_payload_i32(&self, offset: usize) -> Result<i32, ScmiError> {
        Ok(self.read_payload_u32(offset)? as i32)
    }

    /// Returns a pointer to the payload area following the shared-memory header.
    pub fn payload_ptr(&mut self) -> *mut u8 {
        unsafe { self.address.as_ptr().add(Self::PAYLOAD_OFFSET) }
    }

    /// Copies `buff` into the payload area with volatile writes and a write barrier.
    ///
    /// Returns [`ScmiError::ProtocolError`] if the payload would extend beyond
    /// the mapped shared-memory window.
    pub fn write_payload(&mut self, buff: &[u8]) -> Result<(), ScmiError> {
        self.check_payload_range(0, buff.len())?;
        unsafe {
            let dest = self.address.as_ptr().add(size_of::<ShmemHeader>());
            for (i, &b) in buff.iter().enumerate() {
                dest.add(i).write_volatile(b);
            }
        }
        wmb();
        Ok(())
    }

    /// Reads payload bytes starting at `skip` into `buff` with volatile reads.
    ///
    /// Applies a read barrier after copying. Returns
    /// [`ScmiError::ProtocolError`] if the requested window is out of range.
    pub fn read_payload(&mut self, buff: &mut [u8], skip: usize) -> Result<(), ScmiError> {
        self.check_payload_range(skip, buff.len())?;
        unsafe {
            let src = self.payload_ptr();
            for (i, b) in buff.iter_mut().enumerate() {
                *b = src.add(skip + i).read_volatile();
            }
        }
        rmb();
        Ok(())
    }

    fn check_payload_range(&self, offset: usize, len: usize) -> Result<(), ScmiError> {
        let payload_end = offset.checked_add(len).ok_or(ScmiError::ProtocolError)?;
        let window_end = Self::PAYLOAD_OFFSET
            .checked_add(payload_end)
            .ok_or(ScmiError::ProtocolError)?;
        if window_end > self.size {
            return Err(ScmiError::ProtocolError);
        }
        Ok(())
    }

    fn write_u32(&mut self, offset: usize, value: u32) {
        unsafe {
            (self.address.as_ptr().add(offset) as *mut u32).write_volatile(value.to_le());
        }
    }

    fn read_u32(&self, offset: usize) -> u32 {
        unsafe { u32::from_le((self.address.as_ptr().add(offset) as *const u32).read_volatile()) }
    }
}

impl Shmem {
    /// Device-tree compatible string for ARM SCMI shared-memory nodes.
    pub const COMPATIBLE: &str = "arm,scmi-shmem";
}

const fn encode_message_header(protocol_id: u32, message_id: u8) -> u32 {
    ((protocol_id & 0xff) << 10) | (message_id as u32 & 0xff)
}

#[cfg(test)]
mod tests {
    use tock_registers::interfaces::{Readable, Writeable};

    use super::*;

    #[test]
    fn reset_marks_channel_status_free() {
        let mut buffer = [0u32; 8];
        let address = NonNull::new(buffer.as_mut_ptr().cast::<u8>()).unwrap();
        let mut shmem = unsafe { Shmem::new(address, 0, size_of_val(&buffer)) };

        shmem
            .header()
            .channel_status
            .write(ChannelStatus::STATUS::ERROR);

        shmem.reset();

        assert_eq!(
            shmem.header().channel_status.read(ChannelStatus::STATUS),
            ChannelStatus::STATUS::FREE.value
        );
    }

    #[test]
    fn prepare_request_marks_channel_busy_and_programs_header() {
        let mut buffer = [0u32; 8];
        let address = NonNull::new(buffer.as_mut_ptr().cast::<u8>()).unwrap();
        let mut shmem = unsafe { Shmem::new(address, 0, size_of_val(&buffer)) };
        shmem.reset();

        shmem.prepare_request(0x4400, 0).unwrap();

        assert_eq!(shmem.header().channel_status.get(), 0);
        assert_eq!(shmem.header().flags.get(), 0);
        assert_eq!(shmem.header().length.get(), 4);
        assert_eq!(shmem.header().msg_header.get(), 0x4400);
    }
}
