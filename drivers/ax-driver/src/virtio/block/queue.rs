//! Split virtqueue whose rings live in instance DMA allocations.
//!
//! The queue implements the split-virtqueue format of VirtIO 1.2 section 2.6.
//! Modern transports get the two-region layout (descriptor table and driver area
//! in one allocation, device area in another); legacy transports get the single
//! contiguous region of section 2.6.2 whose page frame number the MMIO interface
//! carries.
//!
//! Every ring byte the device reaches is part of an allocation made through the
//! [`DeviceDma`] a probe bound for this controller. Device addresses therefore
//! come from the allocation that owns the buffer, and no global HAL translation
//! of a CPU pointer takes part.
//!
//! The queue carries one request at a time, so the used-ring index it accepts
//! must advance by exactly one entry. Anything else — a missing entry, a larger
//! jump, an unrelated chain identifier or an impossible used length — is reported
//! as a protocol fault and never retires a request, which leaves the runtime to
//! stop and re-initialize the device through a real reset.

use core::{
    mem::size_of,
    ptr,
    sync::atomic::{AtomicU16, Ordering},
};

use dma_api::{ContiguousArray, DeviceDma, DmaAddr, DmaCoherency, DmaDirection};
use mbarrier::mb;
use virtio_drivers::{Error as VirtIoError, transport::Transport};

/// Descriptors, available-ring slots and used-ring slots of this queue.
pub(super) const QUEUE_SIZE: usize = 16;

/// Slot mask shared by the available and used rings.
const QUEUE_MASK: u16 = QUEUE_SIZE as u16 - 1;

/// Fixed size of one split-virtqueue descriptor.
const DESCRIPTOR_SIZE: usize = 16;

/// Alignment the split format requires for the descriptor table.
const DESCRIPTOR_ALIGN: usize = 16;

/// Byte offsets and widths inside one descriptor entry, all little-endian.
const DESC_ADDR: usize = 0;
const DESC_LEN: usize = 8;
const DESC_FLAGS: usize = 12;
const DESC_NEXT: usize = 14;

/// The chain continues in the entry named by the `next` field.
const DESC_F_NEXT: u16 = 1;

/// The device writes the buffer this descriptor names.
const DESC_F_WRITE: u16 = 2;

/// Device flag asking the driver to stop sending used-buffer notifications.
const USED_F_NO_NOTIFY: u16 = 1;

/// Guest page size the legacy MMIO interface expresses queue placement in.
const LEGACY_PAGE_SIZE: usize = 4096;

/// Bytes of the complete descriptor table.
const DESCRIPTOR_TABLE_LEN: usize = DESCRIPTOR_SIZE * QUEUE_SIZE;

/// Bytes of the driver area: flags, index, one slot per descriptor, unused event.
const AVAIL_RING_LEN: usize = 2 + 2 + 2 * QUEUE_SIZE + 2;

/// Bytes of one used-ring entry.
const USED_ELEMENT_LEN: usize = 8;

/// Bytes of the device area: flags, index, one slot per descriptor, unused event.
const USED_RING_LEN: usize = 2 + 2 + USED_ELEMENT_LEN * QUEUE_SIZE + 2;

/// Byte offsets inside the driver area.
const AVAIL_IDX: usize = 2;
const AVAIL_RING: usize = 4;

/// Byte offsets inside the device area.
const USED_FLAGS: usize = 0;
const USED_IDX: usize = 2;
const USED_RING: usize = 4;

const _: () = assert!(QUEUE_SIZE.is_power_of_two() && QUEUE_SIZE <= u16::MAX as usize);
const _: () = assert!(DESCRIPTOR_TABLE_LEN == 256);
const _: () = assert!(AVAIL_RING_LEN == 38);
const _: () = assert!(USED_RING_LEN == 134);

/// One device-visible buffer of a descriptor chain.
#[derive(Clone, Copy)]
pub(super) struct Buffer {
    /// First byte of the buffer in device address space.
    addr: u64,
    /// Length of the buffer in bytes.
    len: u32,
    /// Whether the device writes this buffer.
    write: bool,
}

impl Buffer {
    /// Describes one buffer of a chain.
    ///
    /// A zero-length or oversized buffer cannot be expressed by a descriptor,
    /// so it is refused here instead of being truncated.
    pub(super) fn new(addr: DmaAddr, len: usize, write: bool) -> Result<Self, VirtIoError> {
        let len = u32::try_from(len).map_err(|_| VirtIoError::InvalidParam)?;
        if len == 0 {
            return Err(VirtIoError::InvalidParam);
        }
        Ok(Self {
            addr: addr.as_u64(),
            len,
            write,
        })
    }
}

/// One descriptor as this queue tracks it.
///
/// The shadow copy stays in CPU memory: values read back from the descriptor
/// table belong to the device and are never trusted.
#[derive(Clone, Copy, Default)]
struct Descriptor {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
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
    fn new(legacy: bool) -> Self {
        let driver_len = page_align(DESCRIPTOR_TABLE_LEN + AVAIL_RING_LEN);
        let used_len = page_align(USED_RING_LEN);
        Self {
            legacy,
            driver_len,
            avail_offset: DESCRIPTOR_TABLE_LEN,
            // The legacy interface carries one page frame number for the whole
            // queue, so the device area follows the driver area in the same
            // contiguous region on the next page boundary.
            used_offset: if legacy { driver_len } else { 0 },
            used_len,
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

/// State of the used ring relative to the single request this queue may own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UsedState {
    /// The device has not published an entry.
    Empty,
    /// Exactly one entry was published, which is the only count one outstanding
    /// request can produce.
    Ready,
    /// The device published more entries than this queue ever submitted.
    Violated,
}

/// The single request queue of one virtio-blk controller.
pub(super) struct SplitQueue {
    /// Owner of the descriptor table and driver area allocation.
    ///
    /// Only the pointers below read this memory; the field itself exists so the
    /// allocation lives exactly as long as the queue that publishes it.
    _driver: ContiguousArray<u8>,
    /// Owner of the device area allocation of a modern queue.
    _device: Option<ContiguousArray<u8>>,
    /// Whether this queue follows the legacy transport contract, whose block
    /// interface tells drivers to ignore the reported used length.
    legacy: bool,
    /// Base of the descriptor table inside `driver`.
    desc: *mut u8,
    /// Base of the available ring inside `driver`.
    avail: *mut u8,
    /// Base of the used ring inside `device` or, for a legacy queue, `driver`.
    used: *mut u8,
    /// CPU copy of the descriptor table.
    shadow: [Descriptor; QUEUE_SIZE],
    /// Head of the free descriptor list.
    free_head: u16,
    /// Descriptors currently published to the device.
    num_used: u16,
    /// Available-ring slot the next chain is published in.
    avail_idx: u16,
    /// Used-ring entry this queue has not consumed yet.
    last_used_idx: u16,
}

// SAFETY: every pointer in this queue points into the DMA allocations the queue
// owns, and the allocations move with the queue: their CPU addresses stay stable
// because they are separate heap extents, not storage inside the moved value.
// The device reaches the same bytes through the device addresses recorded in the
// rings, which this structure never rewrites on move.
unsafe impl Send for SplitQueue {}

impl SplitQueue {
    /// Allocates the rings and programs the device with their addresses.
    ///
    /// The queue is created once per controller: the transport has finished
    /// feature negotiation, so the layout choice it reports is final. Only a
    /// coherent requester is accepted, because the rings and every request
    /// backing are cacheable allocations whose ownership transitions carry no
    /// cache maintenance.
    pub(super) fn new(
        transport: &mut impl Transport,
        index: u16,
        dma: &DeviceDma,
    ) -> Result<Self, VirtIoError> {
        if dma.info().coherency() != DmaCoherency::Coherent {
            return Err(VirtIoError::Unsupported);
        }
        if transport.queue_used(index) {
            return Err(VirtIoError::AlreadyUsed);
        }
        if transport.max_queue_size(index) < QUEUE_SIZE as u32 {
            return Err(VirtIoError::InvalidParam);
        }
        let layout = RingLayout::new(transport.requires_legacy_layout());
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

        transport.queue_set(index, QUEUE_SIZE as u32, desc_addr, driver_area, used_area);

        // The free list starts as one chain over the complete table; publishing a
        // chain only links the descriptors it uses.
        let mut shadow = [Descriptor::default(); QUEUE_SIZE];
        for (slot, descriptor) in shadow.iter_mut().enumerate() {
            descriptor.next = ((slot + 1) % QUEUE_SIZE) as u16;
        }
        Ok(Self {
            _driver: driver,
            _device: device,
            legacy: layout.legacy,
            desc,
            avail,
            used: used_base,
            shadow,
            free_head: 0,
            num_used: 0,
            avail_idx: 0,
            last_used_idx: 0,
        })
    }

    /// Number of descriptors that can still be published.
    pub(super) fn available_desc(&self) -> usize {
        QUEUE_SIZE - usize::from(self.num_used)
    }

    /// Whether this queue follows the legacy transport contract.
    pub(super) fn legacy(&self) -> bool {
        self.legacy
    }

    /// Byte address of the descriptor table, for a test that plays the device.
    #[cfg(test)]
    pub(super) fn descriptor_table(&self) -> *mut u8 {
        self.desc
    }

    /// Byte address of the driver area, for a test that plays the device.
    #[cfg(test)]
    pub(super) fn driver_area(&self) -> *mut u8 {
        self.avail
    }

    /// Byte address of the device area, for a test that plays the device.
    #[cfg(test)]
    pub(super) fn device_area(&self) -> *mut u8 {
        self.used
    }

    /// Publishes one descriptor chain and returns its token.
    ///
    /// # Safety
    ///
    /// The caller keeps every buffer named by `buffers` owned and untouched
    /// until [`Self::pop_used`] returns the token this call reports. Each buffer
    /// is a device-visible range of an allocation made through the capability
    /// that created this queue.
    pub(super) unsafe fn add(&mut self, buffers: &[Buffer]) -> Result<u16, VirtIoError> {
        if buffers.is_empty() || buffers.len() > QUEUE_SIZE {
            return Err(VirtIoError::InvalidParam);
        }
        let needed = buffers.len() as u16;
        if self.num_used + needed > QUEUE_SIZE as u16 {
            return Err(VirtIoError::QueueFull);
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
                flags: if buffer.write { DESC_F_WRITE } else { 0 }
                    | if last { 0 } else { DESC_F_NEXT },
                next: if last { 0 } else { next },
            };
            self.shadow[slot] = descriptor;
            // A descriptor is stored before the available index that publishes the
            // chain, so the device never observes a half-written entry.
            self.write_descriptor(slot, descriptor);
            cursor = next;
            self.num_used += 1;
        }
        self.free_head = cursor;

        let slot = usize::from(self.avail_idx & QUEUE_MASK);
        // SAFETY: the slot address lies inside the driver area this queue owns,
        // and it is aligned for a `u16` ring entry.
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

    /// Whether the device published a used-ring entry this queue has not read.
    pub(super) fn used_state(&self) -> UsedState {
        match self.used_index().wrapping_sub(self.last_used_idx) {
            0 => UsedState::Empty,
            1 => UsedState::Ready,
            // One outstanding request can only ever produce one entry, so a
            // larger jump means the used ring was advanced by something this
            // queue did not submit.
            _ => UsedState::Violated,
        }
    }

    /// Whether the device asked to be notified about the published chain.
    pub(super) fn should_notify(&self) -> bool {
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

    /// Orders the published available index before the notification write.
    ///
    /// The notification is a memory-mapped register write, so the ring update
    /// has to reach memory first. VirtIO 1.2 section 2.6.13 states that barrier
    /// as a memory-to-device one, which only a full barrier provides.
    pub(super) fn order_before_notify(&self) {
        mb();
    }

    /// Reclaims the chain the device returned under `token`.
    ///
    /// `writable` is the number of bytes the device may write into this chain's
    /// writable buffers, or `None` for a legacy transport whose reported length
    /// carries no contract and is therefore ignored.
    ///
    /// Returns the number of bytes the device reported, or
    /// [`VirtIoError::NotReady`] when the used ring holds no entry yet. A jump
    /// larger than one entry, an unrelated identifier or — where a length is
    /// binding — a zero or oversized length is a protocol fault: the request is
    /// not retired and the used entry stays unread.
    pub(super) fn pop_used(
        &mut self,
        token: u16,
        writable: Option<u32>,
    ) -> Result<u32, VirtIoError> {
        if self.used_state() != UsedState::Ready {
            return Err(VirtIoError::NotReady);
        }
        let slot = usize::from(self.last_used_idx & QUEUE_MASK);
        // SAFETY: the used-ring entry is inside the device area this queue owns,
        // and `slot` is a valid ring slot.
        let element = unsafe { self.used.add(USED_RING + slot * USED_ELEMENT_LEN) };
        let id = unsafe { u32::from_le(ptr::read_volatile(element.cast::<u32>())) };
        let len = unsafe { u32::from_le(ptr::read_volatile(element.add(4).cast::<u32>())) };
        // The device may only return a chain this queue published. A different
        // identifier means the used entry cannot be attributed to the pending
        // request, so nothing here is retired and the ring state is kept.
        if u16::try_from(id).ok() != Some(token) {
            return Err(VirtIoError::WrongToken);
        }
        // A modern device reports how much of the writable part it wrote, so the
        // status byte has to be inside that report and the report cannot exceed
        // the chain. A legacy device reports a value drivers must ignore, so this
        // check applies only when the caller passes a binding bound.
        if let Some(writable) = writable
            && (len == 0 || len > writable)
        {
            return Err(VirtIoError::InvalidParam);
        }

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
        self.last_used_idx = self.last_used_idx.wrapping_add(1);
        Ok(len)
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
        // SAFETY: every slot of the descriptor table lies inside the driver
        // region this queue owns, and one entry never crosses its end.
        let base = unsafe { self.desc.add(slot * DESCRIPTOR_SIZE) };
        // SAFETY: `slot` is inside the descriptor table this queue owns, and the
        // four fields cover exactly one 16-byte entry at their documented
        // offsets. Volatile writes keep the compiler from merging or dropping
        // stores the device has to observe, and every field is stored in
        // little-endian order as the split format requires.
        unsafe {
            ptr::write_volatile(base.add(DESC_ADDR).cast::<u64>(), descriptor.addr.to_le());
            ptr::write_volatile(base.add(DESC_LEN).cast::<u32>(), descriptor.len.to_le());
            ptr::write_volatile(base.add(DESC_FLAGS).cast::<u16>(), descriptor.flags.to_le());
            ptr::write_volatile(base.add(DESC_NEXT).cast::<u16>(), descriptor.next.to_le());
        }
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

#[cfg(test)]
mod tests {
    use core::ptr;

    use dma_api::ContiguousBox;

    use super::{
        super::test_support::{FakeTransport, non_coherent_dma, test_dma, zero_window_dma},
        *,
    };

    /// Bytes the device may write into the two-descriptor test chain.
    const TEST_WRITABLE: u32 = 1;

    fn read_u16(base: u64, offset: usize) -> u16 {
        // SAFETY: the caller passes a byte inside a live ring allocation this
        // test owns, at an offset that keeps the access aligned.
        u16::from_le(unsafe { ptr::read_volatile((base as *mut u8).add(offset).cast::<u16>()) })
    }

    fn read_u32(base: u64, offset: usize) -> u32 {
        // SAFETY: as above.
        u32::from_le(unsafe { ptr::read_volatile((base as *mut u8).add(offset).cast::<u32>()) })
    }

    fn read_u64(base: u64, offset: usize) -> u64 {
        // SAFETY: as above.
        u64::from_le(unsafe { ptr::read_volatile((base as *mut u8).add(offset).cast::<u64>()) })
    }

    fn write_u16(base: u64, offset: usize, value: u16) {
        // SAFETY: the caller passes a byte inside a live ring allocation this
        // test owns, at an offset that keeps the access aligned.
        unsafe { ptr::write_volatile((base as *mut u8).add(offset).cast::<u16>(), value.to_le()) };
    }

    fn write_u32(base: u64, offset: usize, value: u32) {
        // SAFETY: as above.
        unsafe { ptr::write_volatile((base as *mut u8).add(offset).cast::<u32>(), value.to_le()) };
    }

    #[test]
    fn split_ring_sizes_match_the_standard() {
        assert_eq!(DESCRIPTOR_TABLE_LEN, 16 * QUEUE_SIZE);
        assert_eq!(AVAIL_RING_LEN, 2 * (3 + QUEUE_SIZE));
        assert_eq!(USED_RING_LEN, 2 * 3 + USED_ELEMENT_LEN * QUEUE_SIZE);
    }

    #[test]
    fn legacy_layout_places_both_areas_on_page_boundaries() {
        let layout = RingLayout::new(true);

        assert_eq!(layout.avail_offset, DESCRIPTOR_TABLE_LEN);
        assert_eq!(layout.driver_len, 4096);
        assert_eq!(layout.used_offset, 4096);
        assert_eq!(layout.used_len, 4096);
        assert_eq!(layout.legacy_len(), 8192);
        // The legacy MMIO transport asserts these two distances from the
        // descriptor base before it programs the page frame number.
        assert_eq!(layout.avail_offset, DESCRIPTOR_SIZE * QUEUE_SIZE);
        assert_eq!(
            layout.used_offset,
            page_align(DESCRIPTOR_SIZE * QUEUE_SIZE + 2 * (QUEUE_SIZE + 3))
        );
    }

    #[test]
    fn modern_layout_separates_the_driver_and_device_areas() {
        let layout = RingLayout::new(false);

        assert_eq!(layout.avail_offset, DESCRIPTOR_TABLE_LEN);
        assert_eq!(layout.driver_len, 4096);
        assert_eq!(layout.used_offset, 0);
        assert_eq!(layout.used_len, 4096);
        assert!(layout.avail_offset + AVAIL_RING_LEN <= layout.driver_len);
        assert!(USED_RING_LEN <= layout.used_len);
    }

    #[test]
    fn queue_refuses_a_non_coherent_requester() {
        let dma = non_coherent_dma();
        let mut transport = FakeTransport::new(false);

        assert_eq!(
            SplitQueue::new(&mut transport, 0, &dma).err(),
            Some(VirtIoError::Unsupported)
        );
        // Nothing was programmed into the device.
        assert_eq!(transport.descriptors, 0);
    }

    #[test]
    fn legacy_queue_refuses_page_frame_zero_before_writing_registers() {
        let dma = zero_window_dma();
        let mut transport = FakeTransport::new(true);

        assert_eq!(
            SplitQueue::new(&mut transport, 0, &dma).err(),
            Some(VirtIoError::InvalidParam)
        );
        // Page frame zero means "no queue" to the legacy interface, so the
        // transport must not have been told about this ring.
        assert_eq!(transport.descriptors, 0);
        assert_eq!(transport.driver_area, 0);
        assert_eq!(transport.device_area, 0);
    }

    /// Backing kept alive for as long as the device may hold the chain.
    struct HeldChain {
        _header: ContiguousBox<[u8; 16]>,
        _response: ContiguousBox<u8>,
    }

    /// Publishes one two-descriptor chain and returns its token.
    fn add_chain(queue: &mut SplitQueue, dma: &DeviceDma) -> (HeldChain, u16, u64) {
        let header = dma
            .contiguous_box_zero::<[u8; 16]>(DmaDirection::ToDevice)
            .expect("header backing");
        let response = dma
            .contiguous_box_zero::<u8>(DmaDirection::FromDevice)
            .expect("response backing");
        // The test backend reports device addresses of its own reserved window,
        // never the CPU pointer of the allocation, so a descriptor that carried a
        // CPU address would be visible below.
        assert_ne!(header.dma_addr().as_u64(), header.as_ptr().as_ptr() as u64);
        assert_ne!(
            response.dma_addr().as_u64(),
            response.as_ptr().as_ptr() as u64
        );
        let header_addr = header.dma_addr().as_u64();
        let buffers = [
            Buffer::new(header.dma_addr(), 16, false).expect("header buffer"),
            Buffer::new(response.dma_addr(), 1, true).expect("response buffer"),
        ];
        // SAFETY: the returned backing keeps both buffers owned until the chain is
        // reclaimed, which every caller below does through `pop_used`.
        let token = unsafe { queue.add(&buffers) }.expect("chain publishes");
        (
            HeldChain {
                _header: header,
                _response: response,
            },
            token,
            header_addr,
        )
    }

    /// Creates one queue and checks the placement its transport was programmed with.
    fn test_queue(legacy: bool) -> SplitQueue {
        let dma = test_dma();
        let mut transport = FakeTransport::new(legacy);
        let queue = SplitQueue::new(&mut transport, 0, &dma).expect("rings are allocated");
        assert_eq!(queue.legacy(), legacy);

        // Both interfaces place the driver area directly after the descriptor
        // table. The legacy one publishes a single page frame number, so the
        // device area keeps the next page boundary of that same region, while the
        // modern one owns a separate device area allocation.
        assert_eq!(
            transport.driver_area - transport.descriptors,
            DESCRIPTOR_TABLE_LEN as u64
        );
        if legacy {
            assert!(
                transport
                    .descriptors
                    .is_multiple_of(LEGACY_PAGE_SIZE as u64)
            );
            assert_eq!(
                transport.device_area - transport.descriptors,
                LEGACY_PAGE_SIZE as u64
            );
        } else {
            assert!(transport.device_area.is_multiple_of(4));
            // SAFETY: the driver region spans one page, so this address stays
            // inside the allocation this queue owns.
            let driver_end = unsafe { queue.descriptor_table().add(LEGACY_PAGE_SIZE) };
            assert_ne!(queue.device_area(), driver_end);
        }
        queue
    }

    /// Checks the descriptors and the available ring of the first published chain.
    fn check_publication(queue: &SplitQueue, token: u16, header_addr: u64) {
        let desc = queue.descriptor_table() as u64;
        let avail = queue.driver_area() as u64;
        assert_eq!(read_u64(desc, DESC_ADDR), header_addr);
        assert_eq!(read_u32(desc, DESC_LEN), 16);
        assert_eq!(read_u16(desc, DESC_FLAGS), DESC_F_NEXT);
        let second = desc + DESCRIPTOR_SIZE as u64;
        assert_eq!(read_u16(second, DESC_FLAGS), DESC_F_WRITE);
        assert_eq!(read_u16(avail, AVAIL_IDX), 1);
        assert_eq!(read_u16(avail, AVAIL_RING), token);
    }

    #[test]
    fn modern_queue_reclaims_only_a_complete_matching_entry() {
        let dma = test_dma();
        let mut queue = test_queue(false);
        let (_chain, token, header_addr) = add_chain(&mut queue, &dma);
        check_publication(&queue, token, header_addr);
        assert_eq!(queue.available_desc(), QUEUE_SIZE - 2);

        // No entry yet: the request stays pending and nothing is reported.
        assert_eq!(queue.used_state(), UsedState::Empty);
        assert_eq!(
            queue.pop_used(token, Some(TEST_WRITABLE)),
            Err(VirtIoError::NotReady)
        );

        // A used entry naming another chain cannot retire this request.
        let used = queue.device_area() as u64;
        write_u32(used, USED_RING, u32::from(token) + 1);
        write_u32(used, USED_RING + 4, TEST_WRITABLE);
        write_u16(used, USED_IDX, 1);
        assert_eq!(queue.used_state(), UsedState::Ready);
        assert_eq!(
            queue.pop_used(token, Some(TEST_WRITABLE)),
            Err(VirtIoError::WrongToken)
        );
        assert_eq!(queue.available_desc(), QUEUE_SIZE - 2);

        // A modern report that leaves the status byte uncovered, or one larger
        // than the chain, cannot describe this request.
        write_u32(used, USED_RING, u32::from(token));
        for length in [0, TEST_WRITABLE + 1] {
            write_u32(used, USED_RING + 4, length);
            assert_eq!(
                queue.pop_used(token, Some(TEST_WRITABLE)),
                Err(VirtIoError::InvalidParam)
            );
            assert_eq!(queue.available_desc(), QUEUE_SIZE - 2);
        }

        // Two published entries cannot come from one outstanding request, so the
        // queue reports a violation instead of consuming either of them.
        write_u32(used, USED_RING + 4, TEST_WRITABLE);
        write_u16(used, USED_IDX, 2);
        assert_eq!(queue.used_state(), UsedState::Violated);
        assert_eq!(
            queue.pop_used(token, Some(TEST_WRITABLE)),
            Err(VirtIoError::NotReady)
        );
        assert_eq!(queue.available_desc(), QUEUE_SIZE - 2);

        // The published identifier with a length that covers the chain retires it.
        write_u16(used, USED_IDX, 1);
        assert_eq!(
            queue.pop_used(token, Some(TEST_WRITABLE)),
            Ok(TEST_WRITABLE)
        );
        assert_eq!(queue.available_desc(), QUEUE_SIZE);
        assert_eq!(queue.used_state(), UsedState::Empty);
    }

    #[test]
    fn legacy_queue_ignores_the_reported_used_length() {
        let dma = test_dma();
        let mut queue = test_queue(true);
        let used = queue.device_area() as u64;

        // The legacy block interface tells drivers to ignore the reported length,
        // so a zero length still retires the chain the device returned.
        let (chain, token, header_addr) = add_chain(&mut queue, &dma);
        check_publication(&queue, token, header_addr);
        let first = USED_RING;
        write_u32(used, first, u32::from(token));
        write_u32(used, first + 4, 0);
        write_u16(used, USED_IDX, 1);
        assert_eq!(queue.used_state(), UsedState::Ready);
        assert_eq!(queue.pop_used(token, None), Ok(0));
        assert_eq!(queue.available_desc(), QUEUE_SIZE);
        // The chain is reclaimed, so its backing may go away again.
        drop(chain);

        // An unrelated identifier is refused whatever the length says, and an
        // oversized length is ignored once the identifier matches.
        let (_chain, token, _header_addr) = add_chain(&mut queue, &dma);
        let second = USED_RING + USED_ELEMENT_LEN;
        write_u32(used, second, u32::from(token) + 1);
        write_u32(used, second + 4, u32::MAX);
        write_u16(used, USED_IDX, 2);
        assert_eq!(queue.pop_used(token, None), Err(VirtIoError::WrongToken));
        write_u32(used, second, u32::from(token));
        assert_eq!(queue.pop_used(token, None), Ok(u32::MAX));
        assert_eq!(queue.available_desc(), QUEUE_SIZE);
    }
}
