//! Kernel integration for the reusable cgroup domain model.

use alloc::{string::String, sync::Arc, vec::Vec};
use core::fmt::Write;

use ax_cgroup::{CgroupChildKind, CgroupError, CgroupForkGuard, CgroupNode, ProcessId};
pub use ax_cgroup::{relative_path, root};
use axfs_ng_vfs::NodePermission;

use crate::{
    StarryError,
    task::{Cred, PidIdentity, PidIdentityId, PidView, ProcessData, Tgid, TgidNumber, UserTaskRef},
};

const INTERFACE_FILES: [&str; 7] = [
    "cgroup.procs",
    "cgroup.controllers",
    "cgroup.subtree_control",
    "pids.max",
    "pids.current",
    "pids.peak",
    "pids.events",
];

/// Retains the final cgroup and its path without pinning removable directories.
#[derive(Clone)]
pub(crate) struct MembershipSnapshot {
    lineage: Arc<[Arc<CgroupNode>]>,
}

impl MembershipSnapshot {
    pub(crate) fn new(node: Arc<CgroupNode>) -> Self {
        let mut lineage = Vec::new();
        let mut next = Some(node);
        while let Some(node) = next {
            next = node.parent();
            lineage.push(node);
        }
        Self {
            lineage: lineage.into(),
        }
    }

    pub(crate) fn proc_line(&self, root: &Arc<CgroupNode>) -> String {
        let group = &self.lineage[0];
        let path = relative_path(root, group);
        let removed = self.lineage.get(1).is_some_and(|parent| {
            !parent
                .lookup_child(group.name())
                .is_ok_and(|entry| Arc::ptr_eq(&entry, group))
        });
        let suffix = if removed { " (deleted)" } else { "" };
        alloc::format!("0::{path}{suffix}\n")
    }
}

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
    let thread = current.as_thread();
    let cred = thread.cred();
    let scope = crate::pseudofs::cgroup::clone_scope(current);
    Ok(thread.proc_data.begin_cgroup_process_at(
        process_id(child),
        target,
        scope.as_deref(),
        |node| may_write_procs(&cred, node),
    )?)
}

fn may_write_procs(cred: &Cred, node: &CgroupNode) -> bool {
    let permissions = node.procs_permissions();
    cred.can_write_regular(
        permissions.uid,
        permissions.gid,
        NodePermission::from_bits_truncate(permissions.mode),
    )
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

pub(crate) fn write_procs(
    current: &UserTaskRef,
    node: Arc<CgroupNode>,
    data: &[u8],
    scopes: &[&CgroupNode],
    opener_cred: &Cred,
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
        .migrate_cgroup(node, scopes, |ancestor| {
            may_write_procs(opener_cred, ancestor)
        })
        .map_err(StarryError::from)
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
