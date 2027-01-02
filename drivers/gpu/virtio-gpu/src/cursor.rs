//! VirtIO GPU cursorq: one read-only descriptor per command, no response.

use core::{
    mem::size_of,
    num::{NonZeroU32, NonZeroU64},
    sync::atomic::{AtomicU64, Ordering, fence},
};

use ax_virtio_transport::{Device, Doorbell, Error as TransportError, PAGE_SIZE, QueueAddresses};
use dma_api::{ContiguousArray, DeviceDma, DmaDirection};
use mbarrier::mb;
use zerocopy::{
    Immutable, IntoBytes,
    byteorder::little_endian::{I32, U32, U64},
};

use crate::Error;

pub(crate) const CURSOR_QUEUE: u16 = 1;
const MAX_SLOTS: usize = 16;
const CURSOR_SIDE: u32 = 64;
const UPDATE_CURSOR: u32 = 0x0300;
const MOVE_CURSOR: u32 = 0x0301;

// Separate aligned areas within one coherent page; event indices follow the
// active entries, not MAX_SLOTS. Size and alignment are from VirtIO 1.3 §2.7.
const DESCRIPTORS: usize = 0;
const AVAILABLE: usize = MAX_SLOTS * size_of::<Descriptor>();
const USED: usize = AVAILABLE + 8 + MAX_SLOTS * size_of::<u16>();
const COMMANDS: usize = USED + 8 + MAX_SLOTS * size_of::<UsedElement>();

/// A cursorq command for an already validated VirtIO GPU resource.
///
/// The display owner must validate the scanout, image format and dimensions,
/// finish any controlq rendering/transfer dependencies before Update, and
/// hold the resource leases required by the display transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorCommand {
    /// Load a 64×64 cursor and set its position and hotspot.
    Update {
        /// Target scanout.
        scanout: u32,
        /// Device resource containing the ready cursor image.
        resource: NonZeroU32,
        /// Signed scanout-relative coordinates of the image's top-left.
        position: [i32; 2],
        /// Pixel within the 64×64 image.
        hotspot: [u32; 2],
    },
    /// Move a visible cursor without a controlq command.
    Move {
        /// Target scanout.
        scanout: u32,
        /// The currently visible resource. QEMU uses this field for visibility.
        resource: NonZeroU32,
        /// Signed scanout-relative coordinates of the image's top-left.
        position: [i32; 2],
    },
    /// Hide the cursor using UPDATE_CURSOR with resource ID zero.
    Hide {
        /// Target scanout.
        scanout: u32,
    },
}

/// Identifies one accepted cursorq command, independent of its reusable descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CursorSubmission(NonZeroU64);

// IDs are never reused across queue lifetimes; no completion is published
// through this atomic. A reset ends the ring lifetime and cannot rearm it.
static NEXT_SUBMISSION: AtomicU64 = AtomicU64::new(1);

#[repr(C)]
#[derive(Immutable, IntoBytes)]
struct CursorRequest {
    command: U32,
    // Remaining virtio_gpu_ctrl_hdr bytes: flags, fence_id, ctx_id, ring_idx
    // and padding. Cursor commands have no fence or rendering context.
    header_tail: [u8; 20],
    scanout: U32,
    x: I32,
    y: I32,
    position_padding: U32,
    resource: U32,
    hot_x: U32,
    hot_y: U32,
    padding: U32,
}

#[repr(C)]
#[derive(Immutable, IntoBytes)]
struct Descriptor {
    address: U64,
    length: U32,
    flags_and_next: U32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UsedElement {
    id: U32,
    length: U32,
}

const _: () = {
    assert!(size_of::<CursorRequest>() == 56);
    assert!(size_of::<Descriptor>() == 16);
    assert!(size_of::<UsedElement>() == 8);
    assert!(COMMANDS + MAX_SLOTS * size_of::<CursorRequest>() <= PAGE_SIZE);
};

pub(crate) struct CursorQueue {
    dma: ContiguousArray<u8>,
    addresses: QueueAddresses,
    doorbell: Doorbell,
    slots: u16,
    pending: [Option<CursorSubmission>; MAX_SLOTS],
    avail_idx: u16,
    used_idx: u16,
    event_idx: bool,
    broken: bool,
}

impl CursorQueue {
    /// Allocates without publishing any DMA addresses to the device.
    pub(crate) fn allocate(
        device: &mut Device,
        dma: &DeviceDma,
        event_idx: bool,
    ) -> Result<Option<Self>, Error> {
        let Some((slots, doorbell)) = Self::prepare(device)? else {
            return Ok(None);
        };
        let dma = dma
            .contiguous_array_zero_with_align::<u8>(
                PAGE_SIZE,
                PAGE_SIZE,
                DmaDirection::Bidirectional,
            )
            .map_err(|_| Error::DmaError)?;
        // The descriptor table needs 16-byte alignment, and the CPU performs
        // aligned volatile accesses to the ring indices and used entries.
        if dma.bytes_len() < PAGE_SIZE
            || !dma.dma_addr().as_u64().is_multiple_of(16)
            || !dma.as_ptr().as_ptr().cast::<u32>().is_aligned()
        {
            return Err(Error::DmaError);
        }
        let address = |offset| {
            dma.dma_addr()
                .as_u64()
                .checked_add(offset as u64)
                .ok_or(Error::Overflow)
        };
        let addresses = QueueAddresses {
            descriptors: address(DESCRIPTORS)?.into(),
            driver: address(AVAILABLE)?.into(),
            device: address(USED)?.into(),
        };
        // Validate the entire command area before publishing the ring.
        address(COMMANDS + usize::from(slots) * size_of::<CursorRequest>() - 1)?;
        let queue = Self {
            dma,
            addresses,
            doorbell,
            slots,
            pending: [None; MAX_SLOTS],
            avail_idx: 0,
            used_idx: 0,
            event_idx,
            broken: false,
        };
        for slot in 0..usize::from(slots) {
            let cmd_offset = COMMANDS + slot * size_of::<CursorRequest>();
            let descriptor = Descriptor {
                address: (addresses.descriptors.as_u64() + cmd_offset as u64).into(),
                length: (size_of::<CursorRequest>() as u32).into(),
                flags_and_next: 0.into(),
            };
            queue.write_bytes(
                DESCRIPTORS + slot * size_of::<Descriptor>(),
                descriptor.as_bytes(),
            );
        }
        Ok(Some(queue))
    }

    /// # Safety
    /// Use the same device that prepared the queue, before any reset or other
    /// publication. Keep this queue alive until that device confirms reset.
    pub(crate) unsafe fn publish(&self, device: &mut Device) {
        mb();
        // SAFETY: allocation prepared this queue on this device and checked
        // all offsets. The GPU retains this page until it confirms reset.
        unsafe { device.enable_queue(CURSOR_QUEUE, self.slots, self.addresses) };
    }

    pub(crate) fn is_usable(&self) -> bool {
        !self.broken
    }

    pub(crate) fn submit(
        &mut self,
        command: CursorCommand,
        scanout_count: u32,
    ) -> Result<CursorSubmission, Error> {
        if self.broken {
            return Err(Error::QueueBroken);
        }
        let request = CursorRequest::encode(command, scanout_count)?;
        let slot = self.pending[..usize::from(self.slots)]
            .iter()
            .position(Option::is_none)
            .ok_or(Error::QueueBusy)?;
        let id = NEXT_SUBMISSION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| Error::Overflow)?;
        let submission = CursorSubmission(NonZeroU64::new(id).ok_or(Error::Overflow)?);
        self.pending[slot] = Some(submission);
        self.write_bytes(
            COMMANDS + slot * size_of::<CursorRequest>(),
            request.as_bytes(),
        );
        let entry = self.avail_idx & (self.slots - 1);
        self.write_ring_u16(AVAILABLE + 4 + usize::from(entry) * 2, slot as u16);
        // Publish both the command and descriptor index before avail.idx;
        // order the index ahead of the transport doorbell.
        fence(Ordering::Release);
        self.avail_idx = self.avail_idx.wrapping_add(1);
        self.write_ring_u16(AVAILABLE + 2, self.avail_idx);
        self.notify();
        Ok(submission)
    }

    pub(crate) fn reclaim(&mut self) -> Result<Option<CursorSubmission>, Error> {
        if self.broken {
            return Err(Error::QueueBroken);
        }

        if self.event_idx {
            // Arm for the next used entry before checking the producer index
            // (VirtIO 1.3 §2.7.13.3). Together with the device barrier this
            // prevents a missed wakeup when reclaim reaches an empty ring.
            self.write_ring_u16(AVAILABLE + 4 + usize::from(self.slots) * 2, self.used_idx);
            fence(Ordering::SeqCst);
        }
        let count = self.read_used_idx().wrapping_sub(self.used_idx);
        if count == 0 {
            return Ok(None);
        }
        fence(Ordering::Acquire);
        if usize::from(count) > self.pending.iter().flatten().count() {
            return Err(self.break_queue("invalid used index advance"));
        }
        let index = usize::from(self.used_idx & (self.slots - 1));
        let ptr = self.dma.as_ptr().as_ptr();
        // SAFETY: the used area contains slots * 8 bytes after its 4-byte
        // header; index is masked to that range. The producer index and
        // acquire fence order this volatile read after device publication.
        let element = unsafe {
            ptr.add(USED + 4 + index * 8)
                .cast::<UsedElement>()
                .read_volatile()
        };
        let id = element.id.get() as usize;
        if element.length.get() != 0 {
            return Err(self.break_queue("nonzero used length for a read-only command"));
        }
        if id >= usize::from(self.slots) {
            return Err(self.break_queue("used descriptor ID out of range"));
        }
        let Some(submission) = self.pending[id].take() else {
            return Err(self.break_queue("used descriptor is not in flight"));
        };
        self.used_idx = self.used_idx.wrapping_add(1);
        Ok(Some(submission))
    }

    fn prepare(device: &mut Device) -> Result<Option<(u16, Doorbell)>, Error> {
        // Queue 1 is optional. Try the largest supported power of two without
        // publishing addresses; a missing queue or unusable doorbell rejects
        // even one descriptor. Other faults, such as an active queue, remain
        // initialization errors.
        let mut slots = MAX_SLOTS as u16;
        while slots != 0 {
            match device.prepare_queue(CURSOR_QUEUE, slots) {
                Ok(doorbell) => return Ok(Some((slots, doorbell))),
                Err(TransportError::BadQueue) => slots >>= 1,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(None)
    }

    fn notify(&self) {
        mb();
        self.doorbell.notify();
    }

    fn write_bytes(&self, offset: usize, data: &[u8]) {
        assert!(offset <= PAGE_SIZE && data.len() <= PAGE_SIZE - offset);
        let ptr = self.dma.as_ptr().as_ptr();
        // SAFETY: bounds checked above; callers write only driver-owned
        // bytes (unpublished descriptors or a command without a live token).
        unsafe {
            ptr.add(offset)
                .copy_from_nonoverlapping(data.as_ptr(), data.len())
        };
    }

    fn write_ring_u16(&self, offset: usize, value: u16) {
        debug_assert!(offset >= AVAILABLE && offset + 2 <= USED && offset.is_multiple_of(2));
        let ptr = self.dma.as_ptr().as_ptr();
        // SAFETY: callers use checked split-ring offsets in the aligned
        // driver area; the device reads but does not write these fields.
        unsafe { ptr.add(offset).cast::<u16>().write_volatile(value.to_le()) };
    }

    fn read_used_idx(&self) -> u16 {
        let ptr = self.dma.as_ptr().as_ptr();
        // SAFETY: offset USED + 2 names the aligned u16 producer index in
        // the allocated used area; volatility is required for device writes.
        u16::from_le(unsafe { ptr.add(USED + 2).cast::<u16>().read_volatile() })
    }

    fn break_queue(&mut self, reason: &str) -> Error {
        self.broken = true;
        log::error!("virtio-gpu: cursorq broken ({reason}); reset required");
        Error::QueueBroken
    }
}

impl CursorRequest {
    fn encode(command: CursorCommand, scanout_count: u32) -> Result<Self, Error> {
        let (opcode, scanout, resource, position, hotspot) = match command {
            CursorCommand::Update {
                scanout,
                resource,
                position,
                hotspot,
            } => (UPDATE_CURSOR, scanout, resource.get(), position, hotspot),
            CursorCommand::Move {
                scanout,
                resource,
                position,
            } => (MOVE_CURSOR, scanout, resource.get(), position, [0; 2]),
            CursorCommand::Hide { scanout } => (UPDATE_CURSOR, scanout, 0, [0; 2], [0; 2]),
        };
        if scanout >= scanout_count || hotspot.into_iter().any(|value| value >= CURSOR_SIDE) {
            return Err(Error::InvalidParam);
        }
        Ok(Self {
            command: opcode.into(),
            header_tail: [0; 20],
            scanout: scanout.into(),
            x: position[0].into(),
            y: position[1].into(),
            position_padding: 0.into(),
            resource: resource.into(),
            hot_x: hotspot[0].into(),
            hot_y: hotspot[1].into(),
            padding: 0.into(),
        })
    }
}
