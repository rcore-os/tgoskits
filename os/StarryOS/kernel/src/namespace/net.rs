use alloc::sync::Arc;
use core::sync::atomic::AtomicU64;

use ax_net::{InterfaceFlags, InterfaceId, InterfaceInfo, Ipv4InterfaceConfig};
use axfs_ng_vfs::WeakFilesystem;

use super::{ROOT_USER_NS, UserNamespaceRef};
use crate::{
    Errno, StarryError, StarryResult,
    sync::{Mutex, RawSpinLock},
};

static NEXT_NET_NS_ID: AtomicU64 = AtomicU64::new(0);

/// The initial root network namespace, shared by all processes until
/// they call `unshare(CLONE_NEWNET)` or `clone(CLONE_NEWNET)`.
pub static ROOT_NET_NS: ax_lazyinit::LazyLock<Arc<RawSpinLock<NetNamespace>>> =
    ax_lazyinit::LazyLock::new(|| Arc::new(RawSpinLock::new(NetNamespace::new_root())));

/// Network namespace identity shared through `NsProxy`.
///
/// Sockets and sysfs retain a view of their creating namespace.
/// Child namespaces retain their own loopback control state. Packet delivery
/// and the initial namespace's interface configuration remain in ax-net.
pub struct NetNamespace {
    pub ns_id: u64,
    loopback_up: bool,
    loopback_address: Option<Ipv4InterfaceConfig>,
    user_namespace: UserNamespaceRef,
    sysfs: Arc<Mutex<Option<WeakFilesystem>>>,
}

impl NetNamespace {
    pub fn new_root() -> Self {
        Self {
            loopback_up: false,
            loopback_address: None,
            ns_id: NEXT_NET_NS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            user_namespace: ROOT_USER_NS.clone(),
            sysfs: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn clone_ns(&self, user_namespace: UserNamespaceRef) -> Self {
        Self {
            loopback_up: false,
            loopback_address: None,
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

/// A retained interface view, independent of the reader's namespace.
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

    pub(crate) fn same_namespace(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn is_root(&self) -> bool {
        Arc::ptr_eq(&self.0, &ROOT_NET_NS)
    }

    pub(crate) fn owner(&self) -> UserNamespaceRef {
        self.0.lock_irqsave().user_namespace().clone()
    }

    fn project(&self, mut info: InterfaceInfo) -> Option<InterfaceInfo> {
        if self.is_root() {
            return Some(info);
        }
        if info.id != InterfaceId::LOOPBACK {
            return None;
        }
        let namespace = self.0.lock_irqsave();
        info.ipv4 = namespace.loopback_address;
        info.flags.set(
            InterfaceFlags::UP | InterfaceFlags::RUNNING,
            namespace.loopback_up,
        );
        Some(info)
    }

    pub(crate) fn interfaces(&self) -> impl Iterator<Item = InterfaceInfo> + '_ {
        ax_net::interfaces()
            .into_iter()
            .filter_map(|info| self.project(info))
    }

    pub(crate) fn interface_by_id(&self, id: InterfaceId) -> Option<InterfaceInfo> {
        self.project(ax_net::interface_by_id(id)?)
    }

    pub(crate) fn interface_by_name(&self, name: &str) -> Option<InterfaceInfo> {
        self.project(ax_net::interface_by_name(name)?)
    }

    pub(crate) fn set_loopback_up(&self, up: bool) {
        self.0.lock_irqsave().loopback_up = up;
    }

    pub(crate) fn update_loopback_address(&self, add: bool) -> StarryResult {
        let mut namespace = self.0.lock_irqsave();
        match (add, namespace.loopback_address.is_some()) {
            (true, true) => return Err(StarryError::AlreadyExists),
            (false, false) => return Err(Errno::EADDRNOTAVAIL.into()),
            _ => namespace.loopback_address = add.then_some(Ipv4InterfaceConfig::LOOPBACK),
        }
        Ok(())
    }

    pub(crate) fn default_routes(&self) -> impl Iterator<Item = ax_net::RouteInfo> + '_ {
        ax_net::default_routes()
            .into_iter()
            .filter(|_| self.is_root())
    }
}
