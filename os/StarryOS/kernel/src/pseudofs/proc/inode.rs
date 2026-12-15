//! Mount-local inode numbers and metadata for live proc objects.

use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
};
use core::{
    any::Any,
    ops::Bound::{Excluded, Unbounded},
};

use axfs_ng_vfs::{
    FilesystemOps, Metadata, MetadataUpdate, NodeFlags, NodeOps, NodeType, RegularFileOps,
    VfsError, VfsResult,
};
use inherit_methods_macro::inherit_methods;

use super::{
    magic::NamespaceEntry,
    task::{ThreadDirectoryKind, ThreadEntry},
};
use crate::{
    pseudofs::{NodeOpsMux, SimpleFs, SimpleFsNode, static_dir::mode},
    sync::Mutex,
    task::{PidIdentity, PidIdentityId},
};

// Keep these monotonic inode numbers separate from SimpleFs's low slab IDs.
const FIRST_DYNAMIC_INODE: u64 = 1 << 62;
// Inspect more entries per miss than the single insertion can add.
const INODE_PRUNE_BUDGET: usize = 4;
/// Structured identity of one live dynamic proc node. The mount instance is
/// implied by the per-superblock registry that owns this map; a path string
/// never takes part in the key. A TGID view and its own `task/<tgid>` view do
/// not share an inode (the Linux contract), so both stay distinct kinds.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum ProcInodeKind {
    /// `/proc/<tgid>`: the TGID view directory of a thread group.
    Process,
    /// `/proc/<tgid>/task/<tid>`: the TID view directory of one thread.
    Thread,
    /// `/proc/<tgid>/task`: the group's thread-index directory.
    TaskDirectory,
    /// One named entry inside a TGID- or TID-view directory (`status`, `fd`,
    /// `ns`, magic links, ...).
    ThreadChild(ThreadDirectoryKind, ThreadEntry),
    /// `fd/<fd>`, bound to one installation of that descriptor.
    FdSlot(ThreadDirectoryKind, usize),
    /// `fdinfo/<fd>`, bound to one installation of that descriptor.
    FdInfoSlot(ThreadDirectoryKind, usize),
    /// `ns/<kind>` inside a TGID- or TID-view directory.
    NsEntry(ThreadDirectoryKind, NamespaceEntry),
}

struct LiveProcInode {
    pid: Weak<PidIdentity>,
    slot: Option<Weak<()>>,
    inode: u64,
    /// Shared metadata/inode object for this logical node. Dentries are
    /// rebuilt on every lookup, but every lookup of one live node reports the
    /// same inode number, type and ownership metadata through this object.
    node: Arc<SimpleFsNode>,
}

pub(super) struct ProcInodes {
    state: Mutex<ProcInodeState>,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct ProcInodeKey {
    pid: PidIdentityId,
    kind: ProcInodeKind,
    // The map's weak reference prevents address reuse while this key exists.
    slot: Option<usize>,
}

struct ProcInodeState {
    next: u64,
    live: BTreeMap<ProcInodeKey, LiveProcInode>,
    prune_after: Option<ProcInodeKey>,
}

impl ProcInodeState {
    // Advance over inspected keys, including live ones. The exclusive bound
    // remains valid even if that key was removed; reaching the tail restarts
    // the next pass, which also picks up insertions behind the cursor.
    fn prune_batch(&mut self) -> [Option<LiveProcInode>; INODE_PRUNE_BUDGET] {
        let mut stale = [None; INODE_PRUNE_BUDGET];
        let mut last = None;
        let mut entries = self
            .live
            .range((self.prune_after.map_or(Unbounded, Excluded), Unbounded));
        for slot in &mut stale {
            let Some((&key, entry)) = entries.next() else {
                last = None;
                break;
            };
            last = Some(key);
            if entry.pid.strong_count() == 0
                || entry
                    .slot
                    .as_ref()
                    .is_some_and(|slot| slot.strong_count() == 0)
            {
                *slot = Some(key);
            }
        }
        self.prune_after = last;
        stale.map(|key| key.and_then(|key| self.live.remove(&key)))
    }
}

impl ProcInodes {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(ProcInodeState {
                next: FIRST_DYNAMIC_INODE,
                live: BTreeMap::new(),
                prune_after: None,
            }),
        }
    }

    /// Returns the stable inode number and the shared metadata node of one
    /// live dynamic entity, creating the registry entry on first sight. The
    /// caller revalidates owner and mode on the returned node per lookup,
    /// matching the Linux procfs revalidation contract.
    ///
    /// The registry holds only weak task and fd-slot identities, so it never
    /// extends a task's or descriptor's lifetime. `PidIdentityId` is
    /// monotonic, but weak addresses are recyclable; a key hit is therefore
    /// accepted only when the stored weak handles still upgrade to the
    /// caller's exact incarnations, and any stale entry is replaced with a
    /// fresh inode for the new incarnation.
    pub(super) fn node(
        &self,
        fs: &Arc<SimpleFs>,
        pid: &Arc<PidIdentity>,
        kind: ProcInodeKind,
        node_type: NodeType,
        bits: u16,
        slot: Option<&Arc<()>>,
    ) -> VfsResult<(u64, Arc<SimpleFsNode>)> {
        // Keep old and new installations distinct, even if a lookup that
        // sampled the old slot completes after a lookup of the replacement.
        let key = ProcInodeKey {
            pid: pid.id(),
            kind,
            slot: slot.map(|slot| Arc::as_ptr(slot) as usize),
        };
        let mut state = self.state.lock();
        if let Some(entry) = state.live.get(&key) {
            let same_pid = entry
                .pid
                .upgrade()
                .is_some_and(|live| Arc::ptr_eq(&live, pid));
            let same_slot = match (&entry.slot, slot) {
                (Some(weak), Some(current)) => weak
                    .upgrade()
                    .is_some_and(|live| Arc::ptr_eq(&live, current)),
                (None, None) => true,
                _ => false,
            };
            if same_pid && same_slot {
                return Ok((entry.inode, entry.node.clone()));
            }
        }
        let inode = state.next;
        state.next = inode.checked_add(1).ok_or(VfsError::ValueOverflow)?;
        // Hits never scan the registry. Misses pay for one bounded batch.
        let retired = state.prune_batch();
        let node = Arc::new(SimpleFsNode::new(fs.clone(), node_type, mode(bits)));
        let replaced = state.live.insert(
            key,
            LiveProcInode {
                pid: Arc::downgrade(pid),
                slot: slot.map(Arc::downgrade),
                inode,
                node: node.clone(),
            },
        );
        // A final node drop can take the filesystem's raw inode-slab lock.
        // Release the registry before dropping either set of retired values.
        drop(state);
        drop((retired, replaced));
        Ok((inode, node))
    }
}

// The wrappers share an inode number and metadata, not a dentry. Enumeration
// and stat both resolve this identity.
pub(super) struct ProcNode {
    node: Arc<SimpleFsNode>,
    inode: Option<u64>,
}

impl ProcNode {
    /// A mount-static node that owns its metadata, such as the procfs root.
    pub(super) fn new_owned(fs: Arc<SimpleFs>, node_type: NodeType, bits: u16) -> Self {
        Self {
            node: Arc::new(SimpleFsNode::new(fs, node_type, mode(bits))),
            inode: None,
        }
    }

    /// A dynamic node sharing the registry's metadata object across lookups.
    pub(super) fn from_identity(identity: (u64, Arc<SimpleFsNode>)) -> Self {
        Self {
            node: identity.1,
            inode: Some(identity.0),
        }
    }
}

#[inherit_methods(from = "self.node")]
impl NodeOps for ProcNode {
    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()>;
    fn filesystem(&self) -> &dyn FilesystemOps;
    fn sync(&self, data_only: bool) -> VfsResult<()>;

    fn inode(&self) -> u64 {
        self.inode.unwrap_or_else(|| self.node.inode())
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        let mut metadata = self.node.metadata()?;
        metadata.inode = self.inode();
        Ok(metadata)
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

/// Regular-file identity for dynamic proc nodes. Content operations are
/// constructed fresh per lookup (so seq-file state is never shared between
/// opens), while the inode number and ownership metadata come from the
/// registry's shared node and stay stable across lookups.
struct ProcFileNode<F: ?Sized> {
    inode: u64,
    meta: Arc<SimpleFsNode>,
    inner: Arc<F>,
}

impl<F: RegularFileOps + ?Sized> NodeOps for ProcFileNode<F> {
    fn inode(&self) -> u64 {
        self.inode
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        let mut metadata = self.meta.metadata()?;
        metadata.inode = self.inode;
        Ok(metadata)
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        self.meta.update_metadata(update)
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        self.meta.filesystem()
    }

    fn sync(&self, data_only: bool) -> VfsResult<()> {
        self.meta.sync(data_only)
    }

    fn len(&self) -> VfsResult<u64> {
        self.inner.len()
    }

    fn flags(&self) -> NodeFlags {
        self.inner.flags()
    }

    fn inode_user_data(&self) -> Option<&axfs_ng_vfs::RawSpinLock<axfs_ng_vfs::TypeMap>> {
        // Content may carry a typed open handler, such as the mount table source.
        self.inner.inode_user_data()
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl<F: RegularFileOps + ?Sized> RegularFileOps for ProcFileNode<F> {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.inner.read_at(buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        self.inner.write_at(buf, offset)
    }

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        self.inner.append(buf)
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        self.inner.set_len(len)
    }
}
/// Attaches the registry-backed identity to freshly built file content.
pub(super) fn dynamic_file_entry<F: RegularFileOps + ?Sized>(
    inodes: &ProcInodes,
    fs: &Arc<SimpleFs>,
    pid: &Arc<PidIdentity>,
    view_kind: ThreadDirectoryKind,
    entry: ThreadEntry,
    bits: u16,
    inner: Arc<F>,
) -> VfsResult<NodeOpsMux> {
    let (ino, meta_node) = inodes.node(
        fs,
        pid,
        ProcInodeKind::ThreadChild(view_kind, entry),
        NodeType::RegularFile,
        bits,
        None,
    )?;
    Ok(file_with_identity((ino, meta_node), inner))
}

pub(super) fn file_with_identity<F: RegularFileOps + ?Sized>(
    (inode, meta): (u64, Arc<SimpleFsNode>),
    inner: Arc<F>,
) -> NodeOpsMux {
    NodeOpsMux::File(Arc::new(ProcFileNode { inode, meta, inner }))
}
