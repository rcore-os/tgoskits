use alloc::{borrow::Cow, boxed::Box, string::String, sync::Arc};
use core::ffi::{c_char, c_void};

use axfs_ng_vfs::{
    AtimePolicy, DetachedMount, Filesystem, Location, MountConfigContext, MountFlags, MountOptions,
    MountParameter, MountReconfiguration, MountRequest, Mountpoint,
};
use axpoll::{IoEvents, Pollable};
use linux_raw_sys::general::{
    AT_EMPTY_PATH, AT_NO_AUTOMOUNT, AT_RECURSIVE, AT_SYMLINK_NOFOLLOW, FSMOUNT_CLOEXEC,
    FSOPEN_CLOEXEC, FSPICK_CLOEXEC, FSPICK_EMPTY_PATH, FSPICK_NO_AUTOMOUNT,
    FSPICK_SYMLINK_NOFOLLOW, MOUNT_ATTR__ATIME, MOUNT_ATTR_NOATIME, MOUNT_ATTR_NODEV,
    MOUNT_ATTR_NOEXEC, MOUNT_ATTR_NOSUID, MOUNT_ATTR_NOSYMFOLLOW, MOUNT_ATTR_RDONLY,
    MOUNT_ATTR_STRICTATIME, MOVE_MOUNT_F_EMPTY_PATH, O_PATH, OPEN_TREE_CLOEXEC, OPEN_TREE_CLONE,
    fsconfig_command,
};

use crate::{
    Errno, StarryError, StarryResult,
    file::{
        Directory, File, FileLike, StatfsIdentity, add_file_like, get_file_like, resolve_at_checked,
    },
    mm::{VmPtr, vm_load_string},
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

fn legacy_remount_options(previous: MountOptions, flags: i32) -> MountOptions {
    let mut requested = legacy_mount_options(flags, flags & MS_RDONLY != 0);
    if flags & LEGACY_ATIME_FLAGS == 0 {
        requested.atime = previous.atime;
    }
    requested
}

fn remount_legacy(mount: &Mountpoint, flags: i32) {
    mount.update_mount_options(|options| *options = legacy_remount_options(*options, flags));
}

fn update_mount_restrictions(
    current: &crate::task::UserTaskRef,
    target: &Location,
    update: impl Fn(MountOptions) -> MountOptions,
) -> StarryResult<()> {
    let sysfs = target.filesystem().name() == "sysfs";
    with_sysfs_visibility(current, target.filesystem().name(), |context| {
        if let Some(context) = context
            && target.mountpoint().location().is_some()
            && !context
                .mount_namespace()
                .contains_mountpoint(target.mountpoint())
        {
            return Err(StarryError::OperationNotPermitted);
        }
        target.mountpoint().try_update_mount_options(|previous| {
            let requested = update(*previous);
            if sysfs && !target.mountpoint().permits_inherited_options(requested) {
                return Err(axfs_ng_vfs::VfsError::OperationNotPermitted);
            }
            *previous = requested;
            Ok(())
        })?;
        Ok(())
    })
}

/// Validate the mount namespace owner and use the same FS context throughout publication.
fn with_sysfs_visibility<T>(
    current: &crate::task::UserTaskRef,
    fstype: &str,
    run: impl FnOnce(Option<&ax_fs_ng::FsContext>) -> StarryResult<T>,
) -> StarryResult<T> {
    if fstype != "sysfs" {
        return run(None);
    }
    let thread = current.as_thread();
    let caller = thread.proc_data.namespace_snapshot();
    if caller.in_initial_user_ns() {
        return run(None);
    }
    let context = thread
        .fs_context()
        .ok_or(StarryError::OperationNotPermitted)?;
    let context = context.lock();
    let owner = context
        .mount_namespace()
        .owner()
        .and_then(|owner| {
            owner
                .downcast::<crate::sync::RawSpinLock<crate::namespace::UserNamespace>>()
                .ok()
        })
        .ok_or(StarryError::OperationNotPermitted)?;
    let cred = thread.cred();
    if !crate::namespace::UserNamespace::permits_capability(
        cred.euid,
        cred.has_cap_sys_admin(),
        &caller.user_ns,
        &owner,
    ) {
        return Err(StarryError::OperationNotPermitted);
    }
    run(Some(&context))
}

fn inherited_sysfs_cover(target: &Location) -> bool {
    let mount = target.mountpoint();
    mount.is_locked_cover()
        && (target.filesystem().name() == "sysfs"
            || mount
                .location()
                .is_some_and(|covered| covered.filesystem().name() == "sysfs"))
}

fn mount_legacy(
    current: &crate::task::UserTaskRef,
    target: &Location,
    fs: &Filesystem,
    source: &str,
    flags: i32,
) -> StarryResult<Arc<Mountpoint>> {
    let options = legacy_mount_options(flags, flags & MS_RDONLY != 0);
    with_sysfs_visibility(current, fs.name(), |context| match context {
        Some(context) => Ok(target.mount_from_visible_source(
            fs,
            source,
            options,
            context.mount_namespace(),
            context.root_dir(),
        )?),
        None => Ok(target.mount_with_options(fs, source, options)?),
    })
}

enum MountPhase {
    Configuring {
        backend: Box<dyn MountConfigContext>,
        source: Option<String>,
        readonly: bool,
    },
    AwaitingMount {
        filesystem: Filesystem,
        source: Option<String>,
    },
    Reconfiguring(Remount),
    Failed,
}

struct Remount {
    root: Location,
    readonly: Option<bool>,
    options: Option<Box<dyn MountReconfiguration>>,
}

impl Remount {
    fn new(root: Location) -> Self {
        let options = ax_fs_ng::filesystem_domain()
            .filesystem_types()
            .find(root.filesystem().name())
            .and_then(|ty| ty.reconfigure_context());
        Self {
            root,
            readonly: None,
            options,
        }
    }

    fn configure_backend(&mut self, parameter: MountParameter<'_>) -> StarryResult<()> {
        self.options
            .as_mut()
            .ok_or(StarryError::InvalidInput)?
            .configure(parameter)?;
        Ok(())
    }

    fn apply(
        &mut self,
        current: &crate::task::UserTaskRef,
        mount_flags: Option<i32>,
    ) -> StarryResult<()> {
        crate::pseudofs::check_superblock_admin(current, &self.root)?;
        if let Some(flags) = mount_flags
            && self.root.filesystem().name() == "sysfs"
            && !self
                .root
                .mountpoint()
                .permits_inherited_options(legacy_remount_options(
                    self.root.mountpoint().mount_options(),
                    flags,
                ))
        {
            return Err(StarryError::OperationNotPermitted);
        }
        self.root
            .mountpoint()
            .reconfigure_filesystem(self.readonly.take(), || {
                if let Some(options) = &mut self.options {
                    options.apply(&self.root)?;
                }
                if let Some(flags) = mount_flags {
                    remount_legacy(self.root.mountpoint(), flags);
                }
                Ok(())
            })?;
        Ok(())
    }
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
            Self::Reconfiguring(remount) => match parameter {
                MountParameter::Flag("ro") => remount.readonly = Some(true),
                MountParameter::Flag("rw") => remount.readonly = Some(false),
                parameter => remount.configure_backend(parameter)?,
            },
            _ => return Err(StarryError::ResourceBusy),
        }
        Ok(())
    }

    fn create(&mut self, current: &crate::task::UserTaskRef) -> StarryResult<()> {
        let Self::Configuring { backend, .. } = self else {
            return Err(StarryError::ResourceBusy);
        };
        // An authority failure leaves the context in the parameter phase.
        check_create_authority(current, backend.as_ref())?;
        let Self::Configuring {
            backend,
            source,
            readonly,
        } = core::mem::replace(self, Self::Failed)
        else {
            unreachable!("configuration phase checked before consuming its backend");
        };
        *self = Self::AwaitingMount {
            filesystem: backend.create(MountRequest {
                source: source.as_deref(),
                readonly,
            })?,
            source,
        };
        Ok(())
    }

    fn reconfigure(&mut self, current: &crate::task::UserTaskRef) -> StarryResult<()> {
        let Self::Reconfiguring(remount) = self else {
            return Err(StarryError::ResourceBusy);
        };
        let result = remount.apply(current, None);
        if result.is_err() {
            *self = Self::Failed;
        }
        result
    }
}

fn check_create_authority(
    current: &crate::task::UserTaskRef,
    backend: &dyn MountConfigContext,
) -> StarryResult<()> {
    let thread = current.as_thread();
    if (thread.cred().has_cap_sys_admin()
        && thread.proc_data.namespace_snapshot().in_initial_user_ns())
        || backend.permits_delegated_create()
    {
        Ok(())
    } else {
        Err(StarryError::OperationNotPermitted)
    }
}

struct MountContext(Mutex<MountPhase>);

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

impl Pollable for MountContext {
    fn poll(&self) -> IoEvents {
        IoEvents::empty()
    }

    unsafe fn register_shared(
        &self,
        _sink: &mut dyn axpoll::SharedRegistrationSink,
        _events: IoEvents,
    ) {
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
    if !current.as_thread().cred().has_cap_sys_admin() {
        return Err(crate::StarryError::OperationNotPermitted);
    }

    let name = vm_load_string(current, fs_name)?;
    let filesystem = ax_fs_ng::filesystem_domain()
        .filesystem_types()
        .find(&name)
        .ok_or(StarryError::NoSuchDevice)?;
    MountContext(Mutex::new(MountPhase::Configuring {
        backend: filesystem.create_context()?,
        source: None,
        readonly: false,
    }))
    .add_to_fd_table(flags & FSOPEN_CLOEXEC != 0)
    .map(|fd| fd as isize)
}

pub fn sys_fspick(
    current: &crate::task::UserTaskRef,
    dirfd: i32,
    path: *const c_char,
    flags: u32,
) -> StarryResult<isize> {
    let credentials = current.as_thread().cred();
    if !credentials.has_cap_sys_admin() {
        return Err(StarryError::OperationNotPermitted);
    }
    if flags & !(FSPICK_CLOEXEC | FSPICK_SYMLINK_NOFOLLOW | FSPICK_NO_AUTOMOUNT | FSPICK_EMPTY_PATH)
        != 0
    {
        return Err(StarryError::InvalidInput);
    }
    let mut at_flags = 0;
    if flags & FSPICK_SYMLINK_NOFOLLOW != 0 {
        at_flags |= AT_SYMLINK_NOFOLLOW;
    }
    if flags & FSPICK_EMPTY_PATH != 0 {
        at_flags |= AT_EMPTY_PATH;
    }
    let path = vm_load_string(current, path)?;
    let root = resolve_mount_path(dirfd, &path, at_flags, &credentials)?;
    if !root.is_root_of_mount() {
        return Err(StarryError::InvalidInput);
    }
    MountContext(Mutex::new(MountPhase::Reconfiguring(Remount::new(root))))
        .add_to_fd_table(flags & FSPICK_CLOEXEC != 0)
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
    if fs_fd < 0 {
        return Err(StarryError::InvalidInput);
    }
    // Copy parameters before taking the configuration lock.
    match command {
        command if command == fsconfig_command::FSCONFIG_SET_STRING as u32 => {
            if key.is_null() || value.is_null() || aux != 0 {
                return Err(StarryError::InvalidInput);
            }
            let context = MountContext::from_fd(fs_fd)?;
            let key = vm_load_string(current, key)?;
            let value = vm_load_string(current, value.cast())?;
            context.0.lock().configure(MountParameter::Value {
                key: &key,
                value: &value,
            })
        }
        command if command == fsconfig_command::FSCONFIG_SET_FLAG as u32 => {
            if key.is_null() || !value.is_null() || aux != 0 {
                return Err(StarryError::InvalidInput);
            }
            let context = MountContext::from_fd(fs_fd)?;
            let key = vm_load_string(current, key)?;
            context.0.lock().configure(MountParameter::Flag(&key))
        }
        command
            if command == fsconfig_command::FSCONFIG_CMD_CREATE as u32
                || command == fsconfig_command::FSCONFIG_CMD_RECONFIGURE as u32 =>
        {
            if !key.is_null() || !value.is_null() || aux != 0 {
                return Err(StarryError::InvalidInput);
            }
            let context = MountContext::from_fd(fs_fd)?;
            let mut phase = context.0.lock();
            if command == fsconfig_command::FSCONFIG_CMD_CREATE as u32 {
                phase.create(current)
            } else {
                phase.reconfigure(current)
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
    if !current.as_thread().cred().has_cap_sys_admin() {
        return Err(crate::StarryError::OperationNotPermitted);
    }

    let context = MountContext::from_fd(fs_fd)?;
    let mut phase = context.0.lock();
    let (filesystem, source) = match &*phase {
        MountPhase::AwaitingMount { filesystem, source } => (filesystem, source),
        MountPhase::Reconfiguring(_) => return Err(StarryError::ResourceBusy),
        _ => return Err(StarryError::InvalidInput),
    };
    let options = MountOptions {
        flags: attribute_restrictions(mount_attributes),
        atime: AtimePolicy::Relative,
    };
    let mount = DetachedMount::new(filesystem, source.as_deref().unwrap_or("none"), options);
    with_sysfs_visibility(current, filesystem.name(), |context| {
        if let Some(context) = context {
            mount.require_visible_source(context.mount_namespace(), context.root_dir())?;
        }
        Ok(())
    })?;
    let root = mount.root_location();
    let fd = Directory::new_detached_mount(mount, O_PATH)?
        .add_to_fd_table(flags & FSMOUNT_CLOEXEC != 0)?;
    *phase = MountPhase::Reconfiguring(Remount::new(root));
    Ok(fd as isize)
}

fn resolve_mount_path(
    dirfd: i32,
    path: &str,
    at_flags: u32,
    credentials: &crate::task::Cred,
) -> StarryResult<Location> {
    let policy = super::PosixCredPolicy(credentials);
    resolve_at_checked(dirfd, Some(path), at_flags, |directory| {
        ax_fs_ng::FsContext::check_permission(
            directory,
            &policy,
            axfs_ng_vfs::NodePermission::OTHER_EXEC,
        )
    })?
    .into_file()
    .ok_or(StarryError::InvalidInput)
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
    if clone && !credentials.has_cap_sys_admin() {
        return Err(StarryError::OperationNotPermitted);
    }
    let path = vm_load_string(current, path)?;
    let location = resolve_mount_path(dirfd, &path, flags, &credentials)?;
    let is_dir = location.is_dir();
    let detached = clone
        .then(|| location.clone_detached_mount(recursive))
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
    if !current.as_thread().cred().has_cap_sys_admin() {
        return Err(crate::StarryError::OperationNotPermitted);
    }

    let source = get_file_like(from_dirfd)?;
    let mount = source
        .downcast_ref::<Directory>()
        .and_then(Directory::detached_mount)
        .or_else(|| source.downcast_ref::<File>().and_then(File::detached_mount))
        .ok_or(StarryError::InvalidInput)?;
    let path = vm_load_string(current, to_path)?;
    let fs_context = ax_fs_ng::vfs::current_fs_context();
    let target = if path.starts_with('/') {
        fs_context.lock().resolve(&path)?
    } else {
        crate::file::with_fs(to_dirfd, |fs| Ok(fs.resolve(&path)?))?
    };
    mount.attach(&target)?;
    Ok(0)
}

/// Apply the Linux VFS attributes currently required by util-linux mounts.
///
/// The supported boundary is an existing mount root referenced by a directory
/// fd and an empty path. Mount propagation, idmapped mounts, recursive changes,
/// and setting `MOUNT_ATTR_NOSYMFOLLOW` remain explicit `EINVAL` paths.
pub fn sys_mount_setattr(
    current: &crate::task::UserTaskRef,
    dirfd: i32,
    path: *const c_char,
    flags: u32,
    attributes: *const MountAttr,
    size: usize,
) -> StarryResult<isize> {
    if size != MOUNT_ATTR_SIZE_VER0 || flags != AT_EMPTY_PATH {
        return Err(StarryError::InvalidInput);
    }
    if !current.as_thread().cred().has_cap_sys_admin() {
        return Err(crate::StarryError::OperationNotPermitted);
    }
    if !vm_load_string(current, path)?.is_empty() {
        return Err(crate::StarryError::InvalidInput);
    }

    let attributes = attributes.vm_read(current)?;
    let update = parse_mount_attributes(&attributes)?;

    let location = crate::file::resolve_fd(dirfd)?
        .into_file()
        .ok_or(StarryError::InvalidInput)?;
    if !location.is_root_of_mount() {
        return Err(StarryError::InvalidInput);
    }
    update_mount_restrictions(current, &location, |previous| update.apply(previous))?;
    Ok(0)
}

struct MountAttributeUpdate {
    set: MountFlags,
    clear: MountFlags,
    atime: Option<AtimePolicy>,
}

fn parse_mount_attributes(attributes: &MountAttr) -> StarryResult<MountAttributeUpdate> {
    // No Starry mount sets NOSYMFOLLOW. Clearing it preserves normal symlink lookup.
    let clearable = SUPPORTED_MOUNT_SETATTR_ATTRIBUTES | u64::from(MOUNT_ATTR_NOSYMFOLLOW);
    if attributes.propagation != 0
        || attributes.userns_fd != 0
        || attributes.attr_set & !SUPPORTED_MOUNT_SETATTR_ATTRIBUTES != 0
        || attributes.attr_clr & !clearable != 0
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
    fn apply(&self, mut options: MountOptions) -> MountOptions {
        options.flags.remove(self.clear);
        options.flags.insert(self.set);
        if let Some(atime) = self.atime {
            options.atime = atime;
        }
        options
    }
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
    debug!("sys_mount <= source: {source:?}, target: {target:?}, fs_type: {fs_type:?}");

    if !current.as_thread().cred().has_cap_sys_admin() {
        return Err(crate::StarryError::OperationNotPermitted);
    }

    let fs_context = ax_fs_ng::vfs::current_fs_context();
    let propagation = flags & PROPAGATION_FLAGS;

    if propagation.count_ones() > 1 {
        return Err(StarryError::InvalidInput);
    }

    if propagation != 0 {
        let allowed = propagation | MS_REC | MS_SILENT;
        if flags & !allowed != 0 {
            return Err(StarryError::InvalidInput);
        }

        let target = ax_fs_ng::vfs::current_fs_context().lock().resolve(target)?;
        if !target.is_root_of_mount() {
            return Err(StarryError::InvalidInput);
        }
        let mountpoint = target.mountpoint().clone();
        if (flags & MS_REC) != 0 {
            match propagation {
                MS_SHARED => mountpoint.set_shared_recursive(),
                MS_PRIVATE => mountpoint.set_private_recursive(),
                MS_SLAVE => mountpoint.set_slave_recursive(),
                MS_UNBINDABLE => mountpoint.set_unbindable_recursive(),
                _ => {}
            }
        } else {
            match propagation {
                MS_SHARED => mountpoint.set_shared(),
                MS_PRIVATE => mountpoint.set_private(),
                MS_SLAVE => mountpoint.set_slave(),
                MS_UNBINDABLE => mountpoint.set_unbindable(),
                _ => {}
            }
        }
        return Ok(0);
    }

    if (flags & MS_REMOUNT) != 0 {
        let target = ax_fs_ng::vfs::current_fs_context().lock().resolve(target)?;
        if !target.is_root_of_mount() {
            return Err(StarryError::InvalidInput);
        }
        if flags & MS_BIND == 0 {
            let mut remount = Remount::new(target.clone());
            remount.readonly = Some(flags & MS_RDONLY != 0);
            if !data.is_null() {
                let options = vm_load_string(current, data.cast())?;
                for option in options.split(',').filter(|option| !option.is_empty()) {
                    remount.configure_backend(MountParameter::from_legacy(option))?;
                }
            }
            remount.apply(current, Some(flags))?;
        } else {
            update_mount_restrictions(current, &target, |previous| {
                legacy_remount_options(previous, flags)
            })?;
        }
        return Ok(0);
    }

    if (flags & MS_MOVE) != 0 {
        let ctx = fs_context.lock();
        let source = ctx.resolve(source)?;
        let target = ctx.resolve(target)?;
        if inherited_sysfs_cover(&source) {
            return Err(StarryError::InvalidInput);
        }
        source.move_mount(&target)?;
        drop(ctx);
        return Ok(0);
    }

    if (flags & MS_BIND) != 0 {
        let ctx = fs_context.lock();
        let source = ctx.resolve(source)?;
        let target = ctx.resolve(target)?;
        target.bind_mount(&source, (flags & MS_REC) != 0)?;
        drop(ctx);
        return Ok(0);
    }

    let filesystem = ax_fs_ng::filesystem_domain()
        .filesystem_types()
        .find(&fs_type)
        .ok_or(StarryError::NoSuchDevice)?;
    let target = fs_context.lock().resolve(target)?;
    let mut backend = filesystem.create_context()?;
    if !data.is_null() {
        let parameters = vm_load_string(current, data.cast())?;
        backend.configure_legacy(&parameters)?;
    }
    check_create_authority(current, backend.as_ref())?;
    let filesystem = backend.create(MountRequest {
        source: (!source.is_empty()).then_some(source.as_str()),
        readonly: flags & MS_RDONLY != 0,
    })?;
    mount_legacy(current, &target, &filesystem, mount_source(&source), flags)?;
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

    let fs_context = ax_fs_ng::vfs::current_fs_context();
    let target = if (flags & UMOUNT_NOFOLLOW) != 0 {
        fs_context.lock().resolve_no_follow(target)?
    } else {
        fs_context.lock().resolve(target)?
    };
    // LOOKUP_MOUNTPOINT follows covering mounts even when the last
    // component is ".". After pivot_root(".", "."), this selects the
    // old root stacked over the caller's cwd rather than the new root.
    let target = target.resolve_mountpoint();

    if !current.as_thread().cred().has_cap_sys_admin() {
        return Err(crate::StarryError::OperationNotPermitted);
    }

    // Linux umount2 returns EINVAL for paths that are not mount points.
    if !target.is_root_of_mount() || inherited_sysfs_cover(&target) {
        return Err(StarryError::InvalidInput);
    }

    if (flags & MNT_EXPIRE) != 0 && !target.mountpoint().mark_expired() {
        return Err(StarryError::from(Errno::EAGAIN));
    }

    if (flags & MNT_DETACH) != 0 {
        target.detach_mount()?;
        return Ok(0);
    }

    let plan = target
        .mountpoint()
        .plan_unmount(axfs_ng_vfs::UnmountKind::Normal)?;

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

    if !current.as_thread().cred().has_cap_sys_admin() {
        return Err(crate::StarryError::OperationNotPermitted);
    }

    let fs_context = ax_fs_ng::vfs::current_fs_context();
    let mut ctx = fs_context.lock();

    // The caller's current root must itself be a mount point (Linux
    // EINVAL if e.g. the process chroot'd into a subdirectory).
    if !ctx.root_dir().is_root_of_mount() {
        return Err(StarryError::InvalidInput);
    }

    // Resolve both paths before checking their VFS relationship. Linux permits
    // callers to enter new_root and use pivot_root(".", "old").
    let new_root_loc = ctx.resolve(&new_root)?;
    new_root_loc.check_is_dir()?;
    let put_old_loc = ctx.resolve(&put_old)?;
    put_old_loc.check_is_dir()?;

    if !put_old_loc.is_descendant_of(&new_root_loc) {
        return Err(StarryError::InvalidInput);
    }

    // `pivot_root` rearranges mounts rather than arbitrary directories.
    if new_root_loc.is_root()
        || !new_root_loc.is_root_of_mount()
        || new_root_loc.ptr_eq(ctx.root_dir())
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
