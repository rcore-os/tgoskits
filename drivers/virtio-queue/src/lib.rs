//! Split virtqueue rings built from the DMA capability of one device instance.
//!
//! The module implements the ring geometry and the device-visible accesses of the
//! split virtqueue format of VirtIO 1.2 section 2.6. Modern transports get the
//! two-region layout (descriptor table and driver area in one allocation, device
//! area in another); legacy transports get the single contiguous region of
//! section 2.6.2 whose page frame number the MMIO interface carries.
//!
//! Every ring byte the device reaches is part of an allocation made through the
//! [`DeviceDma`] a probe bound for this controller. Device addresses therefore
//! come from the allocation that owns the buffer, and no global translation of a
//! CPU pointer takes part.
//!
//! The slot count is a type parameter, so one implementation serves queues of
//! different depths. What the ring deliberately leaves to its owner is the
//! policy: how many chains may be in flight, and what a reported used length
//! means. The ring guarantees that a chain is recycled only when the device
//! returned its head while every descriptor that chain continues into is still
//! published, and that every token it hands out names such a head.
//!
//! What no ring can check is the wire: a device that returns the identifier of a
//! chain it already returned, after that identifier was published again for a new
//! chain, is indistinguishable from one returning the new chain. Reclaiming an
//! entry therefore states what the identifier names; it is never proof that the
//! device stopped accessing those buffers. That evidence stays with the driver's
//! own in-flight bookkeeping and its confirmed reset.

#![no_std]

use core::{
    mem::{offset_of, size_of},
    ptr,
    sync::atomic::{AtomicU16, Ordering},
};

use ax_virtio_transport::{Device, Doorbell, Error, QueueAddresses};
use dma_api::{ContiguousArray, DeviceDma, DmaAddr, DmaCoherency, DmaDirection};
use mbarrier::mb;
use virtio_spec::virtq::{AvailF, Desc, DescF, UsedElem, UsedF};

/// Fixed size of one split-virtqueue descriptor.
pub const DESCRIPTOR_SIZE: usize = size_of::<Desc>();

/// Alignment the split format requires for the descriptor table.
const DESCRIPTOR_ALIGN: usize = 16;

/// Byte offsets and widths inside one descriptor entry, all little-endian.
pub const DESC_ADDR: usize = offset_of!(Desc, addr);
/// Byte offset of the `len` field in one descriptor entry: the length in bytes
/// of the buffer the descriptor names.
pub const DESC_LEN: usize = offset_of!(Desc, len);
/// Byte offset of the `flags` field in one descriptor entry.
pub const DESC_FLAGS: usize = offset_of!(Desc, flags);
const DESC_NEXT: usize = offset_of!(Desc, next);

/// The chain continues in the entry named by the `next` field.
pub const DESC_F_NEXT: u16 = DescF::NEXT.bits().to_ne();

/// The device writes the buffer this descriptor names.
pub const DESC_F_WRITE: u16 = DescF::WRITE.bits().to_ne();

/// Device flag asking the driver to stop sending used-buffer notifications.
const USED_F_NO_NOTIFY: u16 = UsedF::NO_NOTIFY.bits().to_ne();

/// Driver flag asking the device to stop sending used-buffer notifications.
const AVAIL_F_NO_INTERRUPT: u16 = AvailF::NO_INTERRUPT.bits().to_ne();

/// Guest page size the legacy MMIO interface expresses queue placement in.
pub const LEGACY_PAGE_SIZE: usize = ax_virtio_transport::PAGE_SIZE;

/// Bytes of one used-ring entry.
pub const USED_ELEMENT_LEN: usize = size_of::<UsedElem>();

/// Byte offsets inside the driver area.
const AVAIL_FLAGS: usize = 0;
/// Byte offset of the driver area's `idx` field, the count of buffers the
/// driver has made available.
pub const AVAIL_IDX: usize = 2;
/// Byte offset of the available ring itself, an array of 16-bit descriptor
/// head indices the driver fills in publication order.
pub const AVAIL_RING: usize = 4;

/// Byte offsets inside the device area.
const USED_FLAGS: usize = 0;
/// Byte offset of the device area's `idx` field, the count of buffers the
/// device has returned to the driver.
pub const USED_IDX: usize = 2;
/// Byte offset of the used ring itself, an array of [`USED_ELEMENT_LEN`]-byte
/// entries the device fills in completion order.
pub const USED_RING: usize = 4;

/// One device-visible buffer of a descriptor chain.
#[derive(Clone, Copy)]
pub struct Buffer {
    /// First byte of the buffer in device address space.
    addr: u64,
    /// Length of the buffer in bytes.
    len: u32,
    /// Whether the device writes this buffer.
    flags: u16,
}

impl Buffer {
    /// Describes one buffer of a chain.
    ///
    /// A zero-length or oversized buffer cannot be expressed by a descriptor, so
    /// it is refused here instead of being truncated.
    pub fn new(addr: DmaAddr, len: usize, write: bool) -> Result<Self, Error> {
        let len = u32::try_from(len).map_err(|_| Error::InvalidParam)?;
        if len == 0 || addr.as_u64().checked_add(u64::from(len - 1)).is_none() {
            return Err(Error::InvalidParam);
        }
        Ok(Self {
            addr: addr.as_u64(),
            len,
            flags: if write { DESC_F_WRITE } else { 0 },
        })
    }
}

/// Role of one descriptor in the CPU shadow table.
///
/// The role is what keeps a returned identifier from moving the free list: only a
/// chain head may be reclaimed, and only while every descriptor that head
/// continues into is still published as a continuation. A returned suffix is
/// neither of those, so it cannot detach the descriptors before it from a chain
/// that could no longer complete.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum SlotRole {
    /// The descriptor is on the free list.
    #[default]
    Free,
    /// The descriptor starts a published chain.
    Head,
    /// The descriptor continues a published chain.
    Continuation,
}

/// One descriptor as this ring tracks it.
///
/// The shadow copy stays in CPU memory: values read back from the descriptor
/// table belong to the device and are never trusted.
#[derive(Clone, Copy, Default)]
struct Descriptor {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
    /// Where this descriptor sits in the chains this ring published.
    role: SlotRole,
}

/// Region sizes and offsets of one split virtqueue.
#[derive(Clone, Copy)]
struct RingLayout {
    /// Whether the legacy contiguous layout is required.
    legacy: bool,
    /// Bytes of the descriptor table and driver area allocation.
    driver_len: usize,
    /// Offset of the available ring inside the driver area allocation.
    avail_offset: usize,
    /// Offset of the used ring, from the device area for the modern layout and
    /// from the driver area for the legacy one.
    used_offset: usize,
    /// Bytes of the used ring allocation.
    used_len: usize,
}

/// One entry the device published in the used ring.
///
/// The value is produced by one private read of the device area and lives only
/// inside the [`SplitRing::reclaim`] call that produced it: a driver cannot hold
/// an observation and later spend it against a different ring state.
struct UsedEntry {
    /// Chain identifier the device returned.
    id: u32,
    /// Bytes the device reported as written.
    len: u32,
}

/// Split virtqueue rings of one `SIZE`-slot queue.
///
/// `SIZE` is the number of descriptors, available-ring slots and used-ring slots;
/// it must be a power of two so a ring index can be masked into the ring.
pub struct SplitRing<const SIZE: usize> {
    /// Notification register endpoint bound to this queue.
    doorbell: Doorbell,
    /// Owner of the descriptor table and driver area allocation.
    ///
    /// Only the pointers below read this memory; the field itself exists so the
    /// allocation lives exactly as long as the ring that publishes it.
    _driver: ContiguousArray<u8>,
    /// Owner of the device area allocation of a modern ring.
    _device: Option<ContiguousArray<u8>>,
    /// Whether this ring follows the legacy transport contract.
    legacy: bool,
    /// Base of the descriptor table inside `_driver`.
    desc: *mut u8,
    /// Base of the available ring inside `_driver`.
    avail: *mut u8,
    /// Base of the used ring inside `_device` or, for a legacy ring, `_driver`.
    used: *mut u8,
    /// Ring index mask, which is `SIZE - 1` for the accepted slot counts.
    slot_mask: u16,
    /// CPU copy of the descriptor table.
    shadow: [Descriptor; SIZE],
    /// Head of the free descriptor list.
    free_head: u16,
    /// Descriptors currently published to the device.
    num_used: u16,
    /// Published chain heads, independent of the descriptors per chain.
    num_chains: u16,
    /// Available-ring slot the next chain is published in.
    avail_idx: u16,
    /// Used-ring entry this ring has not consumed yet.
    last_used_idx: u16,
}

// SAFETY: every pointer in this ring points into the DMA allocations the ring
// owns, and the allocations move with the ring: their CPU addresses stay stable
// because they are separate heap extents, not storage inside the moved value. The
// device reaches the same bytes through the device addresses recorded in the
// rings, which this structure never rewrites on move.
unsafe impl<const SIZE: usize> Send for SplitRing<SIZE> {}

/// One queue's allocated regions and the addresses that describe them.
///
/// A value of this type holds memory the device will reach as soon as it is
/// programmed, so it is only produced by [`SplitRing::allocate`] and consumed by
/// [`SplitRing::program`]: no register names these bytes before both are done.
pub struct RingRegions<const SIZE: usize> {
    index: u16,
    doorbell: Doorbell,
    /// Owner of the descriptor table and driver area allocation.
    driver: ContiguousArray<u8>,
    /// Owner of the device area allocation of a modern ring.
    device: Option<ContiguousArray<u8>>,
    /// Base of the descriptor table inside `driver`.
    desc: *mut u8,
    /// Base of the available ring inside `driver`.
    avail: *mut u8,
    /// Base of the used ring inside `device` or, for a legacy ring, `driver`.
    used: *mut u8,
    /// Device address of the descriptor table.
    desc_addr: u64,
    /// Device address of the driver area.
    driver_area: u64,
    /// Device address of the device area.
    used_area: u64,
    /// Whether this ring follows the legacy transport contract.
    legacy: bool,
}

// SAFETY: the region values own their allocations and only carry the addresses
// that describe them, so moving one between owners moves no device-visible byte.
unsafe impl<const SIZE: usize> Send for RingRegions<SIZE> {}

impl<const SIZE: usize> SplitRing<SIZE> {
    /// Bytes of the complete descriptor table.
    pub const DESCRIPTOR_TABLE_LEN: usize = DESCRIPTOR_SIZE * SIZE;

    /// Bytes of the driver area: flags, index, one slot per descriptor, unused
    /// event.
    pub const AVAIL_RING_LEN: usize = 2 + 2 + 2 * SIZE + 2;

    /// Bytes of the device area: flags, index, one slot per descriptor, unused
    /// event.
    pub const USED_RING_LEN: usize = 2 + 2 + USED_ELEMENT_LEN * SIZE + 2;

    /// Allocates the rings and programs the device with their addresses.
    ///
    /// The ring is created once per queue: the transport has finished feature
    /// negotiation, so the layout choice it reports is final. Only a coherent
    /// requester is accepted, because the rings and every request backing are
    /// cacheable allocations whose ownership transitions carry no cache
    /// maintenance.
    ///
    /// # Safety
    /// This must be the negotiated device's DMA capability. Keep the ring
    /// alive until the device can no longer access its queue.
    pub unsafe fn new(transport: &mut Device, index: u16, dma: &DeviceDma) -> Result<Self, Error> {
        let regions = Self::allocate(transport, index, dma)?;
        // SAFETY: the regions belong to this queue and the caller owns its lifetime.
        Ok(unsafe { Self::program(transport, regions) })
    }

    /// Allocates one queue's regions and validates its geometry.
    ///
    /// Nothing is programmed here, so an owner that brings up more than one queue
    /// can finish every fallible step before the first register write and never
    /// leaves a queue the device can reach without its owner.
    pub fn allocate(
        transport: &mut Device,
        index: u16,
        dma: &DeviceDma,
    ) -> Result<RingRegions<SIZE>, Error> {
        // A ring addresses its slots with a `u16` index it masks with `SIZE - 1`,
        // so only a power-of-two count the wire format can index is accepted.
        if !SIZE.is_power_of_two() || SIZE > u16::MAX as usize {
            return Err(Error::InvalidParam);
        }
        if dma.info().coherency() != DmaCoherency::Coherent {
            return Err(Error::Unsupported);
        }
        let layout = Self::layout(transport.legacy());
        let (driver, device) = allocate_rings(&layout, dma)?;

        let desc_addr = driver.dma_addr().as_u64();
        let driver_area = desc_addr
            .checked_add(layout.avail_offset as u64)
            .ok_or(Error::InvalidParam)?;
        let (used_base, used_area) = match device.as_ref() {
            Some(device) => (device.as_ptr().as_ptr(), device.dma_addr().as_u64()),
            None => (
                region_offset(
                    driver.as_ptr().as_ptr(),
                    driver.bytes_len(),
                    layout.used_offset,
                )?,
                desc_addr
                    .checked_add(layout.used_offset as u64)
                    .ok_or(Error::InvalidParam)?,
            ),
        };
        if layout.legacy {
            // Legacy enablement encodes this base as a page frame number in a 32-bit
            // register. Page frame zero tells the legacy interface that no queue
            // is established (a reset value), so a ring placed there is refused
            // together with an unaligned or unrepresentable base, before any
            // register is written.
            let page = LEGACY_PAGE_SIZE as u64;
            let pfn = desc_addr / page;
            if !desc_addr.is_multiple_of(page) || pfn == 0 || pfn > u32::MAX as u64 {
                return Err(Error::InvalidParam);
            }
        }

        let desc = driver.as_ptr().as_ptr();
        let avail = region_offset(desc, driver.bytes_len(), layout.avail_offset)?;
        check_alignment(desc, DESCRIPTOR_ALIGN)?;
        check_alignment(avail, size_of::<u16>())?;
        check_alignment(used_base, size_of::<u32>())?;

        let doorbell = transport.prepare_queue(index, SIZE as u16)?;
        Ok(RingRegions {
            index,
            doorbell,
            driver,
            device,
            desc,
            avail,
            used: used_base,
            desc_addr,
            driver_area,
            used_area,
            legacy: layout.legacy,
        })
    }

    /// Region sizes and offsets of this slot count.
    fn layout(legacy: bool) -> RingLayout {
        RingLayout::new(
            legacy,
            Self::DESCRIPTOR_TABLE_LEN,
            Self::AVAIL_RING_LEN,
            Self::USED_RING_LEN,
        )
    }

    /// Programs one queue with the regions [`Self::allocate`] produced.
    ///
    /// Every check that can fail ran in `allocate`, so the register write this
    /// performs is the last step of creating the queue.
    ///
    /// # Safety
    /// Use the transport supplied to `allocate` with the same DMA binding
    /// and configuration. Retain this ring until device access has stopped.
    pub unsafe fn program(transport: &mut Device, regions: RingRegions<SIZE>) -> Self {
        // SAFETY: allocate validated all geometry and prepared this endpoint;
        // the caller retains the same device and DMA binding until reset.
        unsafe {
            transport.enable_queue(
                regions.index,
                SIZE as u16,
                QueueAddresses {
                    descriptors: DmaAddr::from(regions.desc_addr),
                    driver: DmaAddr::from(regions.driver_area),
                    device: DmaAddr::from(regions.used_area),
                },
            );
        }

        // The free list starts as one chain over the complete table; publishing a
        // chain only links the descriptors it uses.
        let mut shadow = [Descriptor::default(); SIZE];
        for (slot, descriptor) in shadow.iter_mut().enumerate() {
            descriptor.next = ((slot + 1) % SIZE) as u16;
        }
        Self {
            doorbell: regions.doorbell,
            _driver: regions.driver,
            _device: regions.device,
            legacy: regions.legacy,
            desc: regions.desc,
            avail: regions.avail,
            used: regions.used,
            slot_mask: SIZE as u16 - 1,
            shadow,
            free_head: 0,
            num_used: 0,
            num_chains: 0,
            avail_idx: 0,
            last_used_idx: 0,
        }
    }

    /// Number of descriptors that can still be published.
    pub fn available_desc(&self) -> usize {
        SIZE - usize::from(self.num_used)
    }

    /// Whether this ring follows the legacy transport contract.
    pub fn legacy(&self) -> bool {
        self.legacy
    }

    /// Byte address of the descriptor table, for a test that plays the device.
    #[cfg(feature = "test-support")]
    pub fn descriptor_table(&self) -> *mut u8 {
        self.desc
    }

    /// Byte address of the driver area, for a test that plays the device.
    #[cfg(feature = "test-support")]
    pub fn driver_area(&self) -> *mut u8 {
        self.avail
    }

    /// Byte address of the device area, for a test that plays the device.
    #[cfg(feature = "test-support")]
    pub fn device_area(&self) -> *mut u8 {
        self.used
    }

    /// Encode one indirect chain into a caller-owned DMA table.
    ///
    /// # Safety
    /// The transport must have negotiated indirect descriptors. The table
    /// must map `table_addr` on this device and remain immutable until the
    /// returned head is reclaimed. The buffers follow [`Self::add`].
    pub unsafe fn add_indirect(
        &mut self,
        buffers: &[Buffer],
        table_addr: DmaAddr,
        table: &mut [u8],
    ) -> Result<u16, Error> {
        if buffers.is_empty()
            || buffers.len() > SIZE
            || !table_addr.as_u64().is_multiple_of(DESCRIPTOR_ALIGN as u64)
            || table.len() / DESCRIPTOR_SIZE < buffers.len()
        {
            return Err(Error::InvalidParam);
        }
        let mut head = Buffer::new(table_addr, buffers.len() * DESCRIPTOR_SIZE, false)?;
        head.flags = DescF::INDIRECT.bits().to_ne();
        for (i, (entry, buffer)) in table
            .as_chunks_mut::<DESCRIPTOR_SIZE>()
            .0
            .iter_mut()
            .zip(buffers)
            .enumerate()
        {
            let last = i + 1 == buffers.len();
            let flags = buffer.flags | if last { 0 } else { DESC_F_NEXT };
            let next = if last { 0 } else { (i + 1) as u16 };
            entry[DESC_ADDR..DESC_LEN].copy_from_slice(&buffer.addr.to_le_bytes());
            entry[DESC_LEN..DESC_FLAGS].copy_from_slice(&buffer.len.to_le_bytes());
            entry[DESC_FLAGS..DESC_NEXT].copy_from_slice(&flags.to_le_bytes());
            entry[DESC_NEXT..].copy_from_slice(&next.to_le_bytes());
        }
        // SAFETY: the caller retains both the table and all referenced buffers.
        unsafe { self.add(&[head]) }
    }

    /// Publishes one descriptor chain and returns its token.
    ///
    /// The token is the first descriptor of the chain. It stays unique among the
    /// chains in flight, because a descriptor returns to the free list only when
    /// the device has returned the chain that names it.
    ///
    /// # Safety
    ///
    /// The caller keeps every buffer named by `buffers` owned and untouched until
    /// [`Self::reclaim`] consumes the used entry for the token this call reports.
    /// Each buffer is a device-visible range of an allocation made through the
    /// capability that created this ring.
    pub unsafe fn add(&mut self, buffers: &[Buffer]) -> Result<u16, Error> {
        if buffers.is_empty() || buffers.len() > SIZE {
            return Err(Error::InvalidParam);
        }
        // A ring can never publish more descriptors than its free list holds, and
        // the free list holds exactly the slots that are not out. The rule is
        // written as a subtraction because `num_used` and one request both reach
        // the declared maximum slot count: their sum would overflow the `u16`
        // counter exactly when a full ring asks for every slot it still has.
        if buffers.len() > self.available_desc() {
            return Err(Error::QueueFull);
        }

        let head = self.free_head;
        let mut cursor = head;
        for (position, buffer) in buffers.iter().enumerate() {
            let slot = usize::from(cursor);
            let next = self.shadow[slot].next;
            let last = position + 1 == buffers.len();
            let descriptor = Descriptor {
                addr: buffer.addr,
                len: buffer.len,
                flags: buffer.flags | if last { 0 } else { DESC_F_NEXT },
                next: if last { 0 } else { next },
                role: if position == 0 {
                    SlotRole::Head
                } else {
                    SlotRole::Continuation
                },
            };
            self.shadow[slot] = descriptor;
            // A descriptor is stored before the available index that publishes the
            // chain, so the device never observes a half-written entry.
            self.write_descriptor(slot, descriptor);
            cursor = next;
            self.num_used += 1;
        }
        self.free_head = cursor;

        let slot = usize::from(self.avail_idx & self.slot_mask);
        // SAFETY: the slot address lies inside the driver area this ring owns, and
        // it is aligned for a `u16` ring entry.
        unsafe {
            ptr::write_volatile(
                self.avail.add(AVAIL_RING + slot * 2).cast::<u16>(),
                head.to_le(),
            )
        };
        // VirtIO 1.2 section 2.6.13 requires a full barrier between filling the
        // ring and updating the available index, so the device observes every
        // descriptor and every available slot before it learns of the chain. A
        // release store alone orders only its own address, which is why the
        // barrier is a full one.
        mb();
        self.num_chains += 1;
        self.avail_idx = self.avail_idx.wrapping_add(1);
        unsafe {
            AtomicU16::from_ptr(self.avail.add(AVAIL_IDX).cast::<u16>())
                .store(self.avail_idx.to_le(), Ordering::Release);
        }
        Ok(head)
    }

    /// Number of used-ring entries the device published beyond the ones this ring
    /// consumed.
    pub fn used_count(&self) -> u16 {
        self.used_index().wrapping_sub(self.last_used_idx)
    }

    /// Request an interrupt at the next used entry when EVENT_IDX was
    /// negotiated. Check for completions again after arming.
    pub fn arm_used_event(&mut self) {
        // SAFETY: the trailing used_event lies in the driver-owned area
        // allocated after SIZE available slots, aligned for a u16 access.
        unsafe {
            self.avail
                .add(AVAIL_RING + 2 * SIZE)
                .cast::<u16>()
                .write_volatile(self.last_used_idx.to_le());
        }
        mb();
    }

    /// Preview the next used ID without narrowing device-provided bits.
    /// Only a successful reclaim transfers ownership to the driver.
    pub fn next_used_id(&self) -> Option<u32> {
        self.used_entry().map(|entry| entry.id)
    }

    /// Reclaims the expected chain head after validating its used entry.
    ///
    /// When `writable` is supplied, require a nonzero used length no larger
    /// than that byte count. A protocol error leaves ownership unchanged.
    pub fn reclaim(&mut self, token: u16, writable: Option<u32>) -> Result<u32, Error> {
        self.reclaim_next(writable, |id| id == token)
            .map(|(_, len)| len)
    }

    /// Snapshot the used entry once. Reject a foreign head or invalid length
    /// before recycling any descriptor or advancing the consumer index.
    pub fn reclaim_next(
        &mut self,
        writable: Option<u32>,
        owned: impl FnOnce(u16) -> bool,
    ) -> Result<(u16, u32), Error> {
        // A chain produces exactly one used entry, even when it contains
        // several descriptors. Reject an overrun before consuming any head.
        if self.used_count() > self.num_chains {
            return Err(Error::IoError);
        }
        let entry = self.used_entry().ok_or(Error::NotReady)?;
        let token = u16::try_from(entry.id).map_err(|_| Error::WrongToken)?;
        if !owned(token) {
            return Err(Error::WrongToken);
        }
        if let Some(writable) = writable
            && (entry.len == 0 || entry.len > writable)
        {
            return Err(Error::InvalidParam);
        }
        self.check_chain(token)?;
        self.release_chain(token);
        self.num_chains -= 1;
        self.last_used_idx = self.last_used_idx.wrapping_add(1);
        Ok((token, entry.len))
    }

    /// Entry at the head of the used ring, if the device published one this ring
    /// has not consumed yet.
    ///
    /// Reading the entry neither consumes it nor retires anything, and the value
    /// never leaves this module: [`Self::reclaim_next`] is the only consumer, so an
    /// observation cannot be replayed against a later ring state. An entry this
    /// ring has not consumed cannot be overwritten either: the device publishes
    /// one entry per chain it returns, and no more chains are in flight than the
    /// ring has slots.
    fn used_entry(&self) -> Option<UsedEntry> {
        if self.used_count() == 0 {
            return None;
        }
        let slot = usize::from(self.last_used_idx & self.slot_mask);
        // SAFETY: the used-ring entry is inside the device area this ring owns,
        // and `slot` is a valid ring slot.
        let element = unsafe { self.used.add(USED_RING + slot * USED_ELEMENT_LEN) };
        let id = u32::from_le(unsafe { ptr::read_volatile(element.cast::<u32>()) });
        let len = u32::from_le(unsafe { ptr::read_volatile(element.add(4).cast::<u32>()) });
        Some(UsedEntry { id, len })
    }

    /// Checks, without writing anything, that `token` is the head of one fully
    /// published chain.
    ///
    /// This is the read-only preflight that refuses an identifier the device
    /// returned for the middle or the tail of a chain: reclaiming from a
    /// continuation would leave the descriptors before it referenced by a chain
    /// that can no longer complete. The walk is bounded by `SIZE`, so a chain that
    /// loops back on itself cannot keep this call running.
    fn check_chain(&self, token: u16) -> Result<(), Error> {
        let slot = usize::from(token);
        if slot >= SIZE {
            return Err(Error::WrongToken);
        }
        let head = self.shadow[slot];
        if head.role != SlotRole::Head {
            return Err(Error::WrongToken);
        }
        let mut remaining = if head.flags & DESC_F_NEXT != 0 {
            Some(head.next)
        } else {
            None
        };
        let mut walked = 1usize;
        while let Some(index) = remaining {
            if walked == SIZE {
                return Err(Error::WrongToken);
            }
            let slot = usize::from(index);
            if slot >= SIZE {
                return Err(Error::WrongToken);
            }
            let published = self.shadow[slot];
            if published.role != SlotRole::Continuation {
                return Err(Error::WrongToken);
            }
            walked += 1;
            remaining = if published.flags & DESC_F_NEXT != 0 {
                Some(published.next)
            } else {
                None
            };
        }
        Ok(())
    }

    /// Returns every descriptor of the chain `token` names to the free list.
    ///
    /// The caller has already checked the chain, so this walk only writes.
    fn release_chain(&mut self, token: u16) {
        let mut remaining = Some(token);
        while let Some(index) = remaining {
            let slot = usize::from(index);
            let published = self.shadow[slot];
            remaining = if published.flags & DESC_F_NEXT != 0 {
                Some(published.next)
            } else {
                None
            };
            // The descriptor returns to the free list and its device-visible copy
            // stops naming a buffer the caller may want back.
            let recycled = Descriptor {
                next: self.free_head,
                ..Descriptor::default()
            };
            self.shadow[slot] = recycled;
            self.write_descriptor(slot, recycled);
            self.free_head = index;
            self.num_used -= 1;
        }
    }

    /// Whether the device asked to be notified about the published chain.
    pub fn should_notify(&self) -> bool {
        // VirtIO 1.2 section 2.6.13 also requires a full barrier between
        // publishing the available index and reading the device's notification
        // suppression state: the two live in different memory and can be
        // reordered, so an acquire load of the flags alone is not enough.
        mb();
        // No event-index suppression is negotiated, so only the device's own
        // "do not notify" flag can suppress a notification.
        let flags = unsafe {
            AtomicU16::from_ptr(self.used.add(USED_FLAGS).cast::<u16>()).load(Ordering::Acquire)
        };
        u16::from_le(flags) & USED_F_NO_NOTIFY == 0
    }

    /// Asks the device to suppress or resume used-buffer notifications.
    /// The device may still signal. The owner must recheck after enabling.
    pub fn set_driver_notify(&self, enabled: bool) {
        // SAFETY: the queue owns the aligned word for this entire access.
        // Concurrent IRQ-side mask changes use the same atomic width.
        let flags = unsafe { AtomicU16::from_ptr(self.driver_flags().as_ptr()) };
        if enabled {
            flags.fetch_and(!AVAIL_F_NO_INTERRUPT.to_le(), Ordering::Release);
        } else {
            flags.fetch_or(AVAIL_F_NO_INTERRUPT.to_le(), Ordering::Release);
        }
    }

    /// The driver-owned notification word for an independent IRQ mask.
    ///
    /// The pointer is valid only while this queue is alive. CPU accesses must
    /// use aligned 16-bit atomics; the device only reads this little-endian word.
    pub fn driver_flags(&self) -> ptr::NonNull<u16> {
        // SAFETY: construction checked the driver region length and alignment.
        // The flags word is at the start of the live available ring.
        unsafe { ptr::NonNull::new_unchecked(self.avail.add(AVAIL_FLAGS).cast()) }
    }

    /// Orders published buffers before ringing this queue's notification endpoint.
    ///
    /// This is unconditional. Apply `should_notify` or negotiated event-index
    /// suppression in the queue owner before calling it.
    pub fn notify(&self) {
        mb();
        self.doorbell.notify();
    }

    /// Index of the next used-ring entry the device published.
    fn used_index(&self) -> u16 {
        let index = unsafe {
            AtomicU16::from_ptr(self.used.add(USED_IDX).cast::<u16>()).load(Ordering::Acquire)
        };
        u16::from_le(index)
    }

    /// Stores one descriptor in the device-visible table.
    fn write_descriptor(&self, slot: usize, descriptor: Descriptor) {
        // SAFETY: every slot of the descriptor table lies inside the driver region
        // this ring owns, and one entry never crosses its end.
        let base = unsafe { self.desc.add(slot * DESCRIPTOR_SIZE) };
        // SAFETY: this complete, aligned descriptor is inside the owned table.
        // Only the queue owner writes descriptors, before publishing their heads.
        unsafe {
            ptr::write_volatile(
                base.cast::<Desc>(),
                Desc {
                    addr: virtio_spec::le64::from_ne(descriptor.addr),
                    len: virtio_spec::le32::from_ne(descriptor.len),
                    flags: DescF::from_bits_retain(virtio_spec::le16::from_ne(descriptor.flags)),
                    next: virtio_spec::le16::from_ne(descriptor.next),
                },
            );
        }
    }
}

impl RingLayout {
    fn new(
        legacy: bool,
        descriptor_table_len: usize,
        avail_ring_len: usize,
        used_ring_len: usize,
    ) -> Self {
        let driver_len = page_align(descriptor_table_len + avail_ring_len);
        Self {
            legacy,
            driver_len,
            avail_offset: descriptor_table_len,
            // The legacy interface carries one page frame number for the whole
            // queue, so the device area follows the driver area in the same
            // contiguous region on the next page boundary.
            used_offset: if legacy { driver_len } else { 0 },
            used_len: page_align(used_ring_len),
        }
    }

    /// Bytes of the single region a legacy queue owns.
    fn legacy_len(self) -> usize {
        self.driver_len + self.used_len
    }
}

/// Rounds `size` up to a whole guest page.
const fn page_align(size: usize) -> usize {
    size.div_ceil(LEGACY_PAGE_SIZE) * LEGACY_PAGE_SIZE
}

/// Allocates the ring regions the layout needs from one DMA capability.
fn allocate_rings(
    layout: &RingLayout,
    dma: &DeviceDma,
) -> Result<(ContiguousArray<u8>, Option<ContiguousArray<u8>>), Error> {
    if layout.legacy {
        // One contiguous region, page aligned because the legacy interface
        // publishes it as a page frame number.
        let region = dma
            .contiguous_array_zero_with_align(
                layout.legacy_len(),
                LEGACY_PAGE_SIZE,
                DmaDirection::Bidirectional,
            )
            .map_err(|_| Error::DmaError)?;
        return Ok((region, None));
    }
    let driver = dma
        .contiguous_array_zero_with_align(
            layout.driver_len,
            DESCRIPTOR_ALIGN,
            DmaDirection::ToDevice,
        )
        .map_err(|_| Error::DmaError)?;
    let device = dma
        .contiguous_array_zero_with_align(
            layout.used_len,
            size_of::<u32>(),
            DmaDirection::FromDevice,
        )
        .map_err(|_| Error::DmaError)?;
    Ok((driver, Some(device)))
}

/// Returns the byte at `offset` of the `len`-byte region starting at `base`.
fn region_offset(base: *mut u8, len: usize, offset: usize) -> Result<*mut u8, Error> {
    if offset >= len {
        return Err(Error::InvalidParam);
    }
    // SAFETY: the caller passes the base and length of one region it owns, and
    // `offset` stays inside that region, so the result still points at a byte of
    // the same allocation.
    Ok(unsafe { base.add(offset) })
}

/// Rejects a base address the split format cannot express for `align`.
fn check_alignment(base: *mut u8, align: usize) -> Result<(), Error> {
    if (base as usize).is_multiple_of(align) {
        Ok(())
    } else {
        Err(Error::InvalidParam)
    }
}
