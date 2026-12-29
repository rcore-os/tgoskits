use alloc::{sync::Arc, vec::Vec};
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
/// Sockets, sysfs and proc network files retain a view of the selected namespace.
/// Interface and routing control state remains owned by the global `ax_net`
/// service and control objects.
pub struct NetNamespace {
    pub ns_id: u64,
    user_namespace: UserNamespaceRef,
    proc_owner: (u32, u32),
    proc_identity: Arc<()>,
    sysfs: Arc<Mutex<Option<WeakFilesystem>>>,
}

impl NetNamespace {
    pub fn new_root() -> Self {
        Self::new(ROOT_USER_NS.clone())
    }

    pub(super) fn new(user_namespace: UserNamespaceRef) -> Self {
        // Linux proc_net_ns_init fixes each ID when the network is created.
        // A map installed later must not change even the first lookup.
        let proc_owner = {
            let user = user_namespace.lock_irqsave();
            (
                user.to_kernel_uid(0).unwrap_or(0),
                user.to_kernel_gid(0).unwrap_or(0),
            )
        };
        Self {
            ns_id: NEXT_NET_NS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            user_namespace,
            proc_owner,
            proc_identity: Arc::new(()),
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

    pub(crate) fn current() -> Self {
        let task = crate::task::current_user_task();
        let namespaces = task.as_thread().proc_data.namespace_snapshot();
        Self::new(namespaces.net_ns.clone())
    }

    /// Keep a task's old open reports distinct from a later network's inodes.
    pub(crate) fn proc_metadata(&self) -> (Arc<()>, (u32, u32)) {
        let network = self.0.lock_irqsave();
        (network.proc_identity.clone(), network.proc_owner)
    }

    pub(crate) fn same_namespace(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn is_root(&self) -> bool {
        Arc::ptr_eq(&self.0, &ROOT_NET_NS)
    }

    pub(crate) fn owner(&self) -> UserNamespaceRef {
        self.0.lock_irqsave().user_namespace().clone()
    }

    fn visible(&self, id: ax_net::InterfaceId) -> bool {
        self.is_root() || id == ax_net::InterfaceId::LOOPBACK
    }

    pub(crate) fn interfaces(&self) -> impl Iterator<Item = ax_net::InterfaceInfo> + '_ {
        ax_net::interfaces()
            .into_iter()
            .filter(|info| self.visible(info.id))
    }

    pub(crate) fn net_dev_stats(&self) -> Vec<ax_net::NetDevStats> {
        let mut stats = ax_net::net_dev_stats();
        stats.retain(|stat| self.visible(stat.interface_id));
        stats
    }

    pub(crate) fn arp_entries(&self) -> Vec<ax_net::ArpEntry> {
        // Non-root namespaces currently expose only loopback, which has no ARP.
        if self.is_root() {
            ax_net::arp_entries()
        } else {
            Vec::new()
        }
    }

    pub(crate) fn interface_by_id(&self, id: ax_net::InterfaceId) -> Option<ax_net::InterfaceInfo> {
        self.visible(id)
            .then(|| ax_net::interface_by_id(id))
            .flatten()
    }

    pub(crate) fn interface_by_name(&self, name: &str) -> Option<ax_net::InterfaceInfo> {
        ax_net::interface_by_name(name).filter(|info| self.visible(info.id))
    }

    pub(crate) fn default_routes(&self) -> impl Iterator<Item = ax_net::RouteInfo> + '_ {
        ax_net::default_routes()
            .into_iter()
            .filter(|route| self.visible(route.interface_id))
    }
}
