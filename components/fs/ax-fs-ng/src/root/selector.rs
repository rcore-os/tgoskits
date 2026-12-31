use alloc::vec::Vec;

use axfs_ng_vfs::{VfsError, VfsResult};

use super::{DetectedPartition, PartitionTableKind, RootCandidate, RootSelector};

pub(super) fn select_root_candidate(
    candidates: &[RootCandidate],
    selector: Option<&RootSelector>,
) -> Option<(usize, Option<usize>)> {
    match selector {
        Some(selector) => select_explicit_root(candidates, selector),
        None => select_default_root(candidates),
    }
}

pub(super) fn select_explicit_root(
    candidates: &[RootCandidate],
    selector: &RootSelector,
) -> Option<(usize, Option<usize>)> {
    select_explicit_root_result(candidates, selector).ok()
}

pub(super) fn select_explicit_root_result(
    candidates: &[RootCandidate],
    selector: &RootSelector,
) -> VfsResult<(usize, Option<usize>)> {
    let mut matches = candidates.iter().filter(|candidate| match selector {
        RootSelector::FsUuid(uuid) => candidate
            .filesystem_uuid
            .as_ref()
            .is_some_and(|identity| identity.eq_ignore_ascii_case(uuid)),
        RootSelector::PartUuid(uuid) => candidate
            .partition
            .as_ref()
            .and_then(|partition| partition.info.part_uuid.as_ref())
            .is_some_and(|identity| identity.eq_ignore_ascii_case(uuid)),
        RootSelector::PartLabel(label) => {
            candidate
                .partition
                .as_ref()
                .and_then(|partition| partition.info.name.as_ref())
                == Some(label)
        }
        RootSelector::Device {
            device_name,
            partition_index,
        } => {
            candidate.device_name == *device_name
                && candidate
                    .partition
                    .as_ref()
                    .map(|partition| partition.info.index)
                    == *partition_index
        }
    });
    let candidate = matches.next().ok_or(VfsError::NoSuchDevice)?;
    if matches.next().is_some() {
        warn!("configured root selector matches multiple devices");
        return Err(VfsError::InvalidInput);
    }
    info!("matched root {selector:?} on {}", candidate.description());
    Ok((
        candidate.disk_index,
        candidate
            .partition
            .as_ref()
            .map(|partition| partition.info.index),
    ))
}

pub(super) fn select_default_root(candidates: &[RootCandidate]) -> Option<(usize, Option<usize>)> {
    let rootfs_matches: Vec<_> = candidates
        .iter()
        .filter(|candidate| {
            candidate
                .partition
                .as_ref()
                .and_then(|part| part.info.name.as_deref())
                == Some("rootfs")
        })
        .map(|candidate| {
            (
                candidate.disk_index,
                candidate.partition.as_ref().map(|part| part.info.index),
            )
        })
        .collect();
    if rootfs_matches.len() == 1 {
        info!("  falling back to PARTLABEL=rootfs");
        return rootfs_matches.into_iter().next();
    }
    if rootfs_matches.len() > 1 {
        panic!("multiple partitions are labeled 'rootfs'; specify root= explicitly");
    }

    let partition_matches = supported_filesystem_partition_matches(candidates);
    let bootable_mbr_partition_matches: Vec<_> = partition_matches
        .iter()
        .copied()
        .filter(|(_, partition)| {
            partition.info.table_kind == PartitionTableKind::Mbr && partition.info.bootable
        })
        .map(|(disk_index, partition)| (disk_index, Some(partition.info.index)))
        .collect();
    if bootable_mbr_partition_matches.len() == 1 {
        info!("  only one bootable MBR filesystem partition is available; using it as root");
        return bootable_mbr_partition_matches.into_iter().next();
    }

    let partition_matches: Vec<_> = partition_matches
        .into_iter()
        .map(|(disk_index, partition)| (disk_index, Some(partition.info.index)))
        .collect();
    if partition_matches.len() == 1 {
        info!("  only one supported filesystem partition is available; using it as root");
        return partition_matches.into_iter().next();
    }

    let raw_matches: Vec<_> = candidates
        .iter()
        .filter(|candidate| candidate.partition.is_none())
        .map(|candidate| (candidate.disk_index, None))
        .collect();
    if partition_matches.is_empty() && raw_matches.len() == 1 {
        info!("  only one raw block device is available; using it as root");
        return raw_matches.into_iter().next();
    }

    None
}

fn supported_filesystem_partition_matches(
    candidates: &[RootCandidate],
) -> Vec<(usize, &DetectedPartition)> {
    candidates
        .iter()
        .filter_map(|candidate| {
            let partition = candidate.partition.as_ref()?;
            if !supported_default_root_partition(partition) {
                return None;
            }
            Some((candidate.disk_index, partition))
        })
        .collect()
}

fn supported_default_root_partition(partition: &DetectedPartition) -> bool {
    partition.filesystem.is_some()
}
