#[cfg(feature = "native-block")]
use alloc::boxed::Box;
use alloc::sync::Arc;

use axfs_ng_vfs::{Filesystem, VfsResult};

#[cfg(feature = "native-block")]
use crate::BlockFilesystemType;
use crate::DeviceRef;
#[cfg(feature = "native-block")]
use crate::block::BlockRegion;
#[cfg(feature = "native-block")]
use crate::block::FsBlockDevice;
#[cfg(feature = "native-block")]
use crate::block_error_to_vfs_error;

#[cfg(feature = "native-block")]
struct NativeFilesystem {
    device: alloc::sync::Weak<DeviceRef>,
    region: BlockRegion,
    kind: BlockFilesystemType,
    filesystem: axfs_ng_vfs::WeakFilesystem,
}

// This weak lookup only deduplicates published filesystems. Physical leases
// arbitrate construction and maintenance. Never hold this lock across device I/O.
#[cfg(feature = "native-block")]
static NATIVE_FILESYSTEMS: crate::os::sync::Mutex<alloc::vec::Vec<NativeFilesystem>> =
    crate::os::sync::Mutex::new(alloc::vec::Vec::new());

/// Opens a physical volume described by a current layout observation.
///
/// The descriptor must belong to `dev`; stale layouts and conflicting access
/// owners are rejected before filesystem construction. Read-only publication
/// may first perform journal recovery under exclusive write access.
#[cfg(all(feature = "vfs", feature = "native-block"))]
pub fn new_from_handle(
    dev: Arc<DeviceRef>,
    descriptor: &ax_block::VolumeDescriptor,
    kind: BlockFilesystemType,
    readonly: bool,
) -> VfsResult<Filesystem> {
    new_from_handle_with_kind_readonly(dev, descriptor, kind, readonly)
}

/// Creates a filesystem using on-demand file I/O.
///
/// A device backend must retain its own open reference so the source remains
/// bound until the final filesystem I/O owner has released it.
/// I/O and flush errors propagate through the filesystem's block-I/O boundary.
#[cfg(all(feature = "native-block", feature = "vfs"))]
pub fn new_from_file(
    backend: crate::file::FileBackend,
    kind: BlockFilesystemType,
    read_only: bool,
) -> VfsResult<Filesystem> {
    let device = crate::block::file_image::FileImageDevice::new(backend, read_only)?;
    let region = BlockRegion::from_num_blocks(device.num_blocks());
    block_backend(kind)?.mount(
        crate::filesystem_domain(),
        Box::new(device),
        region,
        read_only,
        crate::block_filesystem::page_cache_host(),
        None,
    )
}

/// Mounts a loop image through a producer-bound native resident endpoint.
///
/// `opened` retains the actual DeviceOpen lease. The loop owner must obtain
/// `endpoint` from that same binding and keep publishing readonly/rundown
/// changes through its sole ResidentLoopBinding controller. No arbitrary
/// OpenedFileIo implementation gains independence through this entry point.
#[cfg(all(feature = "native-block", feature = "vfs"))]
pub fn new_from_resident_loop(
    opened: crate::file::FileBackend,
    endpoint: crate::file::NativeLoopEndpoint,
    kind: BlockFilesystemType,
    read_only: bool,
) -> VfsResult<Filesystem> {
    let device =
        crate::block::file_image::FileImageDevice::new_resident_loop(opened, endpoint, read_only)?;
    let region = BlockRegion::from_num_blocks(device.num_blocks());
    block_backend(kind)?.mount(
        crate::filesystem_domain(),
        Box::new(device),
        region,
        read_only,
        crate::block_filesystem::page_cache_host(),
        None,
    )
}

#[cfg(feature = "native-block")]
pub(crate) fn new_from_handle_with_kind(
    dev: Arc<DeviceRef>,
    descriptor: &ax_block::VolumeDescriptor,
    kind: BlockFilesystemType,
) -> VfsResult<Filesystem> {
    new_from_handle_with_kind_readonly(dev, descriptor, kind, false)
}

#[cfg(feature = "native-block")]
pub(crate) fn new_from_handle_with_kind_readonly(
    dev: Arc<DeviceRef>,
    descriptor: &ax_block::VolumeDescriptor,
    kind: BlockFilesystemType,
    readonly: bool,
) -> VfsResult<Filesystem> {
    let region = descriptor.region();
    dev.validate_volume_descriptor(descriptor)
        .map_err(block_error_to_vfs_error)?;
    let device = Arc::downgrade(&dev);
    let mounted = {
        let mut registry = NATIVE_FILESYSTEMS.lock();
        registry.retain(|entry| entry.filesystem.is_alive());
        registry
            .iter()
            .find(|entry| entry.region == region && entry.device.ptr_eq(&device))
            .map(|entry| (entry.kind, entry.filesystem.clone()))
    };
    // A failed upgrade can release a partially retained backend; its final
    // destructor must also run after releasing the registry lock.
    if let Some((mounted_kind, filesystem)) =
        mounted.and_then(|(kind, mounted)| mounted.upgrade().map(|fs| (kind, fs)))
    {
        if mounted_kind != kind {
            return Err(axfs_ng_vfs::VfsError::InvalidInput);
        }
        // Remount updates this shared superblock state. A construction-time
        // snapshot would accept or reject later mounts using stale policy.
        if filesystem.is_readonly() != readonly {
            return Err(axfs_ng_vfs::VfsError::ResourceBusy);
        }
        return Ok(filesystem);
    }
    // Retain the writable device's original authority for recovery or remount.
    // A read-only publication revokes current writes without losing that grant.
    let preparation_access = if dev.device_info().read_only {
        ax_block::VolumeAccess::ReadOnly
    } else {
        ax_block::VolumeAccess::ReadWrite
    };
    let lease = dev
        .open_volume(descriptor, preparation_access)
        .map_err(block_error_to_vfs_error)?;
    let permissions = lease.permissions();
    let backend: Box<dyn FsBlockDevice> = Box::new(lease);
    let filesystem = block_backend(kind)?.mount(
        crate::filesystem_domain(),
        backend,
        region,
        readonly,
        crate::block_filesystem::page_cache_host(),
        Some(permissions),
    )?;
    filesystem.set_readonly(readonly || filesystem.is_readonly())?;
    let mut registry = NATIVE_FILESYSTEMS.lock();
    registry.push(NativeFilesystem {
        device,
        region,
        kind,
        filesystem: filesystem.downgrade(),
    });
    Ok(filesystem)
}

#[cfg(not(feature = "native-block"))]
pub(crate) fn new_from_handle_with_kind(
    _dev: Arc<DeviceRef>,
    _descriptor: &ax_block::VolumeDescriptor,
    _kind: crate::BlockFilesystemType,
) -> VfsResult<Filesystem> {
    Err(axfs_ng_vfs::VfsError::OperationNotSupported)
}

#[cfg(not(feature = "native-block"))]
pub(crate) fn new_from_handle_with_kind_readonly(
    _dev: Arc<DeviceRef>,
    _descriptor: &ax_block::VolumeDescriptor,
    _kind: crate::BlockFilesystemType,
    _readonly: bool,
) -> VfsResult<Filesystem> {
    Err(axfs_ng_vfs::VfsError::OperationNotSupported)
}

#[cfg(feature = "native-block")]
fn block_backend(
    kind: BlockFilesystemType,
) -> VfsResult<&'static dyn crate::block_filesystem::BlockFilesystemBackend> {
    crate::block_filesystem::lookup(kind).ok_or(axfs_ng_vfs::VfsError::OperationNotSupported)
}

/// Publishes an already prepared mount; disk recovery and GPT I/O finish before
/// entering the registry. Physical access admission owns geometry exclusion.
#[cfg(feature = "native-block")]
pub(crate) fn publish_prepared_block(
    dev: Arc<DeviceRef>,
    region: BlockRegion,
    kind: BlockFilesystemType,
    mounted: Box<dyn crate::block_filesystem::PreparedBlockFilesystem>,
) -> VfsResult<Filesystem> {
    let filesystem = mounted.into_filesystem(
        crate::filesystem_domain(),
        crate::block_filesystem::page_cache_host(),
    )?;
    let mut registry = NATIVE_FILESYSTEMS.lock();
    registry.retain(|entry| entry.filesystem.is_alive());
    registry.push(NativeFilesystem {
        device: Arc::downgrade(&dev),
        region,
        kind,
        filesystem: filesystem.downgrade(),
    });
    Ok(filesystem)
}
