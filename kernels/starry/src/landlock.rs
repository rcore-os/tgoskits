//! Experimental Landlock file-open and execution rights.
//!
//! Scope of an installed filesystem domain:
//! - Mount topology changes (`mount`, `umount2`, `move_mount`, `pivot_root`) are
//!   denied with `EPERM` for any thread restricted by a filesystem domain
//!   (including privileged threads), matching Linux Landlock's `hook_sb_mount`
//!   and topology restrictions.
//!
//! Intentional transitional differences from full Linux Landlock:
//! - Only `EXECUTE | WRITE_FILE | READ_FILE | READ_DIR` are supported so far;
//!   `LANDLOCK_CREATE_RULESET_VERSION` returns `EOPNOTSUPP` to avoid claiming a
//!   complete Linux ABI version while still allowing callers to test this subset.

use alloc::{borrow::Cow, sync::Arc, vec::Vec};

use ax_memory_addr::PAGE_SIZE_4K;
use axfs_ng_vfs::{Location, OpenAccess, VfsError, VfsResult};
use axpoll::{IoEvents, Query, Readiness};
use linux_raw_sys::general::{CAP_SYS_ADMIN, O_RDWR};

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
        let mut active = [(self, 0u64); MAX_LAYERS as usize];
        let active_count = self.collect_active_layers(access, &mut active);
        if active_count == 0 {
            return Ok(());
        }

        let mut unsatisfied = active_count;
        let _namespace = target.mountpoint().domain().read_namespace();
        let mut location = target.clone();
        loop {
            let key = InodeKey::for_location(&location);
            for (domain, remaining) in &mut active[..active_count] {
                if *remaining == 0 {
                    continue;
                }
                *remaining &= !domain.allowed_for_key(key);
                if *remaining == 0 {
                    unsatisfied -= 1;
                    if unsatisfied == 0 {
                        return Ok(());
                    }
                }
            }
            location = location.parent().ok_or(VfsError::PermissionDenied)?;
        }
    }

    fn collect_active_layers<'a>(
        &'a self,
        access: u64,
        out: &mut [(&'a Domain, u64); MAX_LAYERS as usize],
    ) -> usize {
        let mut count = 0;
        let mut layer = Some(self);
        while let Some(domain) = layer {
            let required = domain.handled & access;
            if required != 0 {
                debug_assert!(count < out.len());
                out[count] = (domain, required);
                count += 1;
            }
            layer = domain.parent.as_deref();
        }
        count
    }

    fn allowed_for_key(&self, key: InodeKey) -> u64 {
        self.rules
            .binary_search_by_key(&key, |rule| rule.key)
            .map_or(0, |index| self.rules[index].allowed)
    }
}

pub(crate) fn check_open(loc: &Location, access: OpenAccess, _truncate: bool) -> VfsResult<()> {
    let current = crate::task::try_current_user_task()
        .map_err(|_| VfsError::BadState)?
        .ok_or(VfsError::BadState)?;
    let Some(domain) = current.as_thread().landlock_domain() else {
        return Ok(());
    };
    let mut rights = 0;
    if access.contains(OpenAccess::READ) {
        rights |= if loc.is_dir() { READ_DIR } else { READ_FILE };
    }
    if access.contains(OpenAccess::WRITE) {
        rights |= WRITE_FILE;
    }
    domain.check(loc, rights)
}

pub(crate) fn check_reparent(
    source_dir: Option<&Location>,
    destination_dir: &Location,
) -> VfsResult<()> {
    let current = crate::task::try_current_user_task().map_err(|_| VfsError::BadState)?;
    if current.is_some_and(|task| task.as_thread().landlock_domain().is_some())
        && !source_dir.is_some_and(|src| src.ptr_eq(destination_dir))
    {
        return Err(VfsError::CrossesDevices);
    }
    Ok(())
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

impl Readiness for Ruleset {
    fn poll_ready(&self, _q: &mut Query<'_>) -> IoEvents {
        // Linux ruleset_fops has no poll method, so vfs_poll uses DEFAULT_POLLMASK.
        IoEvents::IN | IoEvents::OUT | IoEvents::RDNORM | IoEvents::WRNORM
    }
}

impl FileLike for Ruleset {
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
    get_file_like(fd)?
        .downcast_arc::<Ruleset>()
        .map_err(|_| Errno::EBADFD.into())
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
    if flags != 0 {
        return Err(StarryError::InvalidInput);
    }
    let set = ruleset_fd(fd)?;
    if kind != PATH_BENEATH {
        return Err(StarryError::InvalidInput);
    }
    let PathBeneath { allowed, parent_fd } = attr.vm_read(current)?;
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
    let thread = current.as_thread();
    if !thread.no_new_privs() && !thread.cred().has_local_cap(CAP_SYS_ADMIN) {
        return Err(StarryError::OperationNotPermitted);
    }
    if flags != 0 {
        return Err(StarryError::InvalidInput);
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
    rules.sort_unstable_by_key(|rule| rule.key);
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
