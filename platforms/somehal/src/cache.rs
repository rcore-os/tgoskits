//! Data-cache maintenance helpers exposed through SomeHAL.

pub use someboot::DCacheOp;

/// Maintains a data-cache range using the active platform implementation.
pub fn dcache_range(op: DCacheOp, addr: *const u8, size: usize) {
    #[cfg(not(target_arch = "riscv32"))]
    someboot::mem::dcache_range(op, addr, size);
    // S31 device DMA requires complete lines. Boot-time hart metadata
    // publication is CPU-to-CPU and uses someboot's own barrier instead.
    #[cfg(target_arch = "riscv32")]
    {
        if size == 0 {
            return;
        }
        let pa = someboot::mem::virt_to_phys(addr);
        let end = pa.checked_add(size).expect("DMA range wraps");
        ax_cpu::barrier::data_fence();
        if pa >= 0x2f04_0000 && end <= 0x2f04_e000 {
            // The SRAM pool is uncached.
            return;
        }
        assert!(
            pa >= 0x5000_0000 && end <= 0x50e8_0000,
            "DMA outside S31 PSRAM"
        );
        // The caller must transfer complete, exclusively owned cache lines.
        assert_eq!((pa | size) & 63, 0, "partial S31 DMA cache line");
        let fid: usize = match op {
            DCacheOp::Invalidate => 1,
            DCacheOp::Clean => 2,
            DCacheOp::CleanInvalidate => 3,
        };
        let error: isize;
        // SAFETY: OpenSBI serializes the cache engine. Both bounds are
        // validated above and the device never receives a virtual address.
        unsafe {
            core::arch::asm!(
                "ecall", in("a7") 0x0900_0612usize, in("a6") fid,
                inlateout("a0") pa => error, inlateout("a1") size => _,
                options(nostack),
            );
        }
        assert_eq!(error, 0, "S31 DMA cache maintenance failed");
        ax_cpu::barrier::data_fence();
    }
}

/// Prepares cached pages before creating an uncached DMA alias.
pub fn dma_coherent_before_map_uncached(addr: *const u8, size: usize) {
    someboot::mem::dma_coherent_before_map_uncached(addr, size);
}

/// Orders accesses before removing an uncached DMA alias.
pub fn dma_coherent_before_unmap_uncached(addr: *const u8, size: usize) {
    someboot::mem::dma_coherent_before_unmap_uncached(addr, size);
}

/// Completes ordering after a DMA coherent alias update.
pub fn dma_coherent_after_mapping_update() {
    someboot::mem::dma_coherent_after_mapping_update();
}
