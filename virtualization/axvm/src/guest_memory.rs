//! Revision-bound guest copies and explicit backing ownership.

use std::{
    alloc::Layout,
    sync::{Arc, Mutex},
    vec::Vec,
};

use axdevice_base::{DeviceError, DeviceResult, GuestMemoryAccess};
use axvm_types::{GuestPhysAddr, HostPhysAddr, HostVirtAddr, MappingFlags};

use crate::{AxVmError, AxVmResult, RunId, sync::MutexExt};

/// The translation revision installed for one run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryRevision {
    pub(crate) run: RunId,
    pub(crate) sequence: u64,
}

/// A validated half-open guest range.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GuestRange {
    pub(crate) start: GuestPhysAddr,
    pub(crate) length: usize,
}

impl GuestRange {
    pub fn new(start: GuestPhysAddr, length: usize) -> AxVmResult<Self> {
        if length == 0 || start.as_usize().checked_add(length).is_none() {
            return Err(AxVmError::invalid_config("invalid guest mapping range"));
        }
        Ok(Self { start, length })
    }
}

impl GuestRange {
    /// Returns the guest physical start of the validated range.
    pub const fn start(self) -> GuestPhysAddr {
        self.start
    }
    /// Returns the byte length of the validated range.
    pub const fn length(self) -> usize {
        self.length
    }
}

impl MemoryRevision {
    /// Returns the execution period whose mappings this revision identifies.
    pub const fn run(self) -> RunId {
        self.run
    }
    /// Returns the monotonically increasing mapping revision in that run.
    pub const fn sequence(self) -> u64 {
        self.sequence
    }
}

/// Retains either an allocation or a host resource's existing lifetime owner.
pub(crate) struct MemoryBacking {
    virtual_start: usize,
    length: usize,
    allocation: Option<Layout>,
    _reservation: Option<Arc<dyn Send + Sync>>,
}

impl MemoryBacking {
    pub(crate) fn allocate(layout: Layout) -> AxVmResult<Arc<Self>> {
        if layout.size() == 0 {
            return Err(AxVmError::invalid_config("empty guest backing allocation"));
        }
        // SAFETY: the nonzero layout is retained unchanged until the final
        // backing lease is dropped. A null allocation is never published.
        let address = unsafe { std::alloc::alloc_zeroed(layout) };
        if address.is_null() {
            return Err(AxVmError::OutOfMemory {
                operation: "allocate guest backing",
            });
        }
        // Zeroing also leaves host cache lines outside the loaded image.
        // A guest can write its early heap with translation and caches off,
        // so release every byte before any guest can access this backing.
        crate::arch::current::make_guest_memory_visible((address as usize).into(), layout.size());
        Ok(Arc::new(Self {
            virtual_start: address as usize,
            length: layout.size(),
            allocation: Some(layout),
            _reservation: None,
        }))
    }

    /// Retains a mapping authorized by an existing host-resource owner.
    ///
    /// # Safety
    ///
    /// `owner` must preserve a RAM mapping of `length` bytes at `address`,
    /// including CPU access permission, until its final strong reference ends.
    /// This constructor must not be used for MMIO or an unreserved host page.
    pub(crate) unsafe fn reserved(
        address: HostVirtAddr,
        length: usize,
        owner: Arc<dyn Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            virtual_start: address.as_usize(),
            length,
            allocation: None,
            _reservation: Some(owner),
        })
    }

    pub(crate) fn address(&self) -> HostVirtAddr {
        self.virtual_start.into()
    }
}

impl Drop for MemoryBacking {
    fn drop(&mut self) {
        if let Some(layout) = self.allocation {
            // SAFETY: this is the final backing owner. Mapping retirement and
            // access leases retain strong references through their last use.
            unsafe { std::alloc::dealloc(self.virtual_start as *mut u8, layout) };
        }
    }
}

/// A mapping and the ownership needed to keep its physical backing valid.
#[derive(Clone)]
pub struct MappingLease {
    pub(crate) range: GuestRange,
    pub(crate) host: HostPhysAddr,
    pub(crate) flags: MappingFlags,
    backing: Arc<MemoryBacking>,
    backing_offset: usize,
}

impl MappingLease {
    /// Allocates page-aligned RAM retained until the mapping and all accesses retire.
    ///
    /// This task-context constructor rejects unaligned ranges and device memory.
    pub fn allocate(range: GuestRange, flags: MappingFlags) -> AxVmResult<Self> {
        let page_size = ax_memory_addr::PAGE_SIZE_4K;
        if !range.start.as_usize().is_multiple_of(page_size)
            || !range.length.is_multiple_of(page_size)
            || flags.contains(MappingFlags::DEVICE)
        {
            return Err(AxVmError::invalid_input(
                "allocate guest mapping",
                "RAM range must be page-aligned",
            ));
        }
        let layout = Layout::from_size_align(range.length, page_size).map_err(|_| {
            AxVmError::invalid_input("allocate guest mapping", "invalid RAM allocation layout")
        })?;
        let backing = MemoryBacking::allocate(layout)?;
        let host = crate::host::paging::virt_to_phys(backing.address());
        Self::new(range, host, flags, backing, 0)
    }

    pub(crate) fn new(
        range: GuestRange,
        host: HostPhysAddr,
        flags: MappingFlags,
        backing: Arc<MemoryBacking>,
        backing_offset: usize,
    ) -> AxVmResult<Self> {
        if backing_offset
            .checked_add(range.length)
            .is_none_or(|end| end > backing.length)
            || host.as_usize().checked_add(range.length).is_none()
            || flags.contains(MappingFlags::DEVICE)
            || crate::host::paging::virt_to_phys(backing.address() + backing_offset) != host
        {
            return Err(AxVmError::invalid_config(
                "mapping exceeds its RAM backing lease",
            ));
        }
        Ok(Self {
            range,
            host,
            flags,
            backing,
            backing_offset,
        })
    }

    pub(crate) fn subrange(&self, range: GuestRange) -> AxVmResult<Self> {
        let offset = range
            .start
            .as_usize()
            .checked_sub(self.range.start.as_usize())
            .ok_or_else(|| AxVmError::invalid_config("mapping subrange starts before backing"))?;
        if offset
            .checked_add(range.length)
            .is_none_or(|end| end > self.range.length)
        {
            return Err(AxVmError::invalid_config(
                "mapping subrange exceeds backing",
            ));
        }
        Self::new(
            range,
            self.host + offset,
            self.flags,
            self.backing.clone(),
            self.backing_offset + offset,
        )
    }
}

/// A control-owner transaction that installs RAM or retires a guest range.
pub enum MemoryUpdate {
    /// Installs a mapping with an owned RAM lifetime lease.
    Map(MappingLease),
    /// Removes a range after access and architecture translation retirement.
    Unmap(GuestRange),
}

struct MemorySnapshot {
    revision: MemoryRevision,
    mappings: Vec<MappingLease>,
}

/// Immutable RAM view prepared before hardware binding for instruction decode.
///
/// This view owns its backing leases. It has no publication mutex or callback;
/// the control owner replaces it only after the corresponding vCPU parks.
pub(crate) struct DecodeMemory {
    #[cfg(any(test, target_arch = "x86_64"))]
    mappings: Vec<MappingLease>,
}

impl DecodeMemory {
    pub(crate) fn new(_mappings: Vec<MappingLease>) -> Self {
        Self {
            #[cfg(any(test, target_arch = "x86_64"))]
            mappings: _mappings,
        }
    }

    #[cfg(any(test, target_arch = "x86_64"))]
    pub(crate) fn read_byte(&self, address: GuestPhysAddr) -> DeviceResult<u8> {
        let current = address.as_usize();
        let mapping = self
            .mappings
            .iter()
            .find(|mapping| {
                current >= mapping.range.start.as_usize()
                    && current - mapping.range.start.as_usize() < mapping.range.length
            })
            .ok_or(DeviceError::NotFound)?;
        if !mapping.flags.contains(MappingFlags::READ) {
            return Err(DeviceError::WriteOnly);
        }
        let offset = current - mapping.range.start.as_usize();
        let pointer =
            (mapping.backing.virtual_start + mapping.backing_offset + offset) as *const u8;
        // SAFETY: MappingLease validated this RAM range against its backing;
        // this immutable view retains that backing through the byte load. No
        // guest Rust reference is constructed, including under concurrent guest
        // writes or DMA.
        Ok(unsafe { pointer.read_volatile() })
    }
}

struct Publication {
    snapshot: Arc<MemorySnapshot>,
    open: bool,
    accesses: usize,
}

struct MemoryState {
    publication: Mutex<Publication>,
    notify_idle: Box<dyn Fn() + Send + Sync>,
}

/// Copies guest bytes while retaining one complete mapping revision.
#[derive(Clone)]
pub struct GuestMemoryPort {
    state: Arc<MemoryState>,
}

impl GuestMemoryPort {
    /// Copies from one revision while retaining its backing for the whole call.
    /// This task-context operation returns an error while access is closed.
    /// Guest RAM may be modified concurrently, so the result is a volatile
    /// byte copy rather than an atomic snapshot.
    pub fn read_bytes(&self, address: GuestPhysAddr, output: &mut [u8]) -> AxVmResult {
        self.with_access(|access| access.read(address, output))
            .map_err(|error| AxVmError::device("admit guest memory read", error))?
            .map_err(|error| AxVmError::device("copy guest memory read", error))
    }

    /// Copies into guest RAM without returning a guest reference. Access may
    /// block in task context; it is refused during translation publication.
    /// Writes use volatile stores and publish each copied segment through the
    /// architecture's guest-memory visibility hook.
    pub fn write_bytes(&self, address: GuestPhysAddr, input: &[u8]) -> AxVmResult {
        self.with_access(|access| access.write(address, input))
            .map_err(|error| AxVmError::device("admit guest memory write", error))?
            .map_err(|error| AxVmError::device("copy guest memory write", error))
    }

    pub(crate) fn new(
        revision: MemoryRevision,
        mappings: Vec<MappingLease>,
        notify_idle: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            state: Arc::new(MemoryState {
                publication: Mutex::new(Publication {
                    snapshot: Arc::new(MemorySnapshot { revision, mappings }),
                    open: true,
                    accesses: 0,
                }),
                notify_idle: Box::new(notify_idle),
            }),
        }
    }

    pub(crate) fn close(&self) {
        self.state.publication.lock_unpoisoned().open = false;
    }

    /// Holds one revision and access admission for an entire scoped DMA call.
    pub(crate) fn with_access<T>(
        &self,
        operation: impl FnOnce(&mut dyn GuestMemoryAccess) -> T,
    ) -> DeviceResult<T> {
        let mut access = self.acquire()?;
        Ok(operation(&mut access))
    }

    /// Validates an entire RAM buffer before an external operation consumes it.
    /// The access lease retains this exact revision through the operation.
    #[cfg(target_arch = "riscv64")]
    pub(crate) fn with_access_range<T>(
        &self,
        address: GuestPhysAddr,
        length: usize,
        required: MappingFlags,
        operation: impl FnOnce(&mut dyn GuestMemoryAccess) -> T,
    ) -> DeviceResult<T> {
        let mut access = self.acquire()?;
        access.validate_range(address, length, required)?;
        Ok(operation(&mut access))
    }

    pub(crate) fn quiescent(&self) -> bool {
        self.state.publication.lock_unpoisoned().accesses == 0
    }

    pub(crate) fn publish(
        &self,
        revision: MemoryRevision,
        mappings: Vec<MappingLease>,
    ) -> AxVmResult<()> {
        let retired = {
            let mut state = self.state.publication.lock_unpoisoned();
            if state.open || state.accesses != 0 {
                return Err(AxVmError::resource_unavailable(
                    "publish guest memory",
                    "access admission is not quiescent",
                ));
            }
            std::mem::replace(
                &mut state.snapshot,
                Arc::new(MemorySnapshot { revision, mappings }),
            )
        };
        drop(retired);
        Ok(())
    }

    /// Withdraws backing ownership from closed ports after hardware retirement.
    pub(crate) fn retire(&self) -> AxVmResult {
        let revision = self.state.publication.lock_unpoisoned().snapshot.revision;
        self.publish(revision, Vec::new())
    }

    pub(crate) fn reopen(&self, expected: MemoryRevision) -> AxVmResult<()> {
        let mut state = self.state.publication.lock_unpoisoned();
        if state.snapshot.revision != expected {
            return Err(AxVmError::resource_unavailable(
                "open guest memory",
                "unexpected memory revision",
            ));
        }
        state.open = true;
        Ok(())
    }

    fn acquire(&self) -> DeviceResult<AccessLease> {
        let mut publication = self.state.publication.lock_unpoisoned();
        if !publication.open {
            return Err(memory_closed());
        }
        publication.accesses = publication
            .accesses
            .checked_add(1)
            .ok_or_else(memory_closed)?;
        Ok(AccessLease {
            state: self.state.clone(),
            snapshot: publication.snapshot.clone(),
        })
    }
}

struct AccessLease {
    state: Arc<MemoryState>,
    snapshot: Arc<MemorySnapshot>,
}

impl AccessLease {
    #[cfg(target_arch = "riscv64")]
    fn validate_range(
        &self,
        start: GuestPhysAddr,
        length: usize,
        required: MappingFlags,
    ) -> DeviceResult {
        let end = start
            .as_usize()
            .checked_add(length)
            .ok_or(DeviceError::OutOfRange {
                addr: start.as_usize() as u64,
            })?;
        let mut current = start.as_usize();
        while current < end {
            let mapping = self
                .snapshot
                .mappings
                .iter()
                .find(|mapping| {
                    let begin = mapping.range.start.as_usize();
                    current >= begin && current - begin < mapping.range.length
                })
                .ok_or(DeviceError::NotFound)?;
            if !mapping.flags.contains(required) {
                return Err(if required.contains(MappingFlags::WRITE) {
                    DeviceError::ReadOnly
                } else {
                    DeviceError::WriteOnly
                });
            }
            current += (mapping.range.length - (current - mapping.range.start.as_usize()))
                .min(end - current);
        }
        Ok(())
    }

    fn copy(
        &self,
        start: GuestPhysAddr,
        length: usize,
        write: bool,
        mut copy_segment: impl FnMut(usize, *mut u8, usize),
    ) -> DeviceResult {
        start
            .as_usize()
            .checked_add(length)
            .ok_or(DeviceError::OutOfRange {
                addr: start.as_usize() as u64,
            })?;
        let mut copied = 0;
        while copied < length {
            let current = start.as_usize() + copied;
            let mapping = self
                .snapshot
                .mappings
                .iter()
                .find(|mapping| {
                    let begin = mapping.range.start.as_usize();
                    current >= begin && current - begin < mapping.range.length
                })
                .ok_or(DeviceError::NotFound)?;
            let required = if write {
                MappingFlags::WRITE
            } else {
                MappingFlags::READ
            };
            if !mapping.flags.contains(required) {
                return Err(if write {
                    DeviceError::ReadOnly
                } else {
                    DeviceError::WriteOnly
                });
            }
            let offset = current - mapping.range.start.as_usize();
            let count = (mapping.range.length - offset).min(length - copied);
            let address = mapping.backing.virtual_start + mapping.backing_offset + offset;
            copy_segment(copied, address as *mut u8, count);
            if write {
                crate::arch::current::make_guest_memory_visible(address.into(), count);
            }
            copied += count;
        }
        Ok(())
    }
}

impl Drop for AccessLease {
    fn drop(&mut self) {
        let idle = {
            let mut publication = self.state.publication.lock_unpoisoned();
            publication.accesses -= 1;
            publication.accesses == 0 && !publication.open
        };
        if idle {
            (self.state.notify_idle)();
        }
    }
}

impl GuestMemoryAccess for AccessLease {
    fn read(&mut self, addr: GuestPhysAddr, out: &mut [u8]) -> DeviceResult {
        self.copy(addr, out.len(), false, |copied, pointer, count| {
            // SAFETY: `copy` selected a mapping containing the whole segment,
            // verified read permission, and retains its backing through this
            // lease. The helper preserves byte-wise order on overlap and never
            // creates a Rust reference over guest memory.
            unsafe {
                copy_from_guest_segment(pointer as *const u8, &mut out[copied..copied + count]);
            }
        })
    }

    fn write(&mut self, addr: GuestPhysAddr, data: &[u8]) -> DeviceResult {
        self.copy(addr, data.len(), true, |copied, pointer, count| {
            // SAFETY: `copy` selected a mapping containing the whole segment,
            // verified write permission, and retains its backing through this
            // lease. The helper never creates a Rust reference over guest
            // memory, and `copy` performs the visibility hook after this call.
            unsafe {
                copy_to_guest_segment(pointer, &data[copied..copied + count]);
            }
        })
    }
}

impl GuestMemoryAccess for GuestMemoryPort {
    fn read(&mut self, addr: GuestPhysAddr, output: &mut [u8]) -> DeviceResult {
        self.with_access(|access| access.read(addr, output))?
    }

    fn write(&mut self, addr: GuestPhysAddr, input: &[u8]) -> DeviceResult {
        self.with_access(|access| access.write(addr, input))?
    }
}

fn memory_closed() -> DeviceError {
    DeviceError::InvalidState {
        operation: "access guest memory",
        detail: "memory access admission is closed".into(),
    }
}

const VOLATILE_WORD_ALIGN: usize = std::mem::align_of::<u64>();
const VOLATILE_WORD_BYTES: usize = std::mem::size_of::<u64>();

fn ranges_overlap(
    first_start: usize,
    first_len: usize,
    second_start: usize,
    second_len: usize,
) -> bool {
    let first_end = first_start.saturating_add(first_len);
    let second_end = second_start.saturating_add(second_len);
    first_start < second_end && second_start < first_end
}

/// Copies one validated guest-RAM segment with volatile loads.
///
/// Guest bytes may be modified concurrently, so no Rust reference is created
/// over them. Aligned eight-byte words cover the middle of non-overlapping
/// ranges, while single bytes cover unaligned head and tail bytes. Overlapping
/// caller output retains the original forward byte order.
///
/// # Safety
///
/// `source..source + destination.len()` must be a live RAM segment retained by
/// the calling access lease and readable for the whole call.
unsafe fn copy_from_guest_segment(mut source: *const u8, destination: &mut [u8]) {
    if ranges_overlap(
        source as usize,
        destination.len(),
        destination.as_ptr() as usize,
        destination.len(),
    ) {
        for (index, byte) in destination.iter_mut().enumerate() {
            // SAFETY: the caller validated the whole segment and `index` remains
            // below `destination.len()`.
            *byte = unsafe { source.add(index).read_volatile() };
        }
        return;
    }

    let mut index = 0;
    while index < destination.len() && !(source as usize).is_multiple_of(VOLATILE_WORD_ALIGN) {
        // SAFETY: the caller validated the whole segment and `index` is below
        // `destination.len()`.
        destination[index] = unsafe { source.read_volatile() };
        // SAFETY: one byte just read remains within the validated segment.
        source = unsafe { source.add(1) };
        index += 1;
    }
    let word_count = (destination.len() - index) / VOLATILE_WORD_BYTES;
    if word_count != 0
        && (destination[index..].as_ptr() as usize).is_multiple_of(VOLATILE_WORD_ALIGN)
    {
        // SAFETY: `destination` is an initialized, exclusively borrowed host
        // slice and the overlap check above proves it does not alias guest
        // memory. Every bit pattern is a valid u64, so `align_to_mut` may
        // expose an aligned u64 view. The guard below requires its prefix to
        // be empty and its middle slice to cover every complete remaining
        // word; otherwise no guest access occurs and the fallback loop runs.
        let (aligned_prefix, aligned_words, _) =
            unsafe { destination[index..].align_to_mut::<u64>() };
        if aligned_prefix.is_empty() && aligned_words.len() == word_count {
            for destination_word in aligned_words {
                // SAFETY: the caller retained the whole readable segment, and
                // the head loop left `source` naturally aligned because bytes
                // remain. Each iteration advances over one of the remaining
                // complete guest words, so this read is one aligned u64 within
                // the segment. It remains a distinct volatile access in
                // ascending order and creates no Rust reference over
                // concurrently modified guest memory.
                *destination_word = unsafe { source.cast::<u64>().read_volatile() };
                // SAFETY: eight bytes just read remain within the validated
                // segment, so one word of advance stays in bounds or ends at
                // its end.
                source = unsafe { source.add(VOLATILE_WORD_BYTES) };
            }
            index += word_count * VOLATILE_WORD_BYTES;
        }
    }
    while destination.len() - index >= VOLATILE_WORD_BYTES {
        // SAFETY: the head loop left `source` naturally aligned and the loop
        // condition leaves at least one complete eight-byte word readable.
        let word = unsafe { source.cast::<u64>().read_volatile() };
        destination[index..index + VOLATILE_WORD_BYTES].copy_from_slice(&word.to_ne_bytes());
        // SAFETY: eight bytes just read remain within the validated segment.
        source = unsafe { source.add(VOLATILE_WORD_BYTES) };
        index += VOLATILE_WORD_BYTES;
    }
    while index < destination.len() {
        // SAFETY: the caller validated the whole segment and `index` is below
        // `destination.len()`.
        destination[index] = unsafe { source.read_volatile() };
        // SAFETY: one byte just read remains within the validated segment.
        source = unsafe { source.add(1) };
        index += 1;
    }
}

/// Copies one validated guest-RAM segment with volatile stores.
///
/// Guest bytes may be modified concurrently, so no Rust reference is created
/// over them. Aligned eight-byte words cover the middle of non-overlapping
/// ranges, while single bytes cover unaligned head and tail bytes. Overlapping
/// caller input retains the original forward byte order.
///
/// # Safety
///
/// `destination..destination + source.len()` must be a live RAM segment
/// retained by the calling access lease and writable for the whole call.
unsafe fn copy_to_guest_segment(mut destination: *mut u8, source: &[u8]) {
    if ranges_overlap(
        destination as usize,
        source.len(),
        source.as_ptr() as usize,
        source.len(),
    ) {
        for (index, byte) in source.iter().enumerate() {
            // SAFETY: the caller validated the whole segment and `index` remains
            // below `source.len()`.
            unsafe { destination.add(index).write_volatile(*byte) };
        }
        return;
    }

    let mut index = 0;
    while index < source.len() && !(destination as usize).is_multiple_of(VOLATILE_WORD_ALIGN) {
        // SAFETY: the caller validated the whole segment and `index` is below
        // `source.len()`.
        unsafe { destination.write_volatile(source[index]) };
        // SAFETY: one byte just written remains within the validated segment.
        destination = unsafe { destination.add(1) };
        index += 1;
    }
    let word_count = (source.len() - index) / VOLATILE_WORD_BYTES;
    if word_count != 0 && (source[index..].as_ptr() as usize).is_multiple_of(VOLATILE_WORD_ALIGN) {
        // SAFETY: `source` is an initialized, immutably borrowed host slice and
        // the overlap check above proves it does not alias guest memory. Every
        // bit pattern is a valid u64, so `align_to` may expose an aligned u64
        // view. The guard below requires its prefix to be empty and its middle
        // slice to cover every complete remaining word; otherwise no guest
        // access occurs and the fallback loop runs.
        let (aligned_prefix, aligned_words, _) = unsafe { source[index..].align_to::<u64>() };
        if aligned_prefix.is_empty() && aligned_words.len() == word_count {
            for &word in aligned_words {
                // SAFETY: the caller retained the whole writable segment, and
                // the head loop left `destination` naturally aligned because
                // bytes remain. Each iteration advances over one of the
                // remaining complete guest words, so this store is one aligned
                // u64 within the segment. It remains a distinct volatile access
                // in ascending order and creates no Rust reference over
                // concurrently modified guest memory.
                unsafe { destination.cast::<u64>().write_volatile(word) };
                // SAFETY: eight bytes just written remain within the validated
                // segment, so one word of advance stays in bounds or ends at
                // its end.
                destination = unsafe { destination.add(VOLATILE_WORD_BYTES) };
            }
            index += word_count * VOLATILE_WORD_BYTES;
        }
    }
    while source.len() - index >= VOLATILE_WORD_BYTES {
        let mut word = [0u8; VOLATILE_WORD_BYTES];
        word.copy_from_slice(&source[index..index + VOLATILE_WORD_BYTES]);
        // SAFETY: the head loop left `destination` naturally aligned and the
        // loop condition leaves at least one complete eight-byte word writable.
        unsafe {
            destination
                .cast::<u64>()
                .write_volatile(u64::from_ne_bytes(word))
        };
        // SAFETY: eight bytes just written remain within the validated segment.
        destination = unsafe { destination.add(VOLATILE_WORD_BYTES) };
        index += VOLATILE_WORD_BYTES;
    }
    while index < source.len() {
        // SAFETY: the caller validated the whole segment and `index` is below
        // `source.len()`.
        unsafe { destination.write_volatile(source[index]) };
        // SAFETY: one byte just written remains within the validated segment.
        destination = unsafe { destination.add(1) };
        index += 1;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{RunId, VmKey};

    const BACKING_BYTES: usize = 0x40;

    #[repr(align(8))]
    struct AlignedHost([u8; BACKING_BYTES]);

    fn backing() -> Arc<MemoryBacking> {
        // Retain a real allocation without depending on host paging setup.
        let word_count = BACKING_BYTES.div_ceil(std::mem::size_of::<u64>());
        let allocation: Arc<Vec<u64>> = Arc::new(vec![0; word_count]);
        let virtual_start = allocation.as_ptr() as usize;
        let reservation: Arc<dyn Send + Sync> = allocation;
        Arc::new(MemoryBacking {
            virtual_start,
            length: BACKING_BYTES,
            allocation: None,
            _reservation: Some(reservation),
        })
    }

    fn mapping(
        start: usize,
        length: usize,
        flags: MappingFlags,
        backing: Arc<MemoryBacking>,
        backing_offset: usize,
    ) -> MappingLease {
        // Unit tests build the already-validated lease directly against the
        // retained allocation above instead of translating host addresses.
        MappingLease {
            range: GuestRange::new(GuestPhysAddr::from(start), length)
                .expect("valid test guest range"),
            host: HostPhysAddr::from_usize(backing.virtual_start + backing_offset),
            flags,
            backing,
            backing_offset,
        }
    }

    fn memory_port(mappings: Vec<MappingLease>) -> GuestMemoryPort {
        GuestMemoryPort::new(
            MemoryRevision {
                run: RunId::new(VmKey::new(1, 1), 1),
                sequence: 1,
            },
            mappings,
            || {},
        )
    }

    #[test]
    fn copies_unaligned_bytes_across_segments_without_touching_neighbors() {
        let memory = memory_port(vec![
            mapping(
                0x1000,
                0x20,
                MappingFlags::READ | MappingFlags::WRITE,
                backing(),
                0,
            ),
            mapping(
                0x1020,
                0x20,
                MappingFlags::READ | MappingFlags::WRITE,
                backing(),
                6,
            ),
        ]);

        memory
            .write_bytes(GuestPhysAddr::from(0x1000), &[0xee; 0x40])
            .unwrap();
        let payload: Vec<u8> = (0..0x28)
            .map(|index| (index as u8).wrapping_mul(7).wrapping_add(3))
            .collect();
        memory
            .write_bytes(GuestPhysAddr::from(0x1004), &payload)
            .unwrap();

        let mut observed = [0u8; 0x40];
        memory
            .read_bytes(GuestPhysAddr::from(0x1000), &mut observed)
            .unwrap();
        assert_eq!(&observed[..4], &[0xee; 4]);
        assert_eq!(&observed[4..4 + payload.len()], payload.as_slice());
        assert_eq!(&observed[4 + payload.len()..], &[0xee; 0x14]);
    }

    #[test]
    fn copies_words_at_host_and_guest_relative_alignment_boundaries() {
        let memory = memory_port(vec![mapping(
            0x1000,
            BACKING_BYTES,
            MappingFlags::READ | MappingFlags::WRITE,
            backing(),
            0,
        )]);

        for (guest_offset, host_offset, read_offset, len) in [
            (0usize, 0, 0, 32),
            (0, 1, 1, 39),
            (1, 1, 1, 40),
            (1, 0, 0, 40),
            (7, 7, 0, 57),
            (3, 0, 3, 49),
        ] {
            memory
                .write_bytes(GuestPhysAddr::from(0x1000), &[0xee; BACKING_BYTES])
                .unwrap();
            let mut host = AlignedHost([0; BACKING_BYTES]);
            for (index, byte) in host.0[host_offset..host_offset + len]
                .iter_mut()
                .enumerate()
            {
                *byte = (index as u8).wrapping_mul(13).wrapping_add(7);
            }
            memory
                .write_bytes(
                    GuestPhysAddr::from(0x1000 + guest_offset),
                    &host.0[host_offset..host_offset + len],
                )
                .unwrap();

            let mut copy = AlignedHost([0; BACKING_BYTES]);
            memory
                .read_bytes(
                    GuestPhysAddr::from(0x1000 + guest_offset),
                    &mut copy.0[read_offset..read_offset + len],
                )
                .unwrap();
            assert_eq!(
                &copy.0[read_offset..read_offset + len],
                &host.0[host_offset..host_offset + len]
            );

            let mut observed = AlignedHost([0; BACKING_BYTES]);
            memory
                .read_bytes(GuestPhysAddr::from(0x1000), &mut observed.0)
                .unwrap();
            assert!(observed.0[..guest_offset].iter().all(|&byte| byte == 0xee));
            assert_eq!(
                &observed.0[guest_offset..guest_offset + len],
                &host.0[host_offset..host_offset + len]
            );
            assert!(
                observed.0[guest_offset + len..]
                    .iter()
                    .all(|&byte| byte == 0xee)
            );
        }
    }

    #[test]
    fn permission_failures_preserve_segments_and_partial_writes() {
        let mut memory = memory_port(vec![
            mapping(
                0x2000,
                0x10,
                MappingFlags::READ | MappingFlags::WRITE,
                backing(),
                3,
            ),
            mapping(0x2010, 0x10, MappingFlags::READ, backing(), 5),
            mapping(0x3000, 8, MappingFlags::WRITE, backing(), 0),
        ]);

        assert_eq!(
            memory.write(GuestPhysAddr::from(0x200b), &[0x5a; 0x10]),
            Err(DeviceError::ReadOnly)
        );
        let mut observed = [0u8; 0x10];
        memory
            .read_bytes(GuestPhysAddr::from(0x200b), &mut observed)
            .unwrap();
        assert_eq!(&observed[..5], &[0x5a; 5]);
        assert_eq!(&observed[5..], &[0; 11]);

        let mut output = [0xa5; 8];
        assert_eq!(
            memory.read(GuestPhysAddr::from(0x3000), &mut output),
            Err(DeviceError::WriteOnly)
        );
        assert_eq!(output, [0xa5; 8]);
    }

    #[test]
    fn empty_copies_do_not_resolve_mappings_and_overflow_is_rejected() {
        let mut memory = memory_port(Vec::new());

        assert!(
            memory
                .read_bytes(GuestPhysAddr::from(usize::MAX), &mut [])
                .is_ok()
        );
        assert!(
            memory
                .write_bytes(GuestPhysAddr::from(usize::MAX), &[])
                .is_ok()
        );

        let mut output = [0u8; 1];
        assert_eq!(
            memory.read(GuestPhysAddr::from(usize::MAX), &mut output),
            Err(DeviceError::OutOfRange {
                addr: usize::MAX as u64,
            })
        );
        assert_eq!(
            memory.write(GuestPhysAddr::from(usize::MAX), &[0u8]),
            Err(DeviceError::OutOfRange {
                addr: usize::MAX as u64,
            })
        );
    }
}
