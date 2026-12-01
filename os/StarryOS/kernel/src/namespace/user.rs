mod id_map;

use alloc::{sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};

use id_map::IdMap;
pub(crate) use id_map::IdMapExtent;

use crate::{StarryError, StarryResult, sync::RawSpinLock};

/// The initial root user namespace, shared by all processes until
/// they call `unshare(CLONE_NEWUSER)` or `clone(CLONE_NEWUSER)`.
pub static ROOT_USER_NS: ax_lazyinit::LazyLock<Arc<RawSpinLock<UserNamespace>>> =
    ax_lazyinit::LazyLock::new(|| Arc::new(RawSpinLock::new(UserNamespace::new_root())));

static NEXT_USER_NS_ID: AtomicU64 = AtomicU64::new(1);
/// Highest parent level allowed by Linux's level-33 child limit.
const MAX_PARENT_LEVEL: u32 = 32;

/// Per-process user namespace.
///
/// Isolates UID/GID mappings so that a process may have uid 0 inside
/// its namespace while mapping to an unprivileged UID in the parent.
/// `owner_uid` is the effective UID of the process that created the
/// namespace (0 for the root namespace).
///
/// UID/GID maps are independent, immutable after their first successful write,
/// and preserve initial-namespace identities. Unmapped identities are projected
/// to the overflow ID by Linux-facing callers.
pub struct UserNamespace {
    /// Globally unique namespace identifier (exposed via /proc/PID/ns/user).
    pub id: u64,
    /// Immutable parent namespace. The root namespace has no parent.
    parent: Option<Arc<RawSpinLock<UserNamespace>>>,
    /// Depth in the user-namespace tree; the root namespace is level zero.
    level: u32,
    /// Effective UID of the namespace creator (0 for root namespace).
    owner_uid: u32,
    uid_map: IdMap,
    gid_map: IdMap,
    setgroups_allowed: bool,
}

enum IdMapKind {
    Uid,
    Gid,
}

/// Immutable map snapshot for procfs; projection never nests namespace locks.
pub(crate) struct UserIdMapSnapshot {
    map: IdMap,
    kind: IdMapKind,
}

impl UserIdMapSnapshot {
    pub(crate) fn project_into(&self, observer: &UserNamespace) -> Vec<IdMapExtent> {
        let observer = match self.kind {
            IdMapKind::Uid => &observer.uid_map,
            IdMapKind::Gid => &observer.gid_map,
        };
        self.map.projected_extents(observer)
    }
}

impl UserNamespace {
    pub fn new_root() -> Self {
        Self {
            id: NEXT_USER_NS_ID.fetch_add(1, Ordering::Relaxed),
            parent: None,
            level: 0,
            owner_uid: 0,
            uid_map: IdMap::new(true),
            gid_map: IdMap::new(true),
            setgroups_allowed: true,
        }
    }

    pub(crate) fn new_child(
        parent: Arc<RawSpinLock<UserNamespace>>,
        owner_uid: u32,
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
            uid_map: IdMap::new(false),
            gid_map: IdMap::new(false),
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
        !self.uid_map.extents().is_empty()
    }

    pub(crate) fn gid_map_is_set(&self) -> bool {
        !self.gid_map.extents().is_empty()
    }

    pub(crate) fn uid_map_snapshot(&self) -> UserIdMapSnapshot {
        UserIdMapSnapshot {
            map: self.uid_map.clone(),
            kind: IdMapKind::Uid,
        }
    }

    pub(crate) fn gid_map_snapshot(&self) -> UserIdMapSnapshot {
        UserIdMapSnapshot {
            map: self.gid_map.clone(),
            kind: IdMapKind::Gid,
        }
    }

    pub(crate) fn install_uid_map(&mut self, extents: Vec<IdMapExtent>) -> StarryResult<()> {
        let parent = self
            .parent
            .as_ref()
            .ok_or(StarryError::OperationNotPermitted)?;
        self.uid_map
            .install(extents, &parent.lock_irqsave().uid_map)
    }

    pub(crate) fn install_gid_map(&mut self, extents: Vec<IdMapExtent>) -> StarryResult<()> {
        let parent = self
            .parent
            .as_ref()
            .ok_or(StarryError::OperationNotPermitted)?;
        self.gid_map
            .install(extents, &parent.lock_irqsave().gid_map)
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
