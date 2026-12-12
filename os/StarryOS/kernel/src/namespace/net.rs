use alloc::sync::Arc;
use core::sync::atomic::AtomicU64;

use crate::{
    namespace::{ROOT_USER_NS, UserNamespace},
    sync::RawSpinLock,
};

static NEXT_NET_NS_ID: AtomicU64 = AtomicU64::new(0);

/// The initial root network namespace, shared by all processes until
/// they call `unshare(CLONE_NEWNET)` or `clone(CLONE_NEWNET)`.
pub static ROOT_NET_NS: ax_lazyinit::LazyLock<Arc<RawSpinLock<NetNamespace>>> =
    ax_lazyinit::LazyLock::new(|| {
        Arc::new(RawSpinLock::new(NetNamespace::new(ROOT_USER_NS.clone())))
    });

/// Network namespace identity and its namespace-scoped sysfs superblock.
pub struct NetNamespace {
    pub ns_id: u64,
    pub(crate) owner: Arc<RawSpinLock<UserNamespace>>,
    pub(crate) sysfs: Option<axfs_ng_vfs::WeakFilesystem>,
}

impl NetNamespace {
    pub(crate) fn new(owner: Arc<RawSpinLock<UserNamespace>>) -> Self {
        Self {
            ns_id: NEXT_NET_NS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            owner,
            sysfs: None,
        }
    }
}
