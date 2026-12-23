//! Permanent, uncached DMA allocations on the ESP32-S31.
//! PSRAM streaming transfers use dma-api and the platform cache hooks.

use ax_sync::RawSpinLock;
use dma_api::DmaOp;

/// DMA alignment required for the S31 cache engine.
pub const CACHE_LINE_SIZE: usize = 64;
const SRAM_DMA_PADDR: usize = 0x2F04_0000;
const SRAM_DMA_SIZE: usize = 0xE000;

/// A physically contiguous buffer the device can reach.
pub struct DmaBuf {
    /// Address the device programs into its descriptor.
    pub paddr: usize,
    /// Address the CPU uses.
    pub vaddr: usize,
    pub size: usize,
}

struct Pool {
    next: usize,
    end: usize,
}

static POOL: RawSpinLock<Pool> = RawSpinLock::new(Pool {
    next: SRAM_DMA_PADDR,
    end: SRAM_DMA_PADDR + SRAM_DMA_SIZE,
});

/// Allocate a permanent device buffer in coherent SRAM. Alignment must be
/// a power of two. Reserve descriptors and payloads together when probing.
pub fn alloc_coherent(size: usize, align: usize) -> Option<DmaBuf> {
    if size == 0 || !align.is_power_of_two() {
        return None;
    }
    let align = align.max(4);
    let mut pool = POOL.lock_irqsave();
    let start = pool.next.checked_add(align - 1)? & !(align - 1);
    let end = start.checked_add(size)?;
    if end > pool.end {
        return None;
    }
    let vaddr = crate::mmio::iomap(start, size).ok()?.as_ptr() as usize;
    pool.next = end;
    drop(pool);
    // SRAM keeps whatever the loader left there.
    unsafe { core::ptr::write_bytes(vaddr as *mut u8, 0, size) };
    Some(DmaBuf {
        paddr: start,
        vaddr,
        size,
    })
}

/// Order payloads, descriptor ownership and device MMIO on both sides
/// of a DMA transfer, including when the buffers are uncached.
#[inline]
pub fn dma_fence() {
    unsafe { core::arch::asm!("fence iorw, iorw", options(nostack)) }
}

/// Exercise the same KlibDma path that noncoherent devices use.
pub(crate) fn cache_selftest() -> bool {
    #[repr(C, align(64))]
    struct TestLine([u8; CACHE_LINE_SIZE]);
    let mut line = TestLine([0x5a; CACHE_LINE_SIZE]);
    let ptr = core::ptr::NonNull::from(&mut line.0);
    let op = axklib::dma::op();
    op.flush(ptr.cast(), CACHE_LINE_SIZE);
    op.invalidate(ptr.cast(), CACHE_LINE_SIZE);
    // SAFETY: This aligned cache line is private and lives until the final read.
    unsafe {
        if ptr.as_ptr().read_volatile() != [0x5a; CACHE_LINE_SIZE] {
            return false;
        }
        ptr.as_ptr().write_volatile([0xa5; CACHE_LINE_SIZE]);
        op.flush_invalidate(ptr.cast(), CACHE_LINE_SIZE);
        ptr.as_ptr().read_volatile() == [0xa5; CACHE_LINE_SIZE]
    }
}
