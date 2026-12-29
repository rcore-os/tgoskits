use alloc::{
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};

use axfs_ng_vfs::VfsError;

#[cfg(axtest)]
use super::AXTEST_DISK_PROTECTED_REGIONS;
use super::{
    AutomaticFilesystems, BlockIdentities, DetectedPartition, DiscoveredDisk, PartitionInfo,
    PartitionTableKind, RootCandidate, RootSelector,
};
use crate::{
    BlockFilesystemType, BlockRegion, DeviceRef,
    block::FsBlockDevice,
    block_filesystem::probe_block,
    volume::{BlockVolume, DiskId, PartitionTableKind as VolumeTableKind},
};

/// Discovers volumes and filesystem kinds on `block_devs`. An unusable disk or
/// filesystem probe does not prevent selection on another device; allocation
/// failures still abort discovery rather than masquerading as a missing root.
pub(super) fn collect_disks(
    block_devs: impl IntoIterator<Item = Arc<DeviceRef>>,
) -> crate::BlockResult<Vec<DiscoveredDisk>> {
    let mut disks = Vec::new();
    let mut identities = BlockIdentities::default();
    #[cfg(axtest)]
    let mut axtest_disk_regions: Vec<(usize, Option<Vec<BlockRegion>>)> = Vec::new();

    for (disk_index, dev) in block_devs.into_iter().enumerate() {
        let identity = identities.allocate(dev.device_info())?;
        let handle = dev.clone();
        let (layout, scan) = match handle.volume_layout(DiskId(disk_index as u64)) {
            Ok(layout) => layout,
            Err(crate::BlockError::NoMemory) => return Err(crate::BlockError::NoMemory),
            Err(error) => {
                warn!("failed to scan disk {disk_index}: {error:?}");
                #[cfg(axtest)]
                axtest_disk_regions.push((Arc::as_ptr(&handle) as usize, None));
                continue;
            }
        };
        let mut dev = match handle.open_volume(&layout, ax_block::VolumeAccess::ReadOnly) {
            Ok(device) => device,
            Err(crate::BlockError::NoMemory) => return Err(crate::BlockError::NoMemory),
            Err(error) => {
                warn!("failed to open disk {disk_index} for filesystem probes: {error:?}");
                continue;
            }
        };
        let (raw_filesystem, _raw_filesystem_region, _filesystem_probe_unknown, partitions) =
            collect_partitions(&mut dev, scan.volumes.clone());
        log_disk(disk_index, dev.name(), &partitions);
        #[cfg(axtest)]
        {
            let protected = axtest_protected_regions(
                &partitions,
                _raw_filesystem_region,
                _filesystem_probe_unknown,
                &scan.table_metadata,
            );
            axtest_disk_regions.push((Arc::as_ptr(&handle) as usize, protected));
        }
        disks.push(DiscoveredDisk {
            identity,
            disk_index,
            handle,
            layout,
            raw_filesystem,
            partitions,
        });
    }

    #[cfg(axtest)]
    AXTEST_DISK_PROTECTED_REGIONS.call_once(|| axtest_disk_regions);

    Ok(disks)
}

pub(super) fn collect_partitions(
    dev: &mut dyn FsBlockDevice,
    volumes: Vec<BlockVolume>,
) -> (
    Option<BlockFilesystemType>,
    Option<BlockRegion>,
    bool,
    Vec<DetectedPartition>,
) {
    let mut partitions = Vec::new();
    let mut raw_filesystem = None;
    let mut raw_filesystem_region = None;
    let mut filesystem_probe_unknown = false;
    for volume in volumes {
        if volume.table_kind == VolumeTableKind::Raw {
            let region = region_from_volume(&volume);
            match probe_block(dev, region) {
                Ok(raw_fs) => {
                    info!("    raw device fs={:?}", raw_fs);
                    if raw_fs.is_some() {
                        raw_filesystem_region = Some(region);
                    }
                    raw_filesystem = raw_fs;
                }
                Err(error) => {
                    warn!(
                        "    raw device filesystem probe failed at lba {}..{}: {error:?}",
                        region.start_lba, region.end_lba,
                    );
                    raw_filesystem = None;
                    raw_filesystem_region = None;
                    filesystem_probe_unknown = true;
                }
            }
            continue;
        }

        let info = partition_info_from_volume(&volume);
        let filesystem = match probe_block(dev, info.region) {
            Ok(filesystem) => filesystem,
            Err(error) => {
                warn!(
                    "    filesystem probe failed for partition {} at lba {}..{}: {error:?}",
                    info.index + 1,
                    info.region.start_lba,
                    info.region.end_lba,
                );
                filesystem_probe_unknown = true;
                None
            }
        };
        info!(
            "    partition {} name={:?} fs={:?} lba {}..{}",
            info.index + 1,
            info.name,
            filesystem,
            info.region.start_lba,
            info.region.end_lba
        );
        partitions.push(DetectedPartition { info, filesystem });
    }

    (
        raw_filesystem,
        raw_filesystem_region,
        filesystem_probe_unknown,
        partitions,
    )
}

fn log_disk(disk_index: usize, device_name: &str, partitions: &[DetectedPartition]) {
    if let Some(first) = partitions.first() {
        info!(
            "  block device {} ({}) has {:?} partition table with {} partitions",
            disk_index,
            device_name,
            first.info.table_kind,
            partitions.len()
        );
    } else {
        info!(
            "  block device {} ({}) has no usable partition table; treating the whole disk as a \
             candidate",
            disk_index, device_name
        );
    }
}

#[cfg(any(axtest, all(test, feature = "native-block")))]
pub(super) fn axtest_protected_regions(
    partitions: &[DetectedPartition],
    raw_filesystem_region: Option<BlockRegion>,
    filesystem_probe_unknown: bool,
    table_metadata: &[crate::volume::BlockRegion],
) -> Option<Vec<BlockRegion>> {
    if filesystem_probe_unknown {
        return None;
    }

    let mut protected = partitions
        .iter()
        .map(|partition| partition.info.region)
        .collect::<Vec<_>>();
    if let Some(region) = raw_filesystem_region {
        protected.push(region);
    }
    protected.extend(
        table_metadata
            .iter()
            .map(|region| BlockRegion::new(region.start_block, region.num_blocks)),
    );
    Some(protected)
}

pub(super) fn partition_info_from_volume(volume: &BlockVolume) -> PartitionInfo {
    PartitionInfo {
        index: volume
            .partition_id
            .0
            .checked_sub(1)
            .map(|index| index as usize)
            .unwrap_or(0),
        table_kind: table_kind_from_volume(volume.table_kind),
        region: region_from_volume(volume),
        name: volume.partlabel.as_ref().map(|label| label.0.clone()),
        part_uuid: volume.partuuid.as_ref().map(|uuid| uuid.0.clone()),
        bootable: volume.bootable,
    }
}

pub(super) fn region_from_volume(volume: &BlockVolume) -> BlockRegion {
    BlockRegion::new(volume.region.start_block, volume.region.num_blocks)
}

fn table_kind_from_volume(kind: VolumeTableKind) -> PartitionTableKind {
    match kind {
        VolumeTableKind::Raw => PartitionTableKind::Raw,
        VolumeTableKind::Gpt => PartitionTableKind::Gpt,
        VolumeTableKind::Mbr => PartitionTableKind::Mbr,
    }
}

/// Reads the identity of an already detected `kind` within device-block `region`.
/// Existing identities are never created or changed. ext4 uses its checksummed
/// superblock UUID; FAT uses the Linux volume-serial spelling. Unidentified
/// filesystems and absent identities return None. Bounds, malformed metadata
/// and I/O errors are returned to the caller, which decides whether this
/// filesystem remains a usable discovery candidate.
pub(super) fn read_filesystem_uuid(
    device: &mut dyn FsBlockDevice,
    region: BlockRegion,
    kind: Option<BlockFilesystemType>,
) -> axfs_ng_vfs::VfsResult<Option<String>> {
    #[cfg(not(feature = "native-block"))]
    let _ = (device, region, kind);
    #[cfg(feature = "native-block")]
    if let Some(backend) = kind.and_then(crate::block_filesystem::lookup) {
        return backend.read_uuid(device, region);
    }
    Ok(None)
}

/// Collects candidates from `disks`, probing identities only when `selector` asks
/// for UUID selection. Unreadable or invalid identities exclude only that
/// candidate; missing and duplicate readable identities are rejected by the
/// selector. Allocation failures abort instead of hiding an incomplete lookup.
pub(super) fn collect_root_candidates(
    disks: &[DiscoveredDisk],
    selector: Option<&RootSelector>,
    automatic: AutomaticFilesystems,
) -> axfs_ng_vfs::VfsResult<Vec<RootCandidate>> {
    let mut candidates = Vec::new();

    for disk in disks {
        let mut device = match matches!(selector, Some(RootSelector::FsUuid(_)))
            .then(|| {
                disk.handle
                    .open_volume(&disk.layout, ax_block::VolumeAccess::ReadOnly)
            })
            .transpose()
        {
            Ok(device) => device,
            Err(crate::BlockError::NoMemory) => return Err(VfsError::NoMemory),
            Err(error) => {
                warn!(
                    "failed to attach UUID probe to disk {}: {error:?}",
                    disk.disk_index
                );
                continue;
            }
        };
        let discovered = collect_device_root_candidates(
            device.as_mut().map(|lease| lease as &mut dyn FsBlockDevice),
            disk.disk_index,
            &disk.identity.name,
            disk.raw_filesystem,
            &disk.partitions,
        )?;
        candidates.extend(discovered.into_iter().filter(|candidate| {
            selector.is_some()
                || automatic.includes(
                    candidate
                        .partition
                        .as_ref()
                        .map_or(disk.raw_filesystem, |partition| partition.filesystem),
                )
        }));
    }
    Ok(candidates)
}

/// Builds candidates for one disk's discovered `partitions` or raw filesystem.
/// `device` supplies read-only identity access only for UUID lookup; None keeps
/// the other selectors free of additional reads. `disk_index` preserves device
/// numbering across skipped disks. `device_name` is assigned in that physical
/// disk's family namespace before discovery. Invalid/unreadable identities exclude only
/// their candidate, while allocation failures abort the lookup.
pub(super) fn collect_device_root_candidates(
    mut device: Option<&mut dyn FsBlockDevice>,
    disk_index: usize,
    device_name: &str,
    raw_filesystem: Option<BlockFilesystemType>,
    partitions: &[DetectedPartition],
) -> axfs_ng_vfs::VfsResult<Vec<RootCandidate>> {
    let mut candidates = Vec::new();
    let mut add_candidate = |partition: Option<DetectedPartition>| {
        let mut candidate = RootCandidate {
            device_name: device_name.to_string(),
            disk_index,
            partition,
            filesystem_uuid: None,
        };
        if let Some(device) = device.as_deref_mut() {
            let (region, filesystem) = candidate.partition.as_ref().map_or_else(
                || {
                    (
                        BlockRegion::from_num_blocks(device.num_blocks()),
                        raw_filesystem,
                    )
                },
                |partition| (partition.info.region, partition.filesystem),
            );
            candidate.filesystem_uuid = match read_filesystem_uuid(device, region, filesystem) {
                Ok(identity) => identity,
                Err(VfsError::NoMemory) => return Err(VfsError::NoMemory),
                Err(error) => {
                    warn!(
                        "skipping UUID probe for {}: {error:?}",
                        candidate.description()
                    );
                    return Ok(());
                }
            };
        }
        candidates.push(candidate);
        Ok(())
    };
    if partitions.is_empty() {
        add_candidate(None)?;
    } else {
        for partition in partitions {
            add_candidate(Some(partition.clone()))?;
        }
    }
    Ok(candidates)
}
