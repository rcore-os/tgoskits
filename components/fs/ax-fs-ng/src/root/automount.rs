use alloc::{format, string::String, vec::Vec};

use axfs_ng_vfs::{
    CreateAttr, CreateSpec, Filesystem, Location, NodePermission, NodeType, VfsError,
};

use super::{
    AutomaticFilesystems, DetectedPartition, DiscoveredDisk, PartitionInfo, describe_partition,
};
use crate::{BlockFilesystemType, fs};

pub(super) enum Automount {
    All,
    RootOnly,
    Only(String),
}

impl Automount {
    pub(super) fn from_bootargs(args: Option<&str>) -> Self {
        let mut policy = Self::All;
        for arg in crate::bootargs::tokens(args.unwrap_or_default()) {
            match arg.as_str() {
                "--" => break,
                "axfs.root_only" => return Self::RootOnly,
                _ => {
                    if let Some(path) = arg.strip_prefix("axfs.automount=") {
                        policy = Self::Only(String::from(path));
                    }
                }
            }
        }
        policy
    }

    fn allows(&self, path: &str) -> bool {
        match self {
            Self::All => true,
            Self::RootOnly => false,
            Self::Only(allowed) => path == allowed,
        }
    }
}

pub(super) fn mount_additional_partitions(
    root: &Location,
    disk: &DiscoveredDisk,
    root_partition_index: Option<usize>,
    automatic: AutomaticFilesystems,
    policy: &Automount,
    owners: &mut Vec<Filesystem>,
) {
    mount_partitions(
        root,
        (disk.disk_index, &disk.partitions),
        root_partition_index,
        automatic,
        policy,
        owners,
        |partition, kind| {
            let descriptor = disk
                .layout
                .subregion(partition.info.region)
                .map_err(crate::block_error_to_vfs_error)?;
            let device = disk.identity.device_id(Some(partition.info.index))?;
            fs::new_from_handle_with_kind(disk.handle.clone(), &descriptor, kind)?
                .with_device(device)
        },
    );
}

fn mount_partitions(
    root: &Location,
    (disk_index, partitions): (usize, &[DetectedPartition]),
    root_partition_index: Option<usize>,
    automatic: AutomaticFilesystems,
    policy: &Automount,
    owners: &mut Vec<Filesystem>,
    mut open: impl FnMut(&DetectedPartition, BlockFilesystemType) -> axfs_ng_vfs::VfsResult<Filesystem>,
) {
    if partitions.is_empty() || matches!(policy, Automount::RootOnly) {
        return;
    }
    if policy.allows("/boot") {
        ensure_mountpoint_dir(root, "/boot");
    }
    for partition in partitions {
        if Some(partition.info.index) == root_partition_index {
            continue;
        }
        let Some(kind) = partition
            .filesystem
            .filter(|kind| automatic.includes(Some(*kind)))
        else {
            continue;
        };
        // Opening a writable filesystem can dirty it even without file I/O.
        let path = mount_path_for_partition(&partition.info);
        if !policy.allows(&path) {
            continue;
        }
        let description = describe_partition(disk_index, partition);
        let fs = match open(partition, kind) {
            Ok(fs) => fs,
            Err(err) => {
                warn!("failed to initialize filesystem for partition {description}: {err:?}");
                continue;
            }
        };
        info!("  mounting partition {description} at {path}");
        let Some(mountpoint) = ensure_mountpoint_dir(root, &path) else {
            continue;
        };
        match mountpoint.mount(&fs) {
            Ok(_) => owners.push(fs),
            Err(err) => warn!("  failed to mount partition {description} at {path}: {err:?}"),
        }
    }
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

fn mount_path_for_partition(partition: &PartitionInfo) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BlockRegion, root::PartitionTableKind};

    #[test]
    fn automount_respects_kernel_options_and_preserves_userdata() {
        let partitions = ["rootfs", "boot", "userdata"]
            .into_iter()
            .enumerate()
            .map(|(index, name)| DetectedPartition {
                info: PartitionInfo {
                    index,
                    table_kind: PartitionTableKind::Gpt,
                    region: BlockRegion::new(index as u64 * 100, 100),
                    name: Some(name.into()),
                    part_uuid: None,
                    bootable: false,
                },
                filesystem: Some(BlockFilesystemType::new("ext4")),
            })
            .collect::<Vec<_>>();
        for (args, expected) in [
            ("", &["boot", "userdata"][..]),
            (
                "-- axfs.root_only axfs.automount=/userdata",
                &["boot", "userdata"],
            ),
            ("axfs.automount=/userdata -- init", &["userdata"]),
            ("axfs.root_only", &[]),
            ("axfs.automount=/userdata axfs.root_only", &[]),
        ] {
            let root = crate::test_memory::isolated_root();
            let mut opened = Vec::new();
            let mut owners = Vec::new();
            mount_partitions(
                &root,
                (0, &partitions),
                Some(0),
                AutomaticFilesystems::All,
                &Automount::from_bootargs(Some(args)),
                &mut owners,
                |partition, _| {
                    opened.push(partition.info.name.clone().unwrap());
                    Ok(crate::test_memory::tmpfs_in(root.mountpoint().domain()))
                },
            );
            assert_eq!(opened, expected, "{args}");
            assert_eq!(owners.len(), expected.len(), "{args}");
            for name in expected.iter().rev() {
                let mounted = root.lookup_no_follow(name).unwrap();
                assert!(mounted.is_root_of_mount(), "{args}: {name}");
                mounted.unmount().unwrap();
            }
        }
    }
}
