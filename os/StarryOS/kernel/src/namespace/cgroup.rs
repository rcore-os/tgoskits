use alloc::sync::Arc;

use ax_cgroup::{CgroupNode, CgroupPin};

use crate::{
    namespace::{ROOT_USER_NS, UserNamespace},
    sync::RawSpinLock,
};

/// Starry credentials own the namespace; the cgroup core owns the pinned hierarchy view.
pub struct CgroupNamespace {
    view: ax_cgroup::CgroupNamespace,
    pub(crate) owner: Arc<RawSpinLock<UserNamespace>>,
}

impl CgroupNamespace {
    pub fn id(&self) -> u64 {
        self.view.id()
    }

    pub fn root(&self) -> Arc<CgroupNode> {
        self.view.root()
    }

    pub fn pin_root(&self) -> CgroupPin {
        self.view.pin_root()
    }
}

/// The initial cgroup namespace rooted at the global cgroup hierarchy.
pub static ROOT_CGROUP_NS: ax_lazyinit::LazyLock<Arc<RawSpinLock<CgroupNamespace>>> =
    ax_lazyinit::LazyLock::new(|| new_cgroup_namespace(ax_cgroup::root(), ROOT_USER_NS.clone()));

/// Create a new cgroup namespace rooted at the supplied membership.
pub fn new_cgroup_namespace(
    root: Arc<CgroupNode>,
    owner: Arc<RawSpinLock<UserNamespace>>,
) -> Arc<RawSpinLock<CgroupNamespace>> {
    Arc::new(RawSpinLock::new(CgroupNamespace {
        view: ax_cgroup::CgroupNamespace::new(root),
        owner,
    }))
}
