//! Independent boot-time partition and filesystem growth before publication.
//!
//! Partition growth runs first, like growpart. Filesystem growth then uses the
//! validated final volume, like resize2fs, without keeping an old-range owner.

#[cfg(feature = "native-block")]
use super::probe::region_from_volume;
use super::{
    probe::{collect_device_root_candidates, collect_partitions},
    selector::select_explicit_root,
    *,
};
use crate::block::FsBlockDevice;
#[cfg(feature = "native-block")]
use crate::block_filesystem::{BlockFilesystemGrower, PreparedBlockFilesystem};

/// Applies the boot growth policy to the actual selected writable root.
/// Mount access is independent of this policy; ordinary mount callers never
/// enter this path. Missing resizer capabilities preserve the existing volume.
pub(super) fn grow_selected_root(
    selected: &mut DiscoveredDisk,
    expected: &RootCandidate,
    selector: Option<&RootSelector>,
    action: RootAction,
) -> axfs_ng_vfs::VfsResult<Option<axfs_ng_vfs::Filesystem>> {
    if action == RootAction::MountReadOnly {
        return Ok(None);
    }
    #[cfg(feature = "native-block")]
    return grow_native_root(selected, expected, selector);
    #[cfg(not(feature = "native-block"))]
    {
        let _ = (selected, expected, selector);
        Ok(None)
    }
}

/// Revalidates geometry and identity after failed optional preparation.
/// The failed session and maintenance owner must already have been dropped.
pub(super) fn refresh_root_layout(
    selected: &mut DiscoveredDisk,
    expected: &RootCandidate,
    selector: Option<&RootSelector>,
) -> axfs_ng_vfs::VfsResult<()> {
    let layout = selected
        .handle
        .describe_volume(BlockRegion::from_num_blocks(
            selected.handle.device_info().num_blocks,
        ))
        .map_err(crate::block_error_to_vfs_error)?;
    let mut probe = selected
        .handle
        .open_volume(&layout, ax_block::VolumeAccess::ReadOnly)
        .map_err(crate::block_error_to_vfs_error)?;
    let (raw, partitions) = refresh_root_device(&mut probe, expected, selector)?;
    selected.layout = layout;
    selected.raw_filesystem = raw;
    selected.partitions = partitions;
    Ok(())
}

/// Rereads media rather than trusting a layout cached before failed preparation.
/// The caller retains a read lease through both the table scan and identity probes.
fn refresh_root_device(
    device: &mut dyn FsBlockDevice,
    expected: &RootCandidate,
    selector: Option<&RootSelector>,
) -> axfs_ng_vfs::VfsResult<(Option<BlockFilesystemType>, Vec<DetectedPartition>)> {
    let scan = crate::volume::scan_volumes(
        &mut crate::volume::DeviceReader::new(device),
        DiskId(expected.disk_index as u64),
    )
    .map_err(root_volume_error)?;
    validate_root_selection(device, &scan, expected, selector)
}

/// Rechecks the original choice while the caller retains maintenance or a read lease.
/// Only an unchanged origin and nonshrinking capacity may survive preparation;
/// table identity, labels, format and the explicit selector must still match.
fn validate_root_selection(
    device: &mut dyn FsBlockDevice,
    scan: &crate::volume::VolumeScan,
    expected: &RootCandidate,
    selector: Option<&RootSelector>,
) -> axfs_ng_vfs::VfsResult<(Option<BlockFilesystemType>, Vec<DetectedPartition>)> {
    let (raw, _, _, partitions) = collect_partitions(device, scan.volumes.clone());
    let index = expected.partition.as_ref().map(|part| part.info.index);
    // Default selection was a global decision. Retain its chosen identity;
    // a per-device snapshot must not rerun that policy or select a new root.
    if let Some(selector) = selector {
        let probe = matches!(selector, RootSelector::FsUuid(_)).then_some(device);
        let candidates = collect_device_root_candidates(
            probe,
            expected.disk_index,
            &expected.device_name,
            raw,
            &partitions,
        )?;
        if select_explicit_root(&candidates, selector) != Some((expected.disk_index, index)) {
            return Err(VfsError::NoSuchDevice);
        }
    }
    if let Some(previous) = &expected.partition {
        let current = partitions
            .iter()
            .find(|part| part.info.index == previous.info.index)
            .ok_or(VfsError::NoSuchDevice)?;
        let mut identity = previous.info.clone();
        // A completed or interrupted resizer may enlarge this same partition.
        // Its start, table kind, UUID, label and filesystem type cannot change.
        identity.region.end_lba = current.info.region.end_lba;
        if current.info.region.end_lba < previous.info.region.end_lba
            || current.info != identity
            || current.filesystem != previous.filesystem
        {
            return Err(VfsError::InvalidData);
        }
    } else if scan.volumes.len() != 1 || scan.volumes[0].table_kind != VolumeTableKind::Raw {
        return Err(VfsError::InvalidData);
    }
    Ok((raw, partitions))
}

#[cfg(feature = "native-block")]
fn grow_native_root(
    selected: &mut DiscoveredDisk,
    expected: &RootCandidate,
    selector: Option<&RootSelector>,
) -> axfs_ng_vfs::VfsResult<Option<axfs_ng_vfs::Filesystem>> {
    let index = expected.partition.as_ref().map(|part| part.info.index);
    let handle = selected.handle.clone();
    // Maintenance drains the cache, so reject ineligible devices before taking it.
    if handle.device_info().read_only || !handle.supports_flush() {
        return Ok(None);
    }
    let kind = selected_filesystem_type(selected.raw_filesystem, &selected.partitions, index);
    let grower = kind
        .and_then(crate::block_filesystem::lookup)
        .and_then(|backend| backend.grower());
    let mut maintenance = handle.maintain().map_err(crate::block_error_to_vfs_error)?;
    let Some(GrownRoot { scan, filesystem }) =
        grow_root_device(&mut maintenance, expected, selector, grower)?
    else {
        return Ok(None);
    };
    let partition_id = index.map_or(0, |index| index + 1);
    let region = scan
        .volumes
        .iter()
        .find(|volume| volume.partition_id.0 as usize == partition_id)
        .map(region_from_volume)
        .ok_or(VfsError::InvalidData)?;
    let (raw, _, _, partitions) = collect_partitions(maintenance.device_mut(), scan.volumes);
    selected.raw_filesystem = raw;
    selected.partitions = partitions;
    selected.layout = handle
        .describe_volume(BlockRegion::from_num_blocks(
            handle.device_info().num_blocks,
        ))
        .map_err(crate::block_error_to_vfs_error)?;
    let (Some(kind), Some(mounted)) = (kind, filesystem) else {
        return Ok(None);
    };
    maintenance
        .publish(region, ax_block::VolumeAccess::ReadWrite)
        .map_err(crate::block_error_to_vfs_error)?;
    fs::publish_prepared_block(handle, region, kind, mounted).map(Some)
}

#[cfg(feature = "native-block")]
struct GrownRoot {
    scan: crate::volume::VolumeScan,
    filesystem: Option<alloc::boxed::Box<dyn PreparedBlockFilesystem>>,
}

/// Performs independent partition growth, then prepares a filesystem within its
/// validated final bounds. A failed partition resize is reported separately;
/// filesystem recovery still decides whether that volume can be mounted.
#[cfg(feature = "native-block")]
fn grow_root_device(
    maintenance: &mut ax_block::DiskMaintenance,
    expected: &RootCandidate,
    selector: Option<&RootSelector>,
    grower: Option<&dyn BlockFilesystemGrower>,
) -> axfs_ng_vfs::VfsResult<Option<GrownRoot>> {
    use crate::volume::PartitionId;
    let disk_index = expected.disk_index;
    let index = expected.partition.as_ref().map(|part| part.info.index);
    if maintenance.device_mut().is_read_only() || !maintenance.device_mut().supports_flush() {
        return Ok(None);
    }
    let partition = PartitionId(
        u32::try_from(index.map_or(0, |index| index + 1)).map_err(|_| VfsError::InvalidInput)?,
    );
    let before = maintenance
        .scan_layout(DiskId(disk_index as u64))
        .map_err(root_volume_error)?;
    validate_root_selection(maintenance.device_mut(), &before, expected, selector)?;
    let source = before
        .volumes
        .iter()
        .find(|volume| volume.partition_id == partition)
        .ok_or(VfsError::InvalidData)?;
    if index.is_some() {
        match maintenance.grow_partition(partition) {
            Ok(()) => {}
            Err(VolumeError::Unsupported) => debug!(
                "automatic partition growth unsupported on disk {disk_index} partition {}",
                partition.0
            ),
            Err(error) => warn!(
                "automatic partition growth failed on disk {disk_index} partition {}: {error}; \
                 validating existing volume",
                partition.0
            ),
        }
    }
    let scan = maintenance
        .scan_layout(DiskId(disk_index as u64))
        .map_err(root_volume_error)?;
    let volume = scan
        .volumes
        .iter()
        .find(|volume| volume.partition_id == partition)
        .ok_or(VfsError::InvalidData)?;
    if volume.region.start_block != source.region.start_block
        || volume.region.num_blocks < source.region.num_blocks
        || volume.table_kind != source.table_kind
        || volume.partuuid != source.partuuid
    {
        return Err(VfsError::InvalidData);
    }
    validate_root_selection(maintenance.device_mut(), &scan, expected, selector)?;
    let Some(grower) = grower else {
        return Ok(Some(GrownRoot {
            scan,
            filesystem: None,
        }));
    };
    let region = region_from_volume(volume);
    let backend = maintenance
        .device_mut()
        .fork_io()
        .map_err(crate::block_error_to_vfs_error)?;
    let mounted = grower.prepare(backend, region)?;
    Ok(Some(GrownRoot {
        scan,
        filesystem: Some(mounted),
    }))
}

/// Preserves volume error categories at the filesystem preparation boundary.
fn root_volume_error(error: crate::volume::Error) -> VfsError {
    use crate::volume::Error as VolumeError;
    match error {
        VolumeError::NoMemory => VfsError::NoMemory,
        VolumeError::Reader | VolumeError::Writer => VfsError::Io,
        VolumeError::Unsupported => VfsError::OperationNotSupported,
        _ => VfsError::InvalidData,
    }
}

/// Host-image fixtures for testing the complete boot growth transaction.
#[cfg(all(feature = "native-block", feature = "host-test"))]
pub mod host_test {
    use alloc::boxed::Box;

    use ax_block::volume::{DeviceReader, PartitionId, VolumeScan, scan_volumes};
    use axfs_ng_vfs::VfsResult;

    use super::*;
    pub use crate::highlevel::FsContext;

    /// Records the selected root before entering the disk's maintenance lease.
    pub struct RootObservation(RootCandidate);

    impl RootObservation {
        pub fn new(
            disk: &mut dyn FsBlockDevice,
            disk_index: usize,
            index: Option<usize>,
            use_uuid: bool,
        ) -> VfsResult<Self> {
            let scan = scan_volumes(&mut DeviceReader::new(disk), DiskId(disk_index as u64))
                .map_err(root_volume_error)?;
            let (raw, _, _, partitions) = collect_partitions(disk, scan.volumes);
            collect_device_root_candidates(
                use_uuid.then_some(disk),
                disk_index,
                "fixture",
                raw,
                &partitions,
            )?
            .into_iter()
            .find(|candidate| candidate.partition.as_ref().map(|part| part.info.index) == index)
            .map(Self)
            .ok_or(VfsError::NoSuchDevice)
        }

        pub fn part_uuid(&self) -> Option<&str> {
            self.0.partition.as_ref()?.info.part_uuid.as_deref()
        }

        pub fn matches(&self, selector: &RootSelector) -> bool {
            select_root_candidate(core::slice::from_ref(&self.0), Some(selector)).is_some()
        }

        pub fn validate(
            &self,
            disk: &mut dyn FsBlockDevice,
            scan: &VolumeScan,
            selector: &RootSelector,
        ) -> VfsResult<()> {
            validate_root_selection(disk, scan, &self.0, Some(selector)).map(|_| ())
        }

        pub fn refresh(
            &self,
            disk: &mut dyn FsBlockDevice,
            selector: &RootSelector,
        ) -> VfsResult<()> {
            refresh_root_device(disk, &self.0, Some(selector)).map(|_| ())
        }

        pub fn grow(
            &self,
            backend: Box<dyn FsBlockDevice>,
            selector: Option<&RootSelector>,
            grower: &dyn BlockFilesystemGrower,
        ) -> VfsResult<Option<VolumeScan>> {
            let index = self.0.partition.as_ref().map(|part| part.info.index);
            let mut maintenance = ax_block::DiskMaintenance::from_test_backend(backend);
            let Some(GrownRoot { scan, filesystem }) =
                grow_root_device(&mut maintenance, &self.0, selector, Some(grower))?
            else {
                return Ok(None);
            };
            let partition = PartitionId(
                u32::try_from(index.map_or(0, |index| index + 1))
                    .map_err(|_| VfsError::InvalidInput)?,
            );
            let region = scan
                .volumes
                .iter()
                .find(|volume| volume.partition_id == partition)
                .map(region_from_volume)
                .ok_or(VfsError::InvalidData)?;
            maintenance
                .publish(region, ax_block::VolumeAccess::ReadWrite)
                .map_err(crate::block_error_to_vfs_error)?;
            let cache = crate::block_filesystem::page_cache_host();
            filesystem
                .ok_or(VfsError::InvalidData)?
                .into_filesystem(crate::filesystem_domain(), cache)?
                .shutdown()?;
            Ok(Some(scan))
        }
    }
}
