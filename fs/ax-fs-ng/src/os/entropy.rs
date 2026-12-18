//! Host-independent entropy capability for filesystem operations.

use ax_lazyinit::OnceLock;
use axfs_ng_vfs::{VfsError, VfsResult};

/// Boot-independent entropy supplied by the embedding OS or platform.
///
/// Implementations must provide cryptographically suitable bytes without
/// opening a filesystem path. Filesystem code can request entropy while the
/// root filesystem itself is still being mounted.
pub trait FsEntropyProvider: Send + Sync {
    /// Fills the entire `output` slice with cryptographically suitable bytes.
    fn fill_bytes(&self, output: &mut [u8]) -> VfsResult<()>;
}

static ENTROPY_PROVIDER: OnceLock<&'static dyn FsEntropyProvider> = OnceLock::new();

/// Installs the host-independent entropy provider.
///
/// Only the first installed provider is retained; later calls are ignored.
pub fn set_entropy_provider(provider: &'static dyn FsEntropyProvider) {
    ENTROPY_PROVIDER.call_once(|| provider);
}

/// Fills `output` with bytes from the installed entropy provider.
///
/// # Errors
///
/// Returns [`VfsError::BadState`] when no provider has been installed, or
/// propagates the provider's failure to generate entropy.
pub fn fill_entropy(output: &mut [u8]) -> VfsResult<()> {
    ENTROPY_PROVIDER
        .get()
        .ok_or(VfsError::BadState)?
        .fill_bytes(output)
}

/// Returns whether an entropy provider has been installed.
pub fn has_entropy_provider() -> bool {
    ENTROPY_PROVIDER.get().is_some()
}
