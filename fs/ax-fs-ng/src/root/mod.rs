//! Root-device selection, preparation and publication for the embedding OS.
//! The growth submodule completes eligible disk changes before a root is shared.

mod grow;

use alloc::{
    borrow::Cow,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicU8, Ordering};

#[cfg(axtest)]
use ax_lazyinit::OnceLock;
use axfs_ng_vfs::{Location, NodePermission, NodeType, VfsError};
#[cfg(feature = "ext4")]
use rsext4::{endian::DiskFormat, superblock::Ext4Superblock};

#[cfg(any(feature = "ext4", test))]
use crate::volume::Error as VolumeError;
#[cfg(test)]
use crate::volume::{DeviceReader as VolumeReader, scan_volumes};
use crate::{
    BlockRegion, DeviceRef, FilesystemKind,
    block::{
        FsBlockDevice,
        runtime::{BlockRuntime, RdifBlockDevice, RdifBlockGroup},
    },
    detect_filesystem, fs,
    migration::{MigrationPlan, MigrationReport},
    volume::{BlockVolume, DiskId, PartitionTableKind as VolumeTableKind},
};

static ROOT_BLOCK_IDENTITY: crate::os::sync::RawSpinLock<Option<RootBlockDevice>> =
    crate::os::sync::RawSpinLock::new(None);
static ROOT_KIND: AtomicU8 = AtomicU8::new(0);
#[cfg(axtest)]
static ROOT_BLOCK_HANDLE: OnceLock<usize> = OnceLock::new();
#[cfg(axtest)]
static ROOT_BLOCK_REGION: OnceLock<BlockRegion> = OnceLock::new();
#[cfg(axtest)]
static AXTEST_SCRATCH_REGION: OnceLock<Option<Result<BlockRegion, String>>> = OnceLock::new();
#[cfg(axtest)]
static AXTEST_DISK_PROTECTED_REGIONS: OnceLock<Vec<(usize, Option<Vec<BlockRegion>>)>> =
    OnceLock::new();

/// Root selected before publishing the first task's filesystem context.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RootKind {
    Memory,
    Block,
}

pub fn root_kind() -> Option<RootKind> {
    match ROOT_KIND.load(Ordering::Acquire) {
        1 => Some(RootKind::Memory),
        2 => Some(RootKind::Block),
        _ => None,
    }
}

/// Linux-facing identity of the selected physical root block device.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RootBlockIdentity {
    /// Whole-disk basename assigned within its hardware family's enumeration.
    pub name: Cow<'static, str>,
    /// Device-family major used consistently by nodes, mounts and diskstats.
    pub major: u32,
    /// Whole-disk minor; each family-local disk reserves 256 consecutive minors.
    pub minor: u32,
}

impl RootBlockIdentity {
    fn device_id(
        &self,
        partition_index: Option<usize>,
    ) -> axfs_ng_vfs::VfsResult<axfs_ng_vfs::DeviceId> {
        let offset = match partition_index {
            Some(index) => u32::try_from(index)
                .ok()
                .and_then(|index| index.checked_add(1))
                .filter(|offset| *offset < MINORS_PER_DISK)
                .ok_or(VfsError::InvalidInput)?,
            None => 0,
        };
        let minor = self
            .minor
            .checked_add(offset)
            .ok_or(VfsError::InvalidInput)?;
        Ok(axfs_ng_vfs::DeviceId::new(self.major, minor))
    }
}

struct RootBlockDevice {
    identity: Arc<RootBlockIdentity>,
    handle: Weak<DeviceRef>,
}

const DEFAULT_ROOT_BLOCK_IDENTITY: RootBlockIdentity = RootBlockIdentity {
    name: Cow::Borrowed("blk0"),
    major: 0,
    minor: 0,
};

/// Returns the identity selected while mounting the root filesystem.
pub fn root_block_identity() -> RootBlockIdentity {
    let identity = ROOT_BLOCK_IDENTITY
        .lock_irqsave()
        .as_ref()
        .map(|root| root.identity.clone());
    // Owned device names may allocate when cloned; keep that outside IRQ
    // exclusion while the Arc preserves the selected snapshot's lifetime.
    identity.map_or(DEFAULT_ROOT_BLOCK_IDENTITY, |identity| {
        identity.as_ref().clone()
    })
}

/// Returns the selected physical root device and its own I/O counters.
/// An in-memory root has no physical disk row. Unrelated disks are not charged
/// to the root device, including during partition discovery.
pub fn root_block_stats() -> Option<(RootBlockIdentity, crate::BlockIoStats)> {
    if root_kind() != Some(RootKind::Block) {
        return None;
    }
    let (identity, handle) = {
        let root = ROOT_BLOCK_IDENTITY.lock_irqsave();
        let root = root.as_ref()?;
        (root.identity.clone(), root.handle.upgrade()?)
    };
    Some((identity.as_ref().clone(), handle.io_stats()))
}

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

/// One root candidate from the existing disk/partition discovery sequence.
struct RootCandidate {
    device_name: String,
    /// Index of the physical disk in the installed block-device enumeration.
    pub disk_index: usize,
    /// Detected partition, or None for a whole-device filesystem.
    pub partition: Option<DetectedPartition>,
    /// On-disk filesystem identity, read only for a UUID root request.
    filesystem_uuid: Option<String>,
}

struct DiscoveredDisk {
    identity: RootBlockIdentity,
    disk_index: usize,
    handle: Arc<DeviceRef>,
    layout: ax_block::VolumeDescriptor,
    raw_filesystem: Option<FilesystemKind>,
    partitions: Vec<DetectedPartition>,
}

#[derive(Clone)]
struct DetectedPartition {
    info: PartitionInfo,
    filesystem: Option<FilesystemKind>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PartitionInfo {
    index: usize,
    table_kind: PartitionTableKind,
    region: BlockRegion,
    name: Option<String>,
    part_uuid: Option<String>,
    bootable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PartitionTableKind {
    Raw,
    Gpt,
    Mbr,
}

impl RootCandidate {
    pub fn description(&self) -> String {
        if let Some(partition) = &self.partition {
            describe_partition(self.disk_index, partition)
        } else {
            format!("disk{} raw device", self.disk_index)
        }
    }
}

/// A disk root and its additional partition mounts prepared without changing the active root.
/// Dropping it leaves the current root and its namespace untouched.
pub struct PreparedRoot {
    filesystem: axfs_ng_vfs::Filesystem,
    context: crate::highlevel::FsContext,
    source: String,
    selected: DiscoveredDisk,
    #[cfg(axtest)]
    selected_partition: Option<usize>,
}

impl PreparedRoot {
    /// Provides file access for installing boot resources before publication.
    pub fn context(&self) -> &crate::highlevel::FsContext {
        &self.context
    }

    /// Migrates an explicit resource plan into this root before publication.
    pub fn migrate(
        &self,
        source: &crate::highlevel::FsContext,
        plan: &MigrationPlan,
    ) -> axfs_ng_vfs::VfsResult<MigrationReport> {
        plan.execute(source, &self.context)
    }

    /// Publishes this filesystem and detaches the previous root.
    /// Existing open locations continue to own the detached filesystem.
    pub fn commit(self) -> axfs_ng_vfs::VfsResult<()> {
        let context = crate::highlevel::ROOT_FS_CONTEXT
            .get()
            .ok_or(VfsError::InvalidInput)?
            .clone();
        let old_root;
        let new_root;
        #[cfg(feature = "vfs")]
        let namespace;
        {
            let mut context_guard = context.lock();
            old_root = context_guard.root_dir().clone();
            let mount_dir = ensure_mountpoint_dir_result(&old_root, "/.rootfs")?;
            // Preserve the complete tree that resource installation validated,
            // including mounts on other partitions and their open filesystem owners.
            let mount = mount_dir.bind_mount(self.context.root_dir(), true)?;
            let candidate = mount.root_location();
            #[cfg(feature = "vfs")]
            {
                namespace = context_guard.mount_namespace().clone();
            }
            new_root = match context_guard.pivot_root(candidate.clone(), candidate.clone()) {
                Ok(root) => root,
                Err(error) => {
                    candidate.detach_mount()?;
                    return Err(error);
                }
            };
        }
        crate::highlevel::FsContext::propagate_pivot_root(
            #[cfg(feature = "vfs")]
            &namespace,
            &old_root,
            &new_root,
        );
        old_root.detach_mount()?;
        crate::register_mounted_filesystem(self.filesystem.clone());
        let root_device = RootBlockDevice {
            identity: Arc::new(self.selected.identity.clone()),
            handle: Arc::downgrade(&self.selected.handle),
        };
        let previous_root = ROOT_BLOCK_IDENTITY.lock_irqsave().replace(root_device);
        drop(previous_root);
        ROOT_KIND.store(2, Ordering::Release);
        #[cfg(axtest)]
        {
            ROOT_BLOCK_HANDLE.call_once(|| Arc::as_ptr(&self.selected.handle) as usize);
            ROOT_BLOCK_REGION.call_once(|| {
                self.selected_partition
                    .and_then(|index| {
                        self.selected
                            .partitions
                            .iter()
                            .find(|partition| partition.info.index == index)
                    })
                    .map_or_else(
                        || {
                            BlockRegion::from_num_blocks(
                                self.selected.handle.device_info().num_blocks,
                            )
                        },
                        |partition| partition.info.region,
                    )
            });
        }
        info!("host root switched to {}; old root detached", self.source);
        Ok(())
    }
}

/// Filesystems eligible for selecting an implicit root or automounting volumes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AutomaticFilesystems {
    #[default]
    All,
    Ext4,
}

impl AutomaticFilesystems {
    fn includes(self, kind: Option<FilesystemKind>) -> bool {
        match self {
            Self::All => true,
            Self::Ext4 => kind != Some(FilesystemKind::Fat),
        }
    }
}

/// Boot assembly policy supplied by the embedding OS.
#[derive(Clone, Copy, Debug, Default)]
pub struct RootInitPolicy {
    pub defer: bool,
    pub automatic_filesystems: AutomaticFilesystems,
}

/// Prepares a disk root from registered devices. An independent boot policy
/// attempts partition and filesystem growth before root publication.
/// `bootargs` supplies root selection and ro/rw policy before `--`. Returns an
/// unpublished root context. Optional growth failures are reported separately;
/// missing devices or failed normal mount/recovery propagate as errors.
pub fn prepare_block_root(bootargs: Option<&str>) -> axfs_ng_vfs::VfsResult<PreparedRoot> {
    let devices = BlockRuntime::installed_devices().ok_or(VfsError::NoSuchDevice)?;
    prepare_root(devices.iter().cloned(), bootargs, AutomaticFilesystems::All)
}

/// A physical disk or partition that can be exposed by an OS device filesystem.
pub struct BlockDeviceNode {
    pub path: String,
    pub device: axfs_ng_vfs::DeviceId,
    pub handle: Arc<DeviceRef>,
    pub region: BlockRegion,
    pub descriptor: ax_block::VolumeDescriptor,
}

/// Describes device nodes from cached validated layout, without filesystem I/O.
/// An exclusively mounted filesystem therefore does not block device discovery.
pub fn block_device_nodes() -> axfs_ng_vfs::VfsResult<Vec<BlockDeviceNode>> {
    let Some(devices) = BlockRuntime::installed_devices() else {
        return Ok(Vec::new());
    };
    let mut nodes = Vec::new();
    let mut identities = BlockIdentities::default();
    for (disk_index, handle) in devices.iter().enumerate() {
        let identity = identities
            .allocate(handle.device_info())
            .map_err(crate::block_error_to_vfs_error)?;
        let (layout, scan) = match handle.volume_layout(DiskId(disk_index as u64)) {
            Ok(layout) => layout,
            Err(crate::BlockError::NoMemory) => return Err(VfsError::NoMemory),
            Err(error) => {
                warn!("failed to describe disk {disk_index}: {error:?}");
                continue;
            }
        };
        nodes.push(BlockDeviceNode {
            path: default_root_source(&identity, None),
            device: identity.device_id(None)?,
            region: layout.region(),
            descriptor: layout.clone(),
            handle: handle.clone(),
        });
        for volume in &scan.volumes {
            if volume.table_kind == VolumeTableKind::Raw {
                continue;
            }
            let info = partition_info_from_volume(volume);
            let descriptor = layout
                .subregion(info.region)
                .map_err(crate::block_error_to_vfs_error)?;
            nodes.push(BlockDeviceNode {
                path: default_root_source(&identity, Some(info.index)),
                device: identity.device_id(Some(info.index))?,
                handle: handle.clone(),
                region: info.region,
                descriptor,
            });
        }
    }
    Ok(nodes)
}

/// Selects the root from `block_devs` using `bootargs`, completes eligible growth,
/// then constructs its unpublished filesystem/context from refreshed geometry.
/// Selection and failed normal mount/recovery abort before handing a root
/// context to an OS. Optional growth errors trigger fresh layout validation;
/// unreadable unrelated discovery candidates are skipped.
fn prepare_root(
    block_devs: impl IntoIterator<Item = Arc<DeviceRef>>,
    bootargs: Option<&str>,
    automatic: AutomaticFilesystems,
) -> axfs_ng_vfs::VfsResult<PreparedRoot> {
    let request = RootRequest::parse_bootargs(bootargs)?;
    let selector = request.as_ref().map(|request| &request.selector);
    let action = request.as_ref().map_or_else(
        || {
            if root_is_readonly(bootargs) {
                RootAction::MountReadOnly
            } else {
                RootAction::MountReadWrite
            }
        },
        |request| request.action,
    );
    let mut disks = collect_disks(block_devs).map_err(crate::error::block_error_to_vfs_error)?;
    let candidates = collect_root_candidates(&disks, selector, automatic)?;
    let (selected_disk_index, selected_partition) =
        select_root_candidate(&candidates, selector).ok_or(VfsError::NoSuchDevice)?;
    let selected_disk_pos = disks
        .iter()
        .position(|disk| disk.disk_index == selected_disk_index)
        .ok_or(VfsError::NoSuchDevice)?;
    let expected = candidates
        .iter()
        .find(|candidate| {
            candidate.disk_index == selected_disk_index
                && candidate.partition.as_ref().map(|part| part.info.index) == selected_partition
        })
        .ok_or(VfsError::NoSuchDevice)?;
    let mut selected = disks.swap_remove(selected_disk_pos);
    let root_device = selected.identity.device_id(selected_partition)?.0;
    let grown_filesystem = match grow::grow_selected_root(&mut selected, expected, selector, action)
    {
        Ok(filesystem) => filesystem,
        Err(error) => {
            // Like a failed startup resizer, this does not decide whether a root
            // is mountable. Drop failed preparation, then validate its latest
            // layout and let the normal mount/recovery path decide.
            warn!(
                "automatic root growth failed on disk {selected_disk_index}: {error:?}; \
                 revalidating root for ordinary mount"
            );
            grow::refresh_root_layout(&mut selected, expected, selector)?;
            None
        }
    };
    let partition = selected_partition
        .and_then(|index| selected.partitions.iter().find(|p| p.info.index == index));
    info!(
        "preparing disk root: {}",
        describe_selection(selected.disk_index, partition)
    );
    let source = bootargs
        .and_then(root_value)
        .unwrap_or_else(|| default_root_source(&selected.identity, selected_partition));
    let region = partition.map_or_else(
        || BlockRegion::from_num_blocks(selected.handle.device_info().num_blocks),
        |p| p.info.region,
    );
    let filesystem = match grown_filesystem {
        Some(filesystem) => filesystem,
        None => {
            let kind = selected_filesystem_kind(
                selected.raw_filesystem,
                &selected.partitions,
                selected_partition,
            )
            .unwrap_or(FilesystemKind::Ext4);
            let descriptor = selected
                .layout
                .subregion(region)
                .map_err(crate::block_error_to_vfs_error)?;
            fs::new_from_handle_with_kind_readonly(
                selected.handle.clone(),
                &descriptor,
                kind,
                action == RootAction::MountReadOnly,
            )?
        }
    };
    let context = crate::highlevel::FsContext::new(
        axfs_ng_vfs::Mountpoint::new_root_with_device_source(&filesystem, root_device, &source)
            .root_location(),
    )?;
    if action == RootAction::MountReadOnly {
        context.root_dir().mountpoint().set_readonly(true);
    }
    mount_additional_partitions(context.root_dir(), &selected, selected_partition, automatic);
    for disk in &disks {
        mount_additional_partitions(context.root_dir(), disk, None, automatic);
    }
    Ok(PreparedRoot {
        filesystem,
        context,
        source,
        selected,
        #[cfg(axtest)]
        selected_partition,
    })
}

pub fn init_root(block_devs: impl IntoIterator<Item = Arc<DeviceRef>>, bootargs: Option<&str>) {
    #[cfg(axtest)]
    AXTEST_SCRATCH_REGION.call_once(|| parse_axtest_scratch_region(bootargs));
    crate::finish_filesystem_init(crate::MemoryFs::new_ramfs(), "rootfs");
    ROOT_KIND.store(1, Ordering::Release);
    prepare_root(block_devs, bootargs, AutomaticFilesystems::All)
        .and_then(PreparedRoot::commit)
        .unwrap_or_else(|error| panic!("failed to mount disk root: {error:?}"));
}

/// Installs an archive root and optionally switches to a disk before app startup.
pub fn init_root_with_memory(
    block_devs: impl IntoIterator<Item = Arc<DeviceRef>>,
    bootargs: Option<&str>,
    memory: Option<axfs_ng_vfs::Filesystem>,
    early_init: Option<&str>,
) -> RootKind {
    init_root_with_policy(
        block_devs,
        bootargs,
        memory,
        early_init,
        RootInitPolicy::default(),
    )
}

fn init_root_with_policy(
    block_devs: impl IntoIterator<Item = Arc<DeviceRef>>,
    bootargs: Option<&str>,
    memory: Option<axfs_ng_vfs::Filesystem>,
    early_init: Option<&str>,
    policy: RootInitPolicy,
) -> RootKind {
    #[cfg(axtest)]
    AXTEST_SCRATCH_REGION.call_once(|| parse_axtest_scratch_region(bootargs));
    let devices: Vec<_> = block_devs.into_iter().collect();
    let use_memory = should_keep_memory_root(
        devices.is_empty(),
        memory.as_ref(),
        bootargs,
        early_init,
        policy.defer,
    )
    .unwrap_or_else(|error| panic!("invalid root request: {error:?}"));
    crate::finish_filesystem_init(memory.unwrap_or_else(crate::MemoryFs::new_ramfs), "rootfs");
    ROOT_KIND.store(1, Ordering::Release);
    if use_memory {
        return RootKind::Memory;
    }
    let source = crate::highlevel::ROOT_FS_CONTEXT
        .get()
        .map(|context| context.lock().clone());
    let prepared = prepare_root(devices, bootargs, policy.automatic_filesystems)
        .unwrap_or_else(|error| panic!("failed to prepare disk root: {error:?}"));
    if let Some(source) = source
        && !prepared.context().root_dir().is_readonly()
    {
        let plan = MigrationPlan::boot_resources()
            .unwrap_or_else(|error| panic!("failed to create boot migration plan: {error:?}"));
        prepared
            .migrate(&source, &plan)
            .unwrap_or_else(|error| panic!("failed to migrate boot resources: {error:?}"));
        drop(source);
    } else if prepared.context().root_dir().is_readonly() {
        warn!("disk root is read-only; skipping immutable boot resource migration");
    }
    prepared
        .commit()
        .unwrap_or_else(|error| panic!("failed to mount disk root: {error:?}"));
    RootKind::Block
}

/// Validates the request before choosing immediate or deferred root preparation.
fn should_keep_memory_root(
    no_block_devices: bool,
    memory: Option<&axfs_ng_vfs::Filesystem>,
    bootargs: Option<&str>,
    early_init: Option<&str>,
    defer: bool,
) -> axfs_ng_vfs::VfsResult<bool> {
    RootRequest::parse_bootargs(bootargs)?;
    // Deferred callers retain memory while preparing the requested block root later.
    if defer {
        return Ok(true);
    }
    Ok(no_block_devices
        || memory.is_some_and(|fs| should_use_memory_root(fs, bootargs, early_init)))
}

fn should_use_memory_root(
    memory: &axfs_ng_vfs::Filesystem,
    bootargs: Option<&str>,
    early_init: Option<&str>,
) -> bool {
    match early_init {
        Some(path) => memory_init_accessible(memory, path),
        None => {
            root_value(bootargs.unwrap_or("")).is_none() && !memory_contains_only_kernel_map(memory)
        }
    }
}

/// A diagnostic-only archive must not change the default block-root choice.
///
/// AXBT maps are carried in the host initramfs even for applications whose
/// normal root is a block device.  Treating that sidecar as a complete memory
/// root would hide the device and make writeback tests exercise the wrong
/// filesystem.  A real initramfs remains the memory root when it contains
/// any startup or userspace entry.
fn memory_contains_only_kernel_map(memory: &axfs_ng_vfs::Filesystem) -> bool {
    let root = axfs_ng_vfs::Mountpoint::new_root(memory).root_location();
    let context =
        crate::highlevel::FsContext::new(root).expect("unpublished memory root must be live");
    let has_map = context.resolve("/symbols/kernel.axbt").is_ok()
        || context.resolve("/boot/symbols/kernel.axbt").is_ok();
    if !has_map {
        return false;
    }
    let Ok(entries) = context.read_dir("/") else {
        return false;
    };
    entries
        .filter_map(Result::ok)
        .all(|entry| matches!(entry.name.as_str(), "." | ".." | "symbols" | "boot"))
}

fn memory_init_accessible(memory: &axfs_ng_vfs::Filesystem, path: &str) -> bool {
    if !path.starts_with('/') {
        return false;
    }
    let root = axfs_ng_vfs::Mountpoint::new_root(memory).root_location();
    let context =
        crate::highlevel::FsContext::new(root).expect("unpublished memory root must be live");
    context.resolve(path).is_ok()
}

/// Returns whether a block handle is the device selected for the root
/// filesystem. This identity prevents destructive axtests from touching the
/// mounted root device.
#[cfg(axtest)]
pub fn axtest_is_root_device(handle: &DeviceRef) -> bool {
    ROOT_BLOCK_HANDLE
        .get()
        .is_some_and(|root| *root == handle as *const DeviceRef as usize)
}

/// Returns the filesystem region selected as root for the given block device.
#[cfg(axtest)]
pub fn axtest_root_region(handle: &DeviceRef) -> Option<BlockRegion> {
    if !axtest_is_root_device(handle) {
        return None;
    }
    Some(
        *ROOT_BLOCK_REGION
            .get()
            .expect("root block region must be published before axtests run"),
    )
}

/// Returns the command-line scratch region requested by the destructive tests.
#[cfg(axtest)]
pub fn axtest_scratch_region_request() -> Option<&'static Result<BlockRegion, String>> {
    AXTEST_SCRATCH_REGION
        .get()
        .and_then(|requested| requested.as_ref())
}

/// Returns regions that destructive axtests must not overwrite on `handle`.
/// An unknown layout is represented by `None` and disqualifies the device.
#[cfg(axtest)]
pub fn axtest_disk_protected_regions(handle: &DeviceRef) -> Option<&'static [BlockRegion]> {
    let ptr = handle as *const DeviceRef as usize;
    AXTEST_DISK_PROTECTED_REGIONS
        .get()?
        .iter()
        .find(|(entry_ptr, _)| *entry_ptr == ptr)
        .and_then(|(_, regions)| regions.as_deref())
}

#[cfg(any(axtest, test))]
fn parse_axtest_scratch_region(bootargs: Option<&str>) -> Option<Result<BlockRegion, String>> {
    let value = bootargs?
        .split_ascii_whitespace()
        .find_map(|arg| arg.strip_prefix("axtest.block_scratch="))?;
    let Some((start_lba, block_count)) = value.split_once(':') else {
        return Some(Err(format!(
            "axtest.block_scratch expects <start_lba>:<blocks>, got {value:?}"
        )));
    };
    let Ok(start_lba) = start_lba.parse::<u64>() else {
        return Some(Err(format!(
            "axtest.block_scratch start_lba {start_lba:?} is not an integer"
        )));
    };
    let Ok(block_count) = block_count.parse::<u64>() else {
        return Some(Err(format!(
            "axtest.block_scratch blocks {block_count:?} is not an integer"
        )));
    };
    if block_count == 0 {
        return Some(Err(
            "axtest.block_scratch blocks must be nonzero".to_string()
        ));
    }
    Some(Ok(BlockRegion::new(start_lba, block_count)))
}

// Minor zero is the whole disk; slots 1..255 are its partitions.
const MINORS_PER_DISK: u32 = 256;

/// One name space per hardware family, shared by root selection and /dev.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum BlockFamily {
    Nvme,
    Ahci,
    Mmc,
    Virtio,
    Generic,
}

impl BlockFamily {
    fn from_info(info: rdif_block::DeviceInfo) -> Self {
        match info.name {
            Some("nvme") => Self::Nvme,
            Some("ahci") => Self::Ahci,
            Some("virtio-blk") => Self::Virtio,
            Some(
                "rockchip-sdhci"
                | "rockchip-rk3568-sdhci"
                | "rockchip-dwmmc"
                | "k230-sdhci"
                | "cvsd"
                | "starfive-jh7110-mmc"
                | "phytium-mci",
            ) => Self::Mmc,
            _ => Self::Generic,
        }
    }

    fn device_name(self, index: usize) -> String {
        match self {
            Self::Nvme => format!("nvme{index}n1"),
            Self::Mmc => format!("mmcblk{index}"),
            Self::Generic => format!("blk{index}"),
            Self::Ahci | Self::Virtio => {
                let mut suffix = Vec::new();
                let mut remaining = index;
                loop {
                    suffix.push(b'a' + (remaining % 26) as u8);
                    if remaining < 26 {
                        break;
                    }
                    remaining = remaining / 26 - 1;
                }
                let prefix = if self == Self::Ahci { "sd" } else { "vd" };
                let mut name = String::from(prefix);
                name.extend(suffix.into_iter().rev().map(char::from));
                name
            }
        }
    }
}

#[derive(Default)]
struct BlockIdentities {
    next: BTreeMap<BlockFamily, usize>,
}

impl BlockIdentities {
    /// Allocate before scanning so unreadable disks do not renumber siblings.
    fn allocate(&mut self, info: rdif_block::DeviceInfo) -> crate::BlockResult<RootBlockIdentity> {
        let family = BlockFamily::from_info(info);
        let index = self.next.entry(family).or_default();
        // Reserve the whole disk and all supported partition slots together.
        let minor = u32::try_from(*index)
            .ok()
            .and_then(|index| index.checked_mul(MINORS_PER_DISK))
            .ok_or(crate::BlockError::InvalidRequest)?;
        let major = match family {
            BlockFamily::Nvme => 259,
            BlockFamily::Ahci => 8,
            BlockFamily::Mmc => 179,
            BlockFamily::Virtio => 252,
            BlockFamily::Generic => 0,
        };
        let identity = RootBlockIdentity {
            name: Cow::Owned(family.device_name(*index)),
            major,
            minor,
        };
        *index = index
            .checked_add(1)
            .ok_or(crate::BlockError::InvalidRequest)?;
        Ok(identity)
    }
}

fn default_root_source(identity: &RootBlockIdentity, partition_index: Option<usize>) -> String {
    partition_index.map_or_else(
        || format!("/dev/{}", identity.name),
        |index| {
            let separator = if identity
                .name
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_digit)
            {
                "p"
            } else {
                ""
            };
            format!("/dev/{}{separator}{}", identity.name, index + 1)
        },
    )
}

pub fn init_root_from_rdif(
    block_devs: impl IntoIterator<Item = RdifBlockDevice>,
    bootargs: Option<&str>,
) {
    let runtime = BlockRuntime::install_from_rdif_devices(block_devs);
    init_root(runtime.devices().iter().cloned(), bootargs);
}

pub fn init_root_from_rdif_sources(
    block_devs: impl IntoIterator<Item = RdifBlockDevice>,
    block_groups: impl IntoIterator<Item = RdifBlockGroup>,
    bootargs: Option<&str>,
) {
    let runtime = BlockRuntime::install_from_rdif_sources(block_devs, block_groups);
    init_root(runtime.devices().iter().cloned(), bootargs);
}

pub fn init_root_from_rdif_sources_with_memory(
    block_devs: impl IntoIterator<Item = RdifBlockDevice>,
    block_groups: impl IntoIterator<Item = RdifBlockGroup>,
    bootargs: Option<&str>,
    memory: Option<axfs_ng_vfs::Filesystem>,
    early_init: Option<&str>,
) -> RootKind {
    init_root_from_rdif_sources_with_policy(
        block_devs,
        block_groups,
        bootargs,
        memory,
        early_init,
        RootInitPolicy::default(),
    )
}

/// Registers devices and chooses the boot root according to the OS policy.
pub fn init_root_from_rdif_sources_with_policy(
    block_devs: impl IntoIterator<Item = RdifBlockDevice>,
    block_groups: impl IntoIterator<Item = RdifBlockGroup>,
    bootargs: Option<&str>,
    memory: Option<axfs_ng_vfs::Filesystem>,
    early_init: Option<&str>,
    policy: RootInitPolicy,
) -> RootKind {
    let runtime = BlockRuntime::install_from_rdif_sources(block_devs, block_groups);
    init_root_with_policy(
        runtime.devices().iter().cloned(),
        bootargs,
        memory,
        early_init,
        policy,
    )
}

/// Discovers volumes and filesystem kinds on `block_devs`. An unusable disk or
/// filesystem probe does not prevent selection on another device; allocation
/// failures still abort discovery rather than masquerading as a missing root.
fn collect_disks(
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

fn collect_partitions(
    dev: &mut dyn FsBlockDevice,
    volumes: Vec<BlockVolume>,
) -> (
    Option<FilesystemKind>,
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
            match detect_filesystem(dev, region) {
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
        let filesystem = match detect_filesystem(dev, info.region) {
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

#[cfg(any(axtest, all(test, feature = "ext4")))]
fn axtest_protected_regions(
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

fn partition_info_from_volume(volume: &BlockVolume) -> PartitionInfo {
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

fn region_from_volume(volume: &BlockVolume) -> BlockRegion {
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
fn read_filesystem_uuid(
    device: &mut dyn FsBlockDevice,
    region: BlockRegion,
    kind: Option<FilesystemKind>,
) -> axfs_ng_vfs::VfsResult<Option<String>> {
    #[cfg(not(any(feature = "ext4", feature = "fat")))]
    let _ = (device, region);
    match kind {
        #[cfg(feature = "ext4")]
        Some(FilesystemKind::Ext4) => {
            let bytes = read_filesystem_bytes(device, region, 1024, rsext4::SUPERBLOCK_SIZE)?;
            let superblock = Ext4Superblock::from_disk_bytes(&bytes);
            if superblock.s_magic != rsext4::EXT4_SUPER_MAGIC {
                return Err(VfsError::InvalidData);
            }
            superblock
                .verify_superblock()
                .map_err(|_| VfsError::InvalidData)?;
            let uuid = u128::from_be_bytes(superblock.s_uuid);
            if uuid == 0 {
                return Ok(None);
            }
            Ok(Some(format!(
                "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
                (uuid >> 96) as u32,
                (uuid >> 80) as u16,
                (uuid >> 64) as u16,
                (uuid >> 48) as u16,
                uuid & 0xffff_ffff_ffff,
            )))
        }
        #[cfg(feature = "fat")]
        Some(FilesystemKind::Fat) => {
            let boot = read_filesystem_bytes(device, region, 0, 512)?;
            if boot[510..512] != [0x55, 0xaa] {
                return Err(VfsError::InvalidData);
            }
            let offset = if &boot[82..87] == b"FAT32" {
                67
            } else if &boot[54..59] == b"FAT16" {
                if !matches!(boot[38], 0x28 | 0x29) {
                    return Ok(None);
                }
                39
            } else {
                return Err(VfsError::InvalidData);
            };
            let serial = u32::from_le_bytes(
                boot[offset..offset + 4]
                    .try_into()
                    .map_err(|_| VfsError::InvalidData)?,
            );
            Ok((serial != 0).then(|| format!("{:04X}-{:04X}", serial >> 16, serial & 0xffff)))
        }
        _ => Ok(None),
    }
}

/// Reads `length` bytes at filesystem-relative `offset`, rounding the device
/// request to full logical sectors. All arithmetic and `region` bounds are
/// checked before I/O; the returned buffer contains exactly the requested bytes.
#[cfg(any(feature = "ext4", feature = "fat"))]
fn read_filesystem_bytes(
    device: &mut dyn FsBlockDevice,
    region: BlockRegion,
    offset: usize,
    length: usize,
) -> axfs_ng_vfs::VfsResult<Vec<u8>> {
    let block_size = device.block_size();
    if block_size < 512 || region.end_lba > device.num_blocks() {
        return Err(VfsError::InvalidInput);
    }
    let end = offset.checked_add(length).ok_or(VfsError::InvalidInput)?;
    let first = offset / block_size;
    let last = end.div_ceil(block_size);
    if last as u64 > region.num_blocks() {
        return Err(VfsError::InvalidInput);
    }
    let start = region
        .start_lba
        .checked_add(first as u64)
        .ok_or(VfsError::InvalidInput)?;
    let size = (last - first)
        .checked_mul(block_size)
        .ok_or(VfsError::InvalidInput)?;
    let mut bytes = alloc::vec![0; size];
    device
        .read_block(start, &mut bytes)
        .map_err(crate::block_error_to_vfs_error)?;
    let within = offset % block_size;
    bytes.copy_within(within..within + length, 0);
    bytes.truncate(length);
    Ok(bytes)
}

/// Collects candidates from `disks`, probing identities only when `selector` asks
/// for UUID selection. Unreadable or invalid identities exclude only that
/// candidate; missing and duplicate readable identities are rejected by the
/// selector. Allocation failures abort instead of hiding an incomplete lookup.
fn collect_root_candidates(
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
fn collect_device_root_candidates(
    mut device: Option<&mut dyn FsBlockDevice>,
    disk_index: usize,
    device_name: &str,
    raw_filesystem: Option<FilesystemKind>,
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

fn select_root_candidate(
    candidates: &[RootCandidate],
    selector: Option<&RootSelector>,
) -> Option<(usize, Option<usize>)> {
    match selector {
        Some(selector) => select_explicit_root(candidates, selector),
        None => select_default_root(candidates),
    }
}

fn select_explicit_root(
    candidates: &[RootCandidate],
    selector: &RootSelector,
) -> Option<(usize, Option<usize>)> {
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
    let candidate = matches.next()?;
    if matches.next().is_some() {
        warn!("configured root selector matches multiple devices");
        return None;
    }
    info!("matched root {selector:?} on {}", candidate.description());
    Some((
        candidate.disk_index,
        candidate
            .partition
            .as_ref()
            .map(|partition| partition.info.index),
    ))
}

fn select_default_root(candidates: &[RootCandidate]) -> Option<(usize, Option<usize>)> {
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

fn mount_additional_partitions(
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
    kind: FilesystemKind,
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
    match fs::new_from_handle_with_kind(disk.handle.clone(), &descriptor, kind) {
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

fn mount_additional_filesystem(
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

fn ensure_mountpoint_dir_result(root: &Location, path: &str) -> axfs_ng_vfs::VfsResult<Location> {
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

    match root.create(name, NodeType::Directory, NodePermission::default(), 0, 0) {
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

fn selected_filesystem_kind(
    raw_filesystem: Option<FilesystemKind>,
    partitions: &[DetectedPartition],
    partition_index: Option<usize>,
) -> Option<FilesystemKind> {
    partition_index.map_or(raw_filesystem, |partition_index| {
        partitions
            .iter()
            .find(|partition| partition.info.index == partition_index)
            .and_then(|partition| partition.filesystem)
    })
}

fn describe_selection(disk_index: usize, partition: Option<&DetectedPartition>) -> String {
    if let Some(partition) = partition {
        describe_partition(disk_index, partition)
    } else {
        format!("disk{} raw device", disk_index)
    }
}

fn describe_partition(disk_index: usize, partition: &DetectedPartition) -> String {
    let name = partition.info.name.as_deref().unwrap_or("<unnamed>");
    let fs = partition
        .filesystem
        .map(filesystem_name)
        .unwrap_or("unknown");
    format!(
        "disk{} partition {} ({}, fs={}, lba {}..{})",
        disk_index,
        partition.info.index + 1,
        name,
        fs,
        partition.info.region.start_lba,
        partition.info.region.end_lba
    )
}

const fn filesystem_name(fs: FilesystemKind) -> &'static str {
    match fs {
        FilesystemKind::Ext4 => "ext4",
        FilesystemKind::Fat => "fat",
    }
}

/// Resolves the last ro/rw token for default root selection without a request.
/// Missing options retain the default writable policy.
fn root_is_readonly(bootargs: Option<&str>) -> bool {
    crate::bootargs::tokens(bootargs.unwrap_or(""))
        .into_iter()
        .take_while(|word| word != "--")
        .filter(|word| matches!(word.as_str(), "ro" | "rw"))
        .last()
        .is_some_and(|word| word == "ro")
}

fn root_value(bootargs: &str) -> Option<String> {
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

fn parse_sd_like(root: &str, prefix: &str) -> Option<(usize, Option<usize>)> {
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

#[cfg(test)]
mod tests {
    #[test]
    fn missing_requested_root_returns_an_error_without_publishing() {
        for bootargs in ["root=/dev/sda", "root=UUID=missing"] {
            assert!(matches!(
                super::prepare_root(
                    core::iter::empty(),
                    Some(bootargs),
                    AutomaticFilesystems::All
                ),
                Err(axfs_ng_vfs::VfsError::NoSuchDevice)
            ));
        }
    }

    use core::{any::Any, time::Duration};

    use axfs_ng_vfs::{
        DeviceId, DirEntry, DirEntrySink, DirNode, DirNodeOps, FileNode, FileNodeOps, Filesystem,
        FilesystemOps, Metadata, MetadataUpdate, NodeFlags, NodeOps, Reference, RenameOptions,
        StatFs, VfsResult, WeakDirEntry,
    };
    use rdif_block::DeviceInfo;

    use super::*;
    use crate::{BlockError, BlockResult, mounts::shutdown_registered_filesystems};

    #[test]
    fn initramfs_selection_follows_pid1_and_explicit_root_rules() {
        crate::os::memory::test_support::with_test_page_provider(true, |_| {
            let fs = crate::MemoryFs::new_ramfs();
            let context = crate::highlevel::FsContext::new(
                axfs_ng_vfs::Mountpoint::new_root(&fs).root_location(),
            )
            .unwrap();
            context
                .create_node(
                    "/init",
                    NodeType::RegularFile,
                    NodePermission::from_bits_truncate(0o644),
                    0,
                    0,
                    &axfs_ng_vfs::MutationCredentials::root(),
                )
                .unwrap();

            assert!(should_use_memory_root(
                &fs,
                Some("root=/dev/sda"),
                Some("/init")
            ));
            let root = Some("root=/dev/sda rw");
            assert!(should_keep_memory_root(false, Some(&fs), root, Some("/init"), false).unwrap());
            assert!(should_keep_memory_root(false, Some(&fs), root, Some("/init"), true).unwrap());
            assert!(!should_use_memory_root(&fs, None, Some("/missing")));
            assert!(should_use_memory_root(&fs, None, None));
            assert!(!should_use_memory_root(&fs, Some("root=/dev/sda"), None));

            let map_fs = crate::MemoryFs::new_ramfs();
            let map_context = crate::highlevel::FsContext::new(
                axfs_ng_vfs::Mountpoint::new_root(&map_fs).root_location(),
            )
            .unwrap();
            map_context
                .create_node(
                    "/symbols",
                    NodeType::Directory,
                    NodePermission::from_bits_truncate(0o755),
                    0,
                    0,
                    &axfs_ng_vfs::MutationCredentials::root(),
                )
                .unwrap();
            map_context
                .create_node(
                    "/symbols/kernel.axbt",
                    NodeType::RegularFile,
                    NodePermission::from_bits_truncate(0o644),
                    0,
                    0,
                    &axfs_ng_vfs::MutationCredentials::root(),
                )
                .unwrap();
            assert!(map_context.resolve("/symbols/kernel.axbt").is_ok());
            assert!(!should_use_memory_root(&map_fs, None, None));
            assert_eq!(
                root_value("root=/dev/sda root=PARTUUID=abcd -- root=/ignored"),
                Some(String::from("PARTUUID=abcd"))
            );
        });
    }

    #[test]
    fn inherited_root_keeps_memory_root_without_block_devices() {
        for root in [
            "root=/dev/nvme0n1",
            "root=/dev/nvme0n1 rw",
            "root=/dev/nvme0n1 ro",
        ] {
            let root = Some(root);
            assert!(should_keep_memory_root(true, None, root, None, false).unwrap());
            assert!(!should_keep_memory_root(false, None, root, None, false).unwrap());
            assert!(should_keep_memory_root(false, None, root, None, true).unwrap());
        }
    }

    #[derive(Clone)]
    struct FlakyMetadataDevice {
        remaining_failures: usize,
        raw_probe_failures: usize,
        data: Vec<u8>,
    }

    struct ReadonlyFs {
        root: std::sync::OnceLock<DirEntry>,
        userdata_kind: Option<NodeType>,
        shutdown_name: Option<&'static str>,
        shutdown_log: Option<Arc<std::sync::Mutex<Vec<&'static str>>>>,
    }

    struct ReadonlyDir {
        fs: Arc<ReadonlyFs>,
        this: WeakDirEntry,
        inode: u64,
    }

    struct ReadonlyLeaf {
        fs: Arc<ReadonlyFs>,
        inode: u64,
        node_type: NodeType,
    }

    impl ReadonlyFs {
        fn new(userdata_kind: Option<NodeType>) -> Arc<Self> {
            Self::new_with_options(userdata_kind, None, None)
        }

        fn new_with_options(
            userdata_kind: Option<NodeType>,
            shutdown_name: Option<&'static str>,
            shutdown_log: Option<Arc<std::sync::Mutex<Vec<&'static str>>>>,
        ) -> Arc<Self> {
            let fs = Arc::new(Self {
                root: std::sync::OnceLock::new(),
                userdata_kind,
                shutdown_name,
                shutdown_log,
            });
            let _ = fs.root.set(DirEntry::new_dir(
                |this| {
                    DirNode::new(Arc::new(ReadonlyDir {
                        fs: fs.clone(),
                        this,
                        inode: 1,
                    }))
                },
                Reference::root(),
            ));
            fs
        }

        fn new_with_shutdown_log(
            name: &'static str,
            shutdown_log: Arc<std::sync::Mutex<Vec<&'static str>>>,
        ) -> Arc<Self> {
            Self::new_with_options(None, Some(name), Some(shutdown_log))
        }
    }

    impl FilesystemOps for ReadonlyFs {
        fn name(&self) -> &str {
            "readonly-test"
        }

        fn is_readonly(&self) -> bool {
            true
        }

        fn root_dir(&self) -> DirEntry {
            self.root.get().unwrap().clone()
        }

        fn stat(&self) -> VfsResult<StatFs> {
            Ok(StatFs {
                fs_type: 0,
                block_size: 512,
                blocks: 0,
                blocks_free: 0,
                blocks_available: 0,
                file_count: 1,
                free_file_count: 0,
                name_length: axfs_ng_vfs::path::MAX_NAME_LEN as u32,
                fragment_size: 0,
            })
        }

        fn shutdown(&self) -> VfsResult<()> {
            if let (Some(name), Some(log)) = (self.shutdown_name, &self.shutdown_log) {
                log.lock().unwrap().push(name);
            }
            Ok(())
        }
    }

    impl NodeOps for ReadonlyDir {
        fn inode(&self) -> u64 {
            self.inode
        }

        fn metadata(&self) -> VfsResult<Metadata> {
            Ok(Metadata {
                device: 0,
                inode: self.inode,
                nlink: 2,
                mode: NodePermission::default(),
                node_type: NodeType::Directory,
                uid: 0,
                gid: 0,
                size: 0,
                block_size: 0,
                blocks: 0,
                rdev: DeviceId::default(),
                atime: Duration::ZERO,
                mtime: Duration::ZERO,
                ctime: Duration::ZERO,
            })
        }

        fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
            Err(VfsError::ReadOnlyFilesystem)
        }

        fn filesystem(&self) -> &dyn FilesystemOps {
            &*self.fs
        }

        fn sync(&self, _data_only: bool) -> VfsResult<()> {
            Ok(())
        }

        fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
            self
        }

        fn flags(&self) -> NodeFlags {
            NodeFlags::empty()
        }
    }

    impl DirNodeOps for ReadonlyDir {
        fn create_symlink(
            &self,
            _name: &str,
            _target: &str,
            _permission: NodePermission,
            _uid: u32,
            _gid: u32,
        ) -> VfsResult<DirEntry> {
            Err(VfsError::ReadOnlyFilesystem)
        }

        fn read_dir(
            &self,
            _cursor: axfs_ng_vfs::DirectoryCursor,
            _sink: &mut dyn DirEntrySink,
        ) -> VfsResult<usize> {
            Ok(0)
        }

        fn lookup(&self, name: axfs_ng_vfs::path::ValidatedName<'_>) -> VfsResult<DirEntry> {
            let name = name.as_str();
            match name {
                "." => self.this.upgrade().ok_or(VfsError::NotFound),
                ".." => self.this.upgrade().ok_or(VfsError::NotFound),
                "userdata" => {
                    let Some(node_type) = self.fs.userdata_kind else {
                        return Err(VfsError::NotFound);
                    };
                    let reference = Reference::new(self.this.upgrade(), name.to_string());
                    Ok(match node_type {
                        NodeType::Directory => DirEntry::new_dir(
                            |this| {
                                DirNode::new(Arc::new(ReadonlyDir {
                                    fs: self.fs.clone(),
                                    this,
                                    inode: 2,
                                }))
                            },
                            reference,
                        ),
                        _ => DirEntry::new_file(
                            FileNode::new(Arc::new(ReadonlyLeaf {
                                fs: self.fs.clone(),
                                inode: 2,
                                node_type,
                            })),
                            node_type,
                            reference,
                        ),
                    })
                }
                _ => Err(VfsError::NotFound),
            }
        }

        fn create(
            &self,
            _name: &str,
            _node_type: NodeType,
            _permission: NodePermission,
            _uid: u32,
            _gid: u32,
        ) -> VfsResult<DirEntry> {
            Err(VfsError::ReadOnlyFilesystem)
        }

        fn link(&self, _name: &str, _node: &DirEntry) -> VfsResult<DirEntry> {
            Err(VfsError::ReadOnlyFilesystem)
        }

        fn unlink(&self, _name: &str, _is_dir: bool) -> VfsResult<()> {
            Err(VfsError::ReadOnlyFilesystem)
        }

        fn rename(
            &self,
            _src_name: &str,
            _dst_dir: &DirNode,
            _dst_name: &str,
            _options: RenameOptions,
        ) -> VfsResult<()> {
            Err(VfsError::ReadOnlyFilesystem)
        }
    }

    impl NodeOps for ReadonlyLeaf {
        fn inode(&self) -> u64 {
            self.inode
        }

        fn metadata(&self) -> VfsResult<Metadata> {
            Ok(Metadata {
                device: 0,
                inode: self.inode,
                nlink: 1,
                mode: NodePermission::default(),
                node_type: self.node_type,
                uid: 0,
                gid: 0,
                size: 0,
                block_size: 0,
                blocks: 0,
                rdev: DeviceId::default(),
                atime: Duration::ZERO,
                mtime: Duration::ZERO,
                ctime: Duration::ZERO,
            })
        }

        fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
            Err(VfsError::ReadOnlyFilesystem)
        }

        fn filesystem(&self) -> &dyn FilesystemOps {
            &*self.fs
        }

        fn sync(&self, _data_only: bool) -> VfsResult<()> {
            Ok(())
        }

        fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
            self
        }
    }

    impl FileNodeOps for ReadonlyLeaf {
        fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
            Ok(0)
        }

        fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
            Err(VfsError::ReadOnlyFilesystem)
        }

        fn append(&self, _buf: &[u8]) -> VfsResult<(usize, u64)> {
            Err(VfsError::ReadOnlyFilesystem)
        }

        fn set_len(&self, _len: u64) -> VfsResult<()> {
            Err(VfsError::ReadOnlyFilesystem)
        }
    }

    impl FlakyMetadataDevice {
        fn new(remaining_failures: usize) -> Self {
            let mut data = alloc::vec![0; 16 * 512];
            data[510] = 0x55;
            data[511] = 0xaa;
            Self {
                remaining_failures,
                raw_probe_failures: 0,
                data,
            }
        }

        #[cfg(feature = "ext4")]
        fn with_raw_ext4_magic(mut self) -> Self {
            let magic_offset = 2 * 512 + 0x38;
            self.data[magic_offset..magic_offset + 2].copy_from_slice(&0xEF53_u16.to_le_bytes());
            self
        }

        #[cfg(feature = "ext4")]
        fn fail_next_raw_filesystem_probe(mut self) -> Self {
            self.raw_probe_failures = 1;
            self
        }
    }

    impl FsBlockDevice for FlakyMetadataDevice {
        fn name(&self) -> &str {
            "flaky-metadata"
        }

        fn num_blocks(&self) -> u64 {
            (self.data.len() / 512) as u64
        }

        fn block_size(&self) -> usize {
            512
        }

        #[cfg(feature = "ext4")]
        fn physical_block_size(&self) -> usize {
            512
        }

        #[cfg(feature = "ext4")]
        fn is_read_only(&self) -> bool {
            false
        }

        #[cfg(feature = "ext4")]
        fn supports_flush(&self) -> bool {
            true
        }

        #[cfg(feature = "ext4")]
        fn supports_fua(&self) -> bool {
            false
        }

        fn read_block(&mut self, block_id: u64, buf: &mut [u8]) -> BlockResult {
            if self.remaining_failures > 0 {
                self.remaining_failures -= 1;
                return Err(BlockError::Io);
            }
            if block_id == 2 && self.raw_probe_failures > 0 {
                self.raw_probe_failures -= 1;
                return Err(BlockError::Io);
            }

            let start = block_id as usize * self.block_size();
            let end = start + buf.len();
            let block = self
                .data
                .get(start..end)
                .ok_or(BlockError::InvalidRequest)?;
            buf.copy_from_slice(block);
            Ok(())
        }

        #[cfg(any(feature = "ext4", feature = "fat"))]
        fn write_block(&mut self, block_id: u64, buf: &[u8]) -> BlockResult {
            let start = usize::try_from(block_id)
                .ok()
                .and_then(|block| block.checked_mul(self.block_size()))
                .ok_or(BlockError::InvalidRequest)?;
            let end = start
                .checked_add(buf.len())
                .ok_or(BlockError::InvalidRequest)?;
            let target = self
                .data
                .get_mut(start..end)
                .ok_or(BlockError::InvalidRequest)?;
            target.copy_from_slice(buf);
            Ok(())
        }

        #[cfg(feature = "ext4")]
        fn write_block_fua(&mut self, _block_id: u64, _buf: &[u8]) -> BlockResult {
            Err(BlockError::Unsupported)
        }

        #[cfg(any(feature = "ext4", feature = "fat"))]
        fn flush(&mut self) -> BlockResult {
            Ok(())
        }
    }

    fn mbr_partition(
        index: usize,
        filesystem: Option<FilesystemKind>,
        bootable: bool,
    ) -> RootCandidate {
        RootCandidate {
            device_name: "sda".into(),
            disk_index: 0,
            filesystem_uuid: None,
            partition: Some(DetectedPartition {
                info: PartitionInfo {
                    index,
                    table_kind: PartitionTableKind::Mbr,
                    region: BlockRegion::new(index as u64 * 100, 100),
                    name: None,
                    part_uuid: None,
                    bootable,
                },
                filesystem,
            }),
        }
    }

    fn gpt_partition_info(name: &str) -> PartitionInfo {
        PartitionInfo {
            index: 0,
            table_kind: PartitionTableKind::Gpt,
            region: BlockRegion::new(0, 100),
            name: Some(name.to_string()),
            part_uuid: None,
            bootable: false,
        }
    }

    /// Resolves identities through production discovery and candidate building,
    /// isolates bad media/partition reads, and rejects missing/duplicate roots.
    #[cfg(any(feature = "ext4", feature = "fat"))]
    #[test]
    fn uuid_root_lookup_uses_filesystem_identity_and_rejects_ambiguity() {
        for (kind, serial_offset, expected) in [
            #[cfg(feature = "ext4")]
            (
                FilesystemKind::Ext4,
                0,
                "00010203-0405-0607-0809-0a0b0c0d0e0f",
            ),
            #[cfg(feature = "fat")]
            (FilesystemKind::Fat, 39, "DEAD-BEEF"),
            #[cfg(feature = "fat")]
            (FilesystemKind::Fat, 67, "DEAD-BEEF"),
        ] {
            let mut device = FlakyMetadataDevice::new(0);
            let region = BlockRegion::new(3, 10);
            let base = region.start_lba as usize * 512;
            match kind {
                FilesystemKind::Ext4 => {
                    device.data[base + 1024 + 0x38..base + 1024 + 0x3a]
                        .copy_from_slice(&0xef53u16.to_le_bytes());
                    for index in 0..16 {
                        device.data[base + 1024 + 0x68 + index] = index as u8;
                    }
                }
                FilesystemKind::Fat => {
                    device.data[base + 510..base + 512].copy_from_slice(&[0x55, 0xaa]);
                    let magic = if serial_offset == 67 { 82 } else { 54 };
                    let name = if serial_offset == 67 {
                        b"FAT32"
                    } else {
                        b"FAT16"
                    };
                    device.data[base + magic..base + magic + 5].copy_from_slice(name);
                    device.data[base + serial_offset - 1] = 0x29;
                    device.data[base + serial_offset..base + serial_offset + 4]
                        .copy_from_slice(&0xdead_beefu32.to_le_bytes());
                }
            }
            let identity = read_filesystem_uuid(&mut device, region, Some(kind)).unwrap();
            assert_eq!(identity.as_deref(), Some(expected));
            let spec = RootRequest::parse_bootargs(Some(&format!(
                "root=UUID={}",
                expected.to_uppercase()
            )))
            .unwrap()
            .unwrap()
            .selector;

            // A real MBR makes the identity probe use the discovered bounds,
            // rather than a candidate assembled by the test itself.
            device.data[450] = 0x83;
            device.data[454..458].copy_from_slice(&(region.start_lba as u32).to_le_bytes());
            device.data[458..462].copy_from_slice(&(region.num_blocks() as u32).to_le_bytes());
            let mut broken_gpt = FlakyMetadataDevice::new(0);
            broken_gpt.data[450] = 0xee;
            broken_gpt.data[454..458].copy_from_slice(&1u32.to_le_bytes());
            broken_gpt.data[458..462].copy_from_slice(&15u32.to_le_bytes());
            let mut candidates = Vec::new();
            for (disk_index, mut source, fail_identity_read) in [
                (0, broken_gpt, false),
                (1, device.clone(), true),
                (7, device.clone(), false),
            ] {
                let Ok(scan) = scan_volumes(
                    &mut VolumeReader::new(&mut source),
                    DiskId(disk_index as u64),
                ) else {
                    continue;
                };
                let (raw, _, _, partitions) = collect_partitions(&mut source, scan.volumes);
                if fail_identity_read {
                    source.remaining_failures = 1;
                }
                candidates.extend(
                    collect_device_root_candidates(
                        Some(&mut source),
                        disk_index,
                        "sda",
                        raw,
                        &partitions,
                    )
                    .unwrap(),
                );
            }
            assert_eq!(
                select_root_candidate(&candidates, Some(&spec)),
                Some((7, Some(0)))
            );

            // A failed identity read on one partition must not exclude a
            // readable matching sibling on that same physical device.
            let mut siblings = device.clone();
            siblings.data.resize(32 * 512, 0);
            siblings.data[19 * 512..29 * 512].copy_from_slice(&device.data[base..base + 10 * 512]);
            siblings.data[466] = 0x83;
            siblings.data[470..474].copy_from_slice(&19u32.to_le_bytes());
            siblings.data[474..478].copy_from_slice(&10u32.to_le_bytes());
            let scan = scan_volumes(&mut VolumeReader::new(&mut siblings), DiskId(9)).unwrap();
            let (raw, _, _, partitions) = collect_partitions(&mut siblings, scan.volumes);
            siblings.remaining_failures = 1;
            let sibling_candidates =
                collect_device_root_candidates(Some(&mut siblings), 9, "sda", raw, &partitions)
                    .unwrap();
            assert_eq!(
                select_root_candidate(&sibling_candidates, Some(&spec)),
                Some((9, Some(1)))
            );

            candidates[0].disk_index = 3;
            assert_eq!(
                select_root_candidate(&candidates, Some(&spec)),
                Some((3, Some(0)))
            );
            candidates[0].partition = None;
            assert_eq!(
                select_root_candidate(&candidates, Some(&spec)),
                Some((3, None))
            );
            let mut duplicate = mbr_partition(1, Some(kind), true);
            duplicate.filesystem_uuid = Some(expected.to_string());
            candidates.push(duplicate);
            assert_eq!(select_root_candidate(&candidates, Some(&spec)), None);
            candidates[0].filesystem_uuid = None;
            candidates[1].filesystem_uuid = None;
            assert_eq!(select_root_candidate(&candidates, Some(&spec)), None);
            device.remaining_failures = 1;
            assert_eq!(
                read_filesystem_uuid(&mut device, region, Some(kind)),
                Err(VfsError::Io)
            );
            assert_eq!(
                read_filesystem_uuid(
                    &mut device,
                    BlockRegion::new(region.start_lba, 0),
                    Some(kind)
                ),
                Err(VfsError::InvalidInput)
            );
            let (offset, length) = match kind {
                FilesystemKind::Ext4 => (1024 + 0x68, 16),
                FilesystemKind::Fat => (serial_offset, 4),
            };
            device.data[base + offset..base + offset + length].fill(0);
            assert_eq!(
                read_filesystem_uuid(&mut device, region, Some(kind)).unwrap(),
                None
            );
            let magic = match kind {
                FilesystemKind::Ext4 => 1024 + 0x38,
                FilesystemKind::Fat => 510,
            };
            device.data[base + magic] = 0;
            assert_eq!(
                read_filesystem_uuid(&mut device, region, Some(kind)),
                Err(VfsError::InvalidData)
            );
        }
    }

    #[test]
    fn volume_reader_retries_transient_metadata_read_errors() {
        let mut dev = FlakyMetadataDevice::new(1);
        let mut reader = VolumeReader::new(&mut dev);
        let scan = scan_volumes(&mut reader, DiskId(0)).unwrap();

        assert_eq!(scan.volumes.len(), 1);
        assert_eq!(scan.volumes[0].table_kind, VolumeTableKind::Raw);
        assert_eq!(
            scan.table_metadata,
            vec![crate::volume::BlockRegion::new(0, 1)]
        );
        assert_eq!(dev.remaining_failures, 0);
    }

    #[cfg(feature = "ext4")]
    #[test]
    fn raw_filesystem_protection_uses_the_production_scan_and_probe_chain() {
        let mut dev = FlakyMetadataDevice::new(0).with_raw_ext4_magic();
        let mut reader = VolumeReader::new(&mut dev);
        let scan = scan_volumes(&mut reader, DiskId(0)).unwrap();
        drop(reader);

        let (raw_filesystem, raw_filesystem_region, raw_probe_unknown, partitions) =
            collect_partitions(&mut dev, scan.volumes);
        let protected = axtest_protected_regions(
            &partitions,
            raw_filesystem_region,
            raw_probe_unknown,
            &scan.table_metadata,
        );

        assert_eq!(raw_filesystem, Some(FilesystemKind::Ext4));
        assert_eq!(raw_filesystem_region, Some(BlockRegion::new(0, 16)));
        assert!(!raw_probe_unknown);
        assert_eq!(
            protected,
            Some(vec![BlockRegion::new(0, 16), BlockRegion::new(0, 1)])
        );
    }

    #[cfg(feature = "ext4")]
    #[test]
    fn raw_filesystem_probe_failure_remains_unknown_after_device_recovery() {
        let mut dev = FlakyMetadataDevice::new(0)
            .with_raw_ext4_magic()
            .fail_next_raw_filesystem_probe();
        let mut reader = VolumeReader::new(&mut dev);
        let scan = scan_volumes(&mut reader, DiskId(0)).unwrap();
        drop(reader);

        let (raw_filesystem, raw_filesystem_region, raw_probe_unknown, partitions) =
            collect_partitions(&mut dev, scan.volumes);
        let protected = axtest_protected_regions(
            &partitions,
            raw_filesystem_region,
            raw_probe_unknown,
            &scan.table_metadata,
        );

        assert_eq!(raw_filesystem, None);
        assert_eq!(raw_filesystem_region, None);
        assert!(raw_probe_unknown);
        assert_eq!(protected, None);
        assert_eq!(
            detect_filesystem(&mut dev, BlockRegion::new(0, 16)),
            Ok(Some(FilesystemKind::Ext4))
        );
    }

    #[test]
    fn volume_reader_reports_persistent_metadata_read_errors() {
        let mut dev = FlakyMetadataDevice::new(4);
        let mut reader = VolumeReader::new(&mut dev);
        let err = scan_volumes(&mut reader, DiskId(0)).unwrap_err();

        assert_eq!(err, VolumeError::Reader);
        assert_eq!(dev.remaining_failures, 0);
    }

    #[test]
    fn missing_scratch_declaration_falls_back_to_the_marker_disk() {
        assert!(parse_axtest_scratch_region(None).is_none());
        assert!(parse_axtest_scratch_region(Some("root=/dev/mmcblk0p1 quiet")).is_none());
    }

    #[test]
    fn malformed_scratch_declarations_are_reported_not_folded_into_fallback() {
        for (declaration, expected_fragment) in [
            ("axtest.block_scratch=2099200", "expects"),
            ("axtest.block_scratch=abc:256", "start_lba"),
            ("axtest.block_scratch=2099200:xyz", "blocks"),
            ("axtest.block_scratch=2099200:0", "nonzero"),
        ] {
            let requested = parse_axtest_scratch_region(Some(declaration))
                .expect("a present declaration must not collapse to the fallback path");
            let error = requested
                .as_ref()
                .expect_err("malformed declarations must be errors");
            assert!(
                error.contains(expected_fragment),
                "declaration {declaration:?} produced unrelated error {error:?}"
            );
        }
    }

    #[test]
    fn valid_scratch_declaration_resolves_to_a_half_open_region() {
        let region =
            parse_axtest_scratch_region(Some("console=ttyS0 axtest.block_scratch=2099200:256"))
                .expect("declaration present")
                .expect("well-formed declaration");
        assert_eq!(region.start_lba, 2_099_200);
        assert_eq!(region.end_lba, 2_099_456);
        assert_eq!(region.num_blocks(), 256);
    }

    #[test]
    fn additional_partition_mount_paths_preserve_userdata_overlay_path() {
        assert_eq!(
            mount_path_for_partition(&gpt_partition_info("userdata")),
            "/userdata"
        );
        assert_eq!(
            mount_path_for_partition(&gpt_partition_info("boot")),
            "/boot"
        );
    }

    #[test]
    fn readonly_root_uses_transient_mountpoint_for_missing_auto_mount_dir() {
        let root_fs = Filesystem::new(crate::filesystem_domain(), ReadonlyFs::new(None));
        let root = axfs_ng_vfs::Mountpoint::new_root(&root_fs).root_location();

        assert_eq!(
            root.create(
                "userdata",
                NodeType::Directory,
                NodePermission::default(),
                0,
                0
            )
            .unwrap_err(),
            VfsError::ReadOnlyFilesystem
        );

        let mountpoint = ensure_mountpoint_dir_result(&root, "/userdata").unwrap();
        assert_eq!(mountpoint.name().as_ref(), "userdata");
        assert_eq!(mountpoint.node_type(), NodeType::Directory);
        assert!(root.lookup_no_follow("userdata").is_ok());
    }

    #[test]
    fn readonly_root_shadows_bad_mountpoint_type_for_auto_mount_dir() {
        let root_fs = Filesystem::new(
            crate::filesystem_domain(),
            ReadonlyFs::new(Some(NodeType::RegularFile)),
        );
        let root = axfs_ng_vfs::Mountpoint::new_root(&root_fs).root_location();

        assert_eq!(
            root.lookup_no_follow("userdata").unwrap().node_type(),
            NodeType::RegularFile
        );

        let mountpoint = ensure_mountpoint_dir_result(&root, "/userdata").unwrap();
        assert_eq!(mountpoint.name().as_ref(), "userdata");
        assert_eq!(mountpoint.node_type(), NodeType::Directory);
        assert_eq!(
            root.lookup_no_follow("userdata").unwrap().node_type(),
            NodeType::Directory
        );
    }

    /// Clears the process-global mount registry when it goes out of scope.
    ///
    /// That registry is a singleton for the whole test binary, so a failed
    /// assertion must not leave this test's filesystems registered for whichever
    /// test runs next.
    struct MountedRegistryGuard;

    impl Drop for MountedRegistryGuard {
        fn drop(&mut self) {
            crate::mounts::clear_registered_filesystems_for_test();
        }
    }

    #[test]
    fn shutdown_closes_root_and_additional_mounts_in_reverse_order() {
        // The cache tests share the process-global page provider and cache
        // registry, so hold that lock while the busy entry below is live.
        crate::os::memory::test_support::with_test_page_provider(true, |_| {
            // An unrelated, mapped, dirty cache entry that refuses writeback.
            // The global cache flush in `shutdown_filesystems` reports it as
            // `ResourceBusy`, which must not stop the registered filesystems
            // from shutting down in reverse order.
            #[cfg(feature = "vfs")]
            let _unrelated_busy = crate::file::BusyDirtyCachedFile::new();

            let shutdown_log = Arc::new(std::sync::Mutex::new(Vec::new()));
            let root_fs = Filesystem::new(
                crate::filesystem_domain(),
                ReadonlyFs::new_with_shutdown_log("root", shutdown_log.clone()),
            );
            let additional_fs = Filesystem::new(
                crate::filesystem_domain(),
                ReadonlyFs::new_with_shutdown_log("additional", shutdown_log.clone()),
            );

            let _registry_guard = MountedRegistryGuard;
            let root = crate::finish_filesystem_init(root_fs, "test-root");
            let mountpoint = ensure_mountpoint_dir_result(&root, "/userdata").unwrap();

            mount_additional_filesystem(&mountpoint, &additional_fs).unwrap();
            shutdown_registered_filesystems().unwrap();

            assert_eq!(
                shutdown_log.lock().unwrap().as_slice(),
                ["additional", "root"]
            );
        });
    }

    #[test]
    fn raw_root_selection_preserves_detected_filesystem_kind() {
        let candidates = [RootCandidate {
            device_name: "sda".into(),
            disk_index: 0,
            partition: None,
            filesystem_uuid: None,
        }];
        let (disk_index, partition_index) =
            select_default_root(&candidates).expect("raw root should be selected");

        assert_eq!(disk_index, 0);
        assert_eq!(partition_index, None);
        assert_eq!(
            selected_filesystem_kind(Some(FilesystemKind::Fat), &[], partition_index),
            Some(FilesystemKind::Fat)
        );
    }

    #[test]
    fn default_root_uses_only_supported_mbr_filesystem_partition_without_boot_flag() {
        let candidates = [
            mbr_partition(0, None, false),
            mbr_partition(1, Some(FilesystemKind::Ext4), false),
        ];

        assert_eq!(select_default_root(&candidates), Some((0, Some(1))));
    }

    #[test]
    fn default_root_prefers_only_bootable_mbr_filesystem_partition() {
        let candidates = [
            mbr_partition(0, Some(FilesystemKind::Ext4), false),
            mbr_partition(1, Some(FilesystemKind::Ext4), true),
        ];

        assert_eq!(select_default_root(&candidates), Some((0, Some(1))));
    }

    #[test]
    fn default_root_source_tracks_the_selected_hardware_device() {
        let devices = [
            Some("virtio-blk"),
            Some("nvme"),
            Some("ahci"),
            Some("ahci"),
            Some("nvme"),
            Some("rockchip-sdhci"),
            None,
            Some("virtio-blk"),
            Some("k230-sdhci"),
        ]
        .map(|name| DeviceInfo {
            name,
            ..DeviceInfo::new(16, 512)
        });
        let mut allocator = BlockIdentities::default();
        let identities: Vec<_> = devices
            .into_iter()
            .map(|info| allocator.allocate(info).unwrap())
            .collect();
        let mut candidates = Vec::new();
        for (disk_index, identity) in identities.iter().enumerate() {
            candidates.extend(
                collect_device_root_candidates(None, disk_index, &identity.name, None, &[])
                    .unwrap(),
            );
            let partition = mbr_partition(0, Some(FilesystemKind::Ext4), false)
                .partition
                .unwrap();
            candidates.extend(
                collect_device_root_candidates(
                    None,
                    disk_index,
                    &identity.name,
                    None,
                    &[partition],
                )
                .unwrap(),
            );
        }
        let selector = RootSelector::parse("/dev/nvme0n1").unwrap();
        assert_eq!(
            select_root_candidate(&candidates, Some(&selector)),
            Some((1, None)),
            "NVMe identity must not resolve to the first globally discovered Virtio disk"
        );
        let names: Vec<_> = identities
            .iter()
            .map(|identity| default_root_source(identity, None))
            .collect();
        assert_eq!(
            names,
            [
                "/dev/vda",
                "/dev/nvme0n1",
                "/dev/sda",
                "/dev/sdb",
                "/dev/nvme1n1",
                "/dev/mmcblk0",
                "/dev/blk0",
                "/dev/vdb",
                "/dev/mmcblk1"
            ]
        );
        for (disk_index, identity) in identities.iter().enumerate() {
            for partition_index in [None, Some(0)] {
                let source = default_root_source(identity, partition_index);
                let selector = RootSelector::parse(&source).unwrap();
                assert_eq!(
                    select_root_candidate(&candidates, Some(&selector)),
                    Some((disk_index, partition_index)),
                    "{source}"
                );
            }
        }
        assert!(
            select_root_candidate(
                &candidates,
                Some(&RootSelector::parse("/dev/nvme2n1").unwrap())
            )
            .is_none()
        );
        for (left_index, left) in identities.iter().enumerate() {
            for right in &identities[left_index + 1..] {
                assert_ne!((left.major, left.minor), (right.major, right.minor));
                assert_ne!((left.major, left.minor + 128), (right.major, right.minor));
            }
        }
        assert_eq!(identities[0].device_id(Some(254)).unwrap().minor(), 255);
        assert!(identities[0].device_id(Some(255)).is_err());
        assert!(identities[0].device_id(Some(usize::MAX)).is_err());
        // The alphabetic namespace continues past z without an alias fallback.
        assert_eq!(BlockFamily::Ahci.device_name(26), "sdaa");
        assert_eq!(parse_sd_like("/dev/sdaa1", "/dev/sd"), Some((26, Some(0))));
    }
}
