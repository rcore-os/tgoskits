//! Process credentials and Linux capability state.
//!
//! This module keeps the per-thread credential snapshot used by StarryOS
//! permission checks.  It tracks UID/GID families, supplementary groups, and
//! the five Linux capability sets exposed through `capget(2)`, `capset(2)`,
//! `/proc/<pid>/status`, and selected `prctl(2)` operations.

use alloc::sync::Arc;

#[cfg(any(feature = "rknpu", all(test, not(axtest), feature = "rga")))]
use linux_raw_sys::general::CAP_SYS_RAWIO;
use linux_raw_sys::general::{
    CAP_CHOWN, CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH, CAP_FOWNER, CAP_IPC_LOCK, CAP_KILL,
    CAP_LAST_CAP, CAP_MKNOD, CAP_NET_RAW, CAP_PERFMON, CAP_SETGID, CAP_SETPCAP, CAP_SETUID,
    CAP_SYS_ADMIN, CAP_SYS_BOOT, CAP_SYS_CHROOT, CAP_SYS_MODULE, CAP_SYS_NICE, CAP_SYS_PTRACE,
    CAP_SYS_RESOURCE, CAP_SYS_TIME,
};

use crate::{
    StarryError, StarryResult,
    namespace::{ROOT_USER_NS, UserNamespace, UserNamespaceRef, namespace_capable},
    sync::RawSpinLock,
};

const CAP_MASK: u64 = (1u64 << (CAP_LAST_CAP + 1)) - 1;
const SECBIT_NOROOT: u32 = 1;
const SECBIT_NO_SETUID_FIXUP: u32 = 1 << 2;
const SECBIT_KEEP_CAPS: u32 = 1 << 4;

/// Return the bit mask for a single Linux capability number.
fn cap_bit(cap: u32) -> u64 {
    if cap <= CAP_LAST_CAP { 1u64 << cap } else { 0 }
}

/// Process credentials used for identity and permission checks.
///
/// The capability fields mirror Linux's inheritable, permitted, effective,
/// bounding, and ambient sets.  StarryOS stores the currently known capability
/// range in a `u64`, which is sufficient for `CAP_LAST_CAP`.
#[derive(Clone, Debug)]
pub struct Cred {
    /// Owns the namespace in which the capability sets and user IDs are interpreted.
    user_namespace: UserNamespaceRef,
    /// Real user ID.
    pub uid: u32,
    /// Real group ID.
    pub gid: u32,
    /// Effective user ID.
    pub euid: u32,
    /// Effective group ID.
    pub egid: u32,
    /// Saved set-user-ID.
    pub suid: u32,
    /// Saved set-group-ID.
    pub sgid: u32,
    /// Filesystem user ID.
    pub fsuid: u32,
    /// Filesystem group ID.
    pub fsgid: u32,
    /// Supplementary group list.
    pub groups: Arc<[u32]>,
    /// Inheritable Linux capabilities.
    pub cap_inheritable: u64,
    /// Permitted Linux capabilities.
    pub cap_permitted: u64,
    /// Effective Linux capabilities.
    pub cap_effective: u64,
    /// Capability bounding set.
    pub cap_bounding: u64,
    /// Ambient Linux capabilities.
    pub cap_ambient: u64,
    /// Linux securebits flags controlled through `prctl(2)`.
    /// Preserve permitted capabilities when all root UIDs become nonzero.
    pub securebits: u32,
    keep_capabilities: bool,
}

/// One prepared executable credential and its matching execution policy.
pub(crate) struct PreparedOrdinaryExec {
    pub(crate) credentials: Arc<Cred>,
    pub(crate) secure_execution: bool,
    pub(crate) dumpable: bool,
    pub(crate) clear_parent_death_signal: bool,
}

impl Cred {
    /// Return the mask of all Linux capabilities known to this kernel.
    pub const fn cap_mask() -> u64 {
        CAP_MASK
    }

    /// Create root credentials with all permitted/effective capabilities.
    pub fn root() -> Self {
        Self {
            user_namespace: ROOT_USER_NS.clone(),
            uid: 0,
            gid: 0,
            euid: 0,
            egid: 0,
            suid: 0,
            sgid: 0,
            fsuid: 0,
            fsgid: 0,
            groups: Arc::from([].as_slice()),
            cap_inheritable: 0,
            cap_permitted: CAP_MASK,
            cap_effective: CAP_MASK,
            cap_bounding: CAP_MASK,
            cap_ambient: 0,
            securebits: 0,
            keep_capabilities: false,
        }
    }

    /// Create credentials for an unprivileged identity.
    ///
    /// The bounding set remains full so future privileged transitions can
    /// still be represented, but the effective/permitted/ambient sets start
    /// empty.
    #[cfg(all(test, not(axtest)))]
    fn unprivileged(uid: u32, gid: u32) -> Self {
        Self {
            user_namespace: ROOT_USER_NS.clone(),
            uid,
            gid,
            euid: uid,
            egid: gid,
            suid: uid,
            sgid: gid,
            fsuid: uid,
            fsgid: gid,
            groups: Arc::from([].as_slice()),
            cap_inheritable: 0,
            cap_permitted: 0,
            cap_effective: 0,
            cap_bounding: CAP_MASK,
            cap_ambient: 0,
            securebits: 0,
            keep_capabilities: false,
        }
    }

    /// Builds the subjective credential used by access checks with real IDs.
    /// The live credential is never changed while resolving a path.
    pub fn for_real_id_access(&self) -> Self {
        let mut access = self.clone();
        access.fsuid = self.uid;
        access.fsgid = self.gid;
        if self.securebits & SECBIT_NO_SETUID_FIXUP == 0 {
            access.cap_effective = if self.is_root_id(self.uid) {
                self.cap_permitted
            } else {
                0
            };
        }
        access
    }

    /// Check authority over initial-namespace resources.
    pub fn has_cap(&self, cap: u32) -> bool {
        self.in_initial_user_namespace() && self.has_local_cap(cap)
    }

    /// Check the actual effective set in this credential's own namespace.
    pub(crate) fn has_local_cap(&self, cap: u32) -> bool {
        self.cap_effective & cap_bit(cap) != 0
    }

    pub(crate) fn has_cap_in(&self, target: &UserNamespaceRef, cap: u32) -> bool {
        namespace_capable(self, target, cap)
    }

    pub(crate) fn user_namespace(&self) -> &UserNamespaceRef {
        &self.user_namespace
    }

    pub(crate) fn in_initial_user_namespace(&self) -> bool {
        Arc::ptr_eq(&self.user_namespace, &ROOT_USER_NS)
    }

    fn is_root_id(&self, id: u32) -> bool {
        self.user_namespace.lock_irqsave().to_kernel_uid(0) == Some(id)
    }

    /// Prepare the complete credential before publishing a new user namespace.
    pub(crate) fn prepare_new_user_namespace(&self) -> StarryResult<Arc<Self>> {
        {
            let parent = self.user_namespace.lock_irqsave();
            if parent.project_kernel_uid(self.euid).is_none()
                || parent.project_kernel_gid(self.egid).is_none()
            {
                return Err(StarryError::OperationNotPermitted);
            }
        }
        let namespace = super::allocation::try_arc(RawSpinLock::new(UserNamespace::new_child(
            self.user_namespace.clone(),
            self.euid,
            self.has_local_cap(linux_raw_sys::general::CAP_SETFCAP),
        )?))?;
        self.prepare_namespace_credentials(namespace)
    }

    pub(crate) fn prepare_namespace_credentials(
        &self,
        namespace: UserNamespaceRef,
    ) -> StarryResult<Arc<Self>> {
        let mut next = self.clone();
        next.user_namespace = namespace;
        next.cap_permitted = CAP_MASK;
        next.cap_effective = CAP_MASK;
        next.cap_bounding = CAP_MASK;
        next.cap_inheritable = 0;
        next.cap_ambient = 0;
        next.securebits = 0;
        next.keep_capabilities = false;
        Ok(super::allocation::try_arc(next)?)
    }

    /// Prepare the post-exec credential without modifying the calling thread.
    pub(crate) fn prepare_ordinary_exec(
        &self,
        no_new_privileges: bool,
        exec_gid: u32,
    ) -> StarryResult<PreparedOrdinaryExec> {
        // Until privileged file execution is supported, only accept a change
        // the caller can already perform in the initial user namespace.
        if exec_gid != self.egid && !self.has_cap(CAP_SETGID) {
            return Err(StarryError::OperationNotSupported);
        }
        let mut next = self.clone();
        next.egid = exec_gid;
        // Linux compares the executable's effective group with the old
        // filesystem/supplementary groups even without a set-ID executable.
        let group_changed = !self.in_group(next.egid);
        if group_changed {
            next.cap_ambient = 0;
        }
        let root_uid = self.user_namespace.lock_irqsave().to_kernel_uid(0);
        let is_root = |id| root_uid == Some(id);
        let root_enabled = self.securebits & SECBIT_NOROOT == 0;
        let permitted = if root_enabled && (is_root(self.uid) || is_root(self.euid)) {
            self.cap_bounding | self.cap_inheritable | next.cap_ambient
        } else {
            next.cap_ambient
        };
        next.cap_permitted = if no_new_privileges {
            permitted & self.cap_permitted
        } else {
            permitted
        };
        next.cap_effective = if root_enabled && is_root(self.euid) {
            next.cap_permitted
        } else {
            next.cap_ambient
        };
        next.suid = self.euid;
        next.fsuid = self.euid;
        next.sgid = next.egid;
        next.fsgid = next.egid;
        next.clear_exec_keep_capabilities();
        next.sanitize_capabilities();
        let secure_execution = group_changed || next.uid != next.euid || next.gid != next.egid;
        // Linux's credential commit can revoke these independently of AT_SECURE,
        // including an ordinary root exec that restores permitted capabilities.
        let commit_revoke = self.euid != next.euid
            || self.egid != next.egid
            || self.fsuid != next.fsuid
            || self.fsgid != next.fsgid
            || next.cap_permitted & !self.cap_permitted != 0;
        let dumpable = self.uid == self.euid && self.gid == self.egid && !commit_revoke;
        Ok(PreparedOrdinaryExec {
            credentials: super::allocation::try_arc(next)?,
            secure_execution,
            dumpable,
            clear_parent_death_signal: secure_execution || commit_revoke,
        })
    }

    /// Recompute capability state after UID/GID credential changes.
    ///
    /// This models the usual Linux setxid transitions: leaving all-root UID
    /// state drops permitted/effective/ambient caps, losing euid 0 clears the
    /// effective set, and regaining euid 0 restores effective from permitted.
    pub fn apply_id_change_capability_rules(&mut self, old: &Self) {
        if old.securebits & SECBIT_NO_SETUID_FIXUP != 0 {
            self.sanitize_capabilities();
            return;
        }

        let root_uid = self.user_namespace.lock_irqsave().to_kernel_uid(0);
        let is_root = |id| root_uid == Some(id);
        let old_any_root = is_root(old.uid) || is_root(old.euid) || is_root(old.suid);
        let new_all_nonroot = !is_root(self.uid) && !is_root(self.euid) && !is_root(self.suid);

        if old_any_root && new_all_nonroot {
            if old.securebits & SECBIT_KEEP_CAPS == 0 && !old.keep_capabilities {
                self.cap_permitted = 0;
            }
            self.cap_effective = 0;
            self.cap_ambient = 0;
        } else if is_root(old.euid) && !is_root(self.euid) {
            self.cap_effective = 0;
            self.cap_ambient = 0;
        } else if !is_root(old.euid) && is_root(self.euid) {
            self.cap_effective = self.cap_permitted;
        }

        self.cap_permitted &= CAP_MASK;
        self.cap_effective &= self.cap_permitted;
        self.cap_inheritable &= CAP_MASK;
        self.cap_bounding &= CAP_MASK;
        self.cap_ambient &= self.cap_permitted & self.cap_inheritable;
    }

    /// Limit all capability sets to the kernel-known range and internal
    /// invariants.
    pub fn sanitize_capabilities(&mut self) {
        self.cap_inheritable &= CAP_MASK;
        self.cap_permitted &= CAP_MASK;
        self.cap_effective &= self.cap_permitted;
        self.cap_bounding &= CAP_MASK;
        self.cap_ambient &= self.cap_permitted & self.cap_inheritable;
    }

    /// Check whether this credential has the privilege to change user IDs
    /// (equivalent to `CAP_SETUID`).
    pub fn has_local_cap_setuid(&self) -> bool {
        self.has_local_cap(CAP_SETUID)
    }

    /// Check whether this credential has the privilege to change group IDs
    /// (equivalent to `CAP_SETGID`).
    pub fn has_local_cap_setgid(&self) -> bool {
        self.has_local_cap(CAP_SETGID)
    }

    /// Check whether this credential may create raw network sockets
    /// (equivalent to `CAP_NET_RAW`).
    pub fn has_cap_net_raw(&self) -> bool {
        self.has_cap(CAP_NET_RAW)
    }

    /// Check whether this credential may raise scheduling priority
    /// (equivalent to `CAP_SYS_NICE`).
    pub fn has_cap_sys_nice(&self) -> bool {
        self.has_cap(CAP_SYS_NICE)
    }

    /// Check whether this credential may change process resource limits
    /// (equivalent to `CAP_SYS_RESOURCE`).
    pub fn has_cap_sys_resource(&self) -> bool {
        self.has_cap(CAP_SYS_RESOURCE)
    }

    /// Check whether this credential may set the system clock
    /// (equivalent to `CAP_SYS_TIME`).
    pub fn has_cap_sys_time(&self) -> bool {
        self.has_cap(CAP_SYS_TIME)
    }

    /// Check whether this credential may bypass `RLIMIT_MEMLOCK`.
    pub fn has_cap_ipc_lock(&self) -> bool {
        self.has_cap(CAP_IPC_LOCK)
    }

    /// Check whether this credential may bypass file read/write/execute
    /// permission checks (equivalent to `CAP_DAC_OVERRIDE`).
    pub fn has_cap_dac_override(&self) -> bool {
        self.has_cap(CAP_DAC_OVERRIDE)
    }

    /// Check whether this credential may bypass directory read and search
    /// permission checks (equivalent to `CAP_DAC_READ_SEARCH`).
    pub fn has_cap_dac_read_search(&self) -> bool {
        self.has_cap(CAP_DAC_READ_SEARCH)
    }

    /// Check whether this credential may perform broad system administration
    /// operations (equivalent to `CAP_SYS_ADMIN`).
    pub fn has_cap_sys_admin(&self) -> bool {
        self.has_cap(CAP_SYS_ADMIN)
    }

    /// Checks authority to change the filesystem root.
    pub fn has_cap_sys_chroot(&self) -> bool {
        self.has_cap(CAP_SYS_CHROOT)
    }

    /// Checks authority to create block or character device inodes.
    pub fn has_cap_mknod(&self) -> bool {
        self.has_cap(CAP_MKNOD)
    }

    /// Check whether this credential may bypass perf monitoring restrictions.
    ///
    /// Linux keeps `CAP_SYS_ADMIN` as a compatibility fallback for
    /// `CAP_PERFMON`.
    pub fn has_cap_perfmon(&self) -> bool {
        self.has_cap(CAP_PERFMON) || self.has_cap_sys_admin()
    }

    /// Check whether this credential may send signals across UID boundaries.
    pub fn has_cap_kill(&self) -> bool {
        self.has_cap(CAP_KILL)
    }

    /// Check whether this credential may reboot the system
    /// (equivalent to `CAP_SYS_BOOT`).
    pub fn has_cap_sys_boot(&self) -> bool {
        self.has_cap(CAP_SYS_BOOT)
    }

    /// Check whether this credential may perform raw I/O — direct access to
    /// physical memory / device addresses (equivalent to `CAP_SYS_RAWIO`, the
    /// capability Linux requires for `/dev/mem`-class access). Gates handing a
    /// raw physical address to a DMA engine, which can otherwise reach arbitrary
    /// system memory.
    #[cfg(any(feature = "rknpu", all(test, not(axtest), feature = "rga")))]
    pub fn has_cap_sys_rawio(&self) -> bool {
        self.has_cap(CAP_SYS_RAWIO)
    }

    /// Check whether this credential may load or unload kernel modules
    /// (equivalent to `CAP_SYS_MODULE`).
    pub fn has_cap_sys_module(&self) -> bool {
        self.has_cap(CAP_SYS_MODULE)
    }

    /// Check whether this credential may inspect another process.
    pub fn has_cap_sys_ptrace(&self) -> bool {
        self.has_cap(CAP_SYS_PTRACE)
    }

    /// Check whether this credential has the privilege to change file
    /// ownership (equivalent to `CAP_CHOWN`).
    pub fn has_cap_chown(&self) -> bool {
        self.has_cap(CAP_CHOWN)
    }

    /// Check whether this credential has the privilege to bypass file
    /// ownership checks (equivalent to `CAP_FOWNER`).
    pub fn has_cap_fowner(&self) -> bool {
        self.has_cap(CAP_FOWNER)
    }

    /// Check whether the caller may adjust capability sets.
    pub fn has_local_cap_setpcap(&self) -> bool {
        self.has_local_cap(CAP_SETPCAP)
    }

    /// Return true if `gid` is the process's fsgid or is in its
    /// supplementary group list. Uses fsgid (not egid) because this
    /// method is used for filesystem permission checks.
    pub fn in_group(&self, gid: u32) -> bool {
        self.fsgid == gid || self.groups.contains(&gid)
    }

    /// Return the per-credential `PR_SET_KEEPCAPS` state.
    pub fn keep_capabilities(&self) -> bool {
        self.keep_capabilities
    }

    /// Clears the exec-inherited KEEP_CAPS value without changing its lock bit.
    /// Returns whether either stored representation changed.
    pub(crate) fn clear_exec_keep_capabilities(&mut self) -> bool {
        let changed = self.keep_capabilities || self.securebits & SECBIT_KEEP_CAPS != 0;
        self.keep_capabilities = false;
        self.securebits &= !SECBIT_KEEP_CAPS;
        changed
    }

    /// Update the per-credential `PR_SET_KEEPCAPS` state.
    pub fn set_keep_capabilities(&mut self, enabled: bool) {
        self.keep_capabilities = enabled;
    }
}

impl Default for Cred {
    fn default() -> Self {
        Self::root()
    }
}

#[cfg(all(test, not(axtest)))]
fn credential_capability_rules_hold_for_test() -> bool {
    let root = Cred::root();
    let mut unprivileged = Cred::unprivileged(1000, 100);
    let last_root_identity_clears_caps = [(0, 1000, 1000), (1000, 0, 1000), (1000, 1000, 0)]
        .into_iter()
        .all(|(uid, euid, suid)| {
            let mut previous = root.clone();
            (previous.uid, previous.euid, previous.suid) = (uid, euid, suid);
            let mut ordinary = previous.clone();
            ordinary.uid = 1000;
            ordinary.euid = 1000;
            ordinary.suid = 1000;
            ordinary.apply_id_change_capability_rules(&previous);
            ordinary.cap_permitted == 0 && ordinary.cap_effective == 0
        });
    let old_root = root.clone();
    let mut dropped = root.clone();
    dropped.uid = 1000;
    dropped.euid = 1000;
    dropped.suid = 1000;
    dropped.cap_inheritable = Cred::cap_mask();
    dropped.cap_ambient = Cred::cap_mask();
    dropped.apply_id_change_capability_rules(&old_root);

    let mut keepcaps_root = root.clone();
    keepcaps_root.set_keep_capabilities(true);
    let mut kept = keepcaps_root.clone();
    kept.uid = 1000;
    kept.euid = 1000;
    kept.suid = 1000;
    kept.cap_ambient = Cred::cap_mask();
    kept.apply_id_change_capability_rules(&keepcaps_root);

    let old_user = Cred::unprivileged(1000, 100);
    let mut regained_effective = old_user.clone();
    regained_effective.euid = 0;
    regained_effective.cap_permitted = cap_bit(CAP_SETUID) | cap_bit(CAP_SETPCAP);
    regained_effective.apply_id_change_capability_rules(&old_user);

    unprivileged.fsgid = 200;
    unprivileged.groups = Arc::from([10, 20].as_slice());
    unprivileged.cap_permitted = cap_bit(CAP_SETUID);
    unprivileged.cap_effective = cap_bit(CAP_SETUID) | cap_bit(CAP_SETPCAP);
    unprivileged.cap_inheritable = !0;
    unprivileged.cap_ambient = !0;
    unprivileged.sanitize_capabilities();

    // Exercise every has_cap_* helper at least once on a root credential so
    // the bit checks are covered. All of these must be true for root.
    #[cfg(any(feature = "rga", feature = "rknpu"))]
    let root_rawio = root.has_cap_sys_rawio();
    #[cfg(not(any(feature = "rga", feature = "rknpu")))]
    let root_rawio = true;
    let root_capability_helpers = root.has_local_cap_setuid()
        && root.has_local_cap_setgid()
        && root.has_cap_net_raw()
        && root.has_cap_sys_nice()
        && root.has_cap_sys_resource()
        && root.has_cap_sys_time()
        && root.has_cap_ipc_lock()
        && root.has_cap_sys_admin()
        && root.has_cap_sys_boot()
        && root_rawio
        && root.has_cap_sys_module()
        && root.has_cap_chown()
        && root.has_cap_dac_override()
        && root.has_cap_fowner()
        && root.has_local_cap_setpcap();

    // Root starts with every known effective capability, including
    // CAP_SYS_PTRACE.
    let root_ptrace = root.has_cap_sys_ptrace();

    // Build a credential with only CAP_NET_RAW effective to confirm the
    // remaining capability helpers report false for non-root.
    let mut net_raw_only = Cred::unprivileged(1000, 100);
    net_raw_only.cap_effective = cap_bit(CAP_NET_RAW);
    #[cfg(any(feature = "rga", feature = "rknpu"))]
    let net_raw_lacks_rawio = !net_raw_only.has_cap_sys_rawio();
    #[cfg(not(any(feature = "rga", feature = "rknpu")))]
    let net_raw_lacks_rawio = true;
    let selective_capability_helpers = net_raw_only.has_cap_net_raw()
        && !net_raw_only.has_local_cap_setuid()
        && !net_raw_only.has_local_cap_setgid()
        && !net_raw_only.has_cap_sys_admin()
        && !net_raw_only.has_cap_sys_boot()
        && net_raw_lacks_rawio
        && !net_raw_only.has_cap_sys_module()
        && !net_raw_only.has_cap_sys_nice()
        && !net_raw_only.has_cap_sys_resource()
        && !net_raw_only.has_cap_sys_time()
        && !net_raw_only.has_cap_ipc_lock()
        && !net_raw_only.has_cap_chown()
        && !net_raw_only.has_cap_dac_override()
        && !net_raw_only.has_cap_fowner()
        && !net_raw_only.has_local_cap_setpcap()
        && !net_raw_only.has_cap_sys_ptrace();

    // The original root/unprivileged rules must still hold.
    root_capability_helpers
        && last_root_identity_clears_caps
        && root_ptrace
        && !Cred::unprivileged(1000, 100).has_local_cap_setuid()
        && selective_capability_helpers
        && dropped.cap_permitted == 0
        && dropped.cap_effective == 0
        && dropped.cap_ambient == 0
        && kept.cap_permitted == Cred::cap_mask()
        && kept.cap_effective == 0
        && kept.cap_ambient == 0
        && kept.keep_capabilities()
        && regained_effective.cap_effective == regained_effective.cap_permitted
        && unprivileged.cap_effective == cap_bit(CAP_SETUID)
        && unprivileged.cap_ambient == unprivileged.cap_permitted & unprivileged.cap_inheritable
        && unprivileged.in_group(200)
        && unprivileged.in_group(10)
        && !unprivileged.in_group(30)
}

#[cfg(all(test, not(axtest)))]
mod tests {
    use super::{Cred, SECBIT_KEEP_CAPS, SECBIT_NO_SETUID_FIXUP};

    #[test]
    fn real_id_access_applies_identity_and_capability_fixups() {
        let mut setuid_root = Cred::root();
        setuid_root.uid = 1000;
        setuid_root.gid = 100;
        let access = setuid_root.for_real_id_access();
        assert_eq!((access.fsuid, access.fsgid), (1000, 100));
        assert_eq!(access.cap_effective, 0);

        let mut dropped_effective = Cred::root();
        dropped_effective.euid = 1000;
        dropped_effective.fsuid = 1000;
        dropped_effective.egid = 100;
        dropped_effective.fsgid = 100;
        dropped_effective.cap_effective = 0;
        let access = dropped_effective.for_real_id_access();
        assert_eq!((access.fsuid, access.fsgid), (0, 0));
        assert_eq!(access.cap_effective, access.cap_permitted);

        setuid_root.securebits = SECBIT_NO_SETUID_FIXUP;
        let access = setuid_root.for_real_id_access();
        assert_eq!((access.fsuid, access.fsgid), (1000, 100));
        assert_eq!(access.cap_effective, setuid_root.cap_effective);
    }

    #[test]
    fn exec_clears_keep_caps_value_without_unlocking_policy() {
        let mut cred = Cred::root();
        let preserved = SECBIT_NO_SETUID_FIXUP | (SECBIT_KEEP_CAPS << 1);
        cred.securebits = preserved | SECBIT_KEEP_CAPS;
        cred.set_keep_capabilities(true);
        cred.clear_exec_keep_capabilities();
        assert!(!cred.keep_capabilities());
        assert_eq!(cred.securebits, preserved);
    }

    #[test]
    fn credential_capability_rules_hold() {
        assert!(super::credential_capability_rules_hold_for_test());
    }
}
