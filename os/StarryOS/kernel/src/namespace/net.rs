use alloc::sync::Arc;
use core::sync::atomic::AtomicU64;

use super::{ROOT_USER_NS, UserNamespaceRef};
use crate::sync::RawSpinLock;

static NEXT_NET_NS_ID: AtomicU64 = AtomicU64::new(0);

/// The initial root network namespace, shared by all processes until
/// they call `unshare(CLONE_NEWNET)` or `clone(CLONE_NEWNET)`.
pub static ROOT_NET_NS: ax_lazyinit::LazyLock<Arc<RawSpinLock<NetNamespace>>> =
    ax_lazyinit::LazyLock::new(|| Arc::new(RawSpinLock::new(NetNamespace::new_root())));

/// Network namespace identity shared through `NsProxy`.
///
/// Namespace-aware consumers use `ns_id` to select the calling task's view,
/// including interface ioctl queries and rtnetlink interface/route dumps.
/// Interface and routing control state remains owned by the global `ax_net`
/// service and control objects.
pub struct NetNamespace {
    pub ns_id: u64,
    user_namespace: UserNamespaceRef,
}

impl NetNamespace {
    pub fn new_root() -> Self {
        Self {
            ns_id: NEXT_NET_NS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            user_namespace: ROOT_USER_NS.clone(),
        }
    }

    pub(crate) fn clone_ns(&self, user_namespace: UserNamespaceRef) -> Self {
        Self {
            ns_id: NEXT_NET_NS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            user_namespace,
        }
    }

    /// The immutable user namespace governing this network namespace.
    pub(crate) fn user_namespace(&self) -> &UserNamespaceRef {
        &self.user_namespace
    }
}
