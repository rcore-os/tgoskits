//! Memory filesystem mount configuration owned by the creating task context.

use alloc::{boxed::Box, sync::Arc};
use core::num::NonZeroU64;

use axfs_backends::memory;
use axfs_ng_vfs::{
    Filesystem, MetadataUpdate, MountConfigContext, MountParameter, MountRequest, NodePermission,
    VfsError, VfsResult,
};

use super::parse_mode;
use crate::{namespace::UserNamespace, sync::RawSpinLock, task::current_user_task};

#[derive(Default)]
struct TmpfsLimits {
    size: Option<u64>,
    inodes: Option<NonZeroU64>,
}

enum MemoryStorage {
    Tmpfs {
        limits: TmpfsLimits,
        root: TmpfsRootOptions,
    },
    Ramfs {
        mode: NodePermission,
    },
}

pub(super) struct MemoryMount {
    storage: MemoryStorage,
}

impl MemoryMount {
    pub(super) fn tmpfs() -> Self {
        let task = current_user_task();
        let cred = task.as_thread().cred();
        let namespace = task
            .as_thread()
            .proc_data
            .namespace_snapshot()
            .user_ns
            .clone();
        let root = TmpfsRootOptions::new(cred.fsuid, cred.fsgid, namespace);
        Self {
            storage: MemoryStorage::Tmpfs {
                limits: TmpfsLimits::default(),
                root,
            },
        }
    }

    pub(super) fn ramfs() -> Self {
        Self {
            storage: MemoryStorage::Ramfs {
                mode: NodePermission::from_bits_truncate(0o755),
            },
        }
    }
}

impl MountConfigContext for MemoryMount {
    fn configure(&mut self, parameter: MountParameter<'_>) -> VfsResult<()> {
        let MountParameter::Value { key, value } = parameter else {
            return Err(VfsError::InvalidInput);
        };
        match (&mut self.storage, key) {
            (MemoryStorage::Ramfs { mode }, "mode") => *mode = parse_mode(value)?,
            (MemoryStorage::Tmpfs { root, .. }, "mode" | "uid" | "gid") => {
                let caller_namespace = current_user_task()
                    .as_thread()
                    .proc_data
                    .namespace_snapshot()
                    .user_ns
                    .clone();
                root.set_option(key, value, &caller_namespace)?;
            }
            (MemoryStorage::Tmpfs { limits, .. }, "size") => {
                limits.size = Some(parse_tmpfs_size(value)?)
            }
            (MemoryStorage::Tmpfs { limits, .. }, "nr_inodes") => {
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
            MemoryStorage::Tmpfs { limits, root } => {
                let filesystem = memory::tmpfs_with_limits(limits.size, limits.inodes);
                root.initialize(&filesystem)?;
                filesystem
            }
            MemoryStorage::Ramfs { mode } => {
                let filesystem = memory::ramfs();
                filesystem.root_dir().update_metadata(MetadataUpdate {
                    mode: Some(mode),
                    owner: Some((0, 0)),
                    ..Default::default()
                })?;
                filesystem
            }
        };
        filesystem.set_readonly(request.readonly);
        Ok(filesystem)
    }
}

struct TmpfsRootOptions {
    creator_namespace: Arc<RawSpinLock<UserNamespace>>,
    mode: NodePermission,
    uid: u32,
    gid: u32,
}

impl TmpfsRootOptions {
    fn new(uid: u32, gid: u32, creator_namespace: Arc<RawSpinLock<UserNamespace>>) -> Self {
        Self {
            creator_namespace,
            mode: NodePermission::from_bits_truncate(0o1777),
            uid,
            gid,
        }
    }

    // Resolve IDs in the caller, then require membership in the captured
    // filesystem namespace. Never hold both namespace locks at once.
    fn set_option(
        &mut self,
        key: &str,
        value: &str,
        caller_namespace: &RawSpinLock<UserNamespace>,
    ) -> VfsResult<()> {
        match key {
            "mode" => {
                let bits = u32::from_str_radix(value, 8).map_err(|_| VfsError::InvalidInput)?;
                self.mode = NodePermission::from_bits_truncate((bits & 0o7777) as u16);
            }
            "uid" => {
                let id = parse_tmpfs_id(value)?;
                let uid = caller_namespace
                    .lock()
                    .to_kernel_uid(id)
                    .ok_or(VfsError::InvalidInput)?;
                if self
                    .creator_namespace
                    .lock()
                    .project_kernel_uid(uid)
                    .is_none()
                {
                    return Err(VfsError::InvalidInput);
                }
                self.uid = uid;
            }
            "gid" => {
                let id = parse_tmpfs_id(value)?;
                let gid = caller_namespace
                    .lock()
                    .to_kernel_gid(id)
                    .ok_or(VfsError::InvalidInput)?;
                if self
                    .creator_namespace
                    .lock()
                    .project_kernel_gid(gid)
                    .is_none()
                {
                    return Err(VfsError::InvalidInput);
                }
                self.gid = gid;
            }
            _ => return Err(VfsError::InvalidInput),
        }
        Ok(())
    }

    fn initialize(&self, filesystem: &Filesystem) -> VfsResult {
        filesystem.root_dir().update_metadata(MetadataUpdate {
            mode: Some(self.mode),
            owner: Some((self.uid, self.gid)),
            ..Default::default()
        })?;
        Ok(())
    }
}

fn parse_tmpfs_id(value: &str) -> VfsResult<u32> {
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
