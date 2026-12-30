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

pub(crate) type NetNamespaceRef = Arc<RawSpinLock<NetNamespace>>;

/// Network namespace identity shared through task and socket references.
///
/// Sockets, sysfs and proc reports retain a view of the selected namespace.
/// The runtime owns independent device, route and transport tables.
pub struct NetNamespace {
    runtime: Option<Arc<ax_net_runtime::NetworkNamespace>>,
    pub ns_id: u64,
    ping_groups: (u32, u32),
    user_namespace: UserNamespaceRef,
    proc_owner: (u32, u32),
    proc_identity: Arc<()>,
    sysfs: Arc<Mutex<Option<WeakFilesystem>>>,
    #[cfg(feature = "net")]
    tun_control: Arc<Mutex<()>>,
}

impl NetNamespace {
    pub fn new_root() -> Self {
        Self::new(ROOT_USER_NS.clone(), None)
    }

    pub(crate) fn create(user_namespace: UserNamespaceRef) -> NetNamespaceRef {
        Arc::new(RawSpinLock::new(Self::new(
            user_namespace,
            Some(ax_net_runtime::NetworkNamespace::new()),
        )))
    }

    fn new(
        user_namespace: UserNamespaceRef,
        runtime: Option<Arc<ax_net_runtime::NetworkNamespace>>,
    ) -> Self {
        // proc_net_ns_init fixes each ID at creation, before a later uid/gid map.
        let proc_owner = {
            let user = user_namespace.lock_irqsave();
            (
                user.to_kernel_uid(0).unwrap_or(0),
                user.to_kernel_gid(0).unwrap_or(0),
            )
        };
        Self {
            ping_groups: (1, 0),
            ns_id: NEXT_NET_NS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            runtime,
            user_namespace,
            proc_owner,
            proc_identity: Arc::new(()),
            sysfs: Arc::new(Mutex::new(None)),
            #[cfg(feature = "net")]
            tun_control: Arc::new(Mutex::new(())),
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
        Self::new(task.as_thread().network_namespace())
    }

    /// Linux reserves zero for an absent network cookie. Keep namespace
    /// inode numbering independent from that ABI convention.
    pub(crate) fn cookie(&self) -> u64 {
        self.0.lock_irqsave().ns_id + 1
    }

    pub(crate) fn ping_groups(&self) -> (u32, u32) {
        self.0.lock_irqsave().ping_groups
    }

    pub(crate) fn set_ping_groups(&self, first: u32, last: u32) {
        self.0.lock_irqsave().ping_groups = if first <= last { (first, last) } else { (1, 0) };
    }

    pub(crate) fn into_ref(self) -> NetNamespaceRef {
        self.0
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

    /// TUN attach, detach and persistence are serialized within this namespace.
    /// Callers must drop the guard before touching userspace.
    #[cfg(feature = "net")]
    pub(crate) fn tun_control(&self) -> Arc<Mutex<()>> {
        self.0.lock_irqsave().tun_control.clone()
    }

    pub(crate) fn runtime(&self) -> Arc<ax_net_runtime::NetworkNamespace> {
        let runtime = self.0.lock_irqsave().runtime.clone();
        // Thread construction also runs before hardware initialization.
        // Resolve the boot namespace only on first network access.
        #[cfg(feature = "net")]
        return runtime.unwrap_or_else(ax_net_runtime::NetworkNamespace::root);
        #[cfg(not(feature = "net"))]
        {
            static LOCAL: ax_lazyinit::LazyLock<Arc<ax_net_runtime::NetworkNamespace>> =
                ax_lazyinit::LazyLock::new(ax_net_runtime::NetworkNamespace::new);
            runtime.unwrap_or_else(|| LOCAL.clone())
        }
    }

    pub(crate) fn interfaces(&self) -> impl Iterator<Item = ax_net_runtime::InterfaceInfo> {
        self.runtime().interfaces().into_iter()
    }

    pub(crate) fn interface_by_id(
        &self,
        id: ax_net_runtime::InterfaceId,
    ) -> Option<ax_net_runtime::InterfaceInfo> {
        self.runtime().interface_by_id(id)
    }

    pub(crate) fn interface_by_name(&self, name: &str) -> Option<ax_net_runtime::InterfaceInfo> {
        self.runtime().interface_by_name(name)
    }

    pub(crate) fn default_routes(&self) -> impl Iterator<Item = ax_net_runtime::RouteInfo> {
        self.runtime().default_routes().into_iter()
    }
}
