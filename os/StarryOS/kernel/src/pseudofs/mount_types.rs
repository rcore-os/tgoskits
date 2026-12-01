use alloc::boxed::Box;

use ax_cgroup::CgroupPin;
use ax_lazyinit::LazyInit;
use axfs_backends::overlay::OverlayMount;
use axfs_ng_vfs::{
    Filesystem, FilesystemType, MountConfigContext, MountParameter, MountRequest, NodePermission,
    VfsError, VfsResult,
};

use super::{
    cgroup::new_cgroup2fs,
    dev::{new_devptsfs, tty::DevPtsOptions},
    proc::new_procfs,
};
use crate::task::{PidNamespaceRef, current_user_task};

mod memory;
use self::memory::MemoryMount;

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
        create_context: || Ok(Box::new(MemoryMount::tmpfs())),
    },
    PseudoFilesystemType {
        name: "ramfs",
        create_context: || Ok(Box::new(MemoryMount::ramfs())),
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
            Ok(Box::new(NamespaceMount::Cgroup(root)))
        },
    },
    PseudoFilesystemType {
        name: "overlay",
        create_context: || {
            Ok(Box::new(OverlayMount::new(
                ax_fs_ng::filesystem_domain().clone(),
                |path| ax_fs_ng::vfs::current_fs_context().lock().resolve(path),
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
        let source = ax_fs_ng::vfs::current_fs_context().lock().resolve(path)?;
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
    Cgroup(CgroupPin),
}

impl MountConfigContext for NamespaceMount {
    fn configure(&mut self, _parameter: MountParameter<'_>) -> VfsResult<()> {
        Err(VfsError::InvalidInput)
    }

    fn create(self: Box<Self>, request: MountRequest<'_>) -> VfsResult<Filesystem> {
        let filesystem = match *self {
            Self::Proc(namespace) => new_procfs(namespace),
            Self::Cgroup(root) => new_cgroup2fs(root),
        };
        filesystem.set_readonly(request.readonly);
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

struct DevPtsMount(DevPtsOptions);

impl MountConfigContext for DevPtsMount {
    fn configure(&mut self, parameter: MountParameter<'_>) -> VfsResult<()> {
        match parameter {
            // Linux accepts this historical spelling; every mount is a fresh instance.
            MountParameter::Flag("newinstance") => {}
            MountParameter::Value { key: "mode", value } => self.0.slave_mode = parse_mode(value)?,
            MountParameter::Value {
                key: key @ ("uid" | "gid"),
                value,
            } => {
                let id = parse_mount_id(value)?;
                let task = current_user_task();
                let namespaces = task.as_thread().proc_data.namespace_snapshot();
                let namespace = namespaces.user_ns.lock();
                if key == "uid" {
                    self.0.slave_uid =
                        Some(namespace.to_kernel_uid(id).ok_or(VfsError::InvalidInput)?);
                } else {
                    self.0.slave_gid =
                        Some(namespace.to_kernel_gid(id).ok_or(VfsError::InvalidInput)?);
                }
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

fn parse_mount_id(value: &str) -> VfsResult<u32> {
    // Linux fs_param_is_uid/gid uses kstrtouint with base zero: one optional
    // plus and final newline, hexadecimal prefix, or octal leading zero.
    let value = value.strip_suffix('\n').unwrap_or(value);
    let value = value.strip_prefix('+').unwrap_or(value);
    let (digits, radix) = if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        (hex, 16)
    } else if value.starts_with('0') {
        (value, 8)
    } else {
        (value, 10)
    };
    // from_str_radix also accepts a plus; only the leading one above is valid.
    if digits.starts_with('+') {
        return Err(VfsError::InvalidInput);
    }
    let id = u32::from_str_radix(digits, radix).map_err(|_| VfsError::InvalidInput)?;
    if id == u32::MAX {
        return Err(VfsError::InvalidInput);
    }
    Ok(id)
}
