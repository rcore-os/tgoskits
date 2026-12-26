//! Filesystem-backed Unix socket namespace hook.
//!
//! Abstract Unix socket names are managed inside ax-net. Path-based Unix socket
//! names are delegated to an optional filesystem provider through this trait.
//!
//! # Integration Boundary
//!
//! The network crate only needs to resolve and bind pathname slots. It does not
//! own dentries, permissions, or mount namespaces. Pathname nodes are removed
//! by filesystem operations, not by closing a socket.
//! Kernels that do not enable filesystem support can leave this provider
//! unregistered and still use unnamed or abstract Unix sockets.

use alloc::{boxed::Box, sync::Arc};

use ax_lazyinit::OnceLock;

use super::BindSlot;
use crate::{NetError, NetResult};

/// Path-based Unix socket namespace provider.
///
/// Provides filesystem backing for Unix domain socket path bindings.
/// Abstract namespace sockets are handled separately within ax-net.
/// Callbacks run in sleepable task context: path lookup and creation can
/// perform filesystem I/O and wait for filesystem locks.
pub trait UnixNamespace: Send + Sync {
    /// Resolve an existing socket path binding.
    fn resolve(&self, path: &str) -> NetResult<Arc<BindSlot>>;

    /// Create or get a socket path binding.
    fn bind(&self, path: &str) -> NetResult<Arc<BindSlot>>;
}

static UNIX_NS: OnceLock<Box<dyn UnixNamespace>> = OnceLock::new();

/// Register Unix namespace provider.
///
/// Must be called before using path-based Unix sockets.
pub fn register_unix_namespace(ns: impl UnixNamespace + 'static) {
    UNIX_NS.call_once(|| Box::new(ns));
}

/// Access the registered Unix namespace.
///
/// Returns `NetError::Unsupported` if no filesystem-backed namespace is available.
pub(crate) fn with_namespace<R>(
    f: impl FnOnce(&dyn UnixNamespace) -> NetResult<R>,
) -> NetResult<R> {
    match UNIX_NS.get() {
        Some(ns) => f(&**ns),
        None => Err(NetError::Unsupported),
    }
}
