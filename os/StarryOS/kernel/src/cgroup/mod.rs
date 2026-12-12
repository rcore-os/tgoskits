//! Kernel integration for the reusable cgroup domain model.

use alloc::{string::String, sync::Arc};
use core::{
    fmt::Write,
    sync::atomic::{AtomicU8, Ordering},
};

use ax_cgroup::{CgroupChildKind, CgroupError, CgroupForkGuard, CgroupNode, ProcessId};
pub use ax_cgroup::{relative_path, root};

use crate::{
    StarryError,
    namespace::{CgroupNamespace, NsProxy, ROOT_CGROUP_NS},
    sync::RawSpinLock,
    task::{Cred, PidIdentity, PidIdentityId, PidView, ProcessData, Tgid, TgidNumber, UserTaskRef},
};

bitflags::bitflags! {
    /// Mount options shared by all views of the unified hierarchy.
    #[derive(Clone, Copy, Default)]
    pub(crate) struct MountOptions: u8 {
        const NS_DELEGATE = 1;
        const MEMORY_RECURSIVE_PROT = 2;
    }
}

impl axfs_ng_vfs::MountReconfiguration for MountOptions {
    fn configure(
        &mut self,
        parameter: axfs_ng_vfs::MountParameter<'_>,
    ) -> axfs_ng_vfs::VfsResult<()> {
        use axfs_ng_vfs::{MountParameter, VfsError};
        self.insert(match parameter {
            MountParameter::Flag("nsdelegate") => Self::NS_DELEGATE,
            MountParameter::Flag("memory_recursiveprot") => Self::MEMORY_RECURSIVE_PROT,
            _ => return Err(VfsError::InvalidInput),
        });
        Ok(())
    }

    fn apply(&mut self, _root: &axfs_ng_vfs::Location) -> axfs_ng_vfs::VfsResult<()> {
        let namespace = crate::task::current_user_task()
            .as_thread()
            .proc_data
            .namespace_snapshot();
        apply_mount_options(&namespace, *self)?;
        *self = Self::empty();
        Ok(())
    }
}

static MOUNT_OPTIONS: AtomicU8 = AtomicU8::new(0);

pub(crate) type NamespaceRef = Arc<RawSpinLock<CgroupNamespace>>;

pub(crate) fn mount_options() -> MountOptions {
    MountOptions::from_bits_retain(MOUNT_OPTIONS.load(Ordering::Relaxed))
}

pub(crate) fn apply_mount_options(
    namespace: &NsProxy,
    options: MountOptions,
) -> axfs_ng_vfs::VfsResult<()> {
    if Arc::ptr_eq(&namespace.cgroup_ns, &ROOT_CGROUP_NS) {
        // The initial cgroup hierarchy belongs to the initial user namespace.
        if !namespace.in_initial_user_ns() {
            return Err(axfs_ng_vfs::VfsError::OperationNotPermitted);
        }
        // The option word is the complete state; it publishes no associated data.
        MOUNT_OPTIONS.store(options.bits(), Ordering::Relaxed);
    }
    Ok(())
}

pub(crate) fn delegated_root(namespace: &NamespaceRef) -> Option<Arc<CgroupNode>> {
    (mount_options().contains(MountOptions::NS_DELEGATE)
        && !Arc::ptr_eq(namespace, &ROOT_CGROUP_NS))
    .then(|| namespace.lock_irqsave().root())
}

/// Credentials and cgroup namespace used to authorize a membership change.
pub(crate) struct MigrationAuthority {
    pub(crate) namespace: NamespaceRef,
    credentials: Arc<Cred>,
    initial_user_ns: bool,
}

impl MigrationAuthority {
    pub(crate) fn new(current: &UserTaskRef, credentials: Arc<Cred>) -> Self {
        let thread = current.as_thread();
        let namespace = thread.proc_data.namespace_snapshot();
        Self {
            namespace: namespace.cgroup_ns.clone(),
            credentials,
            initial_user_ns: namespace.in_initial_user_ns(),
        }
    }

    pub(crate) fn may_write_procs(&self, node: &CgroupNode) -> crate::StarryResult<()> {
        let access = node.procs_access();
        let cred = &self.credentials;
        let class = access.mode >> cred.permission_class_shift(access.uid, access.gid);
        if class & 0o2 != 0 || (self.initial_user_ns && cred.has_cap_dac_override()) {
            Ok(())
        } else {
            Err(StarryError::PermissionDenied)
        }
    }

    pub(crate) fn check_migration(
        &self,
        source: &Arc<CgroupNode>,
        target: &Arc<CgroupNode>,
    ) -> crate::StarryResult<()> {
        let ancestors = |node: &Arc<CgroupNode>| {
            core::iter::successors(Some(node.clone()), |node| node.parent())
        };
        let source_depth = ancestors(source).count();
        let target_depth = ancestors(target).count();
        let common = ancestors(source)
            .skip(source_depth.saturating_sub(target_depth))
            .zip(ancestors(target).skip(target_depth.saturating_sub(source_depth)))
            .find_map(|(left, right)| Arc::ptr_eq(&left, &right).then_some(left))
            .ok_or(StarryError::NotFound)?;
        self.may_write_procs(&common)?;
        if let Some(root) = delegated_root(&self.namespace)
            && !ancestors(&common).any(|node| Arc::ptr_eq(&node, &root))
        {
            return Err(StarryError::NotFound);
        }
        Ok(())
    }
}

const INTERFACE_FILES: [&str; 7] = [
    "cgroup.procs",
    "cgroup.controllers",
    "cgroup.subtree_control",
    "pids.max",
    "pids.current",
    "pids.peak",
    "pids.events",
];

fn process_id(identity: &PidIdentity) -> ProcessId {
    ProcessId::new(identity.id().get()).expect("PID identity generation must be non-zero")
}

fn process_identity(process: ProcessId) -> Option<Arc<PidIdentity>> {
    let identity_id = PidIdentityId::try_from(process.get()).ok()?;
    crate::task::ROOT_PID_NS.lookup_identity(identity_id)
}

/// Attach the first userspace process by stable PID generation.
pub fn attach_initial_process(identity: &Arc<PidIdentity>) -> Result<(), CgroupError> {
    ax_cgroup::attach_initial_process(process_id(identity))
}

/// Reserve one task charge through the process-owned membership transaction.
pub fn begin_task(
    process: &ProcessData,
    child: &Arc<PidIdentity>,
    child_kind: CgroupChildKind,
) -> Result<CgroupForkGuard, CgroupError> {
    process.begin_cgroup_task(process_id(child), child_kind)
}

/// Reserve a process task directly in an explicit target cgroup.
pub fn begin_process_at(
    current: &UserTaskRef,
    target: Arc<CgroupNode>,
    child: &Arc<PidIdentity>,
) -> crate::StarryResult<CgroupForkGuard> {
    let authority = MigrationAuthority::new(current, current.as_thread().cred());
    current
        .as_thread()
        .proc_data
        .begin_cgroup_process_at(target, process_id(child), &authority)
}

/// Rename one exact task generation after execve de-threading.
pub fn rename_task(
    process: &ProcessData,
    old_task: &Arc<PidIdentity>,
    new_task: &Arc<PidIdentity>,
) -> Result<(), CgroupError> {
    process.rename_cgroup_task(process_id(old_task), process_id(new_task))
}

/// Initialize the cgroup hierarchy and task ledger.
pub fn init() {
    ax_cgroup::init();
}

pub fn is_interface_file_name(name: &str) -> bool {
    INTERFACE_FILES.contains(&name)
}

pub fn controllers_text(node: &CgroupNode) -> String {
    let mut text = String::new();
    for controller in node.available_controllers() {
        let _ = writeln!(text, "{controller}");
    }
    text
}

pub fn procs_text(current: &UserTaskRef, node: &CgroupNode) -> String {
    let mut text = String::new();
    let view = PidView::new(current.as_thread().active_pid_namespace());
    for process in node.members() {
        let Some(identity) = process_identity(process) else {
            continue;
        };
        if !identity.has_role::<Tgid>() {
            continue;
        }
        let Some(tgid) = view.visible_process_number(&identity) else {
            continue;
        };
        let _ = writeln!(text, "{tgid}");
    }
    text
}

pub fn subtree_control_text(node: &CgroupNode) -> String {
    let mut text = String::new();
    for controller in node.enabled_subtree_controllers() {
        let _ = writeln!(text, "{controller}");
    }
    text
}

pub fn write_procs(
    current: &UserTaskRef,
    authority: &MigrationAuthority,
    node: Arc<CgroupNode>,
    data: &[u8],
) -> Result<(), StarryError> {
    let local_pid = core::str::from_utf8(data)
        .map_err(|_| StarryError::InvalidInput)?
        .trim()
        .parse::<u32>()
        .map_err(|_| StarryError::InvalidInput)?;
    let identity = if local_pid == 0 {
        current.as_thread().proc_data.identity()
    } else {
        PidView::new(current.as_thread().active_pid_namespace())
            .resolve_process(TgidNumber::try_from(local_pid)?)?
    };
    identity
        .live_data()
        .ok_or(StarryError::NoSuchProcess)?
        .migrate_cgroup(node, authority)
}

pub fn write_subtree_control(node: &CgroupNode, data: &[u8]) -> Result<(), StarryError> {
    let data = core::str::from_utf8(data).map_err(|_| StarryError::InvalidInput)?;
    node.write_subtree_control(data).map_err(StarryError::from)
}

pub fn pids_max_text(node: &CgroupNode) -> Result<String, StarryError> {
    node.pids_max_text().map_err(StarryError::from)
}

pub fn pids_current_text(node: &CgroupNode) -> Result<String, StarryError> {
    node.pids_current_text().map_err(StarryError::from)
}

pub fn pids_peak_text(node: &CgroupNode) -> Result<String, StarryError> {
    node.pids_peak_text().map_err(StarryError::from)
}

pub fn pids_events_text(node: &CgroupNode) -> Result<String, StarryError> {
    node.pids_events_text().map_err(StarryError::from)
}

pub fn write_pids_max(node: &CgroupNode, data: &[u8]) -> Result<(), StarryError> {
    let data = core::str::from_utf8(data).map_err(|_| StarryError::InvalidInput)?;
    node.write_pids_max(data).map_err(StarryError::from)
}
