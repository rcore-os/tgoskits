// RV32 没有 64 位原子指令；`fallback` 后端保持同一 API 与语义。
use portable_atomic::AtomicU64;
use alloc::sync::Arc;

use crate::sync::RawSpinLock;

static NEXT_IPC_NS_ID: AtomicU64 = AtomicU64::new(0);

/// The initial root IPC namespace, shared by all processes until
/// they call `unshare(CLONE_NEWIPC)` or `clone(CLONE_NEWIPC)`.
pub static ROOT_IPC_NS: ax_lazyinit::LazyLock<Arc<RawSpinLock<IpcNamespace>>> =
    ax_lazyinit::LazyLock::new(|| Arc::new(RawSpinLock::new(IpcNamespace::new_root())));

/// Per-process IPC namespace.
///
/// Isolates System V IPC objects (shared memory, semaphores, message
/// queues) and POSIX message queues so that processes in different
/// IPC namespaces cannot access each other's IPC resources.
pub struct IpcNamespace {
    pub ns_id: u64,
}

impl IpcNamespace {
    pub fn new_root() -> Self {
        Self {
            ns_id: NEXT_IPC_NS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
        }
    }

    pub fn clone_ns(&self) -> Self {
        Self {
            ns_id: NEXT_IPC_NS_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
        }
    }
}
