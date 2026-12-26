//! ESP-Hosted shared-memory transport.
//!
//! Two byte rings live in internal SRAM and are synchronized by the
//! `FROM_CPU_1`/`FROM_CPU_2` doorbell registers. Both harts access the SRAM
//! without the data cache, so ordering requires fences rather than cache
//! maintenance.

use alloc::{vec, vec::Vec};
use core::sync::atomic::{Ordering, fence};

use crate::protocol::{
    DEFAULT_RX_BUF_SIZE, DOORBELL_FROM_CPU_1, PAYLOAD_HEADER_LEN, SHM_CTRL, SHM_HEAD_OFF,
    SHM_HOST_REQ_OFF, SHM_MAGIC, SHM_MAGIC_OFF, SHM_REQ_READY_REPLAY, SHM_SIZE, SHM_TAIL_OFF,
    SHM_TO_FW_CTRL, SHM_TO_FW_DATA, SHM_TO_FW_SIZE, SHM_TO_HOST_CTRL, SHM_TO_HOST_DATA,
    SHM_TO_HOST_SIZE, SHM_VERSION, SHM_VERSION_OFF, SHM_WAIT_OFF, frame_checksum,
};

const _: () = assert!(SHM_SIZE == 0xd000);
const TO_HOST_SIZE: u32 = SHM_TO_HOST_SIZE as u32;
const TO_FW_SIZE: u32 = SHM_TO_FW_SIZE as u32;
const RING_MAX_FRAME_LEN: usize = SHM_TO_FW_SIZE - 4;
const DEFAULT_MAX_FRAME_LEN: usize = DEFAULT_RX_BUF_SIZE as usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShmError {
    InvalidMagic(u32),
    UnsupportedVersion(u32),
    RingCorrupt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushResult {
    Pushed { kicked: bool },
    Full,
    TooLarge,
}

/// Byte-record length used by both shared-memory rings.
pub const fn record_len(frame_len: usize) -> usize {
    4 + ((frame_len + 3) & !3)
}

/// Access to the shared block, both rings and the doorbell pair.
pub struct ShmTransport {
    base: usize,
    doorbell: usize,
    rx_tail: u32,
    checksum_enabled: bool,
    max_frame_len: usize,
}

impl ShmTransport {
    /// Validates the firmware magic/version and adopts the host receive tail.
    ///
    /// # Safety
    ///
    /// `base` must map the complete 0xd000-byte shared block and `doorbell`
    /// must map the 8-byte `FROM_CPU_1/2` register pair.
    pub unsafe fn new(base: usize, doorbell: usize) -> Result<Self, ShmError> {
        let magic = unsafe { read32_raw(base + SHM_CTRL + SHM_MAGIC_OFF) };
        if magic != SHM_MAGIC {
            return Err(ShmError::InvalidMagic(magic));
        }
        let version = unsafe { read32_raw(base + SHM_CTRL + SHM_VERSION_OFF) };
        if version != SHM_VERSION {
            return Err(ShmError::UnsupportedVersion(version));
        }
        let rx_tail = unsafe { read32_raw(base + SHM_TO_HOST_CTRL + SHM_TAIL_OFF) };
        Ok(Self {
            base,
            doorbell,
            rx_tail,
            checksum_enabled: false,
            max_frame_len: DEFAULT_MAX_FRAME_LEN,
        })
    }

    fn read32(&self, offset: usize) -> u32 {
        // SAFETY: `new` validated the base mapping covers every accessed offset.
        unsafe { read32_raw(self.base + offset) }
    }

    fn write32(&self, offset: usize, value: u32) {
        // SAFETY: `new` validated the base mapping covers every accessed offset.
        unsafe { write32_raw(self.base + offset, value) }
    }

    /// Rings the firmware doorbell (`FROM_CPU_1`).
    pub fn ring_firmware(&self) {
        fence(Ordering::SeqCst);
        // SAFETY: the doorbell mapping covers the FROM_CPU_1 register.
        unsafe { write32_raw(self.doorbell + DOORBELL_FROM_CPU_1, 1) };
    }

    /// Asks the firmware to replay its boot event through the host request word.
    pub fn request_ready_replay(&self) {
        let request = self.read32(SHM_CTRL + SHM_HOST_REQ_OFF) | SHM_REQ_READY_REPLAY;
        self.write32(SHM_CTRL + SHM_HOST_REQ_OFF, request);
        self.ring_firmware();
    }

    /// Returns whether the firmware ring has unread frames.
    pub fn has_incoming(&self) -> bool {
        self.read32(SHM_TO_HOST_CTRL + SHM_HEAD_OFF) != self.rx_tail
    }

    /// Enables ESP-Hosted header checksums after the boot capability TLV.
    pub fn set_checksum_enabled(&mut self, enabled: bool) {
        self.checksum_enabled = enabled;
    }

    pub fn checksum_enabled(&self) -> bool {
        self.checksum_enabled
    }

    /// Tightens the outbound frame limit to the firmware RX buffer size.
    pub fn set_rx_buf_size(&mut self, rx_buf_size: u32) {
        self.max_frame_len = (rx_buf_size as usize).min(RING_MAX_FRAME_LEN);
    }

    pub fn max_frame_len(&self) -> usize {
        self.max_frame_len
    }

    /// Pushes one complete outer frame to the firmware ring.
    pub fn push_frame(&mut self, frame: &[u8]) -> PushResult {
        if frame.len() > self.max_frame_len {
            return PushResult::TooLarge;
        }
        let checksummed;
        let frame = if self.checksum_enabled && frame.len() >= PAYLOAD_HEADER_LEN {
            let mut copy = frame.to_vec();
            let sum = frame_checksum(frame).to_le_bytes();
            copy[8..10].copy_from_slice(&sum);
            checksummed = copy;
            checksummed.as_slice()
        } else {
            frame
        };
        let need = record_len(frame.len()) as u32;
        let head = self.read32(SHM_TO_FW_CTRL + SHM_HEAD_OFF);
        let tail = self.read32(SHM_TO_FW_CTRL + SHM_TAIL_OFF);
        let used = head.wrapping_sub(tail);
        if used > TO_FW_SIZE || need > TO_FW_SIZE - used {
            self.write32(SHM_TO_FW_CTRL + SHM_WAIT_OFF, 1);
            fence(Ordering::SeqCst);
            let tail = self.read32(SHM_TO_FW_CTRL + SHM_TAIL_OFF);
            let used = head.wrapping_sub(tail);
            if used > TO_FW_SIZE || need > TO_FW_SIZE - used {
                return PushResult::Full;
            }
        }

        self.write_ring(
            SHM_TO_FW_DATA,
            TO_FW_SIZE as usize,
            head,
            &(frame.len() as u32).to_le_bytes(),
        );
        self.write_ring(
            SHM_TO_FW_DATA,
            TO_FW_SIZE as usize,
            head.wrapping_add(4),
            frame,
        );
        // Publish the record bytes before the firmware observes the new head.
        fence(Ordering::SeqCst);
        self.write32(SHM_TO_FW_CTRL + SHM_HEAD_OFF, head.wrapping_add(need));
        fence(Ordering::SeqCst);
        let kicked = self.read32(SHM_TO_FW_CTRL + SHM_TAIL_OFF) == head;
        if kicked {
            self.ring_firmware();
        }
        PushResult::Pushed { kicked }
    }

    fn write_ring(&self, data_offset: usize, size: usize, pos: u32, bytes: &[u8]) {
        let off = pos as usize & (size - 1);
        let first = bytes.len().min(size - off);
        // SAFETY: `pos & (size - 1)` stays inside the ring data window.
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                (self.base + data_offset + off) as *mut u8,
                first,
            );
        }
        if first < bytes.len() {
            // SAFETY: the tail bytes wrap to the start of the same ring.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    bytes[first..].as_ptr(),
                    (self.base + data_offset) as *mut u8,
                    bytes.len() - first,
                );
            }
        }
    }

    fn read_ring(&self, data_offset: usize, size: usize, pos: u32, out: &mut [u8]) {
        let off = pos as usize & (size - 1);
        let first = out.len().min(size - off);
        // SAFETY: `pos & (size - 1)` stays inside the ring data window.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (self.base + data_offset + off) as *const u8,
                out.as_mut_ptr(),
                first,
            );
        }
        if first < out.len() {
            // SAFETY: the tail bytes wrap to the start of the same ring.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (self.base + data_offset) as *const u8,
                    out[first..].as_mut_ptr(),
                    out.len() - first,
                );
            }
        }
    }

    /// Pops one complete outer frame from the host ring.
    ///
    /// A malformed record drops every queued frame and advances the host tail
    /// to the producer head, matching the firmware's resynchronization policy.
    pub fn pop_frame(&mut self) -> Result<Option<Vec<u8>>, ShmError> {
        let head = self.read32(SHM_TO_HOST_CTRL + SHM_HEAD_OFF);
        let tail = self.rx_tail;
        if head == tail {
            return Ok(None);
        }
        fence(Ordering::SeqCst);
        let used = head.wrapping_sub(tail);
        if used > TO_HOST_SIZE {
            self.bad_record(head);
            return Err(ShmError::RingCorrupt);
        }
        let mut len_bytes = [0u8; 4];
        self.read_ring(
            SHM_TO_HOST_DATA,
            TO_HOST_SIZE as usize,
            tail,
            &mut len_bytes,
        );
        let len = u32::from_le_bytes(len_bytes) as usize;
        if len < PAYLOAD_HEADER_LEN
            || len > TO_HOST_SIZE as usize
            || (record_len(len) as u32) > used
        {
            self.bad_record(head);
            return Err(ShmError::RingCorrupt);
        }
        let mut frame = vec![0u8; len];
        self.read_ring(
            SHM_TO_HOST_DATA,
            TO_HOST_SIZE as usize,
            tail.wrapping_add(4),
            &mut frame,
        );
        let new_tail = tail.wrapping_add(record_len(len) as u32);
        self.rx_tail = new_tail;
        // All bytes were copied before the firmware is told it can reuse them.
        fence(Ordering::SeqCst);
        self.write32(SHM_TO_HOST_CTRL + SHM_TAIL_OFF, new_tail);
        fence(Ordering::SeqCst);
        self.notify_wait_cleared();
        Ok(Some(frame))
    }

    fn bad_record(&mut self, head: u32) {
        self.rx_tail = head;
        fence(Ordering::SeqCst);
        self.write32(SHM_TO_HOST_CTRL + SHM_TAIL_OFF, head);
        fence(Ordering::SeqCst);
        self.notify_wait_cleared();
    }

    fn notify_wait_cleared(&self) {
        if self.read32(SHM_TO_HOST_CTRL + SHM_WAIT_OFF) != 0 {
            self.write32(SHM_TO_HOST_CTRL + SHM_WAIT_OFF, 0);
            fence(Ordering::SeqCst);
            self.ring_firmware();
        }
    }
}

unsafe fn read32_raw(address: usize) -> u32 {
    // SAFETY: callers provide aligned mapped register/SRAM addresses.
    unsafe { core::ptr::read_volatile(address as *const u32) }
}

unsafe fn write32_raw(address: usize, value: u32) {
    // SAFETY: callers provide aligned mapped register/SRAM addresses.
    unsafe { core::ptr::write_volatile(address as *mut u32, value) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{DEFAULT_RX_BUF_SIZE, PAYLOAD_HEADER_LEN, PKT_DATA, build_frame};

    struct Harness {
        shm: Vec<u32>,
        doorbell: Vec<u32>,
        transport: ShmTransport,
    }

    impl Harness {
        fn new() -> Self {
            let mut shm = vec![0u32; SHM_SIZE / 4];
            let base = shm.as_mut_ptr() as usize;
            let magic = SHM_MAGIC.to_le_bytes();
            let version = SHM_VERSION.to_le_bytes();
            let bytes = unsafe { core::slice::from_raw_parts_mut(base as *mut u8, 16) };
            bytes[..4].copy_from_slice(&magic);
            bytes[4..8].copy_from_slice(&version);
            let mut doorbell = vec![0u32; 2];
            let doorbell_base = doorbell.as_mut_ptr() as usize;
            let transport = unsafe { ShmTransport::new(base, doorbell_base).unwrap() };
            Self {
                shm,
                doorbell,
                transport,
            }
        }

        fn write_word(&mut self, offset: usize, value: u32) {
            unsafe { write32_raw(self.shm.as_mut_ptr() as usize + offset, value) };
        }

        fn read_word(&self, offset: usize) -> u32 {
            unsafe { read32_raw(self.shm.as_ptr() as usize + offset) }
        }

        fn mirror_fw_record_to_host(&mut self, fw_pos: u32, len: usize) {
            let base = self.shm.as_ptr() as usize;
            for i in 0..len {
                let from = SHM_TO_FW_DATA + ((fw_pos as usize + i) & (SHM_TO_FW_SIZE - 1));
                let to = SHM_TO_HOST_DATA + i;
                let value = unsafe { *(base as *const u8).add(from) };
                unsafe { *((base as *mut u8).add(to)) = value };
            }
            self.write_word(SHM_TO_HOST_CTRL + SHM_HEAD_OFF, len as u32);
            self.transport.rx_tail = 0;
        }
    }

    #[test]
    fn push_and_pop_round_trip_frame_without_corruption() {
        let mut h = Harness::new();
        let frame = build_frame(0, 0, PKT_DATA, b"hello esp-hosted");
        assert_eq!(
            h.transport.push_frame(&frame),
            PushResult::Pushed { kicked: true }
        );
        assert_eq!(h.doorbell[0], 1);
        h.mirror_fw_record_to_host(0, record_len(frame.len()));
        assert_eq!(
            h.transport.pop_frame().unwrap(),
            Some(frame),
            "pushed frame must come back byte-identical"
        );
        assert_eq!(h.transport.pop_frame().unwrap(), None);
    }

    #[test]
    fn ring_wraps_at_the_data_window_boundary() {
        let mut h = Harness::new();
        // Place the producer head three bytes below the ring end; pushing a
        // frame must split both its length word and payload across the wrap.
        let start = TO_FW_SIZE - 3;
        h.write_word(SHM_TO_FW_CTRL + SHM_HEAD_OFF, start);
        h.write_word(SHM_TO_FW_CTRL + SHM_TAIL_OFF, start);
        let frame = build_frame(0, 0, PKT_DATA, b"wrap-boundary-payload");
        assert!(matches!(
            h.transport.push_frame(&frame),
            PushResult::Pushed { .. }
        ));
        // Copy the record bytes from the firmware ring into the host ring in
        // the same wrapped layout and read them back.
        h.mirror_fw_record_to_host(start, record_len(frame.len()));
        assert_eq!(h.transport.pop_frame().unwrap(), Some(frame));
    }

    #[test]
    fn push_frame_enforces_firmware_rx_buf_size() {
        let mut h = Harness::new();
        let max_payload = DEFAULT_RX_BUF_SIZE as usize - PAYLOAD_HEADER_LEN;
        let max_frame = build_frame(0, 0, PKT_DATA, &vec![0u8; max_payload]);
        assert_eq!(max_frame.len(), DEFAULT_RX_BUF_SIZE as usize);
        assert!(matches!(
            h.transport.push_frame(&max_frame),
            PushResult::Pushed { .. }
        ));
        let over_frame = build_frame(0, 0, PKT_DATA, &vec![0u8; max_payload + 1]);
        assert_eq!(over_frame.len(), DEFAULT_RX_BUF_SIZE as usize + 1);
        assert_eq!(h.transport.push_frame(&over_frame), PushResult::TooLarge);

        let mut h = Harness::new();
        h.transport.set_rx_buf_size(4096);
        let fit_payload = 4096 - PAYLOAD_HEADER_LEN;
        let fit_frame = build_frame(0, 0, PKT_DATA, &vec![0u8; fit_payload]);
        assert!(matches!(
            h.transport.push_frame(&fit_frame),
            PushResult::Pushed { .. }
        ));
        let over_frame = build_frame(0, 0, PKT_DATA, &vec![0u8; fit_payload + 1]);
        assert_eq!(h.transport.push_frame(&over_frame), PushResult::TooLarge);
    }

    #[test]
    fn full_ring_sets_wait_flag_and_reports_full() {
        let mut h = Harness::new();
        // Fake a full ring by making tail equal head + size (all bytes used).
        h.write_word(SHM_TO_FW_CTRL + SHM_HEAD_OFF, TO_FW_SIZE);
        h.write_word(SHM_TO_FW_CTRL + SHM_TAIL_OFF, 0);
        let frame = build_frame(0, 0, PKT_DATA, b"data");
        assert_eq!(h.transport.push_frame(&frame), PushResult::Full);
        assert_eq!(h.read_word(SHM_TO_FW_CTRL + SHM_WAIT_OFF), 1);
    }

    #[test]
    fn malformed_record_resynchronizes_tail_to_head() {
        let mut h = Harness::new();
        h.write_word(SHM_TO_HOST_CTRL + SHM_HEAD_OFF, 32);
        // Len word at tail claims a 4-byte frame, below the header minimum.
        h.write_word(SHM_TO_HOST_DATA, 4);
        assert_eq!(h.transport.pop_frame(), Err(ShmError::RingCorrupt));
        assert_eq!(
            h.read_word(SHM_TO_HOST_CTRL + SHM_TAIL_OFF),
            32,
            "tail must skip the corrupt record"
        );
    }

    #[test]
    fn kernel_ring_field_offsets_are_aligned() {
        assert_eq!(record_len(0), 4);
        assert_eq!(record_len(1), 8);
        assert_eq!(record_len(4), 8);
        assert_eq!(record_len(5), 12);
    }
}
