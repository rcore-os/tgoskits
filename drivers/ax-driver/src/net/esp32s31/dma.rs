//! Coherent SRAM DMA pool, descriptor rings, and DMA status classification.

use alloc::{format, string::String};
use core::{alloc::Layout, num::NonZeroUsize, ptr::NonNull};

use ax_sync::RawSpinLock;
use dma_api::{
    DmaAddr, DmaAllocHandle, DmaConstraints, DmaDirection, DmaError, DmaMapHandle, DmaOp,
};
use rd_net::NetIrqSnapshot;

use crate::mmio::iomap;

/// Internal SRAM coherent DMA pool reserved by the platform memory map.
const DMA_POOL_BASE: usize = 0x2F04_0000;
const DMA_POOL_SIZE: usize = 0xE000;
const MAX_POOL_REGIONS: usize = 64;

pub(super) const RX_DESCS: usize = 16;
pub(super) const TX_DESCS: usize = 16;
pub(super) const BUF_SIZE: usize = 1536;
pub(super) const DESC_WORDS: usize = 8;
pub(super) const DESC_SIZE: usize = DESC_WORDS * 4;
pub(super) const RING_ALIGN: usize = 64;

pub(super) const DES0_OWN: u32 = 1 << 31;
pub(super) const DES0_ES: u32 = 1 << 15;
pub(super) const DES0_FS: u32 = 1 << 9;
pub(super) const DES0_LS: u32 = 1 << 8;
pub(super) const DES0_FL_SHIFT: u32 = 16;
pub(super) const DES0_FL_MASK: u32 = 0x3FFF << DES0_FL_SHIFT;
pub(super) const TDES0_FS: u32 = 1 << 28;
pub(super) const TDES0_LS: u32 = 1 << 29;
pub(super) const TDES0_TCH: u32 = 1 << 20;
pub(super) const ERDES1_SAC: u32 = 1 << 14;

// DWMAC 3.70a DMA status bits.
const DMA_STATUS_TI: u32 = 1 << 0;
const DMA_STATUS_TPS: u32 = 1 << 1;
const DMA_STATUS_TU: u32 = 1 << 2;
const DMA_STATUS_TJT: u32 = 1 << 3;
const DMA_STATUS_OVF: u32 = 1 << 4;
const DMA_STATUS_UNF: u32 = 1 << 5;
const DMA_STATUS_RI: u32 = 1 << 6;
const DMA_STATUS_RU: u32 = 1 << 7;
const DMA_STATUS_RPS: u32 = 1 << 8;
const DMA_STATUS_RWT: u32 = 1 << 9;
const DMA_STATUS_ETI: u32 = 1 << 10;
const DMA_STATUS_FBI: u32 = 1 << 13;
const DMA_STATUS_ERI: u32 = 1 << 14;
const DMA_STATUS_AIS: u32 = 1 << 15;
const DMA_STATUS_NIS: u32 = 1 << 16;
pub(super) const DMA_LINE_INTR: u32 = 1 << 26;

pub(super) const DMA_RX_COMPLETE: u32 = DMA_STATUS_RI;
pub(super) const DMA_NORMAL_SUMMARY: u32 = DMA_STATUS_NIS;
pub(super) const DMA_TX_STOPPED: u32 = DMA_STATUS_TPS;
pub(super) const DMA_RX_STOPPED: u32 = DMA_STATUS_RPS;
pub(super) const DMA_EVENT_MASK: u32 = 0x1C01_FFFF;
pub(super) const DMA_TX_EVENTS: u32 = DMA_STATUS_TI
    | DMA_STATUS_TPS
    | DMA_STATUS_TU
    | DMA_STATUS_TJT
    | DMA_STATUS_UNF
    | DMA_STATUS_ETI;
pub(super) const DMA_RX_EVENTS: u32 = DMA_STATUS_RI
    | DMA_STATUS_RU
    | DMA_STATUS_OVF
    | DMA_STATUS_RWT
    | DMA_STATUS_RPS
    | DMA_STATUS_ERI;
pub(super) const DMA_ABNORMAL_EVENTS: u32 = DMA_STATUS_FBI | DMA_STATUS_AIS;
pub(super) const DMA_ERROR_EVENTS: u32 = DMA_ABNORMAL_EVENTS | DMA_LINE_INTR;

// ---------------------------------------------------------------------------
// DMA pool over the SRAM coherent window
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct PoolRegion {
    start: usize,
    len: usize,
}

struct DmaPool {
    base_virt: usize,
    base_phys: u64,
    count: usize,
    regions: [PoolRegion; MAX_POOL_REGIONS],
}

impl DmaPool {
    const fn new() -> Self {
        Self {
            base_virt: 0,
            base_phys: 0,
            count: 0,
            regions: [PoolRegion { start: 0, len: 0 }; MAX_POOL_REGIONS],
        }
    }

    fn init(&mut self, base_virt: usize, base_phys: u64) {
        if self.count != 0 {
            return;
        }
        self.base_virt = base_virt;
        self.base_phys = base_phys;
        self.regions[0] = PoolRegion {
            start: 0,
            len: DMA_POOL_SIZE,
        };
        self.count = 1;
    }

    fn push_region(&mut self, start: usize, len: usize) {
        if len == 0 || self.count >= MAX_POOL_REGIONS {
            return;
        }
        self.regions[self.count] = PoolRegion { start, len };
        self.count += 1;
    }

    fn free_region(&mut self, start: usize, len: usize) {
        let mut start = start;
        let mut end = start + len;
        let mut i = 0;
        while i < self.count {
            let region = self.regions[i];
            let region_end = region.start + region.len;
            if region_end < start || region.start > end {
                i += 1;
                continue;
            }
            start = start.min(region.start);
            end = end.max(region_end);
            self.regions[i] = self.regions[self.count - 1];
            self.count -= 1;
        }
        self.push_region(start, end - start);
    }

    fn allocate(&mut self, layout: Layout, constraints: DmaConstraints) -> Option<DmaAllocHandle> {
        let size = layout.size();
        if self.count == 0 || size == 0 {
            return None;
        }
        let align = layout.align().max(constraints.align).max(1);
        if !align.is_power_of_two() || self.count >= MAX_POOL_REGIONS {
            return None;
        }
        let mut chosen = None;
        for (i, region) in self.regions.iter().take(self.count).copied().enumerate() {
            let aligned = (region.start + align - 1) & !(align - 1);
            let end = aligned.checked_add(size)?;
            if end <= region.start + region.len {
                chosen = Some((i, region, aligned, end));
                break;
            }
        }
        let (i, region, aligned, end) = chosen?;
        let region_end = region.start + region.len;
        self.regions[i] = self.regions[self.count - 1];
        self.count -= 1;
        if aligned > region.start {
            self.push_region(region.start, aligned - region.start);
        }
        if end < region_end {
            self.push_region(end, region_end - end);
        }
        let cpu = NonNull::new((self.base_virt + aligned) as *mut u8)?;
        let dma = DmaAddr::from(self.base_phys + aligned as u64);
        // SAFETY: the region was carved out of the coherent pool above.
        Some(unsafe { DmaAllocHandle::new(cpu, cpu, dma, layout) })
    }

    fn deallocate(&mut self, address: *mut u8, size: usize) {
        let virt = address as usize;
        if self.count == 0 || virt < self.base_virt {
            return;
        }
        let offset = virt - self.base_virt;
        if offset + size > DMA_POOL_SIZE {
            return;
        }
        self.free_region(offset, size);
    }

    fn physical(&self, address: *mut u8) -> Option<DmaAddr> {
        let virt = address as usize;
        if self.count == 0 || virt < self.base_virt {
            return None;
        }
        let offset = virt - self.base_virt;
        (offset < DMA_POOL_SIZE).then(|| DmaAddr::from(self.base_phys + offset as u64))
    }
}

static DMA_POOL: RawSpinLock<DmaPool> = RawSpinLock::new(DmaPool::new());

pub(super) struct Esp32S31Dma;

impl DmaOp for Esp32S31Dma {
    fn page_size(&self) -> usize {
        4096
    }

    unsafe fn alloc_contiguous(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Option<DmaAllocHandle> {
        DMA_POOL.lock_irqsave().allocate(layout, constraints)
    }

    unsafe fn dealloc_contiguous(&self, handle: DmaAllocHandle) {
        DMA_POOL
            .lock_irqsave()
            .deallocate(handle.allocation_ptr().as_ptr().cast(), handle.size());
    }

    unsafe fn alloc_coherent(
        &self,
        constraints: DmaConstraints,
        layout: Layout,
    ) -> Option<DmaAllocHandle> {
        DMA_POOL.lock_irqsave().allocate(layout, constraints)
    }

    unsafe fn dealloc_coherent(&self, handle: DmaAllocHandle) -> Result<(), DmaError> {
        DMA_POOL
            .lock_irqsave()
            .deallocate(handle.allocation_ptr().as_ptr().cast(), handle.size());
        Ok(())
    }

    unsafe fn map_streaming(
        &self,
        constraints: DmaConstraints,
        address: NonNull<u8>,
        size: NonZeroUsize,
        _direction: DmaDirection,
    ) -> Result<DmaMapHandle, DmaError> {
        let align = constraints.align.max(1);
        let layout =
            Layout::from_size_align(size.get(), align).map_err(|_| DmaError::MappingFailed)?;
        let pool = DMA_POOL.lock_irqsave();
        let dma = pool
            .physical(address.as_ptr())
            .ok_or(DmaError::MappingFailed)?;
        let end = dma
            .as_u64()
            .checked_add(size.get() as u64)
            .ok_or(DmaError::MappingFailed)?;
        if end == 0 || end - 1 > constraints.addr_mask {
            return Err(DmaError::MappingFailed);
        }
        // SAFETY: the caller keeps the backing mapping alive for the handle.
        Ok(unsafe { DmaMapHandle::new(address, dma, layout, None) })
    }

    unsafe fn unmap_streaming(&self, _handle: DmaMapHandle) {}
}

pub(super) static ESP32S31_DMA: Esp32S31Dma = Esp32S31Dma;

pub(super) fn init_dma_pool() -> Result<(), String> {
    let ptr = iomap(DMA_POOL_BASE, DMA_POOL_SIZE)
        .map_err(|err| format!("failed to map SRAM DMA pool at {DMA_POOL_BASE:#x}: {err:?}"))?;
    DMA_POOL
        .lock_irqsave()
        .init(ptr.as_ptr() as usize, DMA_POOL_BASE as u64);
    Ok(())
}

// ---------------------------------------------------------------------------
// Descriptor helpers
// ---------------------------------------------------------------------------

#[inline]
pub(super) fn desc_read(base: NonNull<u32>, index: usize, word: usize) -> u32 {
    // SAFETY: descriptor rings are contiguous DMA-coherent allocations of
    // `RING_SIZE * DESC_WORDS` words with 64-byte alignment.
    unsafe { core::ptr::read_volatile(base.as_ptr().add(index * DESC_WORDS + word)) }
}

#[inline]
pub(super) fn desc_write(base: NonNull<u32>, index: usize, word: usize, value: u32) {
    // SAFETY: see `desc_read`.
    unsafe { core::ptr::write_volatile(base.as_ptr().add(index * DESC_WORDS + word), value) };
}

#[inline]
pub(super) fn dma_fence() {
    #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
    // SAFETY: fence has no memory-safety preconditions.
    unsafe {
        core::arch::asm!("fence iorw, iorw", options(nostack));
    }
    #[cfg(not(any(target_arch = "riscv32", target_arch = "riscv64")))]
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
}

pub(super) fn init_tx_descriptor_chain(base: NonNull<u32>, ring_dma: u32) {
    for index in 0..TX_DESCS {
        let next = ring_dma + ((index + 1) % TX_DESCS) as u32 * DESC_SIZE as u32;
        desc_write(base, index, 3, next);
        desc_write(base, index, 2, 0);
        desc_write(base, index, 1, 0);
        desc_write(base, index, 0, TDES0_TCH);
    }
    dma_fence();
}

pub(super) fn init_rx_descriptor_chain(base: NonNull<u32>, ring_dma: u32) {
    for index in 0..RX_DESCS {
        let next = ring_dma + ((index + 1) % RX_DESCS) as u32 * DESC_SIZE as u32;
        desc_write(base, index, 3, next);
        desc_write(base, index, 2, 0);
        desc_write(base, index, 1, BUF_SIZE as u32 | ERDES1_SAC);
        desc_write(base, index, 0, 0);
    }
    dma_fence();
}

pub(super) fn snapshot_from_status(status: u32) -> NetIrqSnapshot {
    let mut snapshot = NetIrqSnapshot::empty();
    if status & DMA_RX_EVENTS != 0 {
        snapshot = snapshot.union(NetIrqSnapshot::RX);
    }
    if status & DMA_TX_EVENTS != 0 {
        snapshot = snapshot.union(NetIrqSnapshot::TX);
    }
    if status & DMA_ERROR_EVENTS != 0 || snapshot == NetIrqSnapshot::empty() {
        snapshot = snapshot.union(NetIrqSnapshot::ERROR);
    }
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_bits_classify_rx_tx_and_errors_by_dwmac_3_events() {
        assert_eq!(snapshot_from_status(DMA_STATUS_ERI), NetIrqSnapshot::RX);
        assert_eq!(snapshot_from_status(DMA_STATUS_ETI), NetIrqSnapshot::TX);
        assert_eq!(snapshot_from_status(DMA_STATUS_FBI), NetIrqSnapshot::ERROR);
        assert_eq!(
            snapshot_from_status(DMA_STATUS_RI | DMA_STATUS_AIS),
            NetIrqSnapshot::RX.union(NetIrqSnapshot::ERROR)
        );
        assert_eq!(
            snapshot_from_status(DMA_STATUS_RI | (1 << 17)),
            NetIrqSnapshot::RX
        );
    }
}
