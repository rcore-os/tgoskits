use alloc::{format, string::String};

use axfs_ng_vfs::{CreateAttr, CreateSpec, Location, NodePermission, NodeType, VfsError};

use super::{
    AutomaticFilesystems, DetectedPartition, DiscoveredDisk, PartitionInfo, describe_partition,
};
use crate::{BlockFilesystemType, fs};

pub(super) fn mount_additional_partitions(
    root: &Location,
    disk: &DiscoveredDisk,
    root_partition_index: Option<usize>,
    automatic: AutomaticFilesystems,
) {
    if disk.partitions.is_empty() {
        return;
    }

    ensure_mountpoint_dir(root, "/boot");
    for partition in &disk.partitions {
        if Some(partition.info.index) == root_partition_index {
            continue;
        }
        let Some(kind) = partition
            .filesystem
            .filter(|kind| automatic.includes(Some(*kind)))
        else {
            continue;
        };
        mount_single_partition(root, disk, partition, kind);
    }
}

fn mount_single_partition(
    root: &Location,
    disk: &DiscoveredDisk,
    partition: &DetectedPartition,
    kind: BlockFilesystemType,
) {
    let mount_path = mount_path_for_partition(&partition.info);
    let description = describe_partition(disk.disk_index, partition);
    let descriptor = match disk.layout.subregion(partition.info.region) {
        Ok(descriptor) => descriptor,
        Err(error) => {
            warn!("failed to describe partition {description}: {error:?}");
            return;
        }
    };
    let filesystem = disk
        .identity
        .device_id(Some(partition.info.index))
        .and_then(|device| {
            fs::new_from_handle_with_kind(disk.handle.clone(), &descriptor, kind)?
                .with_device(device)
        });
    match filesystem {
        Ok(fs) => {
            info!("  mounting partition {} at {}", description, mount_path);
            let Some(mountpoint) = ensure_mountpoint_dir(root, &mount_path) else {
                return;
            };
            if let Err(err) = mount_additional_filesystem(&mountpoint, &fs) {
                warn!(
                    "  failed to mount partition {} at {}: {err:?}",
                    description, mount_path
                );
            }
        }
        Err(err) => {
            warn!(
                "  failed to initialize filesystem for partition {}: {err:?}",
                description
            );
        }
    }
}

pub(super) fn mount_additional_filesystem(
    mountpoint: &Location,
    fs: &axfs_ng_vfs::Filesystem,
) -> axfs_ng_vfs::VfsResult<()> {
    mountpoint.mount(fs)?;
    crate::register_mounted_filesystem(fs.clone());
    Ok(())
}

fn ensure_mountpoint_dir(root: &Location, path: &str) -> Option<Location> {
    match ensure_mountpoint_dir_result(root, path) {
        Ok(location) => Some(location),
        Err(err) => {
            warn!("  failed to create mount point {path}: {err:?}");
            None
        }
    }
}

pub(super) fn ensure_mountpoint_dir_result(
    root: &Location,
    path: &str,
) -> axfs_ng_vfs::VfsResult<Location> {
    let name = path
        .strip_prefix('/')
        .filter(|name| !name.is_empty() && !name.contains('/'))
        .ok_or(VfsError::InvalidInput)?;
    match root.lookup_no_follow(name) {
        Ok(location) if location.node_type() == NodeType::Directory => return Ok(location),
        Ok(_) if !root.is_readonly() => return Err(VfsError::AlreadyExists),
        Ok(_) => return create_transient_mountpoint_dir(root, path, name),
        Err(VfsError::NotFound) => {}
        Err(err) => return Err(err),
    }

    match root.create(
        name,
        CreateSpec::Directory,
        CreateAttr::new(NodePermission::default(), 0, 0),
    ) {
        Ok(location) => Ok(location),
        Err(VfsError::ReadOnlyFilesystem) => create_transient_mountpoint_dir(root, path, name),
        Err(VfsError::AlreadyExists) => root.lookup_no_follow(name),
        Err(err) => Err(err),
    }
}

fn create_transient_mountpoint_dir(
    root: &Location,
    path: &str,
    name: &str,
) -> axfs_ng_vfs::VfsResult<Location> {
    root.create_transient_mount_dir(name, NodePermission::default(), 0, 0)
        .inspect(|_| {
            warn!("  using transient in-memory mount point {path} on read-only root filesystem");
        })
}

pub(super) fn mount_path_for_partition(partition: &PartitionInfo) -> String {
    let name = partition
        .name
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or("partition");
    if name.to_ascii_lowercase().contains("boot") {
        String::from("/boot")
    } else {
        format!("/{name}")
    }
}
