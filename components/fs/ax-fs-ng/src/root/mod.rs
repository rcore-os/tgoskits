//! Root-device selection, preparation and publication for the embedding OS.
//! The growth submodule completes eligible disk changes before a root is shared.

mod automount;
mod cmdline;
mod grow;
mod probe;
mod selector;
#[cfg(any(axtest, test))]
use alloc::string::ToString;
use alloc::{
    borrow::Cow,
    collections::BTreeMap,
    format,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};

#[cfg(axtest)]
use ax_lazyinit::OnceLock;
use axfs_ng_vfs::VfsError;
#[cfg(test)]
use axfs_ng_vfs::{CreateAttr, CreateSpec, NodePermission, NodeType};
#[cfg(all(feature = "native-block", feature = "host-test"))]
pub use grow::host_test;

pub use self::cmdline::{RootAction, RootRequest, RootSelector};
use self::{
    automount::{ensure_mountpoint_dir_result, mount_additional_partitions},
    cmdline::{root_is_readonly, root_value},
    probe::{collect_disks, collect_root_candidates, partition_info_from_volume},
    selector::select_root_candidate,
};
#[cfg(any(feature = "native-block", test))]
use crate::volume::Error as VolumeError;
#[cfg(test)]
use crate::volume::{DeviceReader as VolumeReader, scan_volumes};
use crate::{
    BlockFilesystemType, BlockRegion, DeviceRef,
    block::runtime::{BlockRuntime, RdifBlockDevice, RdifBlockGroup},
    fs,
    migration::{MigrationPlan, MigrationReport},
    volume::{DiskId, PartitionTableKind as VolumeTableKind},
};

static ROOT_STAGE: crate::os::sync::RawSpinLock<RootStage> =
    crate::os::sync::RawSpinLock::new(RootStage::Uninitialized);

enum RootStage {
    Uninitialized,
    Memory,
    Block(RootBlockDevice),
}

fn publish_root_stage(next: RootStage) {
    let previous = {
        let mut stage = ROOT_STAGE.lock_irqsave();
        core::mem::replace(&mut *stage, next)
    };
    drop(previous);
}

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
    /// Root is served by an in-memory filesystem.
    Memory,
    /// Root is mounted from a physical block device.
    Block,
}

/// Returns the currently published root kind, or `None` before publication.
pub fn root_kind() -> Option<RootKind> {
    match &*ROOT_STAGE.lock_irqsave() {
        RootStage::Uninitialized => None,
        RootStage::Memory => Some(RootKind::Memory),
        RootStage::Block(_) => Some(RootKind::Block),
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

/// Returns the identity of the published disk root, if one exists.
pub fn root_block_identity() -> Option<RootBlockIdentity> {
    let identity = {
        let stage = ROOT_STAGE.lock_irqsave();
        let RootStage::Block(root) = &*stage else {
            return None;
        };
        root.identity.clone()
    };
    // Owned names may allocate when cloned, so copy them outside IRQ exclusion.
    Some(identity.as_ref().clone())
}

/// Checks the physical disk behind the published root against the platform's
/// handoff binding. A memory root or an expired disk handle cannot qualify.
pub fn block_handoff_supported(device_id: u64) -> bool {
    let handle = {
        let stage = ROOT_STAGE.lock_irqsave();
        let RootStage::Block(root) = &*stage else {
            return false;
        };
        root.handle.upgrade()
    };
    handle.is_some_and(|root| BlockRuntime::root_handoff_supported(&root, device_id))
}

/// Returns the published disk root and that device's own I/O counters.
pub fn root_block_stats() -> Option<(RootBlockIdentity, crate::BlockIoStats)> {
    let (identity, handle) = {
        let stage = ROOT_STAGE.lock_irqsave();
        let RootStage::Block(root) = &*stage else {
            return None;
        };
        (root.identity.clone(), root.handle.upgrade()?)
    };
    Some((identity.as_ref().clone(), handle.io_stats()))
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
    raw_filesystem: Option<BlockFilesystemType>,
    partitions: Vec<DetectedPartition>,
}

#[derive(Clone)]
struct DetectedPartition {
    info: PartitionInfo,
    filesystem: Option<BlockFilesystemType>,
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
    owners: Vec<axfs_ng_vfs::Filesystem>,
    context: crate::highlevel::FsContext,
    source: String,
    selected: DiscoveredDisk,
    #[cfg(axtest)]
    selected_partition: Option<usize>,
    // Release admission last, including on cancellation and pivot failure.
    publication: crate::mounts::Publication<'static>,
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

    fn retain_mounts(&self) {
        for owner in &self.owners {
            self.publication.retain(owner);
        }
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
                    if let Err(detach_error) = candidate.detach_mount() {
                        // A failed rollback left the bound tree published.
                        self.retain_mounts();
                        return Err(detach_error);
                    }
                    return Err(error);
                }
            };
        }
        self.retain_mounts();
        crate::highlevel::FsContext::propagate_pivot_root(
            #[cfg(feature = "vfs")]
            &namespace,
            &old_root,
            &new_root,
        );
        old_root.detach_mount()?;
        let root_device = RootBlockDevice {
            identity: Arc::new(self.selected.identity.clone()),
            handle: Arc::downgrade(&self.selected.handle),
        };
        publish_root_stage(RootStage::Block(root_device));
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
    /// Allow every registered block filesystem backend.
    All,
    /// Restrict automatic selection to one filesystem backend.
    Only(
        /// The only block filesystem type eligible for automatic selection.
        BlockFilesystemType,
    ),
}

impl AutomaticFilesystems {
    fn includes(self, kind: Option<BlockFilesystemType>) -> bool {
        match self {
            Self::All => true,
            Self::Only(required) => kind == Some(required),
        }
    }
}

/// Boot assembly policy supplied by the embedding OS.
#[derive(Clone, Copy, Debug, Default)]
pub struct RootInitPolicy {
    /// Keep the memory root initially and prepare the block root later.
    pub defer: bool,
    /// Filesystem backends eligible for implicit selection and automounting.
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

/// Opens the physical volume matching `selector` strictly read-only without
/// journal replay, growth, or any writes to the device.
///
/// Returns the resolved volume description and an unpublished read-only
/// filesystem context. Missing volumes return `NoSuchDevice`, ambiguous
/// selections return `InvalidInput`, and malformed or dirty volumes fail
/// without falling back or modifying the device.
#[cfg(all(feature = "vfs", feature = "native-block"))]
pub fn open_readonly_volume(
    selector: &RootSelector,
) -> axfs_ng_vfs::VfsResult<(String, crate::highlevel::FsContext)> {
    let devices = BlockRuntime::installed_devices().ok_or(VfsError::NoSuchDevice)?;
    let disks =
        collect_disks(devices.iter().cloned()).map_err(crate::error::block_error_to_vfs_error)?;
    let candidates = collect_root_candidates(&disks, Some(selector), AutomaticFilesystems::All)?;
    let (selected_disk_index, selected_partition) =
        selector::select_explicit_root_result(&candidates, selector)?;
    let selected = disks
        .iter()
        .find(|disk| disk.disk_index == selected_disk_index)
        .ok_or(VfsError::NoSuchDevice)?;
    let (partition, kind, descriptor) = resolve_selected_volume(selected, selected_partition)?;
    let filesystem =
        fs::new_strict_read_only_from_handle(selected.handle.clone(), &descriptor, kind)?;
    let root_device = selected.identity.device_id(selected_partition)?.0;
    let source = default_root_source(&selected.identity, selected_partition);
    let context = crate::highlevel::FsContext::new(
        axfs_ng_vfs::Mountpoint::new_root_with_device_source(&filesystem, root_device, &source)
            .root_location(),
    )?;
    context.root_dir().mountpoint().set_readonly(true)?;
    Ok((describe_selection(selected.disk_index, partition), context))
}

#[cfg(all(feature = "vfs", feature = "native-block"))]
fn resolve_selected_volume(
    selected: &DiscoveredDisk,
    selected_partition: Option<usize>,
) -> axfs_ng_vfs::VfsResult<(
    Option<&DetectedPartition>,
    BlockFilesystemType,
    ax_block::VolumeDescriptor,
)> {
    let partition = selected_partition
        .and_then(|index| selected.partitions.iter().find(|p| p.info.index == index));
    let region = partition.map_or_else(
        || BlockRegion::from_num_blocks(selected.handle.device_info().num_blocks),
        |p| p.info.region,
    );
    let kind = selected_filesystem_type(
        selected.raw_filesystem,
        &selected.partitions,
        selected_partition,
    )
    .ok_or(VfsError::InvalidData)?;
    let descriptor = selected
        .layout
        .subregion(region)
        .map_err(crate::block_error_to_vfs_error)?;
    Ok((partition, kind, descriptor))
}

/// A physical disk or partition that can be exposed by an OS device filesystem.
pub struct BlockDeviceNode {
    /// Registered block family name, absent for unassigned generic identities.
    pub registration_name: Option<&'static str>,
    /// Path at which the OS should expose this device node.
    pub path: String,
    /// Virtual filesystem device identifier for the node.
    pub device: axfs_ng_vfs::DeviceId,
    /// Live handle to the underlying installed block device.
    pub handle: Arc<DeviceRef>,
    /// Logical block range represented by this node.
    pub region: BlockRegion,
    /// Validated volume descriptor for opening or mounting the region.
    pub descriptor: ax_block::VolumeDescriptor,
    /// Partition metadata, absent for the whole disk.
    pub partition: Option<BlockPartitionNode>,
}

/// Partition metadata from the same layout observation as its device number.
pub struct BlockPartitionNode {
    /// Device identifier of the containing disk.
    pub disk: axfs_ng_vfs::DeviceId,
    /// Partition identifier reported by the layout scan.
    pub number: u32,
    /// Partition label, if provided by the partition table.
    pub name: Option<String>,
    /// Partition UUID, independent of the filesystem UUID.
    pub uuid: Option<String>,
}

impl BlockDeviceNode {
    /// Reads bytes from this disk or partition using its validated layout.
    pub fn read_at(&self, offset: u64, buffer: &mut [u8]) -> axfs_ng_vfs::VfsResult<usize> {
        self.handle
            .read_volume_at(&self.descriptor, offset, buffer)
            .map_err(crate::block_error_to_vfs_error)
    }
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
        let disk = identity.device_id(None)?;
        let registration_name = BlockFamily::from_info(handle.device_info()).registration_name();
        nodes.push(BlockDeviceNode {
            registration_name,
            path: default_root_source(&identity, None),
            device: disk,
            region: layout.region(),
            descriptor: layout.clone(),
            handle: handle.clone(),
            partition: None,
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
                registration_name,
                path: default_root_source(&identity, Some(info.index)),
                device: identity.device_id(Some(info.index))?,
                handle: handle.clone(),
                region: info.region,
                descriptor,
                partition: Some(BlockPartitionNode {
                    disk,
                    number: volume.partition_id.0,
                    name: info.name,
                    uuid: info.part_uuid,
                }),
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
    let publication = crate::mounts::registry().begin()?;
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
            let kind = selected_filesystem_type(
                selected.raw_filesystem,
                &selected.partitions,
                selected_partition,
            )
            .ok_or(VfsError::InvalidData)?;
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
    // A grown root bypasses normal volume construction. Register it before
    // any children, but keep strong shutdown ownership local until pivot.
    publication.track(&filesystem);
    let context = crate::highlevel::FsContext::new(
        axfs_ng_vfs::Mountpoint::new_root_with_device_source(&filesystem, root_device, &source)
            .root_location(),
    )?;
    if action == RootAction::MountReadOnly {
        context.root_dir().mountpoint().set_readonly(true)?;
    }
    let mut owners = alloc::vec![filesystem];
    mount_additional_partitions(
        context.root_dir(),
        &selected,
        selected_partition,
        automatic,
        &mut owners,
    );
    for disk in &disks {
        mount_additional_partitions(context.root_dir(), disk, None, automatic, &mut owners);
    }
    Ok(PreparedRoot {
        owners,
        publication,
        context,
        source,
        selected,
        #[cfg(axtest)]
        selected_partition,
    })
}

/// A RAM root prepared by the embedding runtime before disk discovery.
pub enum BootMemory {
    /// An empty in-memory root filesystem without unpacked initramfs content.
    Empty(
        /// The empty memory-backed filesystem.
        axfs_ng_vfs::Filesystem,
    ),
    /// An in-memory root filesystem populated from initramfs archives.
    Archive(
        /// The populated memory-backed filesystem.
        axfs_ng_vfs::Filesystem,
    ),
}

impl BootMemory {
    fn archive(&self) -> Option<&axfs_ng_vfs::Filesystem> {
        match self {
            Self::Archive(filesystem) => Some(filesystem),
            Self::Empty(_) => None,
        }
    }

    fn into_filesystem(self) -> axfs_ng_vfs::Filesystem {
        match self {
            Self::Empty(filesystem) | Self::Archive(filesystem) => filesystem,
        }
    }
}

fn init_root_with_policy(
    block_devs: impl IntoIterator<Item = Arc<DeviceRef>>,
    bootargs: Option<&str>,
    memory: BootMemory,
    early_init: Option<&str>,
    policy: RootInitPolicy,
) -> RootKind {
    #[cfg(axtest)]
    AXTEST_SCRATCH_REGION.call_once(|| parse_axtest_scratch_region(bootargs));
    let devices: Vec<_> = block_devs.into_iter().collect();
    let use_memory = should_keep_memory_root(
        devices.is_empty(),
        memory.archive(),
        bootargs,
        early_init,
        policy.defer,
    )
    .unwrap_or_else(|error| panic!("invalid root request: {error:?}"));
    crate::finish_filesystem_init(memory.into_filesystem(), "rootfs");
    publish_root_stage(RootStage::Memory);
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

    fn registration_name(self) -> Option<&'static str> {
        match self {
            Self::Nvme => Some("blkext"),
            Self::Ahci => Some("sd"),
            Self::Mmc => Some("mmc"),
            Self::Virtio => Some("virtblk"),
            Self::Generic => None,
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

/// Registers devices and chooses the boot root according to the OS policy.
pub fn init_root_from_rdif_sources(
    block_devs: impl IntoIterator<Item = RdifBlockDevice>,
    block_groups: impl IntoIterator<Item = RdifBlockGroup>,
    bootargs: Option<&str>,
    memory: BootMemory,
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

fn selected_filesystem_type(
    raw_filesystem: Option<BlockFilesystemType>,
    partitions: &[DetectedPartition],
    partition_index: Option<usize>,
) -> Option<BlockFilesystemType> {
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
        .map(BlockFilesystemType::name)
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

#[cfg(test)]
mod tests {
    #[cfg(feature = "native-block")]
    use super::probe::{axtest_protected_regions, collect_partitions, read_filesystem_uuid};
    use super::{
        automount::mount_path_for_partition, cmdline::parse_sd_like,
        probe::collect_device_root_candidates, selector::select_default_root,
    };
    use crate::block::FsBlockDevice;
    #[cfg(feature = "native-block")]
    use crate::block_filesystem::probe_block;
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

    #[test]
    fn explicit_root_selection_distinguishes_missing_and_ambiguous_matches() {
        let mut first = mbr_partition(0, Some(BlockFilesystemType::new("ext4")), false);
        first.partition.as_mut().unwrap().info.name = Some("rootfs".to_string());
        let mut second = mbr_partition(1, Some(BlockFilesystemType::new("ext4")), false);
        second.partition.as_mut().unwrap().info.name = Some("rootfs".to_string());
        let selector = RootSelector::PartLabel("rootfs".to_string());

        assert_eq!(
            selector::select_explicit_root_result(&[], &selector),
            Err(VfsError::NoSuchDevice)
        );
        assert_eq!(
            selector::select_explicit_root_result(core::slice::from_ref(&first), &selector),
            Ok((0, Some(0)))
        );
        assert_eq!(
            selector::select_explicit_root_result(&[first, second], &selector),
            Err(VfsError::InvalidInput)
        );
    }

    use core::any::Any;

    use axfs_ng_vfs::{
        DeviceId, DirEntry, DirEntrySink, DirNode, DirNodeOps, FileNode, FileTime, Filesystem,
        FilesystemOps, Metadata, MetadataUpdate, NodeFlags, NodeOps, Reference, RegularFileOps,
        StatFs, VfsResult, WeakDirEntry,
    };
    use rdif_block::DeviceInfo;

    use super::*;
    use crate::{BlockError, BlockResult, mounts::MountRegistry};

    #[test]
    fn initramfs_selection_follows_pid1_and_explicit_root_rules() {
        crate::os::memory::test_support::with_test_page_provider(true, |_| {
            let fs = crate::test_memory::ramfs();
            let context = crate::highlevel::FsContext::new(
                axfs_ng_vfs::Mountpoint::new_root(&fs).root_location(),
            )
            .unwrap();
            context
                .create_node(
                    "/init",
                    CreateSpec::Regular,
                    CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0),
                    &axfs_ng_vfs::AllowAllPolicy,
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

            let map_fs = crate::test_memory::ramfs();
            let map_context = crate::highlevel::FsContext::new(
                axfs_ng_vfs::Mountpoint::new_root(&map_fs).root_location(),
            )
            .unwrap();
            map_context
                .create_node(
                    "/symbols",
                    CreateSpec::Directory,
                    CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0),
                    &axfs_ng_vfs::AllowAllPolicy,
                )
                .unwrap();
            map_context
                .create_node(
                    "/symbols/kernel.axbt",
                    CreateSpec::Regular,
                    CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0),
                    &axfs_ng_vfs::AllowAllPolicy,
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
        domain: Arc<axfs_ng_vfs::VfsDomain>,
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
            Self::new_with_options(crate::filesystem_domain(), userdata_kind, None, None)
        }

        fn new_with_options(
            domain: &Arc<axfs_ng_vfs::VfsDomain>,
            userdata_kind: Option<NodeType>,
            shutdown_name: Option<&'static str>,
            shutdown_log: Option<Arc<std::sync::Mutex<Vec<&'static str>>>>,
        ) -> Arc<Self> {
            let fs = Arc::new(Self {
                domain: domain.clone(),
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
            domain: &Arc<axfs_ng_vfs::VfsDomain>,
            name: &'static str,
            shutdown_log: Arc<std::sync::Mutex<Vec<&'static str>>>,
        ) -> Arc<Self> {
            Self::new_with_options(domain, None, Some(name), Some(shutdown_log))
        }
    }

    impl FilesystemOps for ReadonlyFs {
        fn domain(&self) -> &Arc<axfs_ng_vfs::VfsDomain> {
            &self.domain
        }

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
                atime: FileTime::ZERO,
                mtime: FileTime::ZERO,
                ctime: FileTime::ZERO,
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
        fn read_dir(
            &self,
            _cursor: axfs_ng_vfs::DirectoryCursor,
            _sink: &mut dyn DirEntrySink,
        ) -> VfsResult<usize> {
            Ok(0)
        }

        fn lookup_in(
            &self,
            _: axfs_ng_vfs::NamespaceAccess<'_>,
            name: &axfs_ng_vfs::NameKey,
        ) -> VfsResult<DirEntry> {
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
                        _ => {
                            assert_eq!(node_type, NodeType::RegularFile);
                            DirEntry::new_file(
                                FileNode::new(Arc::new(ReadonlyLeaf {
                                    fs: self.fs.clone(),
                                    inode: 2,
                                    node_type,
                                })),
                                reference,
                            )
                        }
                    })
                }
                _ => Err(VfsError::NotFound),
            }
        }

        fn namespace_mut_ops(&self) -> VfsResult<&dyn axfs_ng_vfs::NamespaceDirMutOps> {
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
                atime: FileTime::ZERO,
                mtime: FileTime::ZERO,
                ctime: FileTime::ZERO,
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

    impl RegularFileOps for ReadonlyLeaf {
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

        #[cfg(feature = "native-block")]
        fn with_raw_ext4_magic(mut self) -> Self {
            let magic_offset = 2 * 512 + 0x38;
            self.data[magic_offset..magic_offset + 2].copy_from_slice(&0xEF53_u16.to_le_bytes());
            self
        }

        #[cfg(feature = "native-block")]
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

        #[cfg(feature = "native-block")]
        fn physical_block_size(&self) -> usize {
            512
        }

        #[cfg(feature = "native-block")]
        fn is_read_only(&self) -> bool {
            false
        }

        #[cfg(feature = "native-block")]
        fn supports_flush(&self) -> bool {
            true
        }

        #[cfg(feature = "native-block")]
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

        #[cfg(feature = "native-block")]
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

        #[cfg(feature = "native-block")]
        fn write_block_fua(&mut self, _block_id: u64, _buf: &[u8]) -> BlockResult {
            Err(BlockError::Unsupported)
        }

        #[cfg(feature = "native-block")]
        fn flush(&mut self) -> BlockResult {
            Ok(())
        }
    }

    #[cfg(feature = "native-block")]
    fn register_fixture_backend() {
        use alloc::boxed::Box;

        use axfs_ng_vfs::{CacheHost, Filesystem, VfsDomain, VfsResult};

        use crate::block_filesystem::{BlockFilesystemBackend, register};

        struct FixtureBackend;

        impl BlockFilesystemBackend for FixtureBackend {
            fn probe(
                &self,
                device: &mut dyn FsBlockDevice,
                region: BlockRegion,
            ) -> BlockResult<bool> {
                if region.num_blocks() < 3 {
                    return Ok(false);
                }
                let mut metadata = [0; 512];
                device.read_block(region.start_lba + 2, &mut metadata)?;
                Ok(metadata[0x38..0x3a] == 0xef53u16.to_le_bytes())
            }

            fn read_uuid(
                &self,
                device: &mut dyn FsBlockDevice,
                region: BlockRegion,
            ) -> VfsResult<Option<String>> {
                if region.num_blocks() < 3 {
                    return Err(VfsError::InvalidInput);
                }
                let mut metadata = [0; 512];
                device
                    .read_block(region.start_lba + 2, &mut metadata)
                    .map_err(crate::block_error_to_vfs_error)?;
                if metadata[0x38..0x3a] != 0xef53u16.to_le_bytes() {
                    return Err(VfsError::InvalidData);
                }
                let uuid = &metadata[0x68..0x78];
                if uuid.iter().all(|byte| *byte == 0) {
                    return Ok(None);
                }
                use core::fmt::Write;
                let mut value = String::new();
                for (index, byte) in uuid.iter().enumerate() {
                    if matches!(index, 4 | 6 | 8 | 10) {
                        value.push('-');
                    }
                    write!(value, "{byte:02x}").unwrap();
                }
                Ok(Some(value))
            }

            fn mount(
                &self,
                _domain: &Arc<VfsDomain>,
                _device: Box<dyn FsBlockDevice>,
                _region: BlockRegion,
                _access: crate::block_filesystem::BlockFilesystemAccess,
                _cache: Arc<dyn CacheHost>,
            ) -> VfsResult<Filesystem> {
                Err(VfsError::OperationNotSupported)
            }
        }

        static REGISTERED: ax_lazyinit::OnceLock<()> = ax_lazyinit::OnceLock::new();
        REGISTERED
            .call_once(|| register(BlockFilesystemType::new("ext4"), &FixtureBackend).unwrap());
    }

    fn mbr_partition(
        index: usize,
        filesystem: Option<BlockFilesystemType>,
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
    #[cfg(feature = "native-block")]
    #[test]
    fn uuid_root_lookup_uses_filesystem_identity_and_rejects_ambiguity() {
        #[cfg(feature = "native-block")]
        register_fixture_backend();
        {
            let kind = BlockFilesystemType::new("ext4");
            let expected = "00010203-0405-0607-0809-0a0b0c0d0e0f";
            let mut device = FlakyMetadataDevice::new(0);
            let region = BlockRegion::new(3, 10);
            let base = region.start_lba as usize * 512;
            device.data[base + 1024 + 0x38..base + 1024 + 0x3a]
                .copy_from_slice(&0xef53u16.to_le_bytes());
            for index in 0..16 {
                device.data[base + 1024 + 0x68 + index] = index as u8;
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
            let (offset, length) = (1024 + 0x68, 16);
            device.data[base + offset..base + offset + length].fill(0);
            assert_eq!(
                read_filesystem_uuid(&mut device, region, Some(kind)).unwrap(),
                None
            );
            let magic = 1024 + 0x38;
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

    #[cfg(feature = "native-block")]
    #[test]
    fn raw_filesystem_protection_uses_the_production_scan_and_probe_chain() {
        #[cfg(feature = "native-block")]
        register_fixture_backend();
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

        assert_eq!(raw_filesystem, Some(BlockFilesystemType::new("ext4")));
        assert_eq!(raw_filesystem_region, Some(BlockRegion::new(0, 16)));
        assert!(!raw_probe_unknown);
        assert_eq!(
            protected,
            Some(vec![BlockRegion::new(0, 16), BlockRegion::new(0, 1)])
        );
    }

    #[cfg(feature = "native-block")]
    #[test]
    fn raw_filesystem_probe_failure_remains_unknown_after_device_recovery() {
        #[cfg(feature = "native-block")]
        register_fixture_backend();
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
            probe_block(&mut dev, BlockRegion::new(0, 16)),
            Ok(Some(BlockFilesystemType::new("ext4")))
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
                CreateSpec::Directory,
                CreateAttr::new(NodePermission::default(), 0, 0)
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

    #[test]
    fn shutdown_closes_root_and_additional_mounts_in_reverse_order() {
        crate::os::memory::test_support::with_test_page_provider(true, |_| {
            // Never close the singleton domain used by parallel tests.
            let registry = Arc::new(MountRegistry::new());
            let domain = axfs_ng_vfs::VfsDomain::with_mount_admission(Some(registry.clone()));
            let shutdown_log = Arc::new(std::sync::Mutex::new(Vec::new()));
            let root_fs = Filesystem::new(
                &domain,
                ReadonlyFs::new_with_shutdown_log(&domain, "root", shutdown_log.clone()),
            );
            let additional_fs = Filesystem::new(
                &domain,
                ReadonlyFs::new_with_shutdown_log(&domain, "additional", shutdown_log.clone()),
            );
            let context = crate::mount_initial_filesystem(&domain, &root_fs, "test-root").unwrap();
            let mountpoint = ensure_mountpoint_dir_result(context.root_dir(), "/userdata").unwrap();
            #[cfg(feature = "vfs")]
            {
                let _busy = crate::file::BusyDirtyCachedFile::new();
                assert_eq!(
                    registry.shutdown(crate::prepare_shutdown),
                    Err(VfsError::ResourceBusy)
                );
                assert!(shutdown_log.lock().unwrap().is_empty());
            }
            mountpoint.mount(&additional_fs).unwrap();
            drop((root_fs, additional_fs));
            // Other tests may own unrelated busy mappings. Exercise the
            // ordered close independently of the process-wide cache here.
            registry.shutdown(|| Ok(())).unwrap();

            assert_eq!(
                shutdown_log.lock().unwrap().as_slice(),
                ["additional", "root"]
            );
        });
    }

    #[test]
    fn restricted_automatic_root_requires_a_detected_matching_filesystem() {
        let ext4 = BlockFilesystemType::new("ext4");
        let restricted = AutomaticFilesystems::Only(ext4);

        assert!(!restricted.includes(None));
        assert!(!restricted.includes(Some(BlockFilesystemType::new("vfat"))));
        assert!(restricted.includes(Some(ext4)));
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
            selected_filesystem_type(Some(BlockFilesystemType::new("vfat")), &[], partition_index),
            Some(BlockFilesystemType::new("vfat"))
        );
    }

    #[test]
    fn default_root_uses_only_supported_mbr_filesystem_partition_without_boot_flag() {
        let candidates = [
            mbr_partition(0, None, false),
            mbr_partition(1, Some(BlockFilesystemType::new("ext4")), false),
        ];

        assert_eq!(select_default_root(&candidates), Some((0, Some(1))));
    }

    #[test]
    fn default_root_prefers_only_bootable_mbr_filesystem_partition() {
        let candidates = [
            mbr_partition(0, Some(BlockFilesystemType::new("ext4")), false),
            mbr_partition(1, Some(BlockFilesystemType::new("ext4")), true),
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
            let partition = mbr_partition(0, Some(BlockFilesystemType::new("ext4")), false)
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
