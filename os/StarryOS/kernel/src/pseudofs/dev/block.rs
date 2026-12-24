//! Geometry queries for physical block devices and partitions.

use axfs_ng_vfs::{VfsError, VfsResult};
use linux_raw_sys::ioctl::{
    BLKGETNRZONES, BLKGETSIZE, BLKGETSIZE64, BLKGETZONESZ, BLKPBSZGET, BLKROGET, BLKSSZGET,
};

use super::PhysicalBlock;
use crate::{device::DeviceDriver, mm::VmMutPtr, task::UserTaskRef};

pub(super) fn ioctl(
    device: &PhysicalBlock,
    current: &UserTaskRef,
    cmd: u32,
    arg: usize,
) -> VfsResult<usize> {
    let info = device.0.handle.device_info();
    let result = match cmd {
        BLKGETSIZE => {
            // This legacy command returns the number of 512-byte sectors
            // in an unsigned long, independent of the device sector size.
            let sectors =
                usize::try_from(device.len()? / 512).map_err(|_| VfsError::ValueOverflow)?;
            (arg as *mut usize).vm_write(current, sectors)
        }
        BLKGETSIZE64 => (arg as *mut u64).vm_write(current, device.len()?),
        BLKSSZGET => (arg as *mut u32).vm_write(
            current,
            u32::try_from(info.logical_block_size).map_err(|_| VfsError::ValueOverflow)?,
        ),
        BLKPBSZGET => (arg as *mut u32).vm_write(
            current,
            u32::try_from(info.physical_block_size).map_err(|_| VfsError::ValueOverflow)?,
        ),
        BLKROGET => (arg as *mut i32).vm_write(current, i32::from(info.read_only)),
        // The block runtime reports conventional devices.
        BLKGETZONESZ | BLKGETNRZONES => (arg as *mut u32).vm_write(current, 0),
        _ => return Err(VfsError::NotATty),
    };
    result.map_err(crate::StarryError::from)?;
    Ok(0)
}
