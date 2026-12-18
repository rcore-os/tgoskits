//! RDIF queue configuration helpers and SD/MMC error translation.

use rdif_block::{BlkError, DeviceInfo, QueueLimits};
pub use sdmmc_host::block_queue::*;

use crate::Error;

/// Returns the hardware queue limits stored in `config`.
pub const fn queue_limits(config: &BlockConfig) -> QueueLimits {
    config.limits
}

/// Returns the device geometry and name stored in `config`.
pub const fn device_info(config: &BlockConfig) -> DeviceInfo {
    config.device
}

/// Converts a logical 512-byte block index to the CMD17/18/24/25 address.
///
/// High-capacity cards use the block index directly. Standard-capacity cards
/// require a byte address, so the index is multiplied by 512. Returns
/// [`BlkError::InvalidBlockIndex`] if the result cannot fit in `u32`.
pub fn block_addr_for_card(block_id: u64, high_capacity: bool) -> Result<u32, BlkError> {
    let block_id = u32::try_from(block_id).map_err(|_| BlkError::InvalidBlockIndex(block_id))?;
    if high_capacity {
        Ok(block_id)
    } else {
        block_id
            .checked_mul(BLOCK_SIZE as u32)
            .ok_or(BlkError::InvalidBlockIndex(block_id as u64))
    }
}

/// Maps protocol-level SD/MMC failures into RDIF block-layer errors.
///
/// `Busy` becomes `Retry`; missing cards, unsupported commands, and locked
/// cards become `NotSupported`; alignment/argument errors become `Other`; all
/// remaining protocol failures become `Io`.
pub fn map_dev_err_to_blk_err(err: Error) -> BlkError {
    match err {
        Error::Busy => BlkError::Retry,
        Error::NoCard | Error::UnsupportedCommand | Error::CardLocked => BlkError::NotSupported,
        Error::Misaligned | Error::InvalidArgument => {
            BlkError::Other("SD/MMC request is not block aligned")
        }
        _ => BlkError::Io,
    }
}
