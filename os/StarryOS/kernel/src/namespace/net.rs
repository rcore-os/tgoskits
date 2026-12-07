use alloc::sync::Arc;
use core::sync::atomic::AtomicU64;

use axfs_ng_vfs::WeakFilesystem;

use super::{ROOT_USER_NS, UserNamespaceRef};
use crate::sync::{Mutex, RawSpinLock};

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
    sysfs: Arc<Mutex<Option<WeakFilesystem>>>,
}

impl NetNamespace {
    pub fn new_root() -> Self {
        Self {
            ns_id: NEXT_NET_NS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            user_namespace: ROOT_USER_NS.clone(),
            sysfs: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn clone_ns(&self, user_namespace: UserNamespaceRef) -> Self {
        Self {
            ns_id: NEXT_NET_NS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            user_namespace,
            sysfs: Arc::new(Mutex::new(None)),
        }
    }

    /// The immutable user namespace governing this network namespace.
    pub(crate) fn user_namespace(&self) -> &UserNamespaceRef {
        &self.user_namespace
    }

    pub(crate) fn sysfs_cache(&self) -> Arc<Mutex<Option<WeakFilesystem>>> {
        self.sysfs.clone()
    }
}

/// A retained read-only interface view, independent of the reader's namespace.
#[derive(Clone)]
pub(crate) struct NetNamespaceView(Arc<RawSpinLock<NetNamespace>>);

impl NetNamespaceView {
    pub(crate) fn new(namespace: Arc<RawSpinLock<NetNamespace>>) -> Self {
        Self(namespace)
    }

    fn is_root(&self) -> bool {
        self.0.lock_irqsave().ns_id == 0
    }

    pub(crate) fn interfaces(&self) -> impl Iterator<Item = ax_net::InterfaceInfo> + use<> {
        let root = self.is_root();
        ax_net::interfaces()
            .into_iter()
            .filter(move |interface| root || interface.kind == ax_net::InterfaceKind::Loopback)
    }

    pub(crate) fn interface_by_id(&self, id: ax_net::InterfaceId) -> Option<ax_net::InterfaceInfo> {
        let root = self.is_root();
        ax_net::interface_by_id(id)
            .filter(|interface| root || interface.kind == ax_net::InterfaceKind::Loopback)
    }

    pub(crate) fn interface_by_name(&self, name: &str) -> Option<ax_net::InterfaceInfo> {
        let root = self.is_root();
        ax_net::interface_by_name(name)
            .filter(|interface| root || interface.kind == ax_net::InterfaceKind::Loopback)
    }
}
