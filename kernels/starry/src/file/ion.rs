//! Ion Buffer 文件类型
//!
//! 实现 FileLike trait，用于支持对 Ion 分配的缓冲区进行 mmap。

use alloc::{borrow::Cow, sync::Arc};

use ax_memory_addr::{PAGE_SIZE_4K, PhysAddr, PhysAddrRange};
use axpoll::{IoEvents, Query, Readiness};
use sg2002_tpu::ion::IonBuffer;

use super::{FileLike, Kstat, StatfsIdentity};
use crate::{StarryError, StarryResult, mm::SharedMapping, pseudofs::dev::ION_DEVICE};

/// Ion Buffer 文件
///
/// 持有底层 [`IonBuffer`] 的强引用，保证只要 fd（以及由 fd 衍生的 mmap）还存活，
/// 物理页就不会被归还给 DMA / page allocator。
pub struct IonBufferFile {
    epoll_links: crate::file::EpollLinks,
    /// 底层缓冲区
    buffer: Arc<IonBuffer>,
}

impl IonBufferFile {
    /// 创建新的 Ion Buffer 文件
    pub fn new(buffer: Arc<IonBuffer>) -> Self {
        Self {
            epoll_links: crate::file::EpollLinks::new(),
            buffer,
        }
    }

    /// 获取底层缓冲区的强引用
    pub fn buffer(&self) -> &Arc<IonBuffer> {
        &self.buffer
    }
}

impl Readiness for IonBufferFile {
    fn poll_ready(&self, _q: &mut Query<'_>) -> IoEvents {
        IoEvents::IN | IoEvents::OUT
    }
}

impl FileLike for IonBufferFile {
    fn epoll_links(&self) -> Option<&crate::file::EpollLinks> {
        Some(&self.epoll_links)
    }

    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(
            linux_raw_sys::general::DMA_BUF_MAGIC,
        ))
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn read(&self, _dst: &mut super::IoDst) -> StarryResult<usize> {
        // Ion buffer 不支持直接读取
        Err(StarryError::InvalidInput)
    }

    fn write(&self, _src: &mut super::IoSrc) -> StarryResult<usize> {
        // Ion buffer 不支持直接写入
        Err(StarryError::InvalidInput)
    }

    fn stat(&self) -> StarryResult<Kstat> {
        Ok(Kstat {
            size: self.buffer.size as u64,
            ..Default::default()
        })
    }

    fn path(&self) -> Cow<'_, str> {
        Cow::Borrowed("/dev/ion_buffer")
    }

    fn shared_mapping(&self, _offset: u64, length: u64) -> StarryResult<Option<SharedMapping>> {
        if length > self.buffer.mapped_len() as u64 {
            return Err(StarryError::InvalidInput);
        }
        ion_mapping(self.buffer.clone()).map(Some)
    }
}

/// Maps an owned non-cacheable ION buffer into user space.
///
/// Uses only the allocation's proven physical address rather than assuming
/// `dma_addr` is identity-mapped or `cpu_ptr` lives in the linear direct map,
/// and validates page alignment and overflow across the full mapped span.
pub(crate) fn ion_mapping(buffer: Arc<IonBuffer>) -> StarryResult<SharedMapping> {
    let phys = buffer
        .physical_addr()
        .ok_or(StarryError::OperationNotSupported)?;
    let start = usize::try_from(phys.as_u64()).map_err(|_| StarryError::InvalidInput)?;
    let len = buffer.mapped_len();
    if len == 0
        || !start.is_multiple_of(PAGE_SIZE_4K)
        || !len.is_multiple_of(PAGE_SIZE_4K)
        || start.checked_add(len).is_none()
    {
        return Err(StarryError::InvalidInput);
    }
    Ok(SharedMapping::linear(
        PhysAddrRange::from_start_size(PhysAddr::from_usize(start), len),
        Some(buffer),
        crate::mm::OffsetMode::Resolved,
        true,
    ))
}

impl Drop for IonBufferFile {
    fn drop(&mut self) {
        let handle = self.buffer.handle.as_u32();
        debug!("Dropping IonBufferFile, releasing handle: {}", handle);
        // fd 关闭时，向全局 ion 设备发起一次 FREE，确保用户未显式调用
        // ION_IOC_FREE 的情况下，全局 buffer 表里的强引用也会被移除。
        // 物理页的真正释放由最后一个 `Arc<IonBuffer>` 在 Drop 时完成。
        if let Some(dev) = ION_DEVICE.get() {
            dev.release_handle(handle);
        } else {
            error!(
                "Failed to find ion device to free buffer handle: {}",
                handle
            );
        }
    }
}
