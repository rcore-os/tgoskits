use alloc::{boxed::Box, sync::Arc};
use core::num::NonZeroU64;

use ax_cgroup::CgroupPin;
use ax_lazyinit::LazyInit;
use axfs_backends::{memory, overlay::OverlayMount};
use axfs_ng_vfs::{
    Filesystem, FilesystemType, MetadataUpdate, MountConfigContext, MountParameter, MountRequest,
    NodePermission, VfsError, VfsResult,
};

use super::{
    cgroup::new_cgroup2fs,
    dev::{new_devptsfs, tty::DevPtsOptions},
    proc::new_procfs,
};
use crate::{
    namespace::ROOT_CGROUP_NS,
    task::{PidNamespaceRef, current_user_task},
};

struct PseudoFilesystemType {
    name: &'static str,
    create_context: fn() -> VfsResult<Box<dyn MountConfigContext>>,
}

impl FilesystemType for PseudoFilesystemType {
    fn name(&self) -> &'static str {
        self.name
    }

    fn create_context(&self) -> VfsResult<Box<dyn MountConfigContext>> {
        (self.create_context)()
    }
}

static PSEUDO_FILESYSTEMS: &[PseudoFilesystemType] = &[
    PseudoFilesystemType {
        name: "tmpfs",
        create_context: || {
            Ok(Box::new(MemoryMount::new(MemoryStorage::Tmpfs(
                TmpfsLimits::default(),
            ))))
        },
    },
    PseudoFilesystemType {
        name: "ramfs",
        create_context: || Ok(Box::new(MemoryMount::new(MemoryStorage::Ramfs))),
    },
    PseudoFilesystemType {
        name: "devpts",
        create_context: || Ok(Box::new(DevPtsMount(DevPtsOptions::mounted()))),
    },
    PseudoFilesystemType {
        name: "devtmpfs",
        create_context: || SharedMount::open(&DEVTMPFS),
    },
    PseudoFilesystemType {
        name: "sysfs",
        create_context: || SharedMount::open(&SYSFS),
    },
    PseudoFilesystemType {
        name: "proc",
        create_context: || {
            let pid_namespace = current_user_task().as_thread().active_pid_namespace();
            Ok(Box::new(NamespaceMount::Proc(pid_namespace)))
        },
    },
    PseudoFilesystemType {
        name: "cgroup2",
        create_context: || {
            let task = current_user_task();
            let snapshot = task.as_thread().proc_data.namespace_snapshot();
            let root = snapshot.cgroup_ns.lock_irqsave().pin_root();
            Ok(Box::new(NamespaceMount::Cgroup {
                root,
                initial_namespaces: snapshot.in_initial_user_ns()
                    && Arc::ptr_eq(&snapshot.cgroup_ns, &ROOT_CGROUP_NS),
                options: CgroupMountOptions::default(),
            }))
        },
    },
    PseudoFilesystemType {
        name: "overlay",
        create_context: || {
            Ok(Box::new(OverlayMount::new(
                ax_fs_ng::filesystem_domain().clone(),
                resolve_mount_path,
            )))
        },
    },
    PseudoFilesystemType {
        name: "mqueue",
        create_context: || SharedMount::open(&MQUEUE),
    },
    PseudoFilesystemType {
        name: "debugfs",
        create_context: || SharedMount::open(&DEBUGFS),
    },
];

static DEVTMPFS: LazyInit<Filesystem> = LazyInit::new();
static SYSFS: LazyInit<Filesystem> = LazyInit::new();
static MQUEUE: LazyInit<Filesystem> = LazyInit::new();
static DEBUGFS: LazyInit<Filesystem> = LazyInit::new();

fn resolve_mount_path(path: &str) -> VfsResult<axfs_ng_vfs::Location> {
    let cred = current_user_task().as_thread().cred();
    crate::file::current_fs_snapshot().resolve_checked(path, |dir| cred.check_search(dir))
}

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
        let source = resolve_mount_path(path)?;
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
    Cgroup {
        root: CgroupPin,
        initial_namespaces: bool,
        options: CgroupMountOptions,
    },
}

#[derive(Default)]
pub(crate) struct CgroupMountOptions {
    pub(crate) nsdelegate: bool,
}

impl CgroupMountOptions {
    fn configure(&mut self, parameter: MountParameter<'_>) -> VfsResult<()> {
        match parameter {
            MountParameter::Flag("nsdelegate") => self.nsdelegate = true,
            // Stage-2 systemd compatibility only: no memory controller.
            MountParameter::Flag("memory_recursiveprot") => {}
            _ => return Err(VfsError::InvalidInput),
        }
        Ok(())
    }

    pub(crate) fn parse_legacy_remount(parameters: &str) -> VfsResult<Self> {
        // Like Linux cgroup_reconfigure, replace the cgroup-specific option
        // set, including when mount(2) supplies no data.
        let mut options = Self::default();
        for parameter in parameters
            .split(',')
            .filter(|parameter| !parameter.is_empty())
        {
            options.configure(MountParameter::from_legacy(parameter))?;
        }
        Ok(options)
    }
}

impl MountConfigContext for NamespaceMount {
    fn configure(&mut self, parameter: MountParameter<'_>) -> VfsResult<()> {
        match self {
            Self::Cgroup { options, .. } => options.configure(parameter),
            Self::Proc(_) => Err(VfsError::InvalidInput),
        }
    }

    fn create(self: Box<Self>, request: MountRequest<'_>) -> VfsResult<Filesystem> {
        let filesystem = match *self {
            Self::Proc(namespace) => new_procfs(namespace),
            Self::Cgroup {
                root,
                initial_namespaces,
                options,
            } => {
                // The successfully completing caller is also checked at
                // activation, since an fsopen fd can cross namespaces.
                new_cgroup2fs(root, initial_namespaces.then_some(options.nsdelegate))
            }
        };
        filesystem.set_readonly(request.readonly)?;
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

#[derive(Default)]
struct TmpfsLimits {
    size: Option<u64>,
    inodes: Option<NonZeroU64>,
}

enum MemoryStorage {
    Tmpfs(TmpfsLimits),
    Ramfs,
}

struct MemoryMount {
    storage: MemoryStorage,
    mode: NodePermission,
    owner: (u32, u32),
}

impl MemoryMount {
    fn new(storage: MemoryStorage) -> Self {
        Self {
            storage,
            mode: NodePermission::from_bits_truncate(0o755),
            owner: (0, 0),
        }
    }
}

impl MountConfigContext for MemoryMount {
    fn configure(&mut self, parameter: MountParameter<'_>) -> VfsResult<()> {
        let MountParameter::Value { key, value } = parameter else {
            return Err(VfsError::InvalidInput);
        };
        match (&mut self.storage, key) {
            (_, "mode") => self.mode = parse_mode(value)?,
            (MemoryStorage::Tmpfs(_), "uid") => {
                self.owner.0 = value.parse().map_err(|_| VfsError::InvalidInput)?;
            }
            (MemoryStorage::Tmpfs(_), "gid") => {
                self.owner.1 = value.parse().map_err(|_| VfsError::InvalidInput)?;
            }
            (MemoryStorage::Tmpfs(limits), "size") => limits.size = Some(parse_tmpfs_size(value)?),
            (MemoryStorage::Tmpfs(limits), "nr_inodes") => {
                let limit = parse_scaled_integer(value)?;
                // Linux reserves 1024 bytes of inode accounting per entry.
                if limit > (usize::MAX / 1024) as u64 {
                    return Err(VfsError::InvalidInput);
                }
                limits.inodes = NonZeroU64::new(limit);
            }
            _ => return Err(VfsError::InvalidInput),
        }
        Ok(())
    }

    fn create(self: Box<Self>, request: MountRequest<'_>) -> VfsResult<Filesystem> {
        let filesystem = match self.storage {
            MemoryStorage::Tmpfs(limits) => memory::tmpfs_with_limits(limits.size, limits.inodes),
            MemoryStorage::Ramfs => memory::ramfs(),
        };
        filesystem.root_dir().update_metadata(MetadataUpdate {
            mode: Some(self.mode),
            owner: Some(self.owner),
            ..Default::default()
        })?;
        filesystem.set_readonly(request.readonly)?;
        Ok(filesystem)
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
        filesystem.set_readonly(request.readonly)?;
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
        if percent == 0 || percent > 100 {
            return Err(VfsError::InvalidInput);
        }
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

    if bytes == 0 {
        return Err(VfsError::InvalidInput);
    }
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
