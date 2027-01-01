//! Ion 设备实现

use alloc::sync::Arc;

use axfs_ng_vfs::{NodeFlags, VfsError, VfsResult};
use sg2002_tpu::ion::{
    IonAllocData, IonBufferManager, IonFdData, IonHandle, IonHandleData, IonHeapData,
    IonHeapManager, IonHeapQuery, IonHeapType, MAX_HEAP_NAME,
    ioctl::{ION_IOC_ALLOC, ION_IOC_FREE, ION_IOC_HEAP_QUERY, ION_IOC_IMPORT},
};

use super::global_ion_buffer_manager;
use crate::{
    StarryError, StarryResult,
    device::DeviceDriver,
    file::{
        FileDescriptor, FileDescriptorReservation, get_file_like,
        ion::{IonBufferFile, ion_mapping},
    },
    mm::{SharedMapping, VmMutPtr, VmPtr},
};

/// Ion 设备
pub struct IonDevice {
    /// 堆管理器
    heap_manager: IonHeapManager,
    /// 缓冲区管理器 (使用全局共享)
    buffer_manager: Arc<IonBufferManager>,
}

impl IonDevice {
    /// Creates an Ion device bound to the TPU's [`dma_api::DeviceDma`] capability.
    pub fn new(dma: dma_api::DeviceDma) -> Self {
        Self {
            heap_manager: IonHeapManager::new(dma),
            buffer_manager: global_ion_buffer_manager(),
        }
    }

    /// 处理 ION_IOC_ALLOC 命令
    fn handle_alloc(
        &self,
        current: &crate::task::UserTaskRef,
        user_ptr: usize,
    ) -> StarryResult<usize> {
        debug!("Processing ION_IOC_ALLOC");

        // 从用户空间读取分配数据
        let alloc_data = unsafe {
            (user_ptr as *const IonAllocData)
                .vm_read_uninit(current)?
                .assume_init()
        };

        debug!(
            "Alloc request: len={}, heap_id_mask=0x{:x}, flags=0x{:x}",
            alloc_data.len, alloc_data.heap_id_mask, alloc_data.flags
        );

        // 选择堆类型（简化处理，优先选择 DMA coherent）
        let heap_type = if (alloc_data.heap_id_mask & (1 << IonHeapType::DmaCoherent as u32)) != 0 {
            IonHeapType::DmaCoherent
        } else if (alloc_data.heap_id_mask & (1 << IonHeapType::Carveout as u32)) != 0 {
            IonHeapType::Carveout
        } else if (alloc_data.heap_id_mask & (1 << IonHeapType::System as u32)) != 0 {
            IonHeapType::System
        } else {
            error!(
                "No supported heap type in mask: 0x{:x}",
                alloc_data.heap_id_mask
            );
            return Err(StarryError::InvalidInput);
        };

        let len = usize::try_from(alloc_data.len).map_err(|_| StarryError::InvalidInput)?;
        // 分配缓冲区
        let buffer = self.heap_manager.alloc_buffer(len, 1, heap_type)?;

        let reservation = FileDescriptorReservation::new()?;
        let fd = reservation.fd();
        let phys_addr = buffer.dma_addr().as_u64();
        let handle = buffer.handle.as_u32();
        self.buffer_manager.register_buffer(buffer.clone())?;
        // Until copyout succeeds, dropping the file removes the registered
        // handle and dropping the reservation returns the unpublished slot.
        let file = Arc::try_new(IonBufferFile::new(buffer)).map_err(|_| StarryError::NoMemory)?;
        let mut result_data = alloc_data;
        result_data.fd = fd as u32;
        result_data.paddr = phys_addr;
        (user_ptr as *mut IonAllocData).vm_write(current, result_data)?;
        reservation.install(FileDescriptor {
            inner: file,
            cloexec: false,
        });

        info!(
            "Allocated Ion buffer: fd={}, handle={}, phys_addr=0x{:x}, size={}",
            fd, handle, phys_addr, alloc_data.len
        );

        Ok(0)
    }

    /// 处理 ION_IOC_FREE 命令
    fn handle_free(
        &self,
        current: &crate::task::UserTaskRef,
        user_ptr: usize,
    ) -> StarryResult<usize> {
        debug!("Processing ION_IOC_FREE");

        // 从用户空间读取句柄数据
        let handle_data = unsafe {
            (user_ptr as *const IonHandleData)
                .vm_read_uninit(current)?
                .assume_init()
        };

        self.release_handle(handle_data.handle);
        Ok(0)
    }

    /// Releases the global ownership of a buffer without interpreting a user pointer.
    pub(crate) fn release_handle(&self, handle_value: u32) {
        let handle = IonHandle(handle_value);
        debug!("Releasing buffer with handle: {:?}", handle);

        // 仅从全局表中移除强引用；物理页的释放交给最后一个
        // `Arc<IonBuffer>` 在 Drop 中完成（可能是全局表、fd 或 mmap 所持的那一份）。
        // 允许 "未找到"，因为 IonBufferFile::Drop 也会调用 FREE，会出现重复释放。
        match self.buffer_manager.unregister_buffer(handle) {
            Ok(_buffer) => {
                info!("Unregistered Ion buffer: handle={}", handle_value);
            }
            Err(err) => {
                debug!(
                    "ION_IOC_FREE: handle {} not in global table ({:?})",
                    handle_value, err
                );
            }
        }
    }

    /// 处理 ION_IOC_IMPORT 命令
    fn handle_import(
        &self,
        current: &crate::task::UserTaskRef,
        user_ptr: usize,
    ) -> StarryResult<usize> {
        debug!("Processing ION_IOC_IMPORT");

        // 从用户空间读取 FD 数据
        let fd_data = unsafe {
            (user_ptr as *const IonFdData)
                .vm_read_uninit(current)?
                .assume_init()
        };

        debug!("Import request: fd={}", fd_data.fd);

        let file = get_file_like(fd_data.fd).map_err(|_| StarryError::InvalidInput)?;
        let ion_file = file
            .downcast_arc::<IonBufferFile>()
            .map_err(|_| StarryError::InvalidInput)?;
        let buffer = ion_file.buffer();
        if !buffer.belongs_to(self.heap_manager.dma()) {
            return Err(StarryError::InvalidInput);
        }
        let max_addr = sg2002_tpu::tpu::TPU_DMA_MAX_ADDR;
        let align = sg2002_tpu::tpu::TPU_DMA_ALIGN as u64;
        let start = buffer.dma_addr().as_u64();
        let len = buffer.mapped_len();
        if len == 0
            || (start & (align - 1)) != 0
            || start
                .checked_add((len - 1) as u64)
                .is_none_or(|last| last > max_addr)
        {
            return Err(StarryError::InvalidInput);
        }
        let handle = buffer.handle;

        // 返回结果
        let mut result_data = fd_data;
        result_data.handle = handle.as_u32();

        (user_ptr as *mut IonFdData).vm_write(current, result_data)?;

        info!(
            "Imported Ion buffer: fd={}, handle={}",
            fd_data.fd, result_data.handle
        );
        Ok(0)
    }

    /// 处理 ION_IOC_HEAP_QUERY 命令
    fn handle_heap_query(
        &self,
        current: &crate::task::UserTaskRef,
        user_ptr: usize,
    ) -> StarryResult<usize> {
        debug!("Processing ION_IOC_HEAP_QUERY");

        // 从用户空间读取查询数据
        let mut heap_query = unsafe {
            (user_ptr as *const IonHeapQuery)
                .vm_read_uninit(current)?
                .assume_init()
        };

        debug!(
            "Heap query request: cnt={}, heaps=0x{:x}",
            heap_query.cnt, heap_query.heaps
        );

        // 定义支持的堆类型信息
        let supported_heaps = [
            (IonHeapType::System, "system", 0),
            (IonHeapType::DmaCoherent, "dma_coherent", 1),
            (IonHeapType::Carveout, "carveout", 2),
        ];

        let available_heap_count = supported_heaps.len() as u32;
        let requested_count = heap_query.cnt.min(available_heap_count);

        // 如果用户提供了堆缓冲区指针，填充堆信息
        if heap_query.heaps != 0 && requested_count > 0 {
            let heap_data_ptr = heap_query.heaps as *mut IonHeapData;

            for (i, &(heap_type, name, heap_id)) in supported_heaps
                .iter()
                .enumerate()
                .take(requested_count as usize)
            {
                let mut heap_data = IonHeapData {
                    name: [0; MAX_HEAP_NAME],
                    type_: heap_type as u32,
                    heap_id,
                    reserved0: 0,
                    reserved1: 0,
                    reserved2: 0,
                };

                // 复制堆名称
                let name_bytes = name.as_bytes();
                let copy_len = name_bytes.len().min(MAX_HEAP_NAME - 1);
                heap_data.name[..copy_len].copy_from_slice(&name_bytes[..copy_len]);

                // 写入堆数据
                let item_ptr = unsafe { heap_data_ptr.add(i) };
                item_ptr.vm_write(current, heap_data)?;

                info!(
                    "Added heap {}: type={}, heap_id={}, name={}",
                    i, heap_type as u32, heap_id, name
                );
            }
        }

        // 更新返回的堆数量
        heap_query.cnt = available_heap_count;

        // 写回结果
        (user_ptr as *mut IonHeapQuery).vm_write(current, heap_query)?;

        info!(
            "Heap query completed: {} heaps available, {} requested",
            available_heap_count, requested_count
        );
        Ok(0)
    }
}

impl DeviceDriver for IonDevice {
    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
        // Ion 设备不支持直接读写
        Ok(0)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        // Ion 设备不支持直接读写
        Ok(0)
    }

    fn ioctl(&self, current: &crate::task::UserTaskRef, cmd: u32, arg: usize) -> VfsResult<usize> {
        let result = match cmd {
            ION_IOC_HEAP_QUERY => self.handle_heap_query(current, arg),
            ION_IOC_ALLOC => self.handle_alloc(current, arg),
            ION_IOC_FREE => self.handle_free(current, arg),
            ION_IOC_IMPORT => self.handle_import(current, arg),
            _ => {
                warn!("Unsupported Ion ioctl command: 0x{:x}", cmd);
                return Err(VfsError::Unsupported);
            }
        };
        result.map_err(Into::into)
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE
    }

    fn shared_mapping(&self, offset: u64, length: u64) -> Option<SharedMapping> {
        let handle = IonHandle(u32::try_from(offset).ok()?);
        let buffer = self.buffer_manager.get_buffer(handle).ok()?;
        if !buffer.belongs_to(self.heap_manager.dma()) || length > buffer.mapped_len() as u64 {
            return None;
        }
        ion_mapping(buffer).ok()
    }
}

impl Drop for IonDevice {
    fn drop(&mut self) {
        warn!("Ion device is being dropped, cleaning up buffers");
        self.buffer_manager.cleanup_all();
    }
}
