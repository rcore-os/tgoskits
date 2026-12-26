//! Experimental Landlock file-open and execution rights. Unsupported rights
//! and ABI version queries fail explicitly until a complete ABI is implemented.

use alloc::{borrow::Cow, sync::Arc, vec::Vec};

use ax_fs_ng::vfs::FileFlags;
use ax_memory_addr::PAGE_SIZE_4K;
use axfs_ng_vfs::{Location, VfsError, VfsResult};
use axpoll::{IoEvents, Pollable};
use linux_raw_sys::general::{O_PATH, O_RDWR};

use crate::{
    Errno, StarryError, StarryResult,
    file::{FileLike, InodeKey, ResolveAtResult, add_file_like, get_file_like, resolve_fd},
    mm::{VmPtr, vm_load},
    sync::Mutex,
    task::UserTaskRef,
};

const EXECUTE: u64 = 1;
const WRITE_FILE: u64 = 2;
const READ_FILE: u64 = 4;
const READ_DIR: u64 = 8;
const SUPPORTED: u64 = EXECUTE | WRITE_FILE | READ_FILE | READ_DIR;
const MAX_LAYERS: u8 = 16;
const VERSION: u32 = 1;
const PATH_BENEATH: u32 = 1;

#[derive(Clone)]
struct Rule {
    // Keep the filesystem and inode alive even after the originating fd closes.
    _anchor: Location,
    key: InodeKey,
    allowed: u64,
}

struct Ruleset {
    handled: u64,
    rules: Mutex<Vec<Rule>>,
}

/// Immutable policy installed on one thread and inherited by its children.
pub(crate) struct Domain {
    parent: Option<Arc<Domain>>,
    depth: u8,
    handled: u64,
    rules: Vec<Rule>,
}

impl Domain {
    fn check(&self, target: &Location, access: u64) -> VfsResult<()> {
        let _namespace = target.mountpoint().domain().read_namespace();
        let mut layer = Some(self);
        while let Some(domain) = layer {
            let required = domain.handled & access;
            if required != 0 {
                let mut location = target.clone();
                loop {
                    let key = InodeKey::for_location(&location);
                    if domain
                        .rules
                        .iter()
                        .any(|rule| rule.key == key && rule.allowed & required == required)
                    {
                        break;
                    }
                    location = location.parent().ok_or(VfsError::PermissionDenied)?;
                }
            }
            layer = domain.parent.as_deref();
        }
        Ok(())
    }
}

pub(crate) fn check_open(loc: &Location, flags: FileFlags) -> VfsResult<()> {
    let current = crate::task::try_current_user_task()
        .map_err(|_| VfsError::BadState)?
        .ok_or(VfsError::BadState)?;
    let Some(domain) = current.as_thread().landlock_domain() else {
        return Ok(());
    };
    let mut access = 0;
    if flags.contains(FileFlags::READ) {
        access |= if loc.is_dir() { READ_DIR } else { READ_FILE };
    }
    if flags.contains(FileFlags::WRITE) {
        access |= WRITE_FILE;
    }
    domain.check(loc, access)
}

pub(crate) fn check_execute(loc: &Location) -> StarryResult<()> {
    if let Some(task) = crate::task::try_current_user_task()?
        && let Some(domain) = task.as_thread().landlock_domain()
    {
        domain.check(loc, EXECUTE | READ_FILE)?;
    }
    Ok(())
}

/// Mount topology changes could expose objects beneath an authorized directory.
pub(crate) fn check_mount_change(current: &UserTaskRef) -> StarryResult<()> {
    if current.as_thread().landlock_domain().is_some() {
        return Err(StarryError::OperationNotPermitted);
    }
    Ok(())
}

impl Pollable for Ruleset {
    fn poll(&self) -> IoEvents {
        IoEvents::IN | IoEvents::OUT
    }

    unsafe fn register_shared(&self, _: &mut dyn axpoll::SharedRegistrationSink, _: IoEvents) {
        // Anonymous ruleset descriptors have no changing readiness state.
    }
}

impl FileLike for Ruleset {
    fn supports_epoll(&self) -> bool {
        false
    }

    fn validate_write_access(&self) -> StarryResult {
        Err(StarryError::InvalidInput)
    }

    fn open_flags(&self) -> u32 {
        O_RDWR
    }

    fn path(&self) -> Cow<'_, str> {
        "anon_inode:[landlock-ruleset]".into()
    }
}

fn ruleset_fd(fd: i32) -> StarryResult<Arc<Ruleset>> {
    let file = get_file_like(fd)?;
    let open_flags = file.open_flags();
    let ruleset = file.downcast_arc::<Ruleset>().map_err(|_| Errno::EBADFD)?;
    if open_flags & O_PATH != 0 {
        return Err(StarryError::OperationNotPermitted);
    }
    Ok(ruleset)
}

pub(crate) fn create(
    current: &UserTaskRef,
    attr: *const u8,
    size: usize,
    flags: u32,
) -> StarryResult<isize> {
    if flags == VERSION && attr.is_null() && size == 0 {
        // No positive Linux ABI version describes this incomplete permission set.
        return Err(Errno::EOPNOTSUPP.into());
    }
    if flags != 0 {
        return Err(StarryError::InvalidInput);
    }
    if attr.is_null() {
        return Err(StarryError::BadAddress);
    }
    if size < 8 {
        return Err(StarryError::InvalidInput);
    }
    if size > PAGE_SIZE_4K {
        return Err(StarryError::ArgumentListTooLong);
    }
    if size > 8
        && vm_load(current, attr.wrapping_add(8), size - 8)?
            .iter()
            .any(|&byte| byte != 0)
    {
        return Err(StarryError::ArgumentListTooLong);
    }
    let attr = vm_load(current, attr, 8)?;
    let handled = u64::from_ne_bytes([
        attr[0], attr[1], attr[2], attr[3], attr[4], attr[5], attr[6], attr[7],
    ]);
    if handled == 0 {
        return Err(Errno::ENOMSG.into());
    }
    if handled & !SUPPORTED != 0 {
        return Err(StarryError::InvalidInput);
    }
    let file = Arc::try_new(Ruleset {
        handled,
        rules: Mutex::new(Vec::new()),
    })
    .map_err(|_| StarryError::NoMemory)?;
    Ok(add_file_like(file, true)? as isize)
}

#[repr(C, packed)]
#[derive(Clone, Copy, bytemuck::AnyBitPattern)]
pub(crate) struct PathBeneath {
    allowed: u64,
    parent_fd: i32,
}

pub(crate) fn add(
    current: &UserTaskRef,
    fd: i32,
    kind: u32,
    attr: *const PathBeneath,
    flags: u32,
) -> StarryResult<isize> {
    if flags != 0 || kind != PATH_BENEATH {
        return Err(StarryError::InvalidInput);
    }
    let PathBeneath { allowed, parent_fd } = attr.vm_read(current)?;
    let set = ruleset_fd(fd)?;
    if allowed == 0 {
        return Err(Errno::ENOMSG.into());
    }
    if allowed & !set.handled != 0 {
        return Err(StarryError::InvalidInput);
    }
    let ResolveAtResult::File(anchor) = resolve_fd(parent_fd)? else {
        return Err(Errno::EBADFD.into());
    };
    if !anchor.is_dir() && allowed & READ_DIR != 0 {
        return Err(StarryError::InvalidInput);
    }
    let key = InodeKey::for_location(&anchor);
    let mut rules = set.rules.lock();
    if let Some(existing) = rules.iter_mut().find(|r| r.key == key) {
        existing.allowed |= allowed;
    } else {
        rules.try_reserve(1).map_err(|_| StarryError::NoMemory)?;
        rules.push(Rule {
            _anchor: anchor,
            key,
            allowed,
        });
    }
    Ok(0)
}

pub(crate) fn restrict(current: &UserTaskRef, fd: i32, flags: u32) -> StarryResult<isize> {
    if flags != 0 {
        return Err(StarryError::InvalidInput);
    }
    let thread = current.as_thread();
    if !thread.no_new_privs() && !thread.cred().has_cap_sys_admin() {
        return Err(StarryError::OperationNotPermitted);
    }
    let set = ruleset_fd(fd)?;
    let parent = thread.landlock_domain();
    let depth = parent.as_ref().map_or(1, |domain| domain.depth + 1);
    if depth > MAX_LAYERS {
        return Err(StarryError::ArgumentListTooLong);
    }
    let mut rules = Vec::new();
    {
        let source = set.rules.lock();
        rules
            .try_reserve_exact(source.len())
            .map_err(|_| StarryError::NoMemory)?;
        rules.extend_from_slice(&source);
    }
    let domain = Arc::try_new(Domain {
        parent,
        depth,
        handled: set.handled,
        rules,
    })
    .map_err(|_| StarryError::NoMemory)?;
    thread.install_landlock_domain(domain);
    Ok(0)
}
