use alloc::{boxed::Box, sync::Arc};

use ax_cgroup::CgroupPin;
use ax_lazyinit::LazyInit;
use axfs_backends::overlay::OverlayMount;
use axfs_ng_vfs::{
    Filesystem, FilesystemRegistry, FilesystemType, MountConfigContext, MountParameter,
    MountRequest, NodePermission, VfsError, VfsResult,
};

use super::{
    cgroup::new_cgroup2fs,
    dev::{new_devptsfs, tty::DevPtsOptions},
    proc::new_procfs,
};
use crate::{
    namespace::{ROOT_CGROUP_NS, ROOT_USER_NS},
    task::{PidNamespaceRef, current_user_task},
};

mod authority;
mod memory;

pub(crate) use authority::{StarryMountContext, filesystem_owner, mounted_filesystem_owner};
pub(super) use authority::{proc_instance, sysfs_instance};

use self::memory::MemoryMount;

struct SysfsMount {
    namespace: Arc<crate::sync::RawSpinLock<crate::namespace::NetNamespace>>,
}

impl SysfsMount {
    fn open() -> VfsResult<StarryMountContext> {
        let task = current_user_task();
        let namespace = task
            .as_thread()
            .proc_data
            .namespace_snapshot()
            .net_ns
            .clone();
        let owner = namespace.lock_irqsave().user_namespace().clone();
        if !task
            .as_thread()
            .cred()
            .has_cap_in(&owner, linux_raw_sys::general::CAP_SYS_ADMIN)
        {
            return Err(VfsError::OperationNotPermitted);
        }
        Ok(StarryMountContext::new(
            Box::new(Self { namespace }),
            owner,
            ROOT_USER_NS.clone(),
        ))
    }
}

impl MountConfigContext for SysfsMount {
    fn configure(&mut self, _parameter: MountParameter<'_>) -> VfsResult<()> {
        Err(VfsError::InvalidInput)
    }

    fn create(self: Box<Self>, request: MountRequest<'_>) -> VfsResult<Filesystem> {
        Ok(super::sysfs::new_sysfs_in(self.namespace, request.readonly))
    }
}

struct PseudoFilesystemType {
    name: &'static str,
    create_context: fn() -> VfsResult<StarryMountContext>,
}

impl FilesystemType<StarryMountContext> for PseudoFilesystemType {
    fn name(&self) -> &'static str {
        self.name
    }

    fn create_context(&self) -> VfsResult<StarryMountContext> {
        (self.create_context)()
    }
}

static PSEUDO_FILESYSTEMS: &[PseudoFilesystemType] = &[
    PseudoFilesystemType {
        name: "tmpfs",
        create_context: || Ok(StarryMountContext::local(Box::new(MemoryMount::tmpfs()))),
    },
    PseudoFilesystemType {
        name: "ramfs",
        create_context: || Ok(StarryMountContext::local(Box::new(MemoryMount::ramfs()))),
    },
    PseudoFilesystemType {
        name: "devpts",
        create_context: || {
            Ok(StarryMountContext::local(Box::new(DevPtsMount(
                DevPtsOptions::mounted(),
            ))))
        },
    },
    PseudoFilesystemType {
        name: "devtmpfs",
        create_context: || SharedMount::open(&DEVTMPFS),
    },
    PseudoFilesystemType {
        name: "sysfs",
        create_context: SysfsMount::open,
    },
    PseudoFilesystemType {
        name: "proc",
        create_context: || {
            let pid_namespace = current_user_task().as_thread().active_pid_namespace();
            let owner = pid_namespace.user_namespace().clone();
            Ok(StarryMountContext::new(
                Box::new(NamespaceMount::Proc(pid_namespace)),
                owner.clone(),
                owner,
            ))
        },
    },
    PseudoFilesystemType {
        name: "cgroup2",
        create_context: || {
            let task = current_user_task();
            let snapshot = task.as_thread().proc_data.namespace_snapshot();
            let root = snapshot.cgroup_ns.lock_irqsave().pin_root();
            Ok(StarryMountContext::initial(Box::new(
                NamespaceMount::Cgroup {
                    root,
                    initial_namespaces: task.as_thread().cred().in_initial_user_namespace()
                        && Arc::ptr_eq(&snapshot.cgroup_ns, &ROOT_CGROUP_NS),
                    options: CgroupMountOptions::default(),
                },
            )))
        },
    },
    PseudoFilesystemType {
        name: "overlay",
        create_context: || {
            Ok(StarryMountContext::initial(Box::new(OverlayMount::new(
                ax_fs_ng::filesystem_domain().clone(),
                resolve_mount_path,
            ))))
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
static MQUEUE: LazyInit<Filesystem> = LazyInit::new();
static DEBUGFS: LazyInit<Filesystem> = LazyInit::new();

fn resolve_mount_path(path: &str) -> VfsResult<axfs_ng_vfs::Location> {
    let cred = current_user_task().as_thread().cred();
    crate::file::current_fs_snapshot().resolve_checked(path, |dir| cred.check_search(dir))
}

pub(crate) fn registry() -> Arc<FilesystemRegistry<StarryMountContext>> {
    ax_fs_ng::filesystem_domain().extension()
}

pub(super) fn register(
    devtmpfs: Filesystem,
    mqueue: Filesystem,
    debugfs: Filesystem,
) -> VfsResult<()> {
    DEVTMPFS.init_once(devtmpfs);
    MQUEUE.init_once(mqueue);
    DEBUGFS.init_once(debugfs);
    let registry = registry();
    for filesystem in PSEUDO_FILESYSTEMS {
        registry.register(filesystem)?;
    }
    axfs_backends::register_squashfs()?;
    for filesystem in BLOCK_FILESYSTEMS {
        registry.register(filesystem)?;
    }
    Ok(())
}

pub(crate) fn mqueue_device() -> Option<u64> {
    MQUEUE.get().map(Filesystem::anonymous_device)
}

struct BlockMountType {
    kind: ax_fs_ng::BlockFilesystemType,
}

static BLOCK_FILESYSTEMS: &[BlockMountType] = &[
    BlockMountType {
        kind: ax_fs_ng::BlockFilesystemType::new("squashfs"),
    },
    #[cfg(feature = "ext4")]
    BlockMountType {
        kind: ax_fs_ng::BlockFilesystemType::new("ext4"),
    },
    #[cfg(feature = "fat")]
    BlockMountType {
        kind: ax_fs_ng::BlockFilesystemType::new("vfat"),
    },
];

impl FilesystemType<StarryMountContext> for BlockMountType {
    fn name(&self) -> &'static str {
        self.kind.name()
    }

    fn requires_block(&self) -> bool {
        true
    }

    fn create_context(&self) -> VfsResult<StarryMountContext> {
        Ok(StarryMountContext::initial(Box::new(BlockMount(self.kind))))
    }
}

struct BlockMount(ax_fs_ng::BlockFilesystemType);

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
    fn open(instance: &LazyInit<Filesystem>) -> VfsResult<StarryMountContext> {
        let filesystem = instance.get().ok_or(VfsError::BadState)?;
        Ok(StarryMountContext::initial(Box::new(Self(
            filesystem.clone(),
        ))))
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
                let credentials = task.as_thread().cred();
                let namespace = credentials.user_namespace().lock();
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
        filesystem.set_readonly(request.readonly)?;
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
