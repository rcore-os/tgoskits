//! Linux dma-heap nodes. Rockchip bypass engines require a single low
//! physical run even when their libraries select the system heap.

use alloc::sync::Arc;

use ax_alloc::Placement;
use ax_memory_addr::{PhysAddr, PhysAddrRange};
use axfs_ng_vfs::{DeviceId, VfsError, VfsResult};
use bytemuck::{AnyBitPattern, NoUninit};
use dma_api::CpuMemoryType;
use linux_raw_sys::general::{O_ACCMODE, O_CLOEXEC};

use crate::{
    device::DeviceDriver,
    file::{add_file_like, close_file_like, dmabuf::DmaBufFile},
    mm::{UserConstPtr, UserPtr},
};

/// Char-device id for the dma-heap nodes (opened by path; id is informational).
pub const DMA_HEAP_DEVICE_ID: DeviceId = DeviceId::new(0xF1, 0x20);

/// Cache and placement policy is attached to the opened node.
pub const HEAPS: &[(&str, DmaHeap)] = &[
    ("system", DmaHeap::cached(false)),
    ("system-uncached", DmaHeap::uncached(false)),
    ("system-dma32", DmaHeap::cached(true)),
    ("system-uncached-dma32", DmaHeap::uncached(true)),
    ("cma", DmaHeap::cached(false)),
    ("cma-uncached", DmaHeap::uncached(false)),
    ("cma-dma32", DmaHeap::cached(true)),
    ("cma-uncached-dma32", DmaHeap::uncached(true)),
];

/// `DMA_HEAP_IOCTL_ALLOC = _IOWR('H', 0, struct dma_heap_allocation_data)` (24B).
const DMA_HEAP_IOCTL_ALLOC: u32 = 0xC018_4800;

/// `struct dma_heap_allocation_data` (Linux dma-buf heaps UAPI).
#[repr(C)]
#[derive(Clone, Copy, Default, AnyBitPattern, NoUninit)]
struct DmaHeapAllocData {
    len: u64,
    fd: u32,
    fd_flags: u32,
    heap_flags: u64,
}

/// A contiguous dma-buf heap node.
#[derive(Clone, Copy)]
pub struct DmaHeap {
    memory_type: CpuMemoryType,
    dma32: bool,
}

impl DmaHeap {
    const fn cached(dma32: bool) -> Self {
        Self {
            memory_type: CpuMemoryType::WriteBack,
            dma32,
        }
    }
    const fn uncached(dma32: bool) -> Self {
        Self {
            memory_type: CpuMemoryType::NonCacheable,
            dma32,
        }
    }

    fn placement(&self) -> Placement {
        if self.dma32 || cfg!(any(feature = "jpeg", feature = "rknpu", feature = "rga")) {
            Placement::Within(PhysAddrRange::new(
                PhysAddr::from_usize(0),
                PhysAddr::from_usize(1usize << 32),
            ))
        } else {
            Placement::Anywhere
        }
    }
}

impl DeviceDriver for DmaHeap {
    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        Ok(0)
    }

    fn write_at(&self, buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Ok(buf.len())
    }

    fn ioctl(&self, current: &crate::task::UserTaskRef, cmd: u32, arg: usize) -> VfsResult<usize> {
        if cmd != DMA_HEAP_IOCTL_ALLOC {
            return Err(VfsError::NotATty);
        }

        let mut data = copy_in(current, arg)?;

        if data.fd != 0 || data.heap_flags != 0 || data.fd_flags & !(O_CLOEXEC | O_ACCMODE) != 0 {
            return Err(VfsError::InvalidInput);
        }

        let len = usize::try_from(data.len).map_err(|_| VfsError::InvalidInput)?;
        let buf = DmaBufFile::alloc(
            len,
            self.placement(),
            self.memory_type,
            data.fd_flags & O_ACCMODE,
        )?;
        // Honour O_CLOEXEC from fd_flags, matching the dma-heap UAPI (otherwise the
        // fd would leak across exec).
        let cloexec = data.fd_flags & O_CLOEXEC != 0;
        let fd = add_file_like(Arc::new(buf), cloexec)?;

        data.fd = fd as u32;
        if let Err(e) = copy_out(current, &data, arg) {
            // Userspace never learns this fd, so close it here; otherwise the fd
            // slot and its contiguous DMA buffer leak for the process lifetime.
            let _ = close_file_like(fd);
            return Err(e);
        }
        Ok(0)
    }
}

fn copy_in(current: &crate::task::UserTaskRef, uaddr: usize) -> VfsResult<DmaHeapAllocData> {
    UserConstPtr::<DmaHeapAllocData>::from(uaddr)
        .read(current)
        .map_err(|_| VfsError::BadAddress)
}

fn copy_out(
    current: &crate::task::UserTaskRef,
    src: &DmaHeapAllocData,
    uaddr: usize,
) -> VfsResult<()> {
    UserPtr::<DmaHeapAllocData>::from(uaddr)
        .write(current, *src)
        .map_err(|_| VfsError::BadAddress)
}
