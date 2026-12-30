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

/// Creates a filesystem from one prepared immutable file data owner.
///
/// Prepare outside namespace/topology/device binding locks. The handle must
/// retain its actual opened-device lease as well as the native backing owner.
/// `source_name` is diagnostic text captured by the caller, never an I/O path.
/// `source_access` must reflect the same binding as `data`, including later
/// restrictions imposed on the underlying device.
#[cfg(all(feature = "native-block", feature = "vfs"))]
pub fn new_from_file(
    data: crate::file::FileDataHandle,
    source_name: alloc::string::String,
    kind: BlockFilesystemType,
    source_access: Arc<dyn crate::block_filesystem::BlockSourceAccess>,
    read_only: bool,
) -> VfsResult<Filesystem> {
    let publication = crate::mounts::registry().begin()?;
    let access = crate::block_filesystem::BlockFilesystemAccess::file(read_only, source_access)?;
    let device = crate::block::file_image::FileImageDevice::new(data, source_name, read_only)?;
    let region = BlockRegion::from_num_blocks(device.num_blocks());
    let filesystem = block_backend(kind)?.mount(
        crate::filesystem_domain(),
        Box::new(device),
        region,
        access,
        crate::block_filesystem::page_cache_host(),
    )?;
    publication.track(&filesystem);
    Ok(filesystem)
}

#[cfg(all(feature = "vfs", feature = "native-block"))]
fn regions_overlap(left: BlockRegion, right: BlockRegion) -> bool {
    left.start_lba < right.end_lba && right.start_lba < left.end_lba
}

#[cfg(all(feature = "vfs", feature = "native-block"))]
fn has_overlapping_entry(
    registry: &[NativeFilesystem],
    device: &alloc::sync::Weak<DeviceRef>,
    region: BlockRegion,
) -> bool {
    registry
        .iter()
        .any(|entry| entry.device.ptr_eq(device) && regions_overlap(entry.region, region))
}

/// Opens a physical volume strictly read-only without journal replay or any
/// writable authority. Rejects live overlapping mounts, conflicting volume
/// owners, and malformed or dirty filesystems without modifying the device.
#[cfg(all(feature = "vfs", feature = "native-block"))]
pub(crate) fn new_strict_read_only_from_handle(
    dev: Arc<DeviceRef>,
    descriptor: &ax_block::VolumeDescriptor,
    kind: BlockFilesystemType,
) -> VfsResult<Filesystem> {
    let publication = crate::mounts::registry().begin()?;
    let region = descriptor.region();
    dev.validate_volume_descriptor(descriptor)
        .map_err(block_error_to_vfs_error)?;
    let device = Arc::downgrade(&dev);
    let overlapping = {
        let mut registry = NATIVE_FILESYSTEMS.lock();
        registry.retain(|entry| entry.filesystem.is_alive());
        has_overlapping_entry(&registry, &device, region)
    };
    if overlapping {
        return Err(axfs_ng_vfs::VfsError::ResourceBusy);
    }
    let lease = dev
        .open_volume(descriptor, ax_block::VolumeAccess::ReadOnly)
        .map_err(block_error_to_vfs_error)?;
    let access = crate::block_filesystem::BlockFilesystemAccess::volume_strict_read_only(
        lease.permissions(),
    )?;
    let backend: Box<dyn FsBlockDevice> = Box::new(lease);
    let filesystem = block_backend(kind)?.mount(
        crate::filesystem_domain(),
        backend,
        region,
        access,
        crate::block_filesystem::page_cache_host(),
    )?;
    filesystem.set_readonly(true)?;
    publication.track(&filesystem);
    let inserted = {
        let mut registry = NATIVE_FILESYSTEMS.lock();
        registry.retain(|entry| entry.filesystem.is_alive());
        if has_overlapping_entry(&registry, &device, region) {
            false
        } else {
            registry.push(NativeFilesystem {
                device,
                region,
                kind,
                filesystem: filesystem.downgrade(),
            });
            true
        }
    };
    if !inserted {
        drop(filesystem);
        return Err(axfs_ng_vfs::VfsError::ResourceBusy);
    }
    Ok(filesystem)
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
    crate::synchronous(mount_volume::<false>(dev, descriptor, kind, readonly))
}

/// Opens a volume with asynchronous backend recovery and construction.
/// The publication admission and device lease stay owned until completion.
#[cfg(all(feature = "vfs", feature = "native-block"))]
pub async fn new_from_handle_async(
    dev: Arc<DeviceRef>,
    descriptor: &ax_block::VolumeDescriptor,
    kind: BlockFilesystemType,
    readonly: bool,
) -> VfsResult<Filesystem> {
    mount_volume::<true>(dev, descriptor, kind, readonly).await
}

#[cfg(feature = "native-block")]
async fn mount_volume<const ASYNC: bool>(
    dev: Arc<DeviceRef>,
    descriptor: &ax_block::VolumeDescriptor,
    kind: BlockFilesystemType,
    readonly: bool,
) -> VfsResult<Filesystem> {
    let publication = crate::mounts::registry().begin()?;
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
            return Err(axfs_ng_vfs::VfsError::ResourceBusy);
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
    let access =
        crate::block_filesystem::BlockFilesystemAccess::volume(readonly, lease.permissions())?;
    let backend: Box<dyn FsBlockDevice> = Box::new(lease);
    let provider = block_backend(kind)?;
    let domain = crate::filesystem_domain();
    let cache = crate::block_filesystem::page_cache_host();
    let filesystem = if ASYNC {
        provider
            .mount_async(domain, backend, region, access, cache)
            .await?
    } else {
        provider.mount(domain, backend, region, access, cache)?
    };
    filesystem.set_readonly(readonly || filesystem.is_readonly())?;
    publication.track(&filesystem);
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
