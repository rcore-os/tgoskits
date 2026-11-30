use alloc::{sync::Arc, vec::Vec};
use core::any::Any;

use ax_fs_ng::vfs::CachedFile;
use ax_memory_addr::{PhysAddr, PhysAddrRange};
use axfs_ng_vfs::{
    DeviceId, FileNodeOps, FilesystemOps, Metadata, MetadataUpdate, NodeFlags, NodeOps,
    NodePermission, NodeType, RawSpinLock, TypeMap, VfsError, VfsResult,
};
use axpoll::{IoEvents, Pollable};
use inherit_methods_macro::inherit_methods;

use super::{SimpleFs, SimpleFsNode};

/// Mmap behavior for devices.
#[derive(Clone)]
pub enum DeviceMmap {
    /// The device is not mappable (→ ENODEV, matches Linux).
    None,
    /// Maps to a physical address range. The optional retainer keeps
    /// driver-owned backing pages alive for as long as any VMA built
    /// from this mapping exists — pinned by the resulting
    /// [`LinearBackend`] so userspace can't observe freed memory if
    /// the device drops the buffer before munmap.
    Physical(PhysAddrRange, Option<Arc<dyn Any + Send + Sync>>),
    /// Maps to cacheable physical RAM.
    ///
    /// This is for DMA buffers that are normal memory and whose driver/runtime
    /// performs explicit cache maintenance around device access.
    PhysicalCached(PhysAddrRange, Option<Arc<dyn Any + Send + Sync>>),
    /// Maps to an already offset-resolved physical address range.
    ///
    /// This is for file descriptors whose mmap offset is a selector rather than
    /// a byte offset into a linear device, such as io_uring ring offsets.
    PhysicalResolved(PhysAddrRange, Option<Arc<dyn Any + Send + Sync>>),
    /// Cacheable counterpart of [`Self::PhysicalResolved`]: the mmap offset is
    /// a selector (the range is already resolved), but the backing is normal
    /// memory the CPU may cache. GPU host-visible shared memory (e.g. the
    /// virtio-gpu hostmem BAR) lands here — userspace runs atomic RMW on ring
    /// buffers in it, which device-memory mappings would not support.
    PhysicalCachedResolved(PhysAddrRange, Option<Arc<dyn Any + Send + Sync>>),
    /// Maps to an already offset-resolved physical GEM range whose backing
    /// allocation is fully initialized only through complete pages.
    ///
    /// Unlike [`Self::Physical`], this variant caps the mapping length down to
    /// a complete page so a partial final allocation page is never exposed.
    #[cfg(feature = "rknpu")]
    PhysicalResolvedPageCapped(PhysAddrRange, Option<Arc<dyn Any + Send + Sync>>),
    /// Cacheable counterpart of [`Self::PhysicalResolvedPageCapped`].
    #[cfg(feature = "rknpu")]
    PhysicalCachedResolvedPageCapped(PhysAddrRange, Option<Arc<dyn Any + Send + Sync>>),
    /// Maps to an explicit physical page list for this exact mmap request.
    /// The producer has already applied the requested offset and length, so
    /// mmap callers must map these pages in order without adding the offset
    /// again. This covers layouts that are not a single contiguous physical
    /// range, such as BPF ringbuf maps that expose mirrored data pages.
    PhysicalPages(Vec<PhysAddr>, Option<Arc<dyn Any + Send + Sync>>),
    /// Maps to a cached file.
    Cache(CachedFile),
}

/// How a driver supplies an open file description for a special inode.
pub enum DeviceOpenAction {
    /// Use the usual positioned I/O and lifetime hooks on this driver.
    Direct(ax_fs_ng::File),
    /// Open a different device inode selected by this driver.
    Redirect(ax_fs_ng::File),
    /// The driver allocated a per-open session with its own operations.
    Session(Arc<dyn crate::file::FileLike>),
}

/// Trait for device operations.
pub trait DeviceOps: Send + Sync {
    /// Returns the addressable byte length, independently of stat's size field.
    fn len(&self) -> VfsResult<u64> {
        Ok(0)
    }

    /// Flushes device data and, unless `data_only`, its backing metadata.
    fn sync(&self, _data_only: bool) -> VfsResult<()> {
        Err(VfsError::InvalidInput)
    }

    /// Reads data from the device at the specified offset.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize>;
    /// Writes data to the device at the specified offset.
    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize>;
    /// Manipulates the underlying device parameters of special files.
    fn ioctl(
        &self,
        _current: &crate::task::UserTaskRef,
        _cmd: u32,
        _arg: usize,
    ) -> VfsResult<usize> {
        Err(VfsError::NotATty)
    }

    /// Casts the device operations to a dynamic type.
    fn as_any(&self) -> &dyn Any;

    /// Casts the device operations to a [`Pollable`].
    fn as_pollable(&self) -> Option<&dyn Pollable> {
        None
    }

    /// Returns the memory mapping behavior of the device for the given offset.
    ///
    /// # Arguments
    /// * `offset` - The offset from the start of the device
    /// * `length` - The length of the mapping
    fn mmap(&self, _offset: u64, _length: u64) -> DeviceMmap {
        DeviceMmap::None
    }

    /// Returns the flags for the device node.
    fn flags(&self) -> NodeFlags {
        NodeFlags::empty()
    }

    /// Selects the open file implementation after VFS authorization.
    fn open_file(
        &self,
        _current: &crate::task::UserTaskRef,
        file: ax_fs_ng::File,
        _flags: u32,
    ) -> crate::StarryResult<DeviceOpenAction> {
        Ok(DeviceOpenAction::Direct(file))
    }

    /// Called when the device is opened. `exclusive` is true if O_EXCL was set.
    fn open(&self, _exclusive: bool) -> VfsResult<()> {
        Ok(())
    }

    /// Called when the last file descriptor to this device is closed.
    fn close(&self, _exclusive: bool) {}
}

/// A device node in the filesystem.
pub struct Device {
    node: SimpleFsNode,
    ops: Arc<dyn DeviceOps>,
    inode_data: RawSpinLock<TypeMap>,
}

impl Device {
    /// Creates a new device.
    pub fn new(
        fs: Arc<SimpleFs>,
        node_type: NodeType,
        device_id: DeviceId,
        ops: Arc<dyn DeviceOps>,
    ) -> Arc<Self> {
        let node = SimpleFsNode::new(fs, node_type, NodePermission::default());
        node.set_device_id(device_id);
        let mut inode_data = TypeMap::new();
        inode_data.insert(crate::device::ScopedDriver(ops.clone()));
        Arc::new(Self {
            node,
            ops,
            inode_data: RawSpinLock::new(inode_data),
        })
    }

    /// Updates the device ID.
    pub fn set_device_id(&self, device_id: DeviceId) {
        self.node.set_device_id(device_id);
    }
}

#[inherit_methods(from = "self.node")]
impl NodeOps for Device {
    fn inode(&self) -> u64;

    fn metadata(&self) -> VfsResult<Metadata>;

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()>;

    fn filesystem(&self) -> &dyn FilesystemOps;

    fn sync(&self, data_only: bool) -> VfsResult<()> {
        self.ops.sync(data_only)
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn len(&self) -> VfsResult<u64> {
        self.ops.len()
    }

    fn flags(&self) -> NodeFlags {
        self.ops.flags()
    }

    fn inode_user_data(&self) -> Option<&RawSpinLock<TypeMap>> {
        Some(&self.inode_data)
    }
}

impl FileNodeOps for Device {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.ops.read_at(buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        self.ops.write_at(buf, offset)
    }

    fn append(&self, _buf: &[u8]) -> VfsResult<(usize, u64)> {
        Err(VfsError::NotATty)
    }

    fn set_len(&self, _len: u64) -> VfsResult<()> {
        // If can write...
        if self.write_at(b"", 0).is_ok() {
            Ok(())
        } else {
            Err(VfsError::BadFileDescriptor)
        }
    }
}

impl Pollable for dyn DeviceOps {
    fn poll(&self) -> IoEvents {
        if let Some(pollable) = self.as_pollable() {
            pollable.poll()
        } else {
            IoEvents::IN | IoEvents::OUT
        }
    }

    unsafe fn register_shared(
        &self,
        sink: &mut dyn axpoll::SharedRegistrationSink,
        events: IoEvents,
    ) {
        if let Some(pollable) = self.as_pollable() {
            unsafe { pollable.register_shared(sink, events) };
        }
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        if let Some(pollable) = self.as_pollable() {
            unsafe { pollable.register_exclusive(sink, events) };
        }
    }
}
