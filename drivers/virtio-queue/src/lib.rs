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

extern crate alloc;

use alloc::sync::Arc;
use core::{
    mem::{offset_of, size_of},
    ptr,
    sync::atomic::{AtomicU16, Ordering},
};

use dma_api::{ContiguousArray, DeviceDma, DmaAddr, DmaCoherency, DmaDirection};
use mbarrier::mb;
use virtio_drivers::{
    Error as VirtIoError,
    transport::{DeviceStatus, Transport},
};
use virtio_spec::virtq::{Avail, AvailF, Desc, DescF, Used, UsedElem, UsedF};

/// Execution-context policy supplied by the adapter.
///
/// # Safety
/// Each instance must retain exactly its initial register state, invoke each
/// operation once under exclusive access (or return None on contention), and
/// never exchange state between devices. Reset confirmation protects DMA.
pub unsafe trait RegisterLock {
    /// Opaque device-specific registers bound at probe.
    type State;
    /// Bind the window once at probe.
    fn new(registers: Self::State) -> Self;
    /// Serialize a short task-side transaction.
    fn with<R>(&self, f: impl FnOnce(&mut Self::State) -> R) -> R;
    /// Attempt one bounded IRQ transaction without waiting.
    fn try_with<R>(&self, f: impl FnOnce(&mut Self::State) -> R) -> Option<R>;
}

/// Checks a previously issued reset without writing the status register again.
///
/// Only a zero status proves that DMA has stopped. A missing PCI function
/// can return all ones. Reserved status bits must never confirm completion.
///
/// # Errors
///
/// Returns an I/O error when the transport no longer returns a valid status.
pub fn reset_complete(transport: &impl Transport) -> Result<bool, VirtIoError> {
    let status = transport.get_status();
    // PCI truncates 0xff to the set of known flags. MMIO can retain
    // reserved bits, so reject both representations of an absent device.
    if status == DeviceStatus::all() || !DeviceStatus::all().contains(status) {
        return Err(VirtIoError::IoError);
    }
    Ok(status.is_empty())
}

/// Resets the device and waits a bounded number of status reads for it to stop.
///
/// VirtIO 1.2 section 2.4 requires a zero status read before queues can be
/// reused or released. On error, the owner must retain all DMA allocations
/// reachable from the queues. No other access may restart the device here.
pub fn confirm_reset(transport: &mut impl Transport) -> Result<(), VirtIoError> {
    const RESET_CONFIRM_READS: usize = 1024;
    transport.set_status(DeviceStatus::empty());
    for _ in 0..RESET_CONFIRM_READS {
        if reset_complete(transport)? {
            return Ok(());
        }
        core::hint::spin_loop();
    }
    Err(VirtIoError::NotReady)
}

/// Resets a device and completes split-ring feature negotiation before DMA binding.
///
/// The caller waits between nonzero reset observations and may return an
/// error to cancel probing. No feature writes occur until reset completes.
/// The selector receives the device bits and a legacy-layout flag. It may only
/// drop offered bits. Modern transports must accept VERSION_1 and FEATURES_OK.
/// Queue owners program every ring before setting DRIVER_OK.
pub fn negotiate_split(
    transport: &mut impl Transport,
    mut wait: impl FnMut() -> Result<(), VirtIoError>,
    select: impl FnOnce(u64, bool) -> u64,
) -> Result<u64, VirtIoError> {
    transport.set_status(DeviceStatus::empty());
    while !reset_complete(transport)? {
        wait()?;
    }
    let driver = DeviceStatus::ACKNOWLEDGE | DeviceStatus::DRIVER;
    transport.set_status(DeviceStatus::ACKNOWLEDGE);
    transport.set_status(driver);
    let legacy = transport.requires_legacy_layout();
    let offered = transport.read_device_features();
    let negotiated = offered & select(offered, legacy);
    transport.write_driver_features(negotiated);
    if legacy {
        transport.set_guest_page_size(LEGACY_PAGE_SIZE as u32);
    } else {
        let accepted = driver | DeviceStatus::FEATURES_OK;
        transport.set_status(accepted);
        let status = transport.get_status();
        if u128::from(negotiated) & virtio_spec::F::VERSION_1.bits().to_ne() == 0
            || !status.contains(accepted)
            || status.intersects(DeviceStatus::FAILED | DeviceStatus::DEVICE_NEEDS_RESET)
        {
            transport.set_status(status | DeviceStatus::FAILED);
            return Err(VirtIoError::Unsupported);
        }
    }
    Ok(negotiated)
}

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

/// The chain continues in the entry named by the `next` field.
pub const DESC_F_NEXT: u16 = DescF::NEXT.bits().to_ne();

/// The device writes the buffer this descriptor names.
pub const DESC_F_WRITE: u16 = DescF::WRITE.bits().to_ne();

/// Device flag asking the driver to stop sending used-buffer notifications.
const USED_F_NO_NOTIFY: u16 = UsedF::NO_NOTIFY.bits().to_ne();

/// Driver flag asking the device to stop sending used-buffer notifications.
const AVAIL_F_NO_INTERRUPT: u16 = AvailF::NO_INTERRUPT.bits().to_ne();

/// Guest page size the legacy MMIO interface expresses queue placement in.
pub const LEGACY_PAGE_SIZE: usize = 4096;

/// Bytes of one used-ring entry.
pub const USED_ELEMENT_LEN: usize = size_of::<UsedElem>();

/// Byte offsets inside the driver area.
const AVAIL_FLAGS: usize = offset_of!(Avail, flags);
/// Byte offset of the driver area's `idx` field, the count of buffers the
/// driver has made available.
pub const AVAIL_IDX: usize = offset_of!(Avail, idx);
/// Byte offset of the available ring itself, an array of 16-bit descriptor
/// head indices the driver fills in publication order.
pub const AVAIL_RING: usize = AVAIL_IDX + size_of::<u16>();

/// Byte offsets inside the device area.
const USED_FLAGS: usize = offset_of!(Used, flags);
/// Byte offset of the device area's `idx` field, the count of buffers the
/// device has returned to the driver.
pub const USED_IDX: usize = offset_of!(Used, idx);
/// Byte offset of the used ring itself, an array of [`USED_ELEMENT_LEN`]-byte
/// entries the device fills in completion order.
pub const USED_RING: usize = USED_IDX + size_of::<u16>();

/// One device-visible buffer of a descriptor chain.
#[derive(Clone, Copy)]
pub struct Buffer {
    /// First byte of the buffer in device address space.
    addr: u64,
    /// Length of the buffer in bytes.
    len: u32,
    /// Whether the device writes this buffer.
    flags: DescF,
}

impl Buffer {
    /// Describes one buffer of a chain.
    ///
    /// A zero-length or oversized buffer cannot be expressed by a descriptor, so
    /// it is refused here instead of being truncated.
    pub fn new(addr: DmaAddr, len: usize, write: bool) -> Result<Self, VirtIoError> {
        let len = u32::try_from(len).map_err(|_| VirtIoError::InvalidParam)?;
        if len == 0 || addr.as_u64().checked_add(u64::from(len - 1)).is_none() {
            return Err(VirtIoError::InvalidParam);
        }
        Ok(Self {
            addr: addr.as_u64(),
            len,
            flags: if write { DescF::WRITE } else { DescF::empty() },
        })
    }
    fn descriptor(&self, next: Option<u16>) -> Desc {
        Desc {
            addr: self.addr.into(),
            len: self.len.into(),
            flags: if next.is_some() {
                self.flags | DescF::NEXT
            } else {
                self.flags
            },
            next: next.unwrap_or(0).into(),
        }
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

/// CPU-only ownership and chain topology. Neither addresses nor lengths
/// are needed for reclaim. Never trust links read back from a DMA descriptor.
#[derive(Clone, Copy, Default)]
struct Slot {
    next: u16,
    linked: bool,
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

/// Retains exactly the two DMA words needed by an interrupt endpoint and
/// their backing allocations. No descriptor or packet access is exposed.
struct RingMemory {
    driver: ContiguousArray<u8>,
    device: Option<ContiguousArray<u8>>,
    avail_offset: usize,
    used_offset: usize,
    armed_index: AtomicU16,
}

impl RingMemory {
    fn flags(&self) -> &AtomicU16 {
        // SAFETY: allocate validates the flags word alignment and bounds.
        // The allocation is retained by self and all CPU accesses are atomic.
        unsafe {
            AtomicU16::from_ptr(
                self.driver
                    .as_ptr()
                    .as_ptr()
                    .add(self.avail_offset + AVAIL_FLAGS)
                    .cast(),
            )
        }
    }

    fn suppress(&self) {
        self.flags()
            .store(AVAIL_F_NO_INTERRUPT.to_le(), Ordering::Release);
    }
}

/// Interrupt-side view of a split ring using flag-based notifications.
/// The queue owner must arm notifications through SplitRing::set_driver_notify.
pub struct RingInterrupt(Arc<RingMemory>);

impl RingInterrupt {
    /// Whether a completion appeared since the last notification enable.
    pub fn pending(&self) -> bool {
        let memory = &self.0;
        if u16::from_le(memory.flags().load(Ordering::Acquire)) & AVAIL_F_NO_INTERRUPT != 0 {
            return false;
        }
        let region = memory.device.as_ref().unwrap_or(&memory.driver);
        // SAFETY: allocate validates the used area and its alignment for
        // both layouts. The view retains the allocation and observes the
        // same atomic used index as the queue owner.
        let index = unsafe {
            AtomicU16::from_ptr(
                region
                    .as_ptr()
                    .as_ptr()
                    .add(memory.used_offset + USED_IDX)
                    .cast(),
            )
        };
        u16::from_le(index.load(Ordering::Acquire)) != memory.armed_index.load(Ordering::Acquire)
    }

    /// Mask further notifications without borrowing the task's ring state.
    pub fn suppress(&self) {
        self.0.suppress();
    }
}

/// Split virtqueue rings of one `SIZE`-slot queue.
///
/// `SIZE` is the number of descriptors, available-ring slots and used-ring slots;
/// it must be a power of two so a ring index can be masked into the ring.
pub struct SplitRing<const SIZE: usize> {
    /// The IRQ endpoint retains these same allocations, never packet tokens.
    memory: Arc<RingMemory>,
    /// Whether this ring follows the legacy transport contract.
    legacy: bool,
    /// Base of the descriptor table inside the driver region.
    desc: *mut u8,
    /// Base of the available ring inside the driver region.
    avail: *mut u8,
    /// Base of the used ring inside the device region or the legacy combined allocation.
    used: *mut u8,
    /// Ring index mask, which is `SIZE - 1` for the accepted slot counts.
    slot_mask: u16,
    /// CPU copy of the descriptor table.
    shadow: [Slot; SIZE],
    /// Head of the free descriptor list.
    free_head: u16,
    /// Descriptors currently published to the device.
    num_used: u16,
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
    memory: Arc<RingMemory>,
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
    pub const AVAIL_RING_LEN: usize = AVAIL_RING + size_of::<u16>() * (SIZE + 1);

    /// Bytes of the device area: flags, index, one slot per descriptor, unused
    /// event.
    pub const USED_RING_LEN: usize = USED_RING + USED_ELEMENT_LEN * SIZE + size_of::<u16>();

    /// Region sizes and offsets of this slot count.
    fn layout(legacy: bool) -> RingLayout {
        RingLayout::new(
            legacy,
            Self::DESCRIPTOR_TABLE_LEN,
            Self::AVAIL_RING_LEN,
            Self::USED_RING_LEN,
        )
    }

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
    pub unsafe fn new(
        transport: &mut impl Transport,
        index: u16,
        dma: &DeviceDma,
    ) -> Result<Self, VirtIoError> {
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
        transport: &mut impl Transport,
        index: u16,
        dma: &DeviceDma,
    ) -> Result<RingRegions<SIZE>, VirtIoError> {
        // A ring addresses its slots with a `u16` index it masks with `SIZE - 1`,
        // so only a power-of-two count the wire format can index is accepted.
        if !SIZE.is_power_of_two() || SIZE > u16::MAX as usize {
            return Err(VirtIoError::InvalidParam);
        }
        if dma.info().coherency() != DmaCoherency::Coherent {
            return Err(VirtIoError::Unsupported);
        }
        if transport.queue_used(index) {
            return Err(VirtIoError::AlreadyUsed);
        }
        if transport.max_queue_size(index) < SIZE as u32 {
            return Err(VirtIoError::InvalidParam);
        }
        let layout = Self::layout(transport.requires_legacy_layout());
        let (driver, device) = allocate_rings(&layout, dma)?;

        let desc_addr = driver.dma_addr().as_u64();
        let driver_area = desc_addr
            .checked_add(layout.avail_offset as u64)
            .ok_or(VirtIoError::InvalidParam)?;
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
                    .ok_or(VirtIoError::InvalidParam)?,
            ),
        };
        if layout.legacy {
            // `queue_set` encodes this base as a page frame number in a 32-bit
            // register. Page frame zero tells the legacy interface that no queue
            // is established (a reset value), so a ring placed there is refused
            // together with an unaligned or unrepresentable base, before any
            // register is written.
            let page = LEGACY_PAGE_SIZE as u64;
            let pfn = desc_addr / page;
            if !desc_addr.is_multiple_of(page) || pfn == 0 || pfn > u32::MAX as u64 {
                return Err(VirtIoError::InvalidParam);
            }
        }

        let desc = driver.as_ptr().as_ptr();
        let avail = region_offset(desc, driver.bytes_len(), layout.avail_offset)?;
        check_alignment(desc, DESCRIPTOR_ALIGN)?;
        check_alignment(avail, size_of::<u16>())?;
        check_alignment(used_base, size_of::<u32>())?;

        Ok(RingRegions {
            index,
            memory: Arc::new(RingMemory {
                driver,
                device,
                avail_offset: layout.avail_offset,
                used_offset: layout.used_offset,
                armed_index: AtomicU16::new(0),
            }),
            desc,
            avail,
            used: used_base,
            desc_addr,
            driver_area,
            used_area,
            legacy: layout.legacy,
        })
    }

    /// Programs one queue with the regions [`Self::allocate`] produced.
    ///
    /// Every check that can fail ran in `allocate`, so the register write this
    /// performs is the last step of creating the queue.
    ///
    /// # Safety
    /// Use the transport supplied to `allocate` with the same DMA binding
    /// and configuration. Retain this ring until device access has stopped.
    pub unsafe fn program(transport: &mut impl Transport, regions: RingRegions<SIZE>) -> Self {
        transport.queue_set(
            regions.index,
            SIZE as u32,
            regions.desc_addr,
            regions.driver_area,
            regions.used_area,
        );

        // The free list starts as one chain over the complete table; publishing a
        // chain only links the descriptors it uses.
        let mut shadow = [Slot::default(); SIZE];
        for (slot, descriptor) in shadow.iter_mut().enumerate() {
            descriptor.next = ((slot + 1) % SIZE) as u16;
        }
        Self {
            memory: regions.memory,
            legacy: regions.legacy,
            desc: regions.desc,
            avail: regions.avail,
            used: regions.used,
            slot_mask: SIZE as u16 - 1,
            shadow,
            free_head: 0,
            num_used: 0,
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
    ) -> Result<u16, VirtIoError> {
        if buffers.is_empty()
            || buffers.len() > SIZE
            || !table_addr.as_u64().is_multiple_of(DESCRIPTOR_ALIGN as u64)
            || table.len() / DESCRIPTOR_SIZE < buffers.len()
        {
            return Err(VirtIoError::InvalidParam);
        }
        let mut head = Buffer::new(table_addr, buffers.len() * DESCRIPTOR_SIZE, false)?;
        head.flags = DescF::INDIRECT;
        for (i, (entry, buffer)) in table
            .as_chunks_mut::<DESCRIPTOR_SIZE>()
            .0
            .iter_mut()
            .zip(buffers)
            .enumerate()
        {
            let descriptor = buffer.descriptor((i + 1 < buffers.len()).then_some((i + 1) as u16));
            // SAFETY: each exclusive byte chunk is exactly one repr(C) VirtIO
            // descriptor. Its CPU address need not share the DMA alignment.
            unsafe {
                entry
                    .as_mut_ptr()
                    .cast::<Desc>()
                    .write_unaligned(descriptor)
            };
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
    pub unsafe fn add(&mut self, buffers: &[Buffer]) -> Result<u16, VirtIoError> {
        if buffers.is_empty() || buffers.len() > SIZE {
            return Err(VirtIoError::InvalidParam);
        }
        // A ring can never publish more descriptors than its free list holds, and
        // the free list holds exactly the slots that are not out. The rule is
        // written as a subtraction because `num_used` and one request both reach
        // the declared maximum slot count: their sum would overflow the `u16`
        // counter exactly when a full ring asks for every slot it still has.
        if buffers.len() > self.available_desc() {
            return Err(VirtIoError::QueueFull);
        }

        let head = self.free_head;
        let mut cursor = head;
        for (position, buffer) in buffers.iter().enumerate() {
            let slot = usize::from(cursor);
            let next = self.shadow[slot].next;
            let last = position + 1 == buffers.len();
            self.shadow[slot] = Slot {
                next,
                linked: !last,
                role: if position == 0 {
                    SlotRole::Head
                } else {
                    SlotRole::Continuation
                },
            };
            self.write_descriptor(slot, buffer.descriptor((!last).then_some(next)));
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
        self.used_entry().map(|entry| entry.id.to_ne())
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
    fn used_entry(&self) -> Option<UsedElem> {
        if self.used_count() == 0 {
            return None;
        }
        let slot = usize::from(self.last_used_idx & self.slot_mask);
        // SAFETY: the used area starts on a page boundary and its ring
        // is aligned for UsedElem. The bounded slot is in the retained DMA
        // region. UsedElem has two little-endian integers, no invalid values.
        Some(unsafe { ptr::read_volatile(self.used.add(USED_RING).cast::<UsedElem>().add(slot)) })
    }

    /// A block request has one expected chain and, on modern transports,
    /// a writable status byte covered by the used length.
    pub fn reclaim(&mut self, token: u16, writable: Option<u32>) -> Result<u32, VirtIoError> {
        self.reclaim_next(writable, |id| id == token)
            .map(|(_, len)| len)
    }

    /// Snapshot the used entry once. Reject a foreign head or invalid length
    /// before recycling any descriptor or advancing the consumer index.
    pub fn reclaim_next(
        &mut self,
        writable: Option<u32>,
        owned: impl FnOnce(u16) -> bool,
    ) -> Result<(u16, u32), VirtIoError> {
        let entry = self.used_entry().ok_or(VirtIoError::NotReady)?;
        let token = u16::try_from(entry.id.to_ne()).map_err(|_| VirtIoError::WrongToken)?;
        if !owned(token) {
            return Err(VirtIoError::WrongToken);
        }
        let len = entry.len.to_ne();
        if let Some(writable) = writable
            && (len == 0 || len > writable)
        {
            return Err(VirtIoError::InvalidParam);
        }
        self.check_chain(token)?;
        self.release_chain(token);
        self.last_used_idx = self.last_used_idx.wrapping_add(1);
        Ok((token, len))
    }

    /// Checks, without writing anything, that `token` is the head of one fully
    /// published chain.
    ///
    /// This is the read-only preflight that refuses an identifier the device
    /// returned for the middle or the tail of a chain: reclaiming from a
    /// continuation would leave the descriptors before it referenced by a chain
    /// that can no longer complete. The walk is bounded by `SIZE`, so a chain that
    /// loops back on itself cannot keep this call running.
    fn check_chain(&self, token: u16) -> Result<(), VirtIoError> {
        let slot = usize::from(token);
        if slot >= SIZE {
            return Err(VirtIoError::WrongToken);
        }
        let head = self.shadow[slot];
        if head.role != SlotRole::Head {
            return Err(VirtIoError::WrongToken);
        }
        let mut remaining = head.linked.then_some(head.next);
        let mut walked = 1usize;
        while let Some(index) = remaining {
            if walked == SIZE {
                return Err(VirtIoError::WrongToken);
            }
            let slot = usize::from(index);
            if slot >= SIZE {
                return Err(VirtIoError::WrongToken);
            }
            let published = self.shadow[slot];
            if published.role != SlotRole::Continuation {
                return Err(VirtIoError::WrongToken);
            }
            walked += 1;
            remaining = published.linked.then_some(published.next);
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
            remaining = published.linked.then_some(published.next);
            // The descriptor returns to the free list and its device-visible copy
            // stops naming a buffer the caller may want back.
            self.shadow[slot] = Slot {
                next: self.free_head,
                ..Default::default()
            };
            self.write_descriptor(
                slot,
                Desc {
                    addr: 0.into(),
                    len: 0.into(),
                    flags: DescF::empty(),
                    next: 0.into(),
                },
            );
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

    /// Asks the device to suppress, or to resume, used-buffer notifications.
    ///
    /// VirtIO 1.2 section 2.6.13: while the available-ring flag is set the
    /// device must not send a notification for this queue. The flag is the
    /// only defined bit without EVENT_IDX. Both contexts access it atomically.
    pub fn set_driver_notify(&self, enabled: bool) {
        if enabled {
            self.memory
                .armed_index
                .store(self.last_used_idx, Ordering::Release);
            self.memory.flags().store(0, Ordering::Release);
        } else {
            self.memory.suppress();
        }
    }

    /// Share just the interrupt words and their lifetime with an IRQ endpoint.
    pub fn interrupt(&self) -> RingInterrupt {
        RingInterrupt(self.memory.clone())
    }

    /// Orders the published available index before the notification write.
    ///
    /// The notification is a memory-mapped register write, so the ring update has
    /// to reach memory first. VirtIO 1.2 section 2.6.13 states that barrier as a
    /// memory-to-device one, which only a full barrier provides.
    pub fn order_before_notify(&self) {
        mb();
    }

    /// Index of the next used-ring entry the device published.
    fn used_index(&self) -> u16 {
        let index = unsafe {
            AtomicU16::from_ptr(self.used.add(USED_IDX).cast::<u16>()).load(Ordering::Acquire)
        };
        u16::from_le(index)
    }

    /// Stores one descriptor in the device-visible table.
    fn write_descriptor(&self, slot: usize, descriptor: Desc) {
        // SAFETY: the table is 16-byte aligned, and slot is a checked
        // free-list index or belongs to a validated, completed chain.
        // Desc is the split-ring wire layout with explicit little endianness.
        // The publication barrier precedes the available-index update.
        unsafe { ptr::write_volatile(self.desc.cast::<Desc>().add(slot), descriptor) };
    }
}

/// Allocates the ring regions the layout needs from one DMA capability.
fn allocate_rings(
    layout: &RingLayout,
    dma: &DeviceDma,
) -> Result<(ContiguousArray<u8>, Option<ContiguousArray<u8>>), VirtIoError> {
    if layout.legacy {
        // One contiguous region, page aligned because the legacy interface
        // publishes it as a page frame number.
        let region = dma
            .contiguous_array_zero_with_align(
                layout.legacy_len(),
                LEGACY_PAGE_SIZE,
                DmaDirection::Bidirectional,
            )
            .map_err(|_| VirtIoError::DmaError)?;
        return Ok((region, None));
    }
    let driver = dma
        .contiguous_array_zero_with_align(
            layout.driver_len,
            DESCRIPTOR_ALIGN,
            DmaDirection::ToDevice,
        )
        .map_err(|_| VirtIoError::DmaError)?;
    let device = dma
        .contiguous_array_zero_with_align(
            layout.used_len,
            size_of::<u32>(),
            DmaDirection::FromDevice,
        )
        .map_err(|_| VirtIoError::DmaError)?;
    Ok((driver, Some(device)))
}

/// Returns the byte at `offset` of the `len`-byte region starting at `base`.
fn region_offset(base: *mut u8, len: usize, offset: usize) -> Result<*mut u8, VirtIoError> {
    if offset >= len {
        return Err(VirtIoError::InvalidParam);
    }
    // SAFETY: the caller passes the base and length of one region it owns, and
    // `offset` stays inside that region, so the result still points at a byte of
    // the same allocation.
    Ok(unsafe { base.add(offset) })
}

/// Rejects a base address the split format cannot express for `align`.
fn check_alignment(base: *mut u8, align: usize) -> Result<(), VirtIoError> {
    if (base as usize).is_multiple_of(align) {
        Ok(())
    } else {
        Err(VirtIoError::InvalidParam)
    }
}
