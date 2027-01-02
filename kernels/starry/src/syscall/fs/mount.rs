use alloc::{borrow::Cow, string::String, sync::Arc, vec::Vec};
use core::ffi::{c_char, c_void};

use ax_memory_addr::PAGE_SIZE_4K;
use axfs_ng_vfs::{
    AtimePolicy, DetachedMount, Filesystem, Location, MountFlags, MountOptions, MountParameter,
    MountRequest, Mountpoint,
};
use axpoll::{IoEvents, Query, Readiness};
use linux_raw_sys::general::{
    AT_EMPTY_PATH, AT_FDCWD, AT_NO_AUTOMOUNT, AT_RECURSIVE, AT_SYMLINK_NOFOLLOW, FSMOUNT_CLOEXEC,
    FSOPEN_CLOEXEC, MOUNT_ATTR__ATIME, MOUNT_ATTR_NOATIME, MOUNT_ATTR_NODEV, MOUNT_ATTR_NOEXEC,
    MOUNT_ATTR_NOSUID, MOUNT_ATTR_RDONLY, MOUNT_ATTR_STRICTATIME, MOVE_MOUNT_F_EMPTY_PATH,
    MS_NOUSER, O_PATH, OPEN_TREE_CLOEXEC, OPEN_TREE_CLONE, fsconfig_command,
};

use crate::{
    Errno, StarryError, StarryResult,
    file::{Directory, File, FileLike, StatfsIdentity, add_file_like, get_file_like, resolve_at},
    mm::{VmPtr, vm_load_string, vm_read_slice},
    namespace::{UserNamespaceRef, may_change_mount, may_mount},
    pseudofs::{
        cgroup,
        mount_types::{self, CgroupMountOptions, StarryMountContext},
    },
    sync::Mutex,
};

#[cfg(all(test, axtest))]
mod tests;

const MNT_FORCE: i32 = 1;
const MNT_DETACH: i32 = 2;
const MNT_EXPIRE: i32 = 4;
const UMOUNT_NOFOLLOW: i32 = 8;

const MS_RDONLY: i32 = 1;
const MS_NOSUID: i32 = 2;
const MS_NODEV: i32 = 4;
const MS_NOEXEC: i32 = 8;
const MS_NOATIME: i32 = 1 << 10;
const MS_RELATIME: i32 = 1 << 21;
const MS_STRICTATIME: i32 = 1 << 24;
const MS_REMOUNT: i32 = 1 << 5;
const MS_BIND: i32 = 1 << 12;
const MS_MOVE: i32 = 1 << 13;
const MS_REC: i32 = 1 << 14;
const MS_SILENT: i32 = 1 << 15;
const MS_UNBINDABLE: i32 = 1 << 17;
const MS_PRIVATE: i32 = 1 << 18;
const MS_SLAVE: i32 = 1 << 19;
const MS_SHARED: i32 = 1 << 20;
const MS_MGC_VAL: u32 = 0xC0ED_0000;
const MS_MGC_MSK: u32 = 0xFFFF_0000;

const LEGACY_ATIME_FLAGS: i32 = MS_NOATIME | MS_RELATIME | MS_STRICTATIME;

const PROPAGATION_FLAGS: i32 = MS_SHARED | MS_PRIVATE | MS_SLAVE | MS_UNBINDABLE;
const VALID_UMOUNT_FLAGS: i32 = MNT_FORCE | MNT_DETACH | MNT_EXPIRE | UMOUNT_NOFOLLOW;

const SUPPORTED_FSMOUNT_ATTRIBUTES: u32 =
    MOUNT_ATTR_RDONLY | MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV | MOUNT_ATTR_NOEXEC;
const MOUNT_ATTR_SIZE_VER0: usize = core::mem::size_of::<MountAttr>();
const SUPPORTED_MOUNT_SETATTR_ATTRIBUTES: u64 = (MOUNT_ATTR_RDONLY
    | MOUNT_ATTR_NOSUID
    | MOUNT_ATTR_NODEV
    | MOUNT_ATTR_NOEXEC
    | MOUNT_ATTR__ATIME) as u64;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::AnyBitPattern)]
pub struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

fn attribute_restrictions(attributes: u32) -> MountFlags {
    let mut restrictions = MountFlags::empty();
    restrictions.set(MountFlags::READ_ONLY, attributes & MOUNT_ATTR_RDONLY != 0);
    restrictions.set(MountFlags::NO_SUID, attributes & MOUNT_ATTR_NOSUID != 0);
    restrictions.set(MountFlags::NO_DEV, attributes & MOUNT_ATTR_NODEV != 0);
    restrictions.set(MountFlags::NO_EXEC, attributes & MOUNT_ATTR_NOEXEC != 0);
    restrictions
}

fn legacy_mount_options(flags: i32, readonly: bool) -> MountOptions {
    let mut restrictions = MountFlags::empty();
    restrictions.set(MountFlags::READ_ONLY, readonly);
    restrictions.set(MountFlags::NO_SUID, flags & MS_NOSUID != 0);
    restrictions.set(MountFlags::NO_DEV, flags & MS_NODEV != 0);
    restrictions.set(MountFlags::NO_EXEC, flags & MS_NOEXEC != 0);
    let atime = if flags & MS_STRICTATIME != 0 {
        AtimePolicy::Strict
    } else if flags & MS_NOATIME != 0 {
        AtimePolicy::Never
    } else {
        AtimePolicy::Relative
    };
    MountOptions {
        flags: restrictions,
        atime,
    }
}

fn remount_options(mount: &Mountpoint, flags: i32) -> MountOptions {
    let mut requested = legacy_mount_options(flags, flags & MS_RDONLY != 0);
    if flags & LEGACY_ATIME_FLAGS == 0 {
        requested.atime = mount.mount_options().atime;
    }
    requested
}

fn mount_legacy(
    target: &Location,
    fs: &Filesystem,
    source: &str,
    flags: i32,
    namespace: &axfs_ng_vfs::MountNamespace,
) -> StarryResult<Arc<Mountpoint>> {
    let options = legacy_mount_options(flags, flags & MS_RDONLY != 0 || fs.is_readonly());
    Ok(target.mount_with_options_in(namespace, fs, source, options)?)
}

enum MountPhase {
    Configuring {
        backend: StarryMountContext,
        source: Option<String>,
        readonly: bool,
    },
    AwaitingMount {
        filesystem: Filesystem,
        source: Option<String>,
    },
    Reconfiguring {
        filesystem: Filesystem,
        readonly: bool,
    },
    Failed,
}

impl MountPhase {
    fn configure(&mut self, parameter: MountParameter<'_>) -> StarryResult<()> {
        match self {
            Self::Configuring {
                backend,
                source,
                readonly,
            } => match parameter {
                MountParameter::Flag("ro") => *readonly = true,
                MountParameter::Flag("rw") => *readonly = false,
                MountParameter::Value {
                    key: "source",
                    value,
                } => {
                    if value.is_empty() || source.is_some() {
                        return Err(StarryError::InvalidInput);
                    }
                    *source = Some(String::from(value));
                }
                parameter => backend.configure(parameter)?,
            },
            Self::Reconfiguring { readonly, .. } => match parameter {
                MountParameter::Flag("ro") => *readonly = true,
                _ => return Err(StarryError::InvalidInput),
            },
            _ => return Err(StarryError::ResourceBusy),
        }
        Ok(())
    }

    fn create(&mut self, current: &crate::task::UserTaskRef) -> StarryResult<()> {
        if !matches!(self, Self::Configuring { .. }) {
            return Err(StarryError::ResourceBusy);
        }
        let Self::Configuring {
            backend,
            source,
            readonly,
        } = core::mem::replace(self, Self::Failed)
        else {
            unreachable!("configuration phase checked before consuming its backend");
        };
        let filesystem = backend.create(MountRequest {
            source: source.as_deref(),
            readonly,
        })?;
        // CMD_CREATE makes the filesystem effective; SET_FLAG only parses.
        cgroup::activate_mount_policy(current, &filesystem);
        *self = Self::AwaitingMount { filesystem, source };
        Ok(())
    }

    fn reconfigure(&mut self) -> StarryResult<()> {
        let Self::Reconfiguring {
            filesystem,
            readonly,
        } = self
        else {
            return Err(StarryError::ResourceBusy);
        };
        if *readonly {
            filesystem.reconfigure_readonly(true)?;
            *readonly = false;
        }
        Ok(())
    }
}

struct MountContext {
    phase: Mutex<MountPhase>,
    owner: UserNamespaceRef,
}

impl FileLike for MountContext {
    fn statfs_identity(&self) -> Option<StatfsIdentity<'_>> {
        Some(StatfsIdentity::Pseudo(
            linux_raw_sys::general::ANON_INODE_FS_MAGIC,
        ))
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn path(&self) -> Cow<'_, str> {
        "anon_inode:[fscontext]".into()
    }
}

impl Readiness for MountContext {
    fn poll_ready(&self, _q: &mut Query<'_>) -> IoEvents {
        // Linux fscontext_fops has no poll method, so vfs_poll uses DEFAULT_POLLMASK.
        IoEvents::IN | IoEvents::OUT | IoEvents::RDNORM | IoEvents::WRNORM
    }
}

pub fn sys_fsopen(
    current: &crate::task::UserTaskRef,
    fs_name: *const c_char,
    flags: u32,
) -> crate::StarryResult<isize> {
    if flags & !FSOPEN_CLOEXEC != 0 {
        return Err(StarryError::InvalidInput);
    }
    let namespace = crate::file::current_fs_snapshot().mount_namespace().clone();
    may_mount(&current.as_thread().cred(), &namespace)?;

    let name = vm_load_string(current, fs_name)?;
    let filesystem = mount_types::registry()
        .find(&name)
        .ok_or(StarryError::NoSuchDevice)?;
    let backend = filesystem.create_context()?;
    let owner = backend.context_owner.clone();
    MountContext {
        phase: Mutex::new(MountPhase::Configuring {
            backend,
            source: None,
            readonly: false,
        }),
        owner,
    }
    .add_to_fd_table(flags & FSOPEN_CLOEXEC != 0)
    .map(|fd| fd as isize)
}

pub fn sys_fsconfig(
    current: &crate::task::UserTaskRef,
    fs_fd: i32,
    command: u32,
    key: *const c_char,
    value: *const c_void,
    aux: i32,
) -> crate::StarryResult<isize> {
    let context = MountContext::from_fd(fs_fd)?;
    // Copy parameters before taking the configuration lock.
    match command {
        command if command == fsconfig_command::FSCONFIG_SET_STRING as u32 => {
            if key.is_null() || value.is_null() || aux != 0 {
                return Err(StarryError::InvalidInput);
            }
            let key = vm_load_string(current, key)?;
            let value = vm_load_string(current, value.cast())?;
            context.phase.lock().configure(MountParameter::Value {
                key: &key,
                value: &value,
            })
        }
        command if command == fsconfig_command::FSCONFIG_SET_FLAG as u32 => {
            if key.is_null() || !value.is_null() || aux != 0 {
                return Err(StarryError::InvalidInput);
            }
            let key = vm_load_string(current, key)?;
            context.phase.lock().configure(MountParameter::Flag(&key))
        }
        command
            if command == fsconfig_command::FSCONFIG_CMD_CREATE as u32
                || command == fsconfig_command::FSCONFIG_CMD_RECONFIGURE as u32 =>
        {
            if !key.is_null() || !value.is_null() || aux != 0 {
                return Err(StarryError::InvalidInput);
            }
            let credentials = current.as_thread().cred();
            let mut phase = context.phase.lock();
            let owner = match &*phase {
                MountPhase::Reconfiguring { filesystem, .. } => {
                    crate::pseudofs::mount_types::filesystem_owner(filesystem)
                }
                _ => context.owner.clone(),
            };
            if !credentials.has_cap_in(&owner, linux_raw_sys::general::CAP_SYS_ADMIN) {
                return Err(StarryError::OperationNotPermitted);
            }
            if command == fsconfig_command::FSCONFIG_CMD_CREATE as u32 {
                phase.create(current)
            } else {
                phase.reconfigure()
            }
        }
        _ => Err(StarryError::OperationNotSupported),
    }
    .map(|()| 0)
}

pub fn sys_fsmount(
    current: &crate::task::UserTaskRef,
    fs_fd: i32,
    flags: u32,
    mount_attributes: u32,
) -> crate::StarryResult<isize> {
    if flags & !FSMOUNT_CLOEXEC != 0 || mount_attributes & !SUPPORTED_FSMOUNT_ATTRIBUTES != 0 {
        // systemd retries without MOUNT_ATTR_NOSYMFOLLOW on EINVAL.
        return Err(StarryError::InvalidInput);
    }
    let namespace = crate::file::current_fs_snapshot().mount_namespace().clone();
    may_mount(&current.as_thread().cred(), &namespace)?;

    let context = MountContext::from_fd(fs_fd)?;
    let mut phase = context.phase.lock();
    let (filesystem, source) = match &*phase {
        MountPhase::AwaitingMount { filesystem, source } => (filesystem, source),
        MountPhase::Reconfiguring { .. } => return Err(StarryError::ResourceBusy),
        _ => return Err(StarryError::InvalidInput),
    };
    let mount = namespace.prepare_detached_mount(
        filesystem,
        source.as_deref().unwrap_or("none"),
        MountOptions {
            flags: attribute_restrictions(mount_attributes),
            atime: AtimePolicy::Relative,
        },
    )?;
    let filesystem = filesystem.clone();
    let fd = Directory::new_detached_mount(mount, O_PATH)?
        .add_to_fd_table(flags & FSMOUNT_CLOEXEC != 0)?;
    *phase = MountPhase::Reconfiguring {
        filesystem,
        readonly: false,
    };
    Ok(fd as isize)
}

pub fn sys_open_tree(
    current: &crate::task::UserTaskRef,
    dirfd: i32,
    path: *const c_char,
    flags: u32,
) -> StarryResult<isize> {
    const VALID_FLAGS: u32 = AT_EMPTY_PATH
        | AT_NO_AUTOMOUNT
        | AT_RECURSIVE
        | AT_SYMLINK_NOFOLLOW
        | OPEN_TREE_CLONE
        | OPEN_TREE_CLOEXEC;
    let clone = flags & OPEN_TREE_CLONE != 0;
    let recursive = flags & AT_RECURSIVE != 0;
    if flags & !VALID_FLAGS != 0 || (recursive && !clone) {
        return Err(StarryError::InvalidInput);
    }
    let credentials = current.as_thread().cred();
    let namespace = crate::file::current_fs_snapshot().mount_namespace().clone();
    if clone {
        may_mount(&credentials, &namespace)?;
    }
    let path = vm_load_string(current, path)?;
    // Preserve one descriptor snapshot for both its path and anonymous authority.
    // A concurrent close/dup2 must not combine two different open descriptions.
    let source_file = (clone && path.is_empty() && flags & AT_EMPTY_PATH != 0 && dirfd != AT_FDCWD)
        .then(|| get_file_like(dirfd))
        .transpose()?;
    let location = if let Some(file) = &source_file {
        crate::file::resolve_open_file(file.clone())
    } else {
        resolve_at(dirfd, Some(&path), flags, &credentials)?
    }
    .into_file()
    .ok_or(StarryError::InvalidInput)?;
    let is_dir = location.is_dir();
    let detached = clone
        .then(|| {
            location.clone_detached_mount_in(
                &namespace,
                source_file.as_ref().and_then(detached_mount),
                recursive,
            )
        })
        .transpose()?;
    let file: Arc<dyn FileLike> = match (is_dir, detached) {
        (true, Some(mount)) => Arc::new(Directory::new_detached_mount(mount, O_PATH)?),
        (true, None) => Arc::new(Directory::new(location, O_PATH)?),
        (false, Some(mount)) => Arc::new(File::new_detached_mount(mount, O_PATH)?),
        (false, None) => {
            use ax_fs_ng::vfs::{FileBackend, FileFlags};

            let file = ax_fs_ng::File::new(FileBackend::Direct(location), FileFlags::PATH);
            Arc::new(File::new(file, O_PATH)?)
        }
    };
    Ok(add_file_like(file, flags & OPEN_TREE_CLOEXEC != 0)? as isize)
}

fn detached_mount(file: &Arc<dyn FileLike>) -> Option<&DetachedMount> {
    file.downcast_ref::<Directory>()
        .and_then(Directory::detached_mount)
        .or_else(|| file.downcast_ref::<File>().and_then(File::detached_mount))
}

pub fn sys_move_mount(
    current: &crate::task::UserTaskRef,
    from_dirfd: i32,
    from_path: *const c_char,
    to_dirfd: i32,
    to_path: *const c_char,
    flags: u32,
) -> crate::StarryResult<isize> {
    if flags != MOVE_MOUNT_F_EMPTY_PATH || !vm_load_string(current, from_path)?.is_empty() {
        return Err(crate::StarryError::InvalidInput);
    }
    let cred = current.as_thread().cred();
    let namespace = crate::file::current_fs_snapshot().mount_namespace().clone();
    may_mount(&cred, &namespace)?;

    let source = get_file_like(from_dirfd)?;
    let mount = source
        .downcast_ref::<Directory>()
        .and_then(Directory::detached_mount)
        .or_else(|| source.downcast_ref::<File>().and_then(File::detached_mount))
        .ok_or(StarryError::InvalidInput)?;
    let path = vm_load_string(current, to_path)?;
    let dirfd = if path.starts_with('/') {
        AT_FDCWD
    } else {
        to_dirfd
    };
    let target =
        crate::file::fs_snapshot(dirfd)?.resolve_checked(&path, |dir| cred.check_search(dir))?;
    crate::landlock::check_mount_change(current)?;
    mount.attach_in(&namespace, &target)?;
    Ok(0)
}

/// Apply the Linux VFS attributes currently required by util-linux mounts.
///
/// The supported boundary is an existing mount root referenced by a directory
/// fd and an empty path. Mount propagation, idmapped mounts, recursive changes,
/// and `MOUNT_ATTR_NOSYMFOLLOW` remain explicit `EINVAL` paths.
pub fn sys_mount_setattr(
    current: &crate::task::UserTaskRef,
    dirfd: i32,
    path: *const c_char,
    flags: u32,
    attributes: *const MountAttr,
    size: usize,
) -> StarryResult<isize> {
    // Linux reserves the all-zero request as a side-effect-free syscall
    // availability probe. util-linux uses it before choosing the new mount API.
    if flags == 0 && size == 0 {
        return Ok(0);
    }
    if size != MOUNT_ATTR_SIZE_VER0 || flags != AT_EMPTY_PATH {
        return Err(StarryError::InvalidInput);
    }
    let credentials = current.as_thread().cred();
    let namespace = crate::file::current_fs_snapshot().mount_namespace().clone();
    may_mount(&credentials, &namespace)?;
    if !vm_load_string(current, path)?.is_empty() {
        return Err(crate::StarryError::InvalidInput);
    }

    let attributes = attributes.vm_read(current)?;
    let update = parse_mount_attributes(&attributes)?;

    let file = get_file_like(dirfd)?;
    let location = crate::file::resolve_open_file(file.clone())
        .into_file()
        .ok_or(StarryError::InvalidInput)?;
    if !location.is_root_of_mount() {
        return Err(StarryError::InvalidInput);
    }
    let detached = detached_mount(&file);
    if namespace.contains_mountpoint(location.mountpoint()) {
        may_change_mount(&credentials, &namespace, location.mountpoint())?;
    }
    namespace.update_mount_options(location.mountpoint(), detached, |options| {
        update.apply(options)
    })?;
    Ok(0)
}

struct MountAttributeUpdate {
    set: MountFlags,
    clear: MountFlags,
    atime: Option<AtimePolicy>,
}

fn parse_mount_attributes(attributes: &MountAttr) -> StarryResult<MountAttributeUpdate> {
    if attributes.propagation != 0
        || attributes.userns_fd != 0
        || attributes.attr_set & !SUPPORTED_MOUNT_SETATTR_ATTRIBUTES != 0
        || attributes.attr_clr & !SUPPORTED_MOUNT_SETATTR_ATTRIBUTES != 0
    {
        return Err(StarryError::InvalidInput);
    }

    let non_atime_attributes = !(MOUNT_ATTR__ATIME as u64);
    if attributes.attr_set & attributes.attr_clr & non_atime_attributes != 0 {
        return Err(StarryError::InvalidInput);
    }

    let requested_atime = attributes.attr_set & MOUNT_ATTR__ATIME as u64;
    let clear_atime = attributes.attr_clr & MOUNT_ATTR__ATIME as u64;
    let atime = match (clear_atime, requested_atime) {
        (0, 0) => None,
        (clear, requested) if clear == MOUNT_ATTR__ATIME as u64 => Some(match requested {
            0 => AtimePolicy::Relative,
            value if value == MOUNT_ATTR_NOATIME as u64 => AtimePolicy::Never,
            value if value == MOUNT_ATTR_STRICTATIME as u64 => AtimePolicy::Strict,
            _ => return Err(StarryError::InvalidInput),
        }),
        _ => return Err(StarryError::InvalidInput),
    };
    Ok(MountAttributeUpdate {
        set: attribute_restrictions(attributes.attr_set as u32),
        clear: attribute_restrictions(attributes.attr_clr as u32),
        atime,
    })
}

impl MountAttributeUpdate {
    fn apply(&self, options: &mut MountOptions) {
        options.flags.remove(self.clear);
        options.flags.insert(self.set);
        if let Some(atime) = self.atime {
            options.atime = atime;
        }
    }
}

const MAX_MOUNT_OPTIONS_LEN: usize = PAGE_SIZE_4K;

fn copy_mount_options(
    current: &crate::task::UserTaskRef,
    data: *const c_void,
) -> StarryResult<Option<Vec<u8>>> {
    if data.is_null() {
        return Ok(None);
    }
    let start = data as usize;
    let first_len = MAX_MOUNT_OPTIONS_LEN - (start % MAX_MOUNT_OPTIONS_LEN);
    let mut buf = Vec::new();
    buf.try_reserve_exact(MAX_MOUNT_OPTIONS_LEN)
        .map_err(|_| StarryError::NoMemory)?;
    let spare = &mut buf.spare_capacity_mut()[..MAX_MOUNT_OPTIONS_LEN];
    vm_read_slice(current, data.cast::<u8>(), &mut spare[..first_len])?;
    let mut copied = first_len;
    if copied < MAX_MOUNT_OPTIONS_LEN {
        let next_ptr = data.cast::<u8>().wrapping_add(first_len);
        if vm_read_slice(current, next_ptr, &mut spare[copied..]).is_ok() {
            copied = MAX_MOUNT_OPTIONS_LEN;
        }
    }
    // SAFETY: `vm_read_slice` initialized `spare[..copied]`.
    unsafe {
        buf.set_len(copied);
    }
    Ok(Some(buf))
}

fn parse_mount_option_string(bytes: &[u8]) -> StarryResult<&str> {
    // Match Linux path_mount(), which NUL-terminates the last byte of the page.
    let bounded = &bytes[..bytes.len().min(MAX_MOUNT_OPTIONS_LEN - 1)];
    let end = bounded
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bounded.len());
    core::str::from_utf8(&bounded[..end]).map_err(|_| StarryError::IllegalBytes)
}

pub fn sys_mount(
    current: &crate::task::UserTaskRef,
    source: *const c_char,
    target: *const c_char,
    fs_type: *const c_char,
    flags: i32,
    data: *const c_void,
) -> StarryResult<isize> {
    let source = if source.is_null() {
        String::new()
    } else {
        vm_load_string(current, source)?
    };
    let target = vm_load_string(current, target)?;
    let fs_type = if fs_type.is_null() {
        String::new()
    } else {
        vm_load_string(current, fs_type)?
    };
    let options = copy_mount_options(current, data)?;
    debug!("sys_mount <= source: {source:?}, target: {target:?}, fs_type: {fs_type:?}");

    let cred = current.as_thread().cred();
    let fs_context = crate::file::current_fs_snapshot();
    let target = fs_context.resolve_checked(target, |dir| cred.check_search(dir))?;

    let flags = if (flags as u32 & MS_MGC_MSK) == MS_MGC_VAL {
        (flags as u32 & !MS_MGC_MSK) as i32
    } else {
        flags
    };
    if flags as u32 & MS_NOUSER != 0 {
        return Err(StarryError::InvalidInput);
    }
    crate::landlock::check_mount_change(current)?;
    may_mount(&cred, fs_context.mount_namespace())?;

    let propagation = flags & PROPAGATION_FLAGS;

    if propagation.count_ones() > 1 {
        return Err(StarryError::InvalidInput);
    }

    if propagation != 0 {
        let allowed = propagation | MS_REC | MS_SILENT;
        if flags & !allowed != 0 {
            return Err(StarryError::InvalidInput);
        }

        if !target.is_root_of_mount() {
            return Err(StarryError::InvalidInput);
        }
        may_change_mount(&cred, fs_context.mount_namespace(), target.mountpoint())?;
        let propagation = match propagation {
            MS_SHARED => axfs_ng_vfs::MountPropagation::Shared,
            MS_PRIVATE => axfs_ng_vfs::MountPropagation::Private,
            MS_SLAVE => axfs_ng_vfs::MountPropagation::Slave,
            MS_UNBINDABLE => axfs_ng_vfs::MountPropagation::Unbindable,
            _ => return Err(StarryError::InvalidInput),
        };
        fs_context.mount_namespace().set_propagation(
            target.mountpoint(),
            propagation,
            flags & MS_REC != 0,
        )?;
        return Ok(0);
    }

    if (flags & MS_REMOUNT) != 0 {
        if !target.is_root_of_mount() {
            return Err(StarryError::InvalidInput);
        }
        let cgroup_options =
            if flags & MS_BIND == 0 && cgroup::node_from_location(&target).is_some() {
                let parameters = match options.as_deref() {
                    Some(bytes) => parse_mount_option_string(bytes)?,
                    None => "",
                };
                Some(CgroupMountOptions::parse_legacy_remount(parameters)?)
            } else {
                None
            };
        let mp = target.mountpoint();
        may_change_mount(&cred, fs_context.mount_namespace(), mp)?;
        let requested = remount_options(mp, flags);
        mp.check_mount_options(requested)?;
        if flags & MS_BIND == 0 {
            let owner = crate::pseudofs::mount_types::mounted_filesystem_owner(mp);
            if !cred.has_cap_in(&owner, linux_raw_sys::general::CAP_SYS_ADMIN) {
                return Err(StarryError::OperationNotPermitted);
            }
            fs_context
                .mount_namespace()
                .reconfigure_mount(mp, requested, || {
                    if flags & MS_RDONLY == 0 {
                        target.filesystem().remount_read_write()?;
                    }
                    Ok(flags & MS_RDONLY != 0 || target.filesystem().is_readonly())
                })?;
        } else {
            fs_context
                .mount_namespace()
                .update_mount_options(mp, None, |options| *options = requested)?;
        }
        if let Some(options) = cgroup_options {
            cgroup::reconfigure_mount_policy(current, &target, options.nsdelegate);
        }
        return Ok(0);
    }

    if (flags & MS_MOVE) != 0 {
        let source = fs_context.resolve_checked(source, |dir| cred.check_search(dir))?;
        may_change_mount(&cred, fs_context.mount_namespace(), source.mountpoint())?;
        source.move_mount_in(fs_context.mount_namespace(), &target)?;
        return Ok(0);
    }

    if (flags & MS_BIND) != 0 {
        let source = fs_context.resolve_checked(source, |dir| cred.check_search(dir))?;
        may_change_mount(&cred, fs_context.mount_namespace(), source.mountpoint())?;
        target.bind_mount_in(fs_context.mount_namespace(), &source, (flags & MS_REC) != 0)?;
        return Ok(0);
    }

    let filesystem = mount_types::registry()
        .find(&fs_type)
        .ok_or(StarryError::NoSuchDevice)?;
    let mut backend = filesystem.create_context()?;
    if !cred.has_cap_in(
        &backend.context_owner,
        linux_raw_sys::general::CAP_SYS_ADMIN,
    ) {
        return Err(StarryError::OperationNotPermitted);
    }
    if let Some(bytes) = options.as_deref() {
        let parameters = parse_mount_option_string(bytes)?;
        backend.configure_legacy(parameters)?;
    }
    let filesystem = backend.create(MountRequest {
        source: (!source.is_empty()).then_some(source.as_str()),
        readonly: flags & MS_RDONLY != 0,
    })?;
    mount_legacy(
        &target,
        &filesystem,
        mount_source(&source),
        flags,
        fs_context.mount_namespace(),
    )?;
    cgroup::activate_mount_policy(current, &filesystem);
    Ok(0)
}

fn mount_source(source: &str) -> &str {
    if source.is_empty() { "none" } else { source }
}

pub fn sys_umount2(
    current: &crate::task::UserTaskRef,
    target: *const c_char,
    flags: i32,
) -> crate::StarryResult<isize> {
    let target = vm_load_string(current, target)?;
    debug!("sys_umount2 <= target: {target:?}, flags: {flags:#x}");

    if (flags & !VALID_UMOUNT_FLAGS) != 0 {
        return Err(StarryError::InvalidInput);
    }

    if (flags & MNT_EXPIRE) != 0 && (flags & (MNT_FORCE | MNT_DETACH)) != 0 {
        return Err(StarryError::InvalidInput);
    }

    if target.is_empty() {
        return Err(StarryError::NotFound);
    }

    let cred = current.as_thread().cred();
    let fs_context = crate::file::current_fs_snapshot();
    let target = if (flags & UMOUNT_NOFOLLOW) != 0 {
        fs_context.resolve_no_follow_checked(target, |dir| cred.check_search(dir))?
    } else {
        fs_context.resolve_checked(target, |dir| cred.check_search(dir))?
    };
    // LOOKUP_MOUNTPOINT follows covering mounts even when the last
    // component is ".". After pivot_root(".", "."), this selects the
    // old root stacked over the caller's cwd rather than the new root.
    let target = target.resolve_mountpoint();

    may_mount(&cred, fs_context.mount_namespace())?;
    may_change_mount(&cred, fs_context.mount_namespace(), target.mountpoint())?;

    // Linux umount2 returns EINVAL for paths that are not mount points.
    if !target.is_root_of_mount() {
        return Err(StarryError::InvalidInput);
    }

    crate::landlock::check_mount_change(current)?;
    if (flags & MNT_EXPIRE) != 0 && !target.mountpoint().mark_expired() {
        return Err(StarryError::from(Errno::EAGAIN));
    }

    if (flags & MNT_DETACH) != 0 {
        target
            .mountpoint()
            .detach_in(fs_context.mount_namespace())?;
        return Ok(0);
    }

    let plan = target.mountpoint().plan_unmount_in(
        fs_context.mount_namespace(),
        axfs_ng_vfs::UnmountKind::Normal,
    )?;

    plan.check_admission()
        .map_err(axfs_ng_vfs::VfsError::from)?;

    // Flush this filesystem's closed-file cache before its own flush. An
    // unrelated filesystem's busy mapping must not reject this unmount.
    ax_fs_ng::file::sync_filesystem_cached_files(target.mountpoint().filesystem_id())?;

    target.commit_unmount(plan)?;

    Ok(0)
}

pub fn sys_pivot_root(
    current: &crate::task::UserTaskRef,
    new_root: *const c_char,
    put_old: *const c_char,
) -> crate::StarryResult<isize> {
    let new_root = vm_load_string(current, new_root)?;
    let put_old = vm_load_string(current, put_old)?;
    debug!(
        "sys_pivot_root <= new_root: {:?}, put_old: {:?}",
        new_root, put_old
    );

    let cred = current.as_thread().cred();

    let fs_context = ax_fs_ng::vfs::current_fs_context();
    let snapshot = crate::file::current_fs_snapshot();

    may_mount(&cred, snapshot.mount_namespace())?;
    may_change_mount(
        &cred,
        snapshot.mount_namespace(),
        snapshot.root_dir().mountpoint(),
    )?;

    // The caller's current root must itself be a mount point (Linux
    // EINVAL if e.g. the process chroot'd into a subdirectory).
    if !snapshot.root_dir().is_root_of_mount() {
        return Err(StarryError::InvalidInput);
    }

    // Resolve both paths before checking their VFS relationship. Linux permits
    // callers to enter new_root and use pivot_root(".", "old").
    let new_root_loc = snapshot.resolve_checked(&new_root, |dir| cred.check_search(dir))?;
    new_root_loc.check_is_dir()?;
    let put_old_loc = snapshot.resolve_checked(&put_old, |dir| cred.check_search(dir))?;
    put_old_loc.check_is_dir()?;
    crate::landlock::check_mount_change(current)?;

    if !put_old_loc.is_descendant_of(&new_root_loc) {
        return Err(StarryError::InvalidInput);
    }

    // `pivot_root` rearranges mounts rather than arbitrary directories.
    if new_root_loc.is_root()
        || !new_root_loc.is_root_of_mount()
        || new_root_loc.ptr_eq(snapshot.root_dir())
    {
        warn!(
            "sys_pivot_root: new_root {:?} is not a distinct non-global mount root",
            new_root
        );
        return Err(StarryError::InvalidInput);
    }

    // Capture the old root Location BEFORE the pivot, so that we can
    // propagate the change to every other task afterwards (Linux
    // chroot_fs_refs semantics).  We save the full Location (mountpoint +
    // dentry) rather than just the mountpoint, so that tasks chroot'd
    // into a subdirectory of the old root are not incorrectly updated.
    let mut ctx = fs_context.lock();
    ctx.check_snapshot(&snapshot)?;
    let old_root = ctx.root_dir().clone();
    let mount_namespace = ctx.mount_namespace().clone();

    // Perform pivot: swap the root mount (updates this task's FsContext).
    let new_root_loc = ctx.pivot_root(new_root_loc, put_old_loc)?;
    drop(ctx); // Release this task's lock before touching others.

    // Propagate root / cwd to all other tasks whose root_dir or current_dir
    // exactly matches the old root Location — mirroring Linux
    // chroot_fs_refs() in fs/namespace.c.
    ax_fs_ng::vfs::FsContext::propagate_pivot_root(&mount_namespace, &old_root, &new_root_loc);

    Ok(0)
}
