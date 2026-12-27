mod id_map;

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

pub(crate) use id_map::{IdMapExtent, UserIdMap};

use crate::{StarryError, StarryResult, sync::RawSpinLock};

pub(crate) type UserNamespaceRef = Arc<RawSpinLock<UserNamespace>>;

/// Evaluate authority in a specific namespace without nesting namespace locks.
pub(crate) fn namespace_capable(
    credentials: &crate::task::Cred,
    target: &UserNamespaceRef,
    capability: u32,
) -> bool {
    let subject = credentials.user_namespace();
    let subject_level = subject.lock_irqsave().level();
    let mut cursor = target.clone();
    loop {
        if Arc::ptr_eq(&cursor, subject) {
            return credentials.has_local_cap(capability);
        }
        let (level, parent, owner) = {
            let namespace = cursor.lock_irqsave();
            (
                namespace.level,
                namespace.parent.clone(),
                namespace.owner_uid,
            )
        };
        if level <= subject_level {
            return false;
        }
        let Some(parent) = parent else {
            return false;
        };
        if Arc::ptr_eq(&parent, subject) && owner == credentials.euid {
            return true;
        }
        cursor = parent;
    }
}

/// The initial root user namespace, shared by all processes until
/// they call `unshare(CLONE_NEWUSER)` or `clone(CLONE_NEWUSER)`.
pub static ROOT_USER_NS: ax_lazyinit::LazyLock<Arc<RawSpinLock<UserNamespace>>> =
    ax_lazyinit::LazyLock::new(|| Arc::new(RawSpinLock::new(UserNamespace::new_root())));

static NEXT_USER_NS_ID: AtomicU64 = AtomicU64::new(1);
/// Highest parent level allowed by Linux's level-33 child limit.
const MAX_PARENT_LEVEL: u32 = 32;

/// User namespace referenced by immutable credential snapshots.
///
/// Isolates UID/GID mappings so that a process may have uid 0 inside
/// its namespace while mapping to an unprivileged UID in the parent.
/// `owner_uid` is the effective UID of the process that created the
/// namespace (0 for the root namespace).
///
/// UID/GID maps are independent, immutable after their first successful write,
/// and preserve initial-namespace identities. Unmapped identities are projected
/// to the overflow ID by Linux-facing callers.
#[derive(Debug)]
pub struct UserNamespace {
    /// Globally unique namespace identifier (exposed via /proc/PID/ns/user).
    pub id: u64,
    /// Immutable parent namespace. The root namespace has no parent.
    parent: Option<Arc<RawSpinLock<UserNamespace>>>,
    /// Depth in the user-namespace tree; the root namespace is level zero.
    level: u32,
    /// Effective UID of the namespace creator (0 for root namespace).
    owner_uid: u32,
    parent_could_setfcap: bool,
    uid_map: UserIdMap,
    gid_map: UserIdMap,
    setgroups_allowed: bool,
}

impl UserNamespace {
    /// IDs reported to userspace when the namespace has no mapping.
    pub(crate) const OVERFLOW_UID: u32 = 65_534;
    pub(crate) const OVERFLOW_GID: u32 = 65_534;

    pub fn new_root() -> Self {
        Self {
            id: NEXT_USER_NS_ID.fetch_add(1, Ordering::Relaxed),
            parent: None,
            level: 0,
            owner_uid: 0,
            parent_could_setfcap: true,
            uid_map: UserIdMap::new(true),
            gid_map: UserIdMap::new(true),
            setgroups_allowed: true,
        }
    }

    pub(crate) fn new_child(
        parent: Arc<RawSpinLock<UserNamespace>>,
        owner_uid: u32,
        parent_could_setfcap: bool,
    ) -> StarryResult<Self> {
        let (parent_level, setgroups_allowed) = {
            let parent = parent.lock_irqsave();
            (parent.level, parent.setgroups_allowed)
        };
        if parent_level > MAX_PARENT_LEVEL {
            return Err(StarryError::StorageFull);
        }

        Ok(Self {
            id: NEXT_USER_NS_ID.fetch_add(1, Ordering::Relaxed),
            parent: Some(parent),
            level: parent_level + 1,
            owner_uid,
            parent_could_setfcap,
            uid_map: UserIdMap::new(false),
            gid_map: UserIdMap::new(false),
            setgroups_allowed,
        })
    }

    /// Translate a namespace UID to its stable initial-namespace identity.
    pub(crate) fn to_kernel_uid(&self, id: u32) -> Option<u32> {
        self.uid_map.to_kernel(id)
    }

    /// Translate a namespace GID to its stable initial-namespace identity.
    pub(crate) fn to_kernel_gid(&self, id: u32) -> Option<u32> {
        self.gid_map.to_kernel(id)
    }

    /// Project an initial-namespace UID into this namespace.
    pub(crate) fn project_kernel_uid(&self, id: u32) -> Option<u32> {
        self.uid_map.project_kernel(id)
    }

    /// Project an initial-namespace GID into this namespace.
    pub(crate) fn project_kernel_gid(&self, id: u32) -> Option<u32> {
        self.gid_map.project_kernel(id)
    }

    pub(crate) fn setgroups_policy_allows(&self) -> bool {
        self.setgroups_allowed
    }

    pub(crate) fn may_setgroups(&self) -> bool {
        self.setgroups_allowed && self.gid_map_is_set()
    }

    pub(crate) fn configure_setgroups(&mut self, allow: bool) -> StarryResult<()> {
        if (allow && !self.setgroups_allowed) || (!allow && self.gid_map_is_set()) {
            return Err(StarryError::OperationNotPermitted);
        }
        self.setgroups_allowed = allow;
        Ok(())
    }

    pub(crate) fn uid_map_is_set(&self) -> bool {
        self.uid_map.is_set()
    }

    pub(crate) fn gid_map_is_set(&self) -> bool {
        self.gid_map.is_set()
    }

    pub(crate) fn uid_map_snapshot(&self) -> UserIdMap {
        self.uid_map.clone()
    }

    pub(crate) fn gid_map_snapshot(&self) -> UserIdMap {
        self.gid_map.clone()
    }

    pub(crate) fn install_uid_map(&mut self, prepared: &mut Option<UserIdMap>) -> StarryResult<()> {
        self.uid_map.install(prepared)
    }

    pub(crate) fn install_gid_map(&mut self, prepared: &mut Option<UserIdMap>) -> StarryResult<()> {
        self.gid_map.install(prepared)
    }

    pub(crate) fn parent_could_setfcap(&self) -> bool {
        self.parent_could_setfcap
    }

    /// Return a strong snapshot of the parent namespace.
    pub(crate) fn parent(&self) -> Option<Arc<RawSpinLock<UserNamespace>>> {
        self.parent.clone()
    }

    /// Return this namespace's immutable tree depth.
    pub(crate) const fn level(&self) -> u32 {
        self.level
    }

    /// Return the creator's effective UID captured at construction.
    pub(crate) const fn owner_uid(&self) -> u32 {
        self.owner_uid
    }
}
