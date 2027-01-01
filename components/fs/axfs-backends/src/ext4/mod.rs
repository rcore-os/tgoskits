#[cfg(not(feature = "rsext4"))]
mod kext4;
pub(crate) mod probe;
#[cfg(feature = "rsext4")]
mod rsext4;

use alloc::{boxed::Box, string::String, sync::Arc};

use ax_block::{BlockDevice, BlockResult, block::BlockRegion};
use ax_fs_ng::{
    BlockFilesystemType,
    block_filesystem::{
        self, BlockFilesystemAccess, BlockFilesystemBackend, BlockFilesystemGrower,
        PreparedBlockFilesystem,
    },
};
#[cfg(feature = "rsext4")]
use axfs_ng_vfs::VfsError;
use axfs_ng_vfs::{CacheHost, Filesystem, VfsDomain, VfsResult};

#[cfg(feature = "rsext4")]
use self::rsext4::{Ext4Filesystem, MountedExt4, ext4_error_to_vfs_error, prepare_root_growth};

struct Ext4Backend;

impl BlockFilesystemBackend for Ext4Backend {
    fn probe(&self, device: &mut dyn BlockDevice, region: BlockRegion) -> BlockResult<bool> {
        probe::matches_format(device, region)
    }

    fn read_uuid(
        &self,
        device: &mut dyn BlockDevice,
        region: BlockRegion,
    ) -> VfsResult<Option<String>> {
        probe::read_uuid(device, region)
    }

    #[cfg(not(feature = "rsext4"))]
    fn mount(
        &self,
        domain: &Arc<VfsDomain>,
        device: Box<dyn BlockDevice>,
        region: BlockRegion,
        access: BlockFilesystemAccess,
        cache: Arc<dyn CacheHost>,
    ) -> VfsResult<Filesystem> {
        kext4::wait(self.mount_async(domain, device, region, access, cache))
    }

    #[cfg(not(feature = "rsext4"))]
    fn mount_async<'a>(
        &'a self,
        domain: &'a Arc<VfsDomain>,
        device: Box<dyn BlockDevice>,
        region: BlockRegion,
        access: BlockFilesystemAccess,
        cache: Arc<dyn CacheHost>,
    ) -> axfs_ng_vfs::VfsFuture<'a, Filesystem> {
        Box::pin(kext4::mount(domain, device, region, access, cache))
    }

    #[cfg(feature = "rsext4")]
    fn mount(
        &self,
        domain: &Arc<VfsDomain>,
        device: Box<dyn BlockDevice>,
        region: BlockRegion,
        access: BlockFilesystemAccess,
        cache: Arc<dyn CacheHost>,
    ) -> VfsResult<Filesystem> {
        if access.is_strict_read_only() {
            return Ext4Filesystem::new_strict_read_only(
                device,
                region,
                access.into_permissions(),
                domain,
                cache,
            );
        }
        let readonly = access.is_read_only();
        let replay_journal = !readonly || !access.source_read_only()?;
        Ext4Filesystem::new_with_access(
            device,
            region,
            readonly,
            replay_journal,
            access.into_permissions(),
            domain,
            cache,
        )
    }

    fn grower(&self) -> Option<&dyn BlockFilesystemGrower> {
        Some(self)
    }
}

#[cfg(feature = "rsext4")]
struct PreparedExt4 {
    mounted: MountedExt4,
}

#[cfg(feature = "rsext4")]
impl PreparedBlockFilesystem for PreparedExt4 {
    fn into_filesystem(
        self: Box<Self>,
        domain: &Arc<VfsDomain>,
        cache: Arc<dyn CacheHost>,
    ) -> VfsResult<Filesystem> {
        Ext4Filesystem::from_mounted(self.mounted, None, domain, cache)
    }
}

impl BlockFilesystemGrower for Ext4Backend {
    #[cfg(not(feature = "rsext4"))]
    fn prepare(
        &self,
        device: Box<dyn BlockDevice>,
        region: BlockRegion,
    ) -> VfsResult<Box<dyn PreparedBlockFilesystem>> {
        kext4::grow::prepare(device, region)
    }

    #[cfg(feature = "rsext4")]
    fn prepare(
        &self,
        device: Box<dyn BlockDevice>,
        region: BlockRegion,
    ) -> VfsResult<Box<dyn PreparedBlockFilesystem>> {
        let target_bytes = region
            .num_blocks()
            .checked_mul(device.block_size() as u64)
            .ok_or(VfsError::InvalidInput)?;
        let mut session = prepare_root_growth(device, region).map_err(ext4_error_to_vfs_error)?;
        let stats = session.statfs();
        let current_bytes = stats
            .total_blocks
            .checked_mul(stats.block_size)
            .ok_or(VfsError::InvalidData)?;
        if let Some(capacity) = session
            .growth_capacity_if_supported(target_bytes)
            .map_err(ext4_error_to_vfs_error)?
            && capacity > current_bytes
        {
            log::info!("growing ext4 root from {current_bytes} to {capacity} bytes");
            session = session
                .grow_to_current_capacity()
                .map_err(ext4_error_to_vfs_error)?;
        }
        let mounted = session.publish().map_err(ext4_error_to_vfs_error)?;
        Ok(Box::new(PreparedExt4 { mounted }))
    }
}

/// Registers ext4 before the runtime starts mount and boot volume discovery.
pub fn register_ext4() -> VfsResult<()> {
    block_filesystem::register(BlockFilesystemType::new("ext4"), &Ext4Backend)?;
    let backend = if cfg!(feature = "rsext4") {
        "rsext4"
    } else {
        "kext4"
    };
    log::info!("ext4: registered {backend}");
    Ok(())
}

#[cfg(all(
    test,
    any(feature = "host-image-tests", all(feature = "memory", feature = "vfs"))
))]
pub(crate) fn test_register_ext4() {
    static REGISTERED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    REGISTERED.get_or_init(|| register_ext4().expect("test ext4 registration succeeds"));
}

#[cfg(all(
    test,
    any(
        feature = "host-image-tests",
        feature = "rsext4",
        all(feature = "host-test", feature = "vfs")
    )
))]
pub(crate) fn mount_test_volume(
    device: Box<dyn BlockDevice>,
    region: BlockRegion,
    readonly: bool,
    permissions: Option<ax_block::VolumePermissions>,
) -> VfsResult<Filesystem> {
    let access = if let Some(permissions) = permissions {
        BlockFilesystemAccess::volume(readonly, permissions)?
    } else {
        let source = if device.is_read_only() {
            ax_block::VolumeAccess::ReadOnly
        } else {
            ax_block::VolumeAccess::ReadWrite
        };
        BlockFilesystemAccess::file(readonly, Arc::new(source))?
    };
    Ext4Backend.mount(
        ax_fs_ng::filesystem_domain(),
        device,
        region,
        access,
        ax_fs_ng::block_filesystem::page_cache_host(),
    )
}

#[cfg(all(test, feature = "host-image-tests"))]
mod boot_tests;
