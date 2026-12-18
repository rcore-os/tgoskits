// RV32 没有 64 位原子指令；`fallback` 后端保持同一 API 与语义。
use portable_atomic::AtomicU64;
use alloc::sync::Arc;

use crate::sync::RawSpinLock;

static NEXT_NET_NS_ID: AtomicU64 = AtomicU64::new(0);

/// The initial root network namespace, shared by all processes until
/// they call `unshare(CLONE_NEWNET)` or `clone(CLONE_NEWNET)`.
pub static ROOT_NET_NS: ax_lazyinit::LazyLock<Arc<RawSpinLock<NetNamespace>>> =
    ax_lazyinit::LazyLock::new(|| Arc::new(RawSpinLock::new(NetNamespace::new_root())));

/// Per-process network namespace.
///
/// Isolates network interfaces, routing tables, firewall rules, and
/// sockets so that processes in different network namespaces see
/// independent network stacks.
pub struct NetNamespace {
    pub ns_id: u64,
}

impl NetNamespace {
    pub fn new_root() -> Self {
        Self {
            ns_id: NEXT_NET_NS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
        }
    }

    pub fn clone_ns(&self) -> Self {
        Self {
            ns_id: NEXT_NET_NS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
        }
    }
}
