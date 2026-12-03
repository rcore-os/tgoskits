use alloc::string::{String, ToString};

use axfs_ng_vfs::VfsError;

use super::BlockFamily;

/// Identity used to select exactly one discovered root volume.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RootSelector {
    /// Validated Linux-style device name, independent of global discovery order.
    Device {
        /// Physical disk basename, including its device-family prefix.
        device_name: String,
        /// Partition entry index, or `None` for a whole-device filesystem.
        partition_index: Option<usize>,
    },
    /// Partition-table identity, compared without ASCII case differences.
    PartUuid(String),
    /// Exact partition-table label.
    PartLabel(String),
    /// Filesystem identity, compared without ASCII case differences.
    FsUuid(String),
}

impl RootSelector {
    /// Parses a root value without `root=`; rejects unknown or empty identities.
    pub fn parse(root: &str) -> axfs_ng_vfs::VfsResult<Self> {
        for (prefix, constructor) in [
            ("UUID=", Self::FsUuid as fn(String) -> Self),
            ("PARTUUID=", Self::PartUuid),
            ("PARTLABEL=", Self::PartLabel),
        ] {
            if let Some(identity) = root.strip_prefix(prefix) {
                return if identity.is_empty() {
                    Err(VfsError::InvalidInput)
                } else {
                    Ok(constructor(identity.to_string()))
                };
            }
        }
        let (family, disk_index, partition_index) = [
            (BlockFamily::Ahci, parse_sd_like(root, "/dev/sd")),
            (BlockFamily::Virtio, parse_sd_like(root, "/dev/vd")),
            (BlockFamily::Nvme, parse_nvme(root)),
            (BlockFamily::Mmc, parse_numbered_disk(root, "/dev/mmcblk")),
            (BlockFamily::Generic, parse_numbered_disk(root, "/dev/blk")),
        ]
        .into_iter()
        .find_map(|(family, parsed)| parsed.map(|(disk, partition)| (family, disk, partition)))
        .ok_or(VfsError::InvalidInput)?;
        Ok(Self::Device {
            device_name: family.device_name(disk_index),
            partition_index,
        })
    }
}

/// Mount access chosen before publishing the selected root filesystem.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RootAction {
    /// Recover under exclusive access, then publish a read-only mount.
    MountReadOnly,
    /// Read-write mount access; capacity preparation is an independent step.
    MountReadWrite,
}

/// Root identity and mount access derived from the boot arguments.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RootRequest {
    /// Identity to resolve without falling back to another volume.
    pub selector: RootSelector,
    /// Mount access independent of the boot growth policy.
    pub action: RootAction,
}

impl RootRequest {
    /// Parses tokens before `--`, honoring the last `root=` and `ro`/`rw`.
    ///
    /// No selector returns `None` for the ordinary default selection policy.
    /// Only selects identity and mount access. Automatic growth is a separate
    /// boot preparation step, including for the default selected disk root.
    /// Malformed identities return `InvalidInput`; unrelated tokens are ignored.
    pub fn parse_bootargs(bootargs: Option<&str>) -> axfs_ng_vfs::VfsResult<Option<Self>> {
        let mut root = None;
        let mut readonly = false;
        for token in crate::bootargs::tokens(bootargs.unwrap_or("")) {
            if token == "--" {
                break;
            }
            if let Some(value) = token.strip_prefix("root=") {
                root = Some(value.to_string());
            } else if token == "ro" {
                readonly = true;
            } else if token == "rw" {
                readonly = false;
            }
        }
        root.map(|value| {
            Ok(Self {
                selector: RootSelector::parse(&value)?,
                action: if readonly {
                    RootAction::MountReadOnly
                } else {
                    RootAction::MountReadWrite
                },
            })
        })
        .transpose()
    }
}

/// Resolves the last ro/rw token for default root selection without a request.
/// Missing options retain the default writable policy.
pub(super) fn root_is_readonly(bootargs: Option<&str>) -> bool {
    crate::bootargs::tokens(bootargs.unwrap_or(""))
        .into_iter()
        .take_while(|word| word != "--")
        .filter(|word| matches!(word.as_str(), "ro" | "rw"))
        .last()
        .is_some_and(|word| word == "ro")
}

pub(super) fn root_value(bootargs: &str) -> Option<String> {
    crate::bootargs::tokens(bootargs)
        .into_iter()
        .take_while(|arg| arg != "--")
        .filter_map(|arg| {
            arg.strip_prefix("root=")
                .filter(|root| !root.is_empty())
                .map(String::from)
        })
        .last()
}

pub(super) fn parse_sd_like(root: &str, prefix: &str) -> Option<(usize, Option<usize>)> {
    let rest = root.strip_prefix(prefix)?;
    let letters = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
    if letters == 0 {
        return None;
    }
    let mut disk = 0usize;
    for byte in rest[..letters].bytes() {
        disk = disk
            .checked_mul(26)?
            .checked_add((byte.to_ascii_lowercase() - b'a') as usize + 1)?;
    }
    Some((
        disk.checked_sub(1)?,
        parse_one_based_partition(&rest[letters..])?,
    ))
}

fn parse_nvme(root: &str) -> Option<(usize, Option<usize>)> {
    let rest = root.strip_prefix("/dev/nvme")?;
    let (controller, namespace_and_partition) = rest.split_once('n')?;
    let controller = parse_usize(controller)?;
    let (namespace, partition) = namespace_and_partition
        .split_once('p')
        .map_or((namespace_and_partition, None), |(namespace, partition)| {
            (namespace, Some(partition))
        });
    if namespace != "1" {
        return None;
    }
    let partition = match partition {
        Some(partition) => Some(parse_usize(partition)?.checked_sub(1)?),
        None => None,
    };
    Some((controller, partition))
}

fn parse_numbered_disk(root: &str, prefix: &str) -> Option<(usize, Option<usize>)> {
    let rest = root.strip_prefix(prefix)?;
    let (disk, partition) = match rest.split_once('p') {
        Some((disk, partition)) => (disk, partition),
        None => (rest, ""),
    };
    let disk_index = parse_usize(disk)?;
    let partition_index = parse_one_based_partition(partition)?;
    Some((disk_index, partition_index))
}

fn parse_one_based_partition(partition: &str) -> Option<Option<usize>> {
    if partition.is_empty() {
        return Some(None);
    }
    parse_usize(partition).and_then(|partition| partition.checked_sub(1).map(Some))
}

fn parse_usize(text: &str) -> Option<usize> {
    (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}
