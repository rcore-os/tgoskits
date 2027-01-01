//! Ion 驱动数据结构定义

use core::{
    ptr::NonNull,
    sync::atomic::{AtomicU32, Ordering},
};

use dma_api::{CoherentArray, DeviceDma, DmaAddr, DmaCoherency, DmaDomainId, DmaPhysAddr};

/// Ion 堆类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum IonHeapType {
    /// 系统堆，使用普通的系统内存
    System      = 0,
    /// DMA 堆，使用 DMA coherent 内存
    DmaCoherent = 1,
    /// Carveout 堆，预留的物理内存区域
    Carveout    = 2,
}

impl TryFrom<u32> for IonHeapType {
    type Error = ();

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::System),
            1 => Ok(Self::DmaCoherent),
            2 => Ok(Self::Carveout),
            _ => Err(()),
        }
    }
}

/// Ion 缓冲区句柄
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(transparent)]
pub struct IonHandle(
    /// Raw 32-bit handle value exposed for Ion ABI encoding and lookup.
    pub u32,
);

impl Default for IonHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl IonHandle {
    /// Allocates the next nonzero process-wide handle using a wrapping counter.
    pub fn new() -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(1);
        Self(COUNTER.fetch_add(1, Ordering::SeqCst))
    }

    /// Returns the raw 32-bit handle value used by the Ion ABI.
    pub fn as_u32(self) -> u32 {
        self.0
    }
}

/// Ion 缓冲区信息
pub struct IonBuffer {
    /// 缓冲区句柄
    pub handle: IonHandle,
    /// Capability instance that owns `dma`.
    owner: DeviceDma,
    /// Owned DMA-coherent storage.
    dma: CoherentArray<u8>,
    /// 缓冲区大小
    pub size: usize,
}

impl IonBuffer {
    /// Wraps owned DMA-coherent storage, its owning capability, and logical length.
    ///
    /// The buffer receives a fresh [`IonHandle`]. `size` is stored as supplied;
    /// callers must keep it consistent with the storage they pass in.
    pub(super) fn new(owner: DeviceDma, dma: CoherentArray<u8>, size: usize) -> Self {
        Self {
            handle: IonHandle::new(),
            owner,
            dma,
            size,
        }
    }

    /// Returns the device-visible DMA address of the buffer's first byte.
    ///
    /// The address remains valid while this buffer owns the storage.
    pub fn dma_addr(&self) -> DmaAddr {
        self.dma.dma_addr()
    }

    /// Returns the proven physical base address of the backing allocation, if
    /// supplied by the DMA backend.
    ///
    /// Callers must not fall back to [`Self::dma_addr`] when this returns `None`.
    pub fn physical_addr(&self) -> Option<DmaPhysAddr> {
        self.dma.physical_addr()
    }

    /// Reports whether `[addr, addr + size)` lies within this buffer's DMA range.
    pub fn contains_dma_range(&self, addr: u64, size: u64) -> bool {
        let start = self.dma_addr().as_u64();
        let Some(buf_end) = start.checked_add(self.mapped_len() as u64) else {
            return false;
        };
        let Some(op_end) = addr.checked_add(size) else {
            return false;
        };
        addr >= start && op_end <= buf_end
    }

    /// Includes zeroed padding up to the end of the last mapped page.
    pub fn mapped_len(&self) -> usize {
        self.dma.bytes_len()
    }

    /// Returns whether this buffer was allocated from `device`.
    pub fn belongs_to(&self, device: &DeviceDma) -> bool {
        self.owner.same_scope(device)
    }

    /// Returns the DMA address domain of the owning capability.
    pub const fn domain_id(&self) -> DmaDomainId {
        self.owner.info().domain()
    }

    /// Returns the cache-coherency property of the owning capability.
    pub fn coherency(&self) -> DmaCoherency {
        self.owner.info().coherency()
    }

    /// Returns a non-null CPU pointer to the buffer's first byte.
    ///
    /// The pointer remains valid while this buffer owns the storage.
    pub fn cpu_ptr(&self) -> NonNull<u8> {
        self.dma.as_ptr()
    }
}

/// Ion 分配请求
#[derive(Debug, Clone, Copy, bytemuck::NoUninit)]
#[repr(C)]
pub struct IonAllocData {
    /// 请求的大小
    pub len: u64,
    /// 堆掩码
    pub heap_id_mask: u32,
    /// 标志
    pub flags: u32,
    /// 返回的文件描述符
    pub fd: u32,
    /// 未使用字段
    pub unused: u32,
    /// 物理地址
    pub paddr: u64,
    /// 缓冲区名称
    pub name: [u8; MAX_ION_BUFFER_NAME],
}

/// Ion FD 数据（用于导入外部 fd）
#[derive(Debug, Clone, Copy, bytemuck::NoUninit)]
#[repr(C)]
pub struct IonFdData {
    /// 外部文件描述符
    pub fd: i32,
    /// 返回的 Ion 句柄
    pub handle: u32,
}

/// Ion 句柄数据（用于释放缓冲区）
#[derive(Debug, Clone, Copy, bytemuck::NoUninit)]
#[repr(C)]
pub struct IonHandleData {
    /// Ion 句柄
    pub handle: u32,
}

/// Byte capacity of the NUL-terminated name in an [`IonHeapData`] record.
pub const MAX_HEAP_NAME: usize = 32;
/// Byte capacity of the name in an [`IonAllocData`] allocation request.
pub const MAX_ION_BUFFER_NAME: usize = 32;

/// C ABI descriptor for one Ion heap returned by a heap query.
#[repr(C)]
#[derive(Debug, Copy, Clone, bytemuck::NoUninit)]
pub struct IonHeapData {
    /// NUL-terminated heap name padded with zero bytes to [`MAX_HEAP_NAME`].
    pub name: [u8; MAX_HEAP_NAME],
    /// Heap kind encoded as an [`IonHeapType`] discriminant.
    pub type_: u32,
    /// Stable identifier of this heap within the Ion device.
    pub heap_id: u32,
    /// Reserved ABI word; currently zero.
    pub reserved0: u32,
    /// Reserved ABI word; currently zero.
    pub reserved1: u32,
    /// Reserved ABI word; currently zero.
    pub reserved2: u32,
}

/// Ion 堆查询数据
#[derive(Debug, Clone, Copy, bytemuck::NoUninit)]
#[repr(C)]
pub struct IonHeapQuery {
    /// 堆计数（输入：要查询的堆数量，输出：实际堆数量）
    pub cnt: u32,
    /// 保留字段
    pub reserved0: u32,
    /// 堆数据指针（用户空间地址）
    pub heaps: u64,
    /// 保留字段
    pub reserved1: u32,
    /// 保留字段
    pub reserved2: u32,
}

const _: () = assert!(core::mem::size_of::<IonAllocData>() == 64);
const _: () = assert!(core::mem::offset_of!(IonAllocData, len) == 0);
const _: () = assert!(core::mem::offset_of!(IonAllocData, heap_id_mask) == 8);
const _: () = assert!(core::mem::offset_of!(IonAllocData, flags) == 12);
const _: () = assert!(core::mem::offset_of!(IonAllocData, fd) == 16);
const _: () = assert!(core::mem::offset_of!(IonAllocData, unused) == 20);
const _: () = assert!(core::mem::offset_of!(IonAllocData, paddr) == 24);
const _: () = assert!(core::mem::offset_of!(IonAllocData, name) == 32);

const _: () = assert!(core::mem::size_of::<IonFdData>() == 8);
const _: () = assert!(core::mem::offset_of!(IonFdData, fd) == 0);
const _: () = assert!(core::mem::offset_of!(IonFdData, handle) == 4);

const _: () = assert!(core::mem::size_of::<IonHandleData>() == 4);
const _: () = assert!(core::mem::offset_of!(IonHandleData, handle) == 0);

const _: () = assert!(core::mem::size_of::<IonHeapData>() == 52);
const _: () = assert!(core::mem::offset_of!(IonHeapData, name) == 0);
const _: () = assert!(core::mem::offset_of!(IonHeapData, type_) == 32);
const _: () = assert!(core::mem::offset_of!(IonHeapData, heap_id) == 36);
const _: () = assert!(core::mem::offset_of!(IonHeapData, reserved0) == 40);
const _: () = assert!(core::mem::offset_of!(IonHeapData, reserved1) == 44);
const _: () = assert!(core::mem::offset_of!(IonHeapData, reserved2) == 48);

const _: () = assert!(core::mem::size_of::<IonHeapQuery>() == 24);
const _: () = assert!(core::mem::offset_of!(IonHeapQuery, cnt) == 0);
const _: () = assert!(core::mem::offset_of!(IonHeapQuery, reserved0) == 4);
const _: () = assert!(core::mem::offset_of!(IonHeapQuery, heaps) == 8);
const _: () = assert!(core::mem::offset_of!(IonHeapQuery, reserved1) == 16);
const _: () = assert!(core::mem::offset_of!(IonHeapQuery, reserved2) == 20);

/// Ion IOCTL 命令
pub mod ioctl {
    pub use super::*;

    /// 魔数
    pub const ION_IOC_MAGIC: u8 = b'I';

    /// 分配内存
    pub const ION_IOC_ALLOC: u32 = ioctl_iowr!(ION_IOC_MAGIC, 0, IonAllocData);
    /// 查询堆信息
    pub const ION_IOC_HEAP_QUERY: u32 = ioctl_iowr!(ION_IOC_MAGIC, 8, IonHeapQuery);

    /// 释放内存
    pub const ION_IOC_FREE: u32 = ioctl_iow!(ION_IOC_MAGIC, 1, IonHandleData);
    /// 导入 fd
    pub const ION_IOC_IMPORT: u32 = ioctl_iowr!(ION_IOC_MAGIC, 5, IonFdData);
}

/// IOCTL 宏定义
macro_rules! ioctl_iowr {
    ($magic:expr, $nr:expr, $ty:ty) => {
        (3u32 << 30)
            | (($magic as u32) << 8)
            | ($nr as u32)
            | ((core::mem::size_of::<$ty>() as u32) << 16)
    };
}

macro_rules! ioctl_iow {
    ($magic:expr, $nr:expr, $ty:ty) => {
        (1u32 << 30)
            | (($magic as u32) << 8)
            | ($nr as u32)
            | ((core::mem::size_of::<$ty>() as u32) << 16)
    };
}

#[allow(unused_macros)]
macro_rules! ioctl_ior {
    ($magic:expr, $nr:expr, $ty:ty) => {
        (2u32 << 30)
            | (($magic as u32) << 8)
            | ($nr as u32)
            | ((core::mem::size_of::<$ty>() as u32) << 16)
    };
}

pub(crate) use ioctl_iow;
pub(crate) use ioctl_iowr;
