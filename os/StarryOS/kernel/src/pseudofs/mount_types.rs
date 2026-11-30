use alloc::boxed::Box;

use ax_fs_ng::MemoryFs;
use axfs_ng_vfs::{
    Filesystem, FilesystemType, MetadataUpdate, MountConfigContext, MountParameter, NodePermission,
    VfsError, VfsResult,
};

use super::dev::{new_devptsfs, tty::DevPtsOptions};

struct NodevType {
    name: &'static str,
    create_context: fn() -> Box<dyn MountConfigContext>,
}

impl FilesystemType for NodevType {
    fn name(&self) -> &'static str {
        self.name
    }

    fn create_context(&self) -> Box<dyn MountConfigContext> {
        (self.create_context)()
    }
}

static NODEV_TYPES: [NodevType; 3] = [
    NodevType {
        name: "tmpfs",
        create_context: || {
            Box::new(MemoryMount::new(MemoryStorage::Tmpfs(
                TmpfsLimits::default(),
            )))
        },
    },
    NodevType {
        name: "ramfs",
        create_context: || Box::new(MemoryMount::new(MemoryStorage::Ramfs)),
    },
    NodevType {
        name: "devpts",
        create_context: || Box::new(DevPtsMount(DevPtsOptions::mounted())),
    },
];

pub(super) fn register() -> VfsResult<()> {
    let registry = ax_fs_ng::filesystem_domain().filesystem_types();
    for filesystem in &NODEV_TYPES {
        registry.register(filesystem)?;
    }
    Ok(())
}

#[derive(Default)]
struct TmpfsLimits {
    size: Option<u64>,
    inode_limit_requested: bool,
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
            (MemoryStorage::Tmpfs(limits), "nr_inodes") if !value.is_empty() => {
                limits.inode_limit_requested = true;
            }
            _ => return Err(VfsError::InvalidInput),
        }
        Ok(())
    }

    fn create(self: Box<Self>) -> VfsResult<Filesystem> {
        let filesystem = match self.storage {
            MemoryStorage::Tmpfs(limits) => {
                if limits.inode_limit_requested {
                    return Err(VfsError::OperationNotSupported);
                }
                limits
                    .size
                    .map_or_else(MemoryFs::new, MemoryFs::new_with_size_limit)
            }
            MemoryStorage::Ramfs => MemoryFs::new_ramfs(),
        };
        filesystem.root_dir().update_metadata(MetadataUpdate {
            mode: Some(self.mode),
            owner: Some(self.owner),
            ..Default::default()
        })?;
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

    fn create(self: Box<Self>) -> VfsResult<Filesystem> {
        Ok(new_devptsfs(self.0))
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
            .ok_or(VfsError::InvalidInput)?
    };

    if bytes == 0 {
        return Err(VfsError::InvalidInput);
    }
    bytes
        .checked_add(PAGE_SIZE - 1)
        .map(|size| size / PAGE_SIZE * PAGE_SIZE)
        .ok_or(VfsError::InvalidInput)
}
