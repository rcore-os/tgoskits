use core::num::NonZeroUsize;

use dma_api::{DmaConstraints, DmaDeviceInfo};

use crate::request::RequestFlags;

/// Geometry and identification of an exposed block device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Total number of logical blocks addressable on the device.
    pub num_blocks: u64,
    /// Addressing unit used by every request LBA and block count.
    pub logical_block_size: usize,
    /// Smallest device block that may require read-modify-write internally.
    pub physical_block_size: usize,
    /// Whether the device rejects write and write-zeroes operations.
    pub read_only: bool,
    /// Optional driver- or firmware-supplied device name.
    pub name: Option<&'static str>,
    /// Optional vendor identifier string.
    pub vendor: Option<&'static str>,
    /// Optional model identifier string.
    pub model: Option<&'static str>,
}

impl DeviceInfo {
    /// Creates read-write device information with the given capacity and block
    /// size.
    ///
    /// The physical block size initially equals the logical block size, and all
    /// optional identification strings are unset.
    pub const fn new(num_blocks: u64, logical_block_size: usize) -> Self {
        Self {
            num_blocks,
            logical_block_size,
            physical_block_size: logical_block_size,
            read_only: false,
            name: None,
            vendor: None,
            model: None,
        }
    }

    /// Overrides the physical block size reported by the device.
    pub const fn with_physical_block_size(mut self, physical_block_size: usize) -> Self {
        self.physical_block_size = physical_block_size;
        self
    }
}

/// Static I/O limits and DMA capabilities of one hardware queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueLimits {
    /// Complete DMA identity and constraints of the physical device served by this queue.
    pub dma: DmaDeviceInfo,
    /// Required alignment of every device-visible segment length.
    pub dma_length_alignment: usize,
    /// Maximum number of requests that may be outstanding in this queue at once.
    pub max_inflight: usize,
    /// Maximum requests one native queue operation may stage before commit.
    pub max_submit_batch: usize,
    /// Maximum number of logical blocks one read or write request may cover.
    pub max_blocks_per_request: u32,
    /// Maximum logical blocks per zero-range request; zero means unsupported.
    /// Independent of DMA transfer and segment limits.
    pub max_write_zeroes_blocks: u32,
    /// Maximum number of DMA segments allowed in one data request.
    pub max_segments: usize,
    /// Request flags supported by the queue.
    ///
    /// [`RequestFlags::NOWAIT`] remains valid even when absent because it is
    /// consumed by the runtime before reaching hardware.
    pub supported_flags: RequestFlags,
    /// Whether the queue supports flush requests.
    pub supports_flush: bool,
}

impl QueueLimits {
    /// Creates conservative single-inflight, single-block, single-segment
    /// limits for `dma`.
    ///
    /// The resulting DMA alignment and maximum segment size preserve any
    /// stricter device constraints. The queue supports no optional flags or
    /// flush operations.
    pub const fn simple(logical_block_size: usize, dma: DmaDeviceInfo) -> Self {
        let device_constraints = dma.constraints();
        let align = if device_constraints.align > logical_block_size {
            device_constraints.align
        } else {
            logical_block_size
        };
        let max_segment_size = match device_constraints.max_segment_size {
            Some(max) if max < logical_block_size => max,
            _ => logical_block_size,
        };
        let constraints = DmaConstraints {
            align,
            max_segment_size: Some(max_segment_size),
            // This queue accepts one segment per request; the device-level
            // bound can only be equal or wider, so state the stricter value.
            max_segments: Some(NonZeroUsize::MIN),
            ..device_constraints
        };
        Self {
            dma: dma.with_constraints(constraints),
            dma_length_alignment: logical_block_size,
            max_inflight: 1,
            max_submit_batch: 1,
            max_blocks_per_request: 1,
            max_write_zeroes_blocks: 0,
            max_segments: 1,
            supported_flags: RequestFlags::NONE,
            supports_flush: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use dma_api::{DmaCoherency, DmaDomainId};

    use super::*;

    #[test]
    fn simple_limits_preserve_stricter_device_constraints() {
        let dma = DmaDeviceInfo::new(
            DmaDomainId::Direct,
            DmaCoherency::NonCoherent,
            DmaConstraints::new(0xffff)
                .with_align(1024)
                .with_boundary(4096)
                .with_max_segment_size(256),
        );

        let limits = QueueLimits::simple(512, dma);

        assert_eq!(limits.dma.domain(), DmaDomainId::Direct);
        assert_eq!(limits.dma.coherency(), DmaCoherency::NonCoherent);
        assert_eq!(
            limits.dma.constraints(),
            DmaConstraints {
                max_dma_addr: 0xffff,
                align: 1024,
                boundary: Some(4096),
                max_segment_size: Some(256),
                max_segments: Some(NonZeroUsize::MIN),
            }
        );
    }
}

/// Stable identity and immutable capabilities of one hardware queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueInfo {
    /// Driver-local queue identifier.
    pub id: usize,
    /// Device geometry and identification exposed by the queue.
    pub device: DeviceInfo,
    /// Queue-specific request and DMA limits.
    pub limits: QueueLimits,
}
