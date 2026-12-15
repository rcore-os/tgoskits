//! Dynamic binding validation and bounded directory enumeration.

use alloc::{
    borrow::Cow,
    string::ToString,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::any::Any;

use axfs_ng_vfs::{
    DirEntry, DirEntrySink, DirNodeOps, DirectoryCursor, FilesystemOps, Metadata, MetadataUpdate,
    NameKey, NamespaceAccess, NodeOps, NodeType, Reference, VfsError, VfsResult, WeakDirEntry,
    path::{DOT, DOTDOT},
};
use inherit_methods_macro::inherit_methods;

use super::inode::ProcNode;
use crate::{
    file::FD_TABLE,
    pseudofs::{
        DirMaker, SimpleFs, SimpleFsNode,
        static_dir::{FIRST_CHILD, child_reference},
    },
    task::{PidIdentity, PidNumber, PidView, Process, Tgid, Tid, UserTaskRef, WeakUserTaskRef},
};

pub(super) fn upgrade_proc_task(task: &WeakUserTaskRef) -> VfsResult<Option<UserTaskRef>> {
    live_task(task, |_| {})
}

pub(super) fn require_proc_task(task: &WeakUserTaskRef) -> VfsResult<UserTaskRef> {
    upgrade_proc_task(task)?.ok_or(VfsError::NotFound)
}
/// Upper bound on the identities copied by one enumeration batch. Keeps the
/// work of a single `getdents64` continuation bounded by the sink capacity
/// plus one batch, independent of the directory's live size.
pub(super) const PROC_DIR_BATCH: usize = 64;
/// Owner evidence for a transient proc binding, independent of its inode.
pub(super) enum ProcBinding {
    Pid(PidView, PidNumber, Weak<PidIdentity>, ProcPidRole),
    Group(Weak<Process>),
    Task(WeakUserTaskRef),
    Fd(WeakUserTaskRef, usize, Weak<()>),
}

pub(super) enum ProcPidRole {
    Group,
    RootThread(WeakUserTaskRef),
    MemberThread(WeakUserTaskRef),
}

impl ProcBinding {
    pub(super) fn attach(self, entry: &DirEntry) {
        entry.user_data().insert(self);
    }

    fn is_live(&self, access: NamespaceAccess<'_>) -> VfsResult<bool> {
        match self {
            Self::Pid(view, number, identity, role) => {
                let Ok(current) = view.resolve_identity(*number) else {
                    return Ok(false);
                };
                if !core::ptr::eq(identity.as_ptr(), Arc::as_ptr(&current)) {
                    return Ok(false);
                }
                Ok(match role {
                    ProcPidRole::Group => {
                        let process = current.public_process().ok();
                        let live = current.has_role::<Tgid>() && process.is_some();
                        access.defer_drop(process);
                        live
                    }
                    ProcPidRole::RootThread(expected) | ProcPidRole::MemberThread(expected) => {
                        // de_thread can replace the runtime task of the same
                        // PID identity. A TID view still belongs to the task
                        // generation that supplied it, not the successor.
                        let task = current.live_task();
                        let live = current.has_role::<Tid>()
                            && task
                                .as_ref()
                                .is_some_and(|task| task.downgrade() == *expected)
                            && (!matches!(role, ProcPidRole::RootThread(_))
                                || !current.has_role::<Tgid>());
                        access.defer_drop(task);
                        live
                    }
                })
            }
            Self::Group(group) => {
                let Some(group) = group.upgrade() else {
                    return Ok(false);
                };
                let live = group.identity().has_role::<Tgid>();
                access.defer_drop(group);
                Ok(live)
            }
            Self::Task(task) => Ok(upgrade_lookup_task(task, access)?.is_some()),
            Self::Fd(task, number, installation) => {
                let Some(task) = upgrade_lookup_task(task, access)? else {
                    return Ok(false);
                };
                let table = task.as_thread().clone_scope_item(&FD_TABLE);
                let file = table.pin_proc_descriptor(*number, installation);
                let current = file.is_some();
                access.defer_drop((table, file));
                Ok(current)
            }
        }
    }
}

fn upgrade_lookup_task(
    task: &WeakUserTaskRef,
    access: NamespaceAccess<'_>,
) -> VfsResult<Option<UserTaskRef>> {
    live_task(task, |owner| access.defer_drop(owner.clone()))
}

fn live_task(
    task: &WeakUserTaskRef,
    retain: impl FnOnce(&UserTaskRef),
) -> VfsResult<Option<UserTaskRef>> {
    let task = (*task).upgrade().map_err(|_| VfsError::BadState)?;
    // Even an expired binding can own the last reference during validation.
    if let Some(owner) = &task {
        retain(owner);
    }
    Ok(task.filter(|task| task.as_thread().pid_identity().live_task().as_ref() == Some(task)))
}

pub(super) fn require_lookup_task(
    task: &WeakUserTaskRef,
    access: NamespaceAccess<'_>,
) -> VfsResult<UserTaskRef> {
    upgrade_lookup_task(task, access)?.ok_or(VfsError::NotFound)
}

pub(super) trait ProcDirOps: Send + Sync + 'static {
    /// Copies at most `limit` child identities whose cookies are strictly
    /// greater than `after`, in ascending cookie order. Foreign locks are
    /// held only to copy identifiers; names and allocations are built
    /// outside them.
    fn children_after(&self, after: u64, limit: usize) -> VfsResult<Vec<(u64, Cow<'_, str>)>>;

    /// The cookie just past the last visible entry, anchoring `SEEK_END`.
    fn end_cookie(&self) -> u64;

    fn lookup_child(
        &self,
        name: &str,
        reference: Reference,
        access: NamespaceAccess<'_>,
    ) -> VfsResult<DirEntry>;

    fn child_binding(&self, _name: &str) -> Option<ProcBinding> {
        None
    }

    fn is_cacheable(&self) -> bool {
        false
    }

    fn is_cacheable_child(&self, _name: &str) -> bool {
        false
    }
}

pub(super) struct ProcDirectory<C> {
    node: ProcNode,
    this: WeakDirEntry,
    ops: Arc<C>,
}

impl<C: ProcDirOps> ProcDirectory<C> {
    fn lookup_binding(&self, name: &str, access: NamespaceAccess<'_>) -> VfsResult<DirEntry> {
        let entry = self
            .ops
            .lookup_child(name, child_reference(&self.this, name)?, access)?;
        if let Some(binding) = self.ops.child_binding(name) {
            binding.attach(&entry);
        }
        Ok(entry)
    }

    /// A mount-static directory that owns its node, such as the procfs root.
    pub(super) fn maker(fs: Arc<SimpleFs>, bits: u16, ops: C) -> DirMaker {
        let ops = Arc::new(ops);
        Arc::new(move |this| {
            Arc::new(Self {
                node: ProcNode::new_owned(fs.clone(), NodeType::Directory, bits),
                this,
                ops: ops.clone(),
            })
        })
    }

    /// A dynamic directory sharing the registry's identity across lookups.
    pub(super) fn maker_with_identity(ops: C, identity: (u64, Arc<SimpleFsNode>)) -> DirMaker {
        let ops = Arc::new(ops);
        Arc::new(move |this| {
            Arc::new(Self {
                node: ProcNode::from_identity(identity.clone()),
                this,
                ops: ops.clone(),
            })
        })
    }
}

#[inherit_methods(from = "self.node")]
impl<C: ProcDirOps> NodeOps for ProcDirectory<C> {
    fn inode(&self) -> u64;
    fn metadata(&self) -> VfsResult<Metadata>;
    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()>;
    fn filesystem(&self) -> &dyn FilesystemOps;
    fn sync(&self, data_only: bool) -> VfsResult<()>;

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl<C: ProcDirOps> DirNodeOps for ProcDirectory<C> {
    fn namespace_mut_ops(&self) -> VfsResult<&dyn axfs_ng_vfs::NamespaceDirMutOps> {
        Err(VfsError::OperationNotPermitted)
    }

    fn lookup_in(&self, access: NamespaceAccess<'_>, key: &NameKey) -> VfsResult<DirEntry> {
        access.check_domain(self.filesystem().domain())?;
        self.lookup_binding(key.as_str(), access)
    }

    fn revalidate_child_in(
        &self,
        access: NamespaceAccess<'_>,
        _: &NameKey,
        expected: &DirEntry,
    ) -> VfsResult<bool> {
        access.check_domain(self.filesystem().domain())?;
        if !core::ptr::addr_eq(expected.filesystem(), self.filesystem()) {
            return Ok(false);
        }
        let binding = expected
            .user_data()
            .get::<ProcBinding>()
            .ok_or(VfsError::OperationNotSupported)?;
        binding.is_live(access)
    }

    fn is_cacheable(&self) -> bool {
        self.ops.is_cacheable()
    }

    fn is_cacheable_child(&self, name: &str) -> bool {
        self.ops.is_cacheable_child(name)
    }

    fn read_dir(&self, cursor: DirectoryCursor, sink: &mut dyn DirEntrySink) -> VfsResult<usize> {
        read_dir_batched(&self.this, &*self.ops, cursor, sink)
    }

    fn directory_end_cursor(&self) -> VfsResult<DirectoryCursor> {
        Ok(DirectoryCursor::new(self.ops.end_cookie()))
    }
}

/// Reads a dynamic directory in bounded batches. Dots keep their reserved
/// cookies; children resume from the last delivered cookie, so seek and
/// paging semantics are unchanged. Work per continuation is bounded by the
/// sink capacity plus one [`PROC_DIR_BATCH`] slice.
fn read_dir_batched<C: ProcDirOps>(
    this: &WeakDirEntry,
    ops: &C,
    cursor: DirectoryCursor,
    sink: &mut dyn DirEntrySink,
) -> VfsResult<usize> {
    let this = this.upgrade().ok_or(VfsError::NotFound)?;
    let directory = this.as_dir()?;
    let mut count = 0;
    let mut previous = cursor.offset();
    for (cookie, name) in [(0u64, DOT), (1u64, DOTDOT)] {
        if cookie < previous {
            continue;
        }
        let child = if name == DOT {
            this.clone()
        } else {
            this.parent().unwrap_or_else(|| this.clone())
        };
        if !sink.accept(
            name.as_bytes(),
            child.inode(),
            child.node_type(),
            DirectoryCursor::new(cookie + 1),
        ) {
            return Ok(count);
        }
        count += 1;
        previous = cookie + 1;
    }
    loop {
        let batch = ops.children_after(previous.saturating_sub(1), PROC_DIR_BATCH)?;
        if batch.is_empty() {
            return Ok(count);
        }
        for (cookie, name) in &batch {
            if *cookie < previous {
                continue;
            }
            // Entries that vanished since the batch was copied are consumed
            // like Linux readdir does; only accepted entries advance the
            // caller-visible cursor.
            previous = *cookie + 1;
            let child = match directory.lookup(name.as_ref()) {
                Ok(entry) => entry,
                Err(VfsError::NotFound) => continue,
                Err(error) => return Err(error),
            };
            if !sink.accept(
                name.as_bytes(),
                child.inode(),
                child.node_type(),
                DirectoryCursor::new(*cookie + 1),
            ) {
                return Ok(count);
            }
            count += 1;
        }
        if batch.len() < PROC_DIR_BATCH {
            return Ok(count);
        }
    }
}

/// Slices a fixed, ordered name list into one bounded batch of cookies
/// strictly after `after`. Static tables are traversed in place; no full
/// list is materialized.
pub(super) fn static_name_batch<'a>(
    names: impl Iterator<Item = &'a str>,
    after: u64,
    limit: usize,
) -> Vec<(u64, Cow<'a, str>)> {
    let start = after.saturating_sub(FIRST_CHILD - 1) as usize;
    names
        .skip(start)
        .take(limit)
        .enumerate()
        .map(|(offset, name)| (FIRST_CHILD + (start + offset) as u64, Cow::Borrowed(name)))
        .collect()
}

/// Builds one bounded batch from ascending namespace-visible numbers. Names
/// are rendered only for the delivered batch, not for the whole directory.
pub(super) fn numeric_name_batch(
    numbers: &[u32],
    after: u64,
    limit: usize,
) -> Vec<(u64, Cow<'static, str>)> {
    let after_number = after.checked_sub(FIRST_CHILD);
    let start = numbers.partition_point(|&number| {
        after_number.is_some_and(|boundary| u64::from(number) <= boundary)
    });
    numbers[start..]
        .iter()
        .take(limit)
        .map(|&number| {
            (
                FIRST_CHILD + u64::from(number),
                Cow::Owned(number.to_string()),
            )
        })
        .collect()
}
pub(super) fn parse_number(name: &str) -> VfsResult<u32> {
    if (name.starts_with('0') && name.len() > 1) || !name.as_bytes().iter().all(u8::is_ascii_digit)
    {
        return Err(VfsError::NotFound);
    }
    name.parse().map_err(|_| VfsError::NotFound)
}
