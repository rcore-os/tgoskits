use alloc::sync::Arc;
use core::{
    ffi::c_char,
    sync::atomic::{AtomicU64, Ordering},
};

use super::{ROOT_USER_NS, UserNamespaceRef};
use crate::sync::RawSpinLock;

mod build_info {
    #[cfg(target_arch = "x86_64")]
    pub const ARCH: &str = "x86_64";
    #[cfg(target_arch = "aarch64")]
    pub const ARCH: &str = "aarch64";
    #[cfg(target_arch = "riscv64")]
    pub const ARCH: &str = "riscv64";
    #[cfg(target_arch = "riscv32")]
    pub const ARCH: &str = "riscv32";
    #[cfg(target_arch = "loongarch64")]
    pub const ARCH: &str = "loongarch64";
}

/// The initial root UTS namespace, shared by all processes until
/// they call `unshare(CLONE_NEWUTS)`.
pub static ROOT_UTS_NS: ax_lazyinit::LazyLock<Arc<RawSpinLock<UtNamespace>>> =
    ax_lazyinit::LazyLock::new(|| Arc::new(RawSpinLock::new(UtNamespace::new_root())));

const fn pad_str(info: &str) -> [c_char; 65] {
    let mut data: [c_char; 65] = [0; 65];
    unsafe {
        core::ptr::copy_nonoverlapping(info.as_ptr().cast(), data.as_mut_ptr(), info.len());
    }
    data
}

static NEXT_UTS_NS_ID: AtomicU64 = AtomicU64::new(1);

/// Per-process UTS namespace, containing the hostname and domain name
/// visible to `uname(2)`.  When a process calls `unshare(CLONE_NEWUTS)` or
/// `clone(CLONE_NEWUTS)`, it receives a fresh copy of the parent namespace
/// so that subsequent `sethostname(2)` / `setdomainname(2)` do not affect
/// the original namespace.
pub struct UtNamespace {
    pub id: u64,
    pub nodename: [c_char; 65],
    pub domainname: [c_char; 65],
    user_namespace: UserNamespaceRef,
}

impl UtNamespace {
    /// Create the initial root UTS namespace with default values.
    pub fn new_root() -> Self {
        Self {
            id: NEXT_UTS_NS_ID.fetch_add(1, Ordering::Relaxed),
            nodename: pad_str("starry"),
            domainname: pad_str("https://github.com/Starry-OS/StarryOS"),
            user_namespace: ROOT_USER_NS.clone(),
        }
    }

    /// Clone the namespace (shallow copy of nodename/domainname).
    pub(crate) fn clone_ns(&self, user_namespace: UserNamespaceRef) -> Self {
        Self {
            id: NEXT_UTS_NS_ID.fetch_add(1, Ordering::Relaxed),
            nodename: self.nodename,
            domainname: self.domainname,
            user_namespace,
        }
    }

    /// The immutable user namespace governing hostname and domainname changes.
    pub(crate) fn user_namespace(&self) -> &UserNamespaceRef {
        &self.user_namespace
    }
}

const SYSNAME: &str = "Linux";
const RELEASE: &str = "10.0.0";
const VERSION: &str = "10.0.0";

/// The fields used by /proc/version are independent of the caller's UTS namespace.
pub(crate) fn version_banner() -> alloc::string::String {
    alloc::format!(
        "{SYSNAME} version {RELEASE} (StarryOS {}) {VERSION}\n",
        env!("CARGO_PKG_VERSION")
    )
}

/// Build a `new_utsname` from a UTS namespace.
/// The `sysname`, `release`, `version`, and `machine` fields are
/// system-wide constants; only `nodename` and `domainname` are
/// per-namespace.
pub fn build_utsname(ns: &UtNamespace) -> linux_raw_sys::system::new_utsname {
    linux_raw_sys::system::new_utsname {
        sysname: pad_str(SYSNAME),
        nodename: ns.nodename,
        release: pad_str(RELEASE),
        version: pad_str(VERSION),
        machine: pad_str(build_info::ARCH),
        domainname: ns.domainname,
    }
}
