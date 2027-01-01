//! DMA-backed block queue geometry and hardware limit configuration.

use rdif_block::{
    DeviceInfo, QueueLimits, RequestFlags,
    dma_api::{DeviceDma, DmaConstraints},
};

/// Logical block size in bytes used by SD/MMC block queues.
pub const BLOCK_SIZE: usize = 512;
/// Default 32-bit DMA address mask used when no host mask overrides it.
pub const DEFAULT_DMA_MASK: u64 = u32::MAX as u64;
/// Default maximum number of 512-byte blocks in one block request.
pub const DEFAULT_DMA_MAX_BLOCKS_PER_REQUEST: u32 = u16::MAX as u32 + 1;

/// Immutable SD/MMC block geometry and hardware queue constraints.
///
/// DMA allocation ownership stays with the physical host. This value is safe
/// to copy into the controller and hardware queue without cloning a
/// [`DeviceDma`] capability.
#[derive(Clone, Copy)]
pub struct BlockConfig {
    /// Device name, capacity, and logical block size exposed to block consumers.
    pub device: DeviceInfo,
    /// DMA address-domain constraints and queue-depth limits.
    pub limits: QueueLimits,
}

impl BlockConfig {
    /// Builds a single-inflight DMA configuration for an SD/MMC host.
    ///
    /// The DMA alignment is raised to at least one 512-byte block, and the
    /// returned capability is copied without acquiring DMA ownership.
    pub fn dma(name: &'static str, capacity_blocks: u64, dma: &DeviceDma) -> Self {
        let current = dma.info().constraints();
        Self {
            device: DeviceInfo {
                name: Some(name),
                ..DeviceInfo::new(capacity_blocks, BLOCK_SIZE)
            },
            limits: QueueLimits {
                dma: dma.info().with_constraints(
                    current.intersect(DmaConstraints::new(u64::MAX).with_align(BLOCK_SIZE)),
                ),
                dma_length_alignment: BLOCK_SIZE,
                max_inflight: 1,
                max_submit_batch: 1,
                max_blocks_per_request: DEFAULT_DMA_MAX_BLOCKS_PER_REQUEST,
                max_segments: 1,
                supported_flags: RequestFlags::NONE,
                supports_flush: false,
                max_write_zeroes_blocks: 0,
            },
        }
    }

    /// Restricts the device-visible inclusive maximum DMA address.
    pub fn with_dma_mask(mut self, dma_mask: u64) -> Self {
        let constraints = self
            .limits
            .dma
            .constraints()
            .intersect(DmaConstraints::new(dma_mask));
        self.limits.dma = self.limits.dma.with_constraints(constraints);
        self
    }

    /// Sets the maximum number of blocks accepted in one request.
    pub fn with_max_blocks_per_request(mut self, max_blocks_per_request: u32) -> Self {
        self.limits.max_blocks_per_request = max_blocks_per_request;
        self
    }

    /// Sets the maximum DMA segment size in bytes.
    pub fn with_max_segment_size(mut self, max_segment_size: usize) -> Self {
        let constraints = self
            .limits
            .dma
            .constraints()
            .intersect(DmaConstraints::new(u64::MAX).with_max_segment_size(max_segment_size));
        self.limits.dma = self.limits.dma.with_constraints(constraints);
        self
    }

    /// Sets the DMA address boundary in bytes that one segment may not cross.
    pub fn with_segment_boundary(mut self, segment_boundary: usize) -> Self {
        let constraints = self
            .limits
            .dma
            .constraints()
            .intersect(DmaConstraints::new(u64::MAX).with_boundary(segment_boundary));
        self.limits.dma = self.limits.dma.with_constraints(constraints);
        self
    }

    /// Returns whether this configuration uses DMA; always true.
    pub const fn uses_dma(&self) -> bool {
        true
    }

    /// Returns the configured device name, or `"sdmmc"` when unnamed.
    pub const fn name(&self) -> &'static str {
        match self.device.name {
            Some(name) => name,
            None => "sdmmc",
        }
    }

    /// Returns the device capacity in logical blocks.
    pub const fn capacity_blocks(&self) -> u64 {
        self.device.num_blocks
    }

    /// Updates the reported device capacity in logical blocks.
    pub fn set_capacity_blocks(&mut self, capacity_blocks: u64) {
        self.device.num_blocks = capacity_blocks;
    }
}
