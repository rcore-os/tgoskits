use alloc::{boxed::Box, sync::Arc};
use core::num::NonZeroU64;

use ax_cgroup::CgroupPin;
use ax_lazyinit::LazyInit;
use axfs_backends::{memory, overlay::OverlayMount};
use axfs_ng_vfs::{
    Filesystem, FilesystemType, Location, MetadataUpdate, MountConfigContext, MountParameter,
    MountReconfiguration, MountRequest, NodePermission, VfsError, VfsResult,
};

use super::{
    cgroup::new_cgroup2fs,
    dev::{new_devptsfs, tty::DevPtsOptions},
    proc::new_procfs,
};
use crate::{
    namespace::{NetNamespace, ROOT_NET_NS, ROOT_USER_NS, UserNamespace},
    sync::RawSpinLock,
    task::{PidNamespaceRef, UserTaskRef, current_user_task},
};

struct PseudoFilesystemType {
    name: &'static str,
    create_context: fn() -> VfsResult<Box<dyn MountConfigContext>>,
    reconfigure: Option<fn() -> Box<dyn MountReconfiguration>>,
}

impl FilesystemType for PseudoFilesystemType {
    fn name(&self) -> &'static str {
        self.name
    }

    fn create_context(&self) -> VfsResult<Box<dyn MountConfigContext>> {
        (self.create_context)()
    }

    fn reconfigure_context(&self) -> Option<Box<dyn MountReconfiguration>> {
        self.reconfigure.map(|new| new())
    }
}

/// Attached only to the canonical root of a newly created userns-owned
/// filesystem. Bind mounts of subdirectories consult this same superblock root.
struct SuperblockOwner(Arc<RawSpinLock<UserNamespace>>);

pub(crate) fn check_superblock_admin(
    current: &UserTaskRef,
    location: &axfs_ng_vfs::Location,
) -> crate::StarryResult<()> {
    let holder = location
        .filesystem()
        .root_dir()
        .user_data()
        .get::<SuperblockOwner>();
    let owner = holder.as_ref().map_or(&*ROOT_USER_NS, |holder| &holder.0);
    if userns_mount_capable(current, owner) {
        Ok(())
    } else {
        Err(crate::StarryError::OperationNotPermitted)
    }
}

fn userns_mount_capable(current: &UserTaskRef, owner: &Arc<RawSpinLock<UserNamespace>>) -> bool {
    let thread = current.as_thread();
    let caller = thread.proc_data.namespace_snapshot();
    let cred = thread.cred();
    UserNamespace::permits_capability(cred.euid, cred.has_cap_sys_admin(), &caller.user_ns, owner)
}

struct UsernsMount<C> {
    context: C,
    owner: Arc<RawSpinLock<UserNamespace>>,
}

fn userns_mount(context: impl MountConfigContext + 'static) -> Box<dyn MountConfigContext> {
    Box::new(UsernsMount {
        context,
        owner: current_user_task()
            .as_thread()
            .proc_data
            .namespace_snapshot()
            .user_ns
            .clone(),
    })
}

impl<C: MountConfigContext> MountConfigContext for UsernsMount<C> {
    fn permits_delegated_create(&self) -> bool {
        userns_mount_capable(&current_user_task(), &self.owner)
    }

    fn configure(&mut self, parameter: MountParameter<'_>) -> VfsResult<()> {
        self.context.configure(parameter)
    }

    fn configure_legacy(&mut self, options: &str) -> VfsResult<()> {
        self.context.configure_legacy(options)
    }

    fn create(self: Box<Self>, request: MountRequest<'_>) -> VfsResult<Filesystem> {
        let filesystem = Box::new(self.context).create(request)?;
        if !Arc::ptr_eq(&self.owner, &ROOT_USER_NS) {
            filesystem
                .root_dir()
                .user_data()
                .insert(SuperblockOwner(self.owner));
        }
        Ok(filesystem)
    }
}

fn resolve_mount_source(path: &str) -> VfsResult<Location> {
    let task = current_user_task();
    let credentials = task.as_thread().cred();
    let policy = crate::syscall::PosixCredPolicy(&credentials);
    let fs = ax_fs_ng::vfs::current_fs_context();
    fs.lock().resolve_checked(path, |directory| {
        ax_fs_ng::FsContext::check_permission(directory, &policy, NodePermission::OTHER_EXEC)
    })
}

static PSEUDO_FILESYSTEMS: &[PseudoFilesystemType] = &[
    PseudoFilesystemType {
        name: "tmpfs",
        reconfigure: Some(|| Box::new(TmpfsMount::default())),
        create_context: || {
            let cred = current_user_task().as_thread().cred();
            Ok(userns_mount(TmpfsMount {
                uid: cred.fsuid,
                gid: cred.fsgid,
                ..Default::default()
            }))
        },
    },
    PseudoFilesystemType {
        name: "ramfs",
        reconfigure: None,
        create_context: || {
            Ok(userns_mount(RamfsMount(
                NodePermission::from_bits_truncate(0o755),
            )))
        },
    },
    PseudoFilesystemType {
        name: "devpts",
        reconfigure: None,
        create_context: || Ok(userns_mount(DevPtsMount(DevPtsOptions::mounted()))),
    },
    PseudoFilesystemType {
        name: "devtmpfs",
        reconfigure: None,
        create_context: || SharedMount::open(&DEVTMPFS),
    },
    PseudoFilesystemType {
        name: "sysfs",
        reconfigure: None,
        create_context: SysfsMount::open,
    },
    PseudoFilesystemType {
        name: "proc",
        reconfigure: None,
        create_context: || {
            let pid_namespace = current_user_task().as_thread().active_pid_namespace();
            Ok(Box::new(UsernsMount {
                owner: pid_namespace.owner.clone(),
                context: NamespaceMount::Proc(pid_namespace),
            }))
        },
    },
    PseudoFilesystemType {
        name: "cgroup2",
        reconfigure: Some(|| Box::new(crate::cgroup::MountOptions::empty())),
        create_context: || {
            let task = current_user_task();
            let snapshot = task.as_thread().proc_data.namespace_snapshot();
            let namespace = snapshot.cgroup_ns.lock_irqsave();
            let root = namespace.pin_root();
            let owner = namespace.owner.clone();
            drop(namespace);
            Ok(Box::new(NamespaceMount::Cgroup(
                root,
                owner,
                crate::cgroup::MountOptions::empty(),
            )))
        },
    },
    PseudoFilesystemType {
        name: "overlay",
        reconfigure: None,
        create_context: || {
            Ok(userns_mount(OverlayMount::new(
                ax_fs_ng::filesystem_domain().clone(),
                resolve_mount_source,
            )))
        },
    },
    PseudoFilesystemType {
        name: "mqueue",
        reconfigure: None,
        create_context: || SharedMount::open(&MQUEUE),
    },
    PseudoFilesystemType {
        name: "debugfs",
        reconfigure: None,
        create_context: || SharedMount::open(&DEBUGFS),
    },
];

static DEVTMPFS: LazyInit<Filesystem> = LazyInit::new();
static SYSFS: LazyInit<Filesystem> = LazyInit::new();
static MQUEUE: LazyInit<Filesystem> = LazyInit::new();
static DEBUGFS: LazyInit<Filesystem> = LazyInit::new();

pub(super) fn register(
    devtmpfs: Filesystem,
    sysfs: Filesystem,
    mqueue: Filesystem,
    debugfs: Filesystem,
) -> VfsResult<()> {
    DEVTMPFS.init_once(devtmpfs);
    SYSFS.init_once(sysfs);
    MQUEUE.init_once(mqueue);
    DEBUGFS.init_once(debugfs);
    let registry = ax_fs_ng::filesystem_domain().filesystem_types();
    for filesystem in PSEUDO_FILESYSTEMS {
        registry.register(filesystem)?;
    }
    #[cfg(any(feature = "ext4", feature = "fat"))]
    for filesystem in BLOCK_FILESYSTEMS {
        registry.register(filesystem)?;
    }
    Ok(())
}

pub(crate) fn mqueue_device() -> Option<u64> {
    MQUEUE.get().map(Filesystem::anonymous_device)
}

#[cfg(any(feature = "ext4", feature = "fat"))]
struct BlockMountType {
    kind: ax_fs_ng::BlockFilesystemType,
}

#[cfg(any(feature = "ext4", feature = "fat"))]
static BLOCK_FILESYSTEMS: &[BlockMountType] = &[
    #[cfg(feature = "ext4")]
    BlockMountType {
        kind: ax_fs_ng::BlockFilesystemType::new("ext4"),
    },
    #[cfg(feature = "fat")]
    BlockMountType {
        kind: ax_fs_ng::BlockFilesystemType::new("vfat"),
    },
];

#[cfg(any(feature = "ext4", feature = "fat"))]
impl FilesystemType for BlockMountType {
    fn name(&self) -> &'static str {
        self.kind.name()
    }

    fn requires_block(&self) -> bool {
        true
    }

    fn create_context(&self) -> VfsResult<Box<dyn MountConfigContext>> {
        Ok(Box::new(BlockMount(self.kind)))
    }
}

#[cfg(any(feature = "ext4", feature = "fat"))]
struct BlockMount(ax_fs_ng::BlockFilesystemType);

#[cfg(any(feature = "ext4", feature = "fat"))]
impl MountConfigContext for BlockMount {
    fn configure(&mut self, _parameter: MountParameter<'_>) -> VfsResult<()> {
        Err(VfsError::InvalidInput)
    }

    fn create(self: Box<Self>, request: MountRequest<'_>) -> VfsResult<Filesystem> {
        use axfs_ng_vfs::{MountFlags, NodeType};

        let path = request
            .source
            .filter(|path| !path.is_empty())
            .ok_or(VfsError::InvalidInput)?;
        let source = resolve_mount_source(path)?;
        let metadata = source.metadata()?;
        if metadata.node_type != NodeType::BlockDevice {
            return Err(VfsError::NotABlockDevice);
        }
        if source
            .mountpoint()
            .mount_options()
            .flags
            .contains(MountFlags::NO_DEV)
        {
            return Err(VfsError::PermissionDenied);
        }
        crate::device::lookup_block(metadata.rdev)?.mount(source, self.0, request.readonly)
    }
}

enum NamespaceMount {
    Proc(PidNamespaceRef),
    Cgroup(
        CgroupPin,
        Arc<RawSpinLock<UserNamespace>>,
        crate::cgroup::MountOptions,
    ),
}

impl MountConfigContext for NamespaceMount {
    fn permits_delegated_create(&self) -> bool {
        matches!(self, Self::Cgroup(_, owner, _) if userns_mount_capable(&current_user_task(), owner))
    }

    fn configure(&mut self, parameter: MountParameter<'_>) -> VfsResult<()> {
        let Self::Cgroup(_, _, options) = self else {
            return Err(VfsError::InvalidInput);
        };
        axfs_ng_vfs::MountReconfiguration::configure(options, parameter)
    }

    fn create(self: Box<Self>, request: MountRequest<'_>) -> VfsResult<Filesystem> {
        match *self {
            Self::Proc(namespace) => {
                let fs = new_procfs(namespace);
                fs.set_readonly(request.readonly);
                Ok(fs)
            }
            Self::Cgroup(root, _, options) => new_cgroup2fs(root, request.readonly, options),
        }
    }
}

struct SysfsNetTag(Arc<RawSpinLock<NetNamespace>>);

impl core::fmt::Debug for SysfsNetTag {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("SysfsNetTag")
            .field(&self.0.lock_irqsave().ns_id)
            .finish()
    }
}

impl axfs_ng_vfs::FilesystemMountLease for SysfsNetTag {}

struct SysfsMount {
    net: Arc<RawSpinLock<NetNamespace>>,
    owner: Arc<RawSpinLock<UserNamespace>>,
}

impl SysfsMount {
    fn open() -> VfsResult<Box<dyn MountConfigContext>> {
        let current = current_user_task();
        let net = current
            .as_thread()
            .proc_data
            .namespace_snapshot()
            .net_ns
            .clone();
        let owner = net.lock_irqsave().owner.clone();
        if !userns_mount_capable(&current, &owner) {
            return Err(VfsError::OperationNotPermitted);
        }
        Ok(Box::new(Self { net, owner }))
    }
}

impl MountConfigContext for SysfsMount {
    fn permits_delegated_create(&self) -> bool {
        userns_mount_capable(&current_user_task(), &self.owner)
    }

    fn configure(&mut self, _parameter: MountParameter<'_>) -> VfsResult<()> {
        Err(VfsError::InvalidInput)
    }

    fn create(self: Box<Self>, request: MountRequest<'_>) -> VfsResult<Filesystem> {
        if Arc::ptr_eq(&self.net, &ROOT_NET_NS) {
            return SYSFS.get().cloned().ok_or(VfsError::BadState);
        }
        if let Some(fs) = self
            .net
            .lock_irqsave()
            .sysfs
            .as_ref()
            .and_then(axfs_ng_vfs::WeakFilesystem::upgrade)
        {
            return Ok(fs);
        }

        // Existing sysfs entries describe untagged hardware. Build the same tree
        // for this namespace and keep its superblock distinct from other netns.
        let filesystem =
            super::sysfs::new_sysfs_with_lease(Some(Arc::new(SysfsNetTag(self.net.clone()))));
        filesystem.set_readonly(request.readonly);
        let published = filesystem.downgrade();
        let mut net = self.net.lock_irqsave();
        if let Some(fs) = net
            .sysfs
            .as_ref()
            .and_then(axfs_ng_vfs::WeakFilesystem::upgrade)
        {
            return Ok(fs);
        }
        net.sysfs = Some(published);
        Ok(filesystem)
    }
}

struct SharedMount(Filesystem);

impl SharedMount {
    fn open(instance: &LazyInit<Filesystem>) -> VfsResult<Box<dyn MountConfigContext>> {
        let filesystem = instance.get().ok_or(VfsError::BadState)?;
        Ok(Box::new(Self(filesystem.clone())))
    }
}

impl MountConfigContext for SharedMount {
    fn configure(&mut self, _parameter: MountParameter<'_>) -> VfsResult<()> {
        Err(VfsError::InvalidInput)
    }

    fn create(self: Box<Self>, _request: MountRequest<'_>) -> VfsResult<Filesystem> {
        // Acquiring the existing superblock cannot change its write state.
        Ok(self.0)
    }
}

struct TmpfsMount {
    size: Option<u64>,
    inodes: Option<u64>,
    mode: NodePermission,
    uid: u32,
    gid: u32,
}

impl Default for TmpfsMount {
    fn default() -> Self {
        Self {
            size: None,
            inodes: None,
            mode: NodePermission::from_bits_truncate(0o1777),
            uid: 0,
            gid: 0,
        }
    }
}

impl TmpfsMount {
    fn parse(&mut self, parameter: MountParameter<'_>) -> VfsResult<()> {
        let MountParameter::Value { key, value } = parameter else {
            return Err(VfsError::InvalidInput);
        };
        match key {
            "mode" => self.mode = parse_mode(value)?,
            "uid" => self.uid = value.parse().map_err(|_| VfsError::InvalidInput)?,
            "gid" => self.gid = value.parse().map_err(|_| VfsError::InvalidInput)?,
            "size" => self.size = Some(parse_tmpfs_size(value)?),
            "nr_inodes" => {
                let limit = parse_scaled_integer(value)?;
                if limit > (usize::MAX / 1024) as u64 {
                    return Err(VfsError::InvalidInput);
                }
                self.inodes = Some(limit);
            }
            _ => return Err(VfsError::InvalidInput),
        }
        Ok(())
    }

    fn build(&self, readonly: bool) -> VfsResult<Filesystem> {
        let page_size = ax_memory_addr::PAGE_SIZE_4K as u64;
        let half_pages = ax_runtime::hal::mem::total_ram_size() as u64 / page_size / 2;
        let bytes = NonZeroU64::new(self.size.unwrap_or(half_pages * page_size));
        let inodes = NonZeroU64::new(self.inodes.unwrap_or(half_pages));
        let fs = memory::tmpfs_with_limits(bytes.map(NonZeroU64::get), inodes);
        fs.root_dir().update_metadata(MetadataUpdate {
            mode: Some(self.mode),
            owner: Some((self.uid, self.gid)),
            ..Default::default()
        })?;
        fs.set_readonly(readonly);
        Ok(fs)
    }
}

impl MountConfigContext for TmpfsMount {
    fn configure(&mut self, parameter: MountParameter<'_>) -> VfsResult<()> {
        self.parse(parameter)
    }

    fn create(self: Box<Self>, request: MountRequest<'_>) -> VfsResult<Filesystem> {
        self.build(request.readonly)
    }
}

impl MountReconfiguration for TmpfsMount {
    fn configure(&mut self, parameter: MountParameter<'_>) -> VfsResult<()> {
        self.parse(parameter)
    }

    fn apply(&mut self, root: &Location) -> VfsResult<()> {
        // Linux leaves mode and ownership of an existing root inode untouched.
        memory::MemoryFs::reconfigure_tmpfs_limits(
            root.entry(),
            self.size.take(),
            self.inodes.take(),
        )
    }
}

pub(super) fn boot_tmpfs() -> VfsResult<Filesystem> {
    TmpfsMount::default().build(false)
}

struct RamfsMount(NodePermission);

impl MountConfigContext for RamfsMount {
    fn configure(&mut self, parameter: MountParameter<'_>) -> VfsResult<()> {
        let MountParameter::Value { key: "mode", value } = parameter else {
            return Err(VfsError::InvalidInput);
        };
        self.0 = parse_mode(value)?;
        Ok(())
    }

    fn create(self: Box<Self>, request: MountRequest<'_>) -> VfsResult<Filesystem> {
        let fs = memory::ramfs();
        fs.root_dir().update_metadata(MetadataUpdate {
            mode: Some(self.0),
            ..Default::default()
        })?;
        fs.set_readonly(request.readonly);
        Ok(fs)
    }
}

struct DevPtsMount(DevPtsOptions);

impl MountConfigContext for DevPtsMount {
    fn configure(&mut self, parameter: MountParameter<'_>) -> VfsResult<()> {
        match parameter {
            // Linux accepts this historical spelling; every mount is a fresh instance.
            MountParameter::Flag("newinstance") => {}
            MountParameter::Value { key: "mode", value } => self.0.slave_mode = parse_mode(value)?,
            MountParameter::Value { key: "gid", value } => {
                self.0.slave_gid = value.parse().map_err(|_| VfsError::InvalidInput)?;
            }
            MountParameter::Value {
                key: "ptmxmode",
                value,
            } => self.0.ptmx_mode = parse_mode(value)?,
            _ => return Err(VfsError::InvalidInput),
        }
        Ok(())
    }

    fn create(self: Box<Self>, request: MountRequest<'_>) -> VfsResult<Filesystem> {
        let filesystem = new_devptsfs(self.0);
        filesystem.set_readonly(request.readonly);
        Ok(filesystem)
    }
}

fn parse_mode(value: &str) -> VfsResult<NodePermission> {
    let mode = u16::from_str_radix(value, 8).map_err(|_| VfsError::InvalidInput)?;
    NodePermission::from_bits(mode).ok_or(VfsError::InvalidInput)
}

fn parse_tmpfs_size(value: &str) -> VfsResult<u64> {
    const PAGE_SIZE: u64 = 4096;

    let bytes = if let Some(percent) = value.strip_suffix('%') {
        let percent = percent.parse::<u64>().map_err(|_| VfsError::InvalidInput)?;
        let total_pages = (ax_runtime::hal::mem::total_ram_size() as u64).div_ceil(PAGE_SIZE);
        total_pages
            .checked_mul(percent)
            .ok_or(VfsError::InvalidInput)?
            .div_ceil(100)
            .checked_mul(PAGE_SIZE)
            .ok_or(VfsError::InvalidInput)?
    } else {
        parse_scaled_integer(value)?
    };

    bytes
        .checked_add(PAGE_SIZE - 1)
        .map(|size| size / PAGE_SIZE * PAGE_SIZE)
        .ok_or(VfsError::InvalidInput)
}

fn parse_scaled_integer(value: &str) -> VfsResult<u64> {
    let (number, multiplier) = match value.as_bytes().last().copied() {
        Some(b'k' | b'K') => (&value[..value.len() - 1], 1_u64 << 10),
        Some(b'm' | b'M') => (&value[..value.len() - 1], 1_u64 << 20),
        Some(b'g' | b'G') => (&value[..value.len() - 1], 1_u64 << 30),
        Some(b't' | b'T') => (&value[..value.len() - 1], 1_u64 << 40),
        Some(b'p' | b'P') => (&value[..value.len() - 1], 1_u64 << 50),
        Some(b'e' | b'E') => (&value[..value.len() - 1], 1_u64 << 60),
        _ => (value, 1),
    };
    number
        .parse::<u64>()
        .map_err(|_| VfsError::InvalidInput)?
        .checked_mul(multiplier)
        .ok_or(VfsError::InvalidInput)
}
