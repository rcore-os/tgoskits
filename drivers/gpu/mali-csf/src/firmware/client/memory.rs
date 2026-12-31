//! Immutable application page tables. Application pages, ring control and the
//! tiler heap occupy disjoint L0 slots. Retain every DMA owner with the root.
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::ops::Range;

use dma_api::{DmaAddr, DmaError};

use super::{
    BootError, ClientJob, ContiguousArray, DeviceDma, DmaDirection, PAGE, READ, RING, WRITE, XN,
    table,
};

const CONTEXT: u64 = RING + (1 << 39);
// Reserve 128 MiB per heap within the private L0 slot. A context page,
// a 2 MiB alignment gap and at most 64 MiB of chunks fit in one slot.
const HEAP_STRIDE: u64 = 128 << 20;
const NO_MEMORY: BootError = BootError::Dma(DmaError::NoMemory);
const PAGE_BYTES: u64 = PAGE as u64;
const MAX_TABLES: usize = 4096;

/// Application descriptor attributes. The executable bit applies to shader
/// code, not command lists read as data by the command stream frontend.
#[derive(Clone, Copy, Debug)]
pub struct Access {
    pub read_only: bool,
    pub no_execute: bool,
    pub uncached: bool,
}

impl Access {
    fn descriptor(self) -> u64 {
        // AS_MEMATTR[0] selects Mali's internal shareability domain. A
        // non-shareable write-back mapping can leave different shader cores
        // reading stale tiles. Match Panthor's ARM_64_LPAE_S1 encodings.
        const SH_INNER: u64 = 3 << 8;
        const SH_OUTER: u64 = 2 << 8;
        let base = if self.read_only { READ } else { WRITE };
        let attr = if self.uncached {
            base | SH_OUTER
        } else {
            (base & !(7 << 2)) | SH_INNER
        };
        if self.no_execute { attr | XN } else { attr }
    }
}

/// A pinned GPU mapping of a page-aligned portion of a client allocation.
pub struct ClientRegion {
    device: DeviceDma,
    va: Range<u64>,
    bus: DmaAddr,
    access: Access,
    _pin: Arc<dyn Send + Sync>,
}

impl ClientRegion {
    /// Bind a contiguous segment already reserved for bidirectional access.
    ///
    /// # Safety
    /// From `bus` for the length of `va`, the supplied owner must retain
    /// initialized device-accessible storage in this DMA scope. It must
    /// allow concurrent external accesses (no Rust references to the data)
    /// and maintain CPU/device coherency until the last owner is dropped.
    pub unsafe fn from_dma(
        device: &DeviceDma,
        owner: Arc<dyn Send + Sync>,
        va: Range<u64>,
        bus: DmaAddr,
        access: Access,
    ) -> Result<Self, BootError> {
        if va.is_empty()
            || va.end > RING
            || !(va.start | va.end | bus.as_u64()).is_multiple_of(PAGE_BYTES)
            || bus
                .checked_add(va.end - va.start)
                .is_none_or(|end| end > 1u64 << 32)
        {
            return Err(BootError::InvalidJob);
        }
        Ok(Self {
            device: device.clone(),
            va,
            bus,
            access,
            _pin: owner,
        })
    }
}

/// Private tiler storage. The GPU owns the context and free list for the
/// lifetime of this heap. An allocation failure never publishes a partial list.
pub struct TilerHeap {
    base: u64,
    context: ContiguousArray<u64>,
    chunks: Vec<ContiguousArray<u64>>,
}

impl TilerHeap {
    /// Number of heaps that can coexist in one application address space.
    pub const SLOTS: usize = super::CHANNELS;

    /// Allocate the initial linked chunks. This queue does not grow the heap
    /// on an out-of-memory exception.
    pub fn new(dma: &DeviceDma, slot: usize, size: usize, count: usize) -> Result<Self, BootError> {
        if slot >= Self::SLOTS
            || !(128 * 1024..=8 * 1024 * 1024).contains(&size)
            || !size.is_multiple_of(PAGE)
            || count == 0
        {
            return Err(BootError::InvalidJob);
        }
        if count > (64 << 20) / size {
            return Err(NO_MEMORY);
        }
        let allocate = |bytes: usize| {
            dma.contiguous_array_zero_with_align::<u64>(
                bytes / 8,
                PAGE,
                DmaDirection::Bidirectional,
            )
            .map_err(BootError::Dma)
        };
        let base = CONTEXT + (slot as u64) * HEAP_STRIDE;
        let context = allocate(PAGE)?;
        context.prepare_for_device(0..PAGE);
        let mut chunks = Vec::new();
        chunks.try_reserve_exact(count).map_err(|_| NO_MEMORY)?;
        for i in 0..count {
            let mut chunk = allocate(size)?;
            if i + 1 < count {
                let next = base + (2 << 20) + ((i + 1) * size) as u64;
                chunk.set_cpu(0, next | (size / PAGE) as u64);
            }
            chunk.prepare_for_device(0..size);
            chunks.push(chunk);
        }
        Ok(Self {
            base,
            context,
            chunks,
        })
    }

    /// GPU addresses of the context and first chunk, in that order.
    pub const fn addresses(&self) -> (u64, u64) {
        (self.base, self.base + (2 << 20))
    }
}

// Sorted, non-overlapping ranges allow one cursor per level. The indices
// point into the owned table vector and survive reallocation.
struct Tables<'a> {
    dma: &'a DeviceDma,
    pages: Vec<ContiguousArray<u64>>,
    path: [usize; 4],
    previous: Option<u64>,
}

impl Tables<'_> {
    fn allocate(&mut self) -> Result<usize, BootError> {
        let index = self.pages.len();
        if index >= MAX_TABLES {
            return Err(NO_MEMORY);
        }
        self.pages.try_reserve(1).map_err(|_| NO_MEMORY)?;
        self.pages.push(table(self.dma)?);
        Ok(index)
    }

    fn map(&mut self, va: Range<u64>, bus: DmaAddr, flags: u64) -> Result<(), BootError> {
        if self.previous.is_some_and(|last| last >= va.start) {
            return Err(BootError::InvalidJob);
        }
        for page in va.clone().step_by(PAGE) {
            for level in 0..3 {
                let prefix = page >> (39 - level * 9);
                if self
                    .previous
                    .is_some_and(|last| last >> (39 - level * 9) == prefix)
                {
                    continue;
                }
                let new = self.allocate()?;
                let address = self.pages[new].dma_addr().as_u64();
                self.pages[self.path[level]].set_cpu((prefix & 511) as usize, address | 0x403);
                self.path[level + 1] = new;
            }
            let physical = bus.as_u64() + (page - va.start);
            self.pages[self.path[3]].set_cpu(((page >> 12) & 511) as usize, physical | flags);
            self.previous = Some(page);
        }
        Ok(())
    }
}

// A cached root is unreachable from the GPU while the idle root is
// installed. Weak identities cannot be reused after a rebind or heap
// replacement. Shared BOs must be reacquired and compared on every job.
pub(super) struct ClientMap {
    tables: Vec<ContiguousArray<u64>>,
    private: Weak<Vec<ClientRegion>>,
    shared: Vec<(Range<u64>, u64, u64)>,
    heaps: [Option<Weak<TilerHeap>>; TilerHeap::SLOTS],
    coverage: Vec<Range<u64>>,
}

impl ClientMap {
    fn matches(&self, dma: &DeviceDma, job: &ClientJob) -> bool {
        self.private.ptr_eq(&Arc::downgrade(&job.private))
            && self.shared.len() == job.shared.len()
            && self
                .shared
                .iter()
                .zip(&job.shared)
                .all(|((va, bus, attrs), r)| {
                    r.device.same_scope(dma)
                        && *va == r.va
                        && *bus == r.bus.as_u64()
                        && *attrs == r.access.descriptor()
                })
            && self
                .heaps
                .iter()
                .zip(&job.heaps)
                .all(|(old, new)| match (old, new) {
                    (None, None) => true,
                    (Some(weak), Some(h)) => weak.ptr_eq(&Arc::downgrade(h)),
                    _ => false,
                })
    }

    /// Validate the stream again even on a cache hit. Keep the original
    /// mapping bounds independent of the address of the previous CALL.
    pub(super) fn prepare(
        cached: Option<Self>,
        dma: &DeviceDma,
        ring_l1: DmaAddr,
        job: &ClientJob,
        stream: Range<u64>,
    ) -> Result<Self, BootError> {
        let map = match cached.filter(|map| map.matches(dma, job)) {
            Some(map) => map,
            None => Self::new(dma, ring_l1, job)?,
        };
        let first = map.coverage.partition_point(|r| r.end <= stream.start);
        if !map
            .coverage
            .get(first)
            .is_some_and(|r| r.start <= stream.start && stream.end <= r.end)
        {
            return Err(BootError::InvalidJob);
        }
        Ok(map)
    }

    fn new(dma: &DeviceDma, ring_l1: DmaAddr, job: &ClientJob) -> Result<Self, BootError> {
        let mut tables = Tables {
            dma,
            pages: Vec::new(),
            path: [0; 4],
            previous: None,
        };
        tables.allocate()?;
        tables.pages[0].set_cpu((RING >> 39) as usize, ring_l1.as_u64() | 0x403);
        let mut shared = Vec::new();
        shared
            .try_reserve_exact(job.shared.len())
            .map_err(|_| NO_MEMORY)?;
        shared.extend(
            job.shared
                .iter()
                .map(|r| (r.va.clone(), r.bus.as_u64(), r.access.descriptor())),
        );
        let mut coverage: Vec<Range<u64>> = Vec::new();
        let mut private_regions = job.private.iter().peekable();
        let mut shared_regions = job.shared.iter().peekable();
        while let Some(region) = match (private_regions.peek(), shared_regions.peek()) {
            (Some(a), Some(b)) if a.va.start < b.va.start => private_regions.next(),
            (_, Some(_)) => shared_regions.next(),
            _ => private_regions.next(),
        } {
            if !region.device.same_scope(dma) {
                return Err(BootError::InvalidJob);
            }
            tables.map(region.va.clone(), region.bus, region.access.descriptor())?;
            if let Some(last) = coverage.last_mut()
                && last.end == region.va.start
            {
                last.end = region.va.end;
            } else {
                coverage.try_reserve(1).map_err(|_| NO_MEMORY)?;
                coverage.push(region.va.clone());
            }
        }
        for h in job.heaps.iter().flatten() {
            if !h.context.belongs_to(dma) {
                return Err(BootError::InvalidJob);
            }
            let flags = Access {
                read_only: false,
                no_execute: true,
                uncached: false,
            }
            .descriptor();
            let (context, mut start) = h.addresses();
            tables.map(context..context + PAGE_BYTES, h.context.dma_addr(), flags)?;
            for allocation in &h.chunks {
                let end = start + allocation.bytes_len() as u64;
                tables.map(start..end, allocation.dma_addr(), flags)?;
                start = end;
            }
        }
        for page in &tables.pages {
            page.prepare_for_device(0..PAGE);
        }
        Ok(Self {
            tables: tables.pages,
            private: Arc::downgrade(&job.private),
            shared,
            heaps: core::array::from_fn(|i| job.heaps[i].as_ref().map(Arc::downgrade)),
            coverage,
        })
    }

    pub(super) fn root(&self) -> u64 {
        self.tables[0].dma_addr().as_u64()
    }
}
