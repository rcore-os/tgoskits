use alloc::{
    borrow::{Cow, ToOwned},
    boxed::Box,
    string::String,
    sync::{Arc, Weak},
    vec,
    vec::Vec,
};
use core::{
    any::Any,
    iter,
    ops::Deref,
    sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    time::Duration,
};

use hashbrown::HashMap;
use inherit_methods_macro::inherit_methods;

use crate::{
    CreateAttr, CreateSpec, DeviceId, DirEntry, DirEntrySink, DirMutOps, DirNode, DirNodeOps,
    DirectoryCursor, DirectoryReadState, Filesystem, FilesystemMountLease, FilesystemMountState,
    FilesystemOps, Metadata, MetadataUpdate, NodeFlags, NodeOps, NodePermission, NodeType,
    OpenOptions, RawSpinLock, RawSpinLockGuard, Reference, ReferenceKey, RenameOptions, TypeMap,
    VfsDomain, VfsError, VfsResult, WeakDirEntry, XattrSetMode,
    fs::MountedCacheLease,
    path::{DOT, DOTDOT, PathBuf, ValidatedName},
};

mod admission;
mod lifetime;
mod namespace;
mod options;
mod propagation;
mod reconfigure;

mod unmount;

use lifetime::{MountAttachment, MountTreeLease};
use namespace::TopologyUpdate;
pub use namespace::{
    MountEventObserver, MountNamespace, MountNamespaceCloneMode, MountOwnerScope, NamespaceId,
};
pub use options::{AtimePolicy, MountFlags, MountLocks, MountOptions};
pub use propagation::MountPropagation;
pub use unmount::*;

struct SyntheticMountDir {
    parent: DirEntry,
    this: WeakDirEntry,
    inode: u64,
    mode: NodePermission,
    uid: u32,
    gid: u32,
}

impl SyntheticMountDir {
    fn new(
        parent: DirEntry,
        this: WeakDirEntry,
        inode: u64,
        mode: NodePermission,
        uid: u32,
        gid: u32,
    ) -> Self {
        Self {
            parent,
            this,
            inode,
            mode,
            uid,
            gid,
        }
    }
}

impl NodeOps for SyntheticMountDir {
    fn inode(&self) -> u64 {
        self.inode
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        Ok(Metadata {
            device: 0,
            inode: self.inode,
            nlink: 2,
            mode: self.mode,
            node_type: NodeType::Directory,
            uid: self.uid,
            gid: self.gid,
            size: 0,
            block_size: 0,
            blocks: 0,
            rdev: DeviceId::default(),
            atime: Duration::ZERO,
            mtime: Duration::ZERO,
            ctime: Duration::ZERO,
        })
    }

    fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
        Err(VfsError::ReadOnlyFilesystem)
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        self.parent.filesystem()
    }

    fn sync(&self, _data_only: bool) -> VfsResult<()> {
        Ok(())
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl DirNodeOps for SyntheticMountDir {
    fn read_dir(&self, cursor: DirectoryCursor, sink: &mut dyn DirEntrySink) -> VfsResult<usize> {
        let entries = [
            (DOT, self.inode, NodeType::Directory),
            (DOTDOT, self.parent.inode(), NodeType::Directory),
        ];
        let start = usize::try_from(cursor.offset()).unwrap_or(usize::MAX);
        let mut count = 0;
        for (index, (name, ino, node_type)) in entries.iter().enumerate().skip(start) {
            if !sink.accept(
                name.as_bytes(),
                *ino,
                *node_type,
                DirectoryCursor::new((index + 1) as u64),
            ) {
                break;
            }
            count += 1;
        }
        Ok(count)
    }

    fn lookup(&self, name: ValidatedName<'_>) -> VfsResult<DirEntry> {
        let name = name.as_str();
        match name {
            DOT => self.this.upgrade().ok_or(VfsError::NotFound),
            DOTDOT => Ok(self.parent.clone()),
            _ => Err(VfsError::NotFound),
        }
    }

    fn mut_ops(&self) -> VfsResult<&dyn DirMutOps> {
        Err(VfsError::ReadOnlyFilesystem)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PropagationType {
    Private,
    Shared,
    Unbindable,
}

#[derive(Debug, Default)]
struct MountUseState {
    users: usize,
    normally_unmounted: bool,
}

/// Owns one counted mount use, released automatically on drop.
///
/// Unlike an ordinary `Arc<Mountpoint>`, this guard prevents normal unmount
/// while an operation or open file is active. Lazy detachment remains allowed.
#[derive(Debug)]
pub struct MountUseGuard {
    mountpoint: Arc<Mountpoint>,
    _tree_lease: Arc<MountTreeLease>,
}

impl Drop for MountUseGuard {
    fn drop(&mut self) {
        // Release the state lock before dropping the mount/filesystem owner.
        {
            let mut state = self.mountpoint.active_uses.lock();
            debug_assert!(state.users > 0);
            state.users -= 1;
        }
    }
}

/// A path retained by an open handle or another active VFS consumer.
#[derive(Clone, Debug)]
pub struct PinnedLocation {
    location: Location,
    _mount_use: Arc<MountUseGuard>,
}

impl PinnedLocation {
    /// Retains the location and prevents normal unmount of its mount.
    pub fn new(location: Location) -> VfsResult<Self> {
        let mount_use = location.mountpoint().acquire_use()?;
        Ok(Self::with_mount_use(location, mount_use))
    }

    fn new_locked(location: Location) -> VfsResult<Self> {
        let mount_use = location.mountpoint().acquire_use_locked()?;
        Ok(Self::with_mount_use(location, mount_use))
    }

    fn with_mount_use(location: Location, mount_use: MountUseGuard) -> Self {
        Self {
            location,
            _mount_use: Arc::new(mount_use),
        }
    }

    pub fn location(&self) -> &Location {
        &self.location
    }
}

impl Deref for PinnedLocation {
    type Target = Location;

    fn deref(&self) -> &Location {
        self.location()
    }
}

/// Owns an anonymous mount tree until it is attached or its handle closes.
pub struct DetachedMount {
    root: Arc<Mountpoint>,
    attached: AtomicBool,
}

impl DetachedMount {
    pub fn new(filesystem: &Filesystem, source: &str, options: MountOptions) -> Self {
        let root = Mountpoint::new_root_with_source(filesystem, source);
        root.initialize_mount_options(options);
        Self::from_root(root)
    }

    fn from_root(root: Arc<Mountpoint>) -> Self {
        root.mark_anonymous_root();
        Self {
            root,
            attached: AtomicBool::new(false),
        }
    }

    pub fn root_location(&self) -> Location {
        self.root.root_location()
    }

    /// Requires topology. Attachment publishes the parent and one-shot latch
    /// together; a formerly attached root cannot become anonymous again.
    fn is_anonymous_root_locked(&self, mountpoint: &Arc<Mountpoint>) -> bool {
        Arc::ptr_eq(&self.root, mountpoint)
            && !self.attached.load(Ordering::Acquire)
            && self.root.is_root()
    }

    pub fn attach(&self, target: &Location) -> VfsResult<()> {
        self.root
            .attach_detached_scoped(target, None, &self.attached)
    }

    /// Attaches only to a location in the supplied namespace, with membership
    /// checked under the same topology lock as publication.
    pub fn attach_in(&self, namespace: &MountNamespace, target: &Location) -> VfsResult<()> {
        self.root
            .attach_detached_scoped(target, Some(namespace), &self.attached)
    }
}

impl Drop for DetachedMount {
    fn drop(&mut self) {
        if self.attached.load(Ordering::Acquire) {
            return;
        }
        let mut topology = TopologyUpdate::new(self.root.domain());
        self.root
            .retire_tree_locked(unmount::RetireTree::AnonymousConnected, &mut topology);
    }
}

type MountCopies = Vec<(Arc<Mountpoint>, Arc<Mountpoint>)>;

#[derive(Debug)]
pub struct Mountpoint {
    /// Root dir entry in the mountpoint.
    root: DirEntry,
    /// Location in the parent mountpoint. `None` for the global root mount.
    attachment: RawSpinLock<MountAttachment>,
    /// Children of the mountpoint in this namespace-local mount tree.
    children: RawSpinLock<HashMap<ReferenceKey, Arc<Self>>>,
    namespaces: RawSpinLock<Vec<Weak<MountNamespace>>>,
    /// Device ID (filesystem superblock device — used for major:minor in mountinfo).
    device: u64,
    /// Source name supplied when this mount was created (Linux `mnt_devname`).
    source: String,
    /// Mount identifier (Linux `mnt_id`), unique within the VFS domain.
    /// Distinct from `device` which is the filesystem's device number.
    mount_id: u64,
    /// Peer group ID for shared mounts (Linux `mnt_group_id`). 0 = not shared.
    /// Assigned when `set_shared()` is first called; shared among all mounts in
    /// the same peer group.
    peer_group_id: AtomicU64,
    filesystem_state: Arc<FilesystemMountState>,
    active_uses: RawSpinLock<MountUseState>,
    /// Per-mount restrictions and access time policy published together.
    mount_options: AtomicU8,
    /// Protected by topology before each state transition.
    mount_locks: RawSpinLock<MountLocks>,
    /// Bound once for namespace roots; wrappers of the same tree share it.
    owner_scope: RawSpinLock<Option<MountOwnerScope>>,
    /// Expire mark for umount2(MNT_EXPIRE).
    expired: AtomicBool,
    /// Mount propagation type.
    propagation: RawSpinLock<PropagationType>,
    /// Other shared peers in the same propagation group.
    peers: RawSpinLock<Vec<Weak<Self>>>,
    /// Slave mounts that receive propagation events from this shared mount.
    slaves: RawSpinLock<Vec<Weak<Self>>>,
    /// Shared masters that this slave receives propagation events from.
    masters: RawSpinLock<Vec<Weak<Self>>>,
    /// Resource ownership tied to the active mount rather than the cached
    /// lifetime of this mountpoint object.
    _cache_lease: Option<MountedCacheLease>,
    // Declared last: dentries retire before the filesystem drains its caches.
    _filesystem_lease: Option<Arc<dyn FilesystemMountLease>>,
}

impl Mountpoint {
    /// Returns the domain responsible for this mount and its topology.
    pub fn domain(&self) -> &Arc<VfsDomain> {
        &self.filesystem_state.domain
    }

    fn check_domain(&self, other: &Self) -> VfsResult<()> {
        if !Arc::ptr_eq(self.domain(), other.domain()) {
            return Err(VfsError::CrossesDevices);
        }
        Ok(())
    }

    /// Identifies the filesystem within this VFS domain independently of device numbers.
    pub fn filesystem_id(&self) -> crate::FilesystemId {
        self.filesystem_state.id
    }

    /// Admits an active use atomically with normal-unmount commit.
    /// A resolved path cannot acquire a use after its mount was normally removed.
    pub fn acquire_use(self: &Arc<Self>) -> VfsResult<MountUseGuard> {
        let _topology = self.domain().topology.lock();
        self.acquire_use_locked()
    }

    fn acquire_use_locked(self: &Arc<Self>) -> VfsResult<MountUseGuard> {
        let tree_lease = self.tree_lease();
        let mut state = self.active_uses.lock();
        if state.normally_unmounted {
            return Err(VfsError::NotFound);
        }
        state.users += 1;
        Ok(MountUseGuard {
            mountpoint: self.clone(),
            _tree_lease: tree_lease,
        })
    }

    #[cfg(test)]
    fn new_with_root(
        root: DirEntry,
        location_in_parent: Option<Location>,
        device: u64,
    ) -> Arc<Self> {
        let parent = location_in_parent
            .as_ref()
            .expect("fixture mount has a parent");
        let state = Arc::new(FilesystemMountState::new(
            parent.mountpoint().domain(),
            crate::FilesystemId::allocate(parent.mountpoint().domain()),
            root.filesystem().is_readonly(),
            None,
        ));
        Self::new_with_root_and_source(root, location_in_parent, device, "none".into(), state)
    }

    fn new_with_root_and_source(
        root: DirEntry,
        location_in_parent: Option<Location>,
        device: u64,
        source: String,
        filesystem_state: Arc<FilesystemMountState>,
    ) -> Arc<Self> {
        let filesystem_lease = root.filesystem().mount_lease();
        // Backing-resource ownership alone does not retire VFS caches. Only
        // backends with an explicit writeback/retirement contract can delegate it.
        let cache_owner = filesystem_lease
            .as_ref()
            .map_or(crate::DirectoryCacheOwnership::Vfs, |lease| {
                lease.directory_cache_ownership()
            });
        let cache_lease = match cache_owner {
            crate::DirectoryCacheOwnership::Vfs => Some(filesystem_state.retain_cache(&root)),
            crate::DirectoryCacheOwnership::BackendLease => None,
        };
        let device = filesystem_state.device(device);
        Arc::new(Self {
            root,
            attachment: RawSpinLock::new(MountAttachment::new(location_in_parent.as_ref())),
            children: RawSpinLock::new(HashMap::default()),
            namespaces: RawSpinLock::new(Vec::new()),
            device,
            source,
            mount_id: filesystem_state
                .domain
                .next_mount_id
                .fetch_add(1, Ordering::Relaxed),
            peer_group_id: AtomicU64::new(0),
            filesystem_state,
            active_uses: RawSpinLock::new(MountUseState::default()),
            mount_options: AtomicU8::new(MountOptions::default().encode()),
            mount_locks: RawSpinLock::new(MountLocks::empty()),
            owner_scope: RawSpinLock::new(None),
            expired: AtomicBool::new(false),
            propagation: RawSpinLock::new(PropagationType::Private),
            peers: RawSpinLock::default(),
            slaves: RawSpinLock::default(),
            masters: RawSpinLock::default(),
            _cache_lease: cache_lease,
            _filesystem_lease: filesystem_lease,
        })
    }

    /// Creates a mountpoint with the source name exposed through mount metadata.
    fn new_with_source(
        fs: &Filesystem,
        location_in_parent: Option<Location>,
        source: &str,
    ) -> Arc<Self> {
        Self::new_with_device_source(
            fs,
            location_in_parent,
            fs.mount_state.anonymous_device,
            source,
        )
    }

    /// Selects a filesystem device number on the instance's first publication.
    /// Later mounts retain that identity; mount identifiers remain independent.
    fn new_with_device_source(
        fs: &Filesystem,
        location_in_parent: Option<Location>,
        device: u64,
        source: &str,
    ) -> Arc<Self> {
        let result = Self::new_with_root_and_source(
            fs.root_dir(),
            location_in_parent,
            device,
            source.to_owned(),
            fs.mount_state.clone(),
        );
        let mut options = result.mount_options();
        options.flags.set(MountFlags::READ_ONLY, fs.is_readonly());
        result.initialize_mount_options(options);
        result
    }

    pub fn new_root(fs: &Filesystem) -> Arc<Self> {
        Self::new_root_with_source(fs, "none")
    }

    /// Creates the root mountpoint with the source name exposed through mount metadata.
    pub fn new_root_with_source(fs: &Filesystem, source: &str) -> Arc<Self> {
        Self::new_with_source(fs, None, source)
    }

    /// Creates a root mountpoint with an explicitly selected filesystem
    /// device number.
    pub fn new_root_with_device_source(fs: &Filesystem, device: u64, source: &str) -> Arc<Self> {
        Self::new_with_device_source(fs, None, device, source)
    }

    fn bind(
        source: &Location,
        location_in_parent: Option<Location>,
        recursive: bool,
        topology: &mut TopologyUpdate<'_>,
    ) -> VfsResult<Arc<Self>> {
        Self::validate_bind_copy_locked(source, recursive, topology)?;
        let result = Self::new_with_root_and_source(
            source.entry.clone(),
            location_in_parent,
            source.mountpoint.device(),
            source.mountpoint.source.clone(),
            source.mountpoint.filesystem_state.clone(),
        );
        topology.defer_mount(result.clone());
        result.initialize_mount_options(source.mountpoint.mount_options());
        *result.mount_locks.lock() = source.mountpoint.mount_locks() - MountLocks::ATTACHMENT;
        let mut clones = vec![(source.mountpoint.clone(), result.clone())];
        if recursive {
            Self::clone_children_from(
                &source.mountpoint,
                &result,
                true,
                Some(source),
                &mut clones,
                topology,
            );
        }
        Self::rebuild_cloned_relations(&clones, MountNamespaceCloneMode::Preserve, topology);
        Ok(result)
    }

    fn validate_bind_copy_locked(
        source: &Location,
        recursive: bool,
        topology: &mut TopologyUpdate<'_>,
    ) -> VfsResult<()> {
        topology.defer_location(source.clone());
        let mut frontier = vec![source.mountpoint.clone()];
        while let Some(parent) = frontier.pop() {
            topology.defer_mount(parent.clone());
            for child in parent.children() {
                topology.defer_mount(child.clone());
                if Arc::ptr_eq(&parent, source.mountpoint())
                    && !child
                        .location_locked(topology)
                        .is_some_and(|location| location.is_descendant_of(source))
                {
                    continue;
                }
                if child.mount_locks().contains(MountLocks::ATTACHMENT) {
                    if !recursive {
                        return Err(VfsError::InvalidInput);
                    }
                    if child.is_unbindable() {
                        return Err(VfsError::OperationNotPermitted);
                    }
                }
                if recursive && !child.is_unbindable() {
                    frontier.push(child);
                }
            }
        }
        Ok(())
    }

    fn clone_shallow(source: &Arc<Self>, location_in_parent: Option<Location>) -> Arc<Self> {
        let result = Self::new_with_root_and_source(
            source.root.clone(),
            location_in_parent,
            source.device(),
            source.source.clone(),
            source.filesystem_state.clone(),
        );
        result.initialize_mount_options(source.mount_options());
        *result.mount_locks.lock() = source.mount_locks() - MountLocks::ATTACHMENT;
        *result.propagation.lock() = source.propagation();
        result
            .expired
            .store(source.expired.load(Ordering::Acquire), Ordering::Release);
        result
    }

    fn clone_children_from(
        source: &Arc<Self>,
        target: &Arc<Self>,
        skip_unbindable: bool,
        within: Option<&Location>,
        clones: &mut MountCopies,
        topology: &mut TopologyUpdate<'_>,
    ) {
        let children: Vec<_> = source
            .children
            .lock()
            .iter()
            .map(|(key, child)| (key.clone(), child.clone()))
            .collect();
        let children: Vec<_> = children
            .into_iter()
            .filter(|(_, child)| {
                !(skip_unbindable && child.is_unbindable())
                    && within.is_none_or(|ancestor| {
                        child
                            .location_locked(topology)
                            .is_some_and(|location| location.is_descendant_of(ancestor))
                    })
            })
            .collect();

        for (key, child) in children {
            let location = child
                .location_locked(topology)
                .map(|loc| Location::new(target.clone(), loc.entry.clone()));
            let cloned = Self::clone_shallow(&child, location);
            topology.defer_mount(child.clone());
            topology.defer_mount(cloned.clone());
            *cloned.mount_locks.lock() = child.mount_locks();
            clones.push((child.clone(), cloned.clone()));
            target.children.lock().insert(key, cloned.clone());
            Self::clone_children_from(&child, &cloned, skip_unbindable, None, clones, topology);
        }
    }

    fn clone_tree_locked(
        self: &Arc<Self>,
        mode: MountNamespaceCloneMode,
        topology: &mut TopologyUpdate<'_>,
    ) -> (Arc<Self>, MountCopies) {
        let result = Self::clone_shallow(self, None);
        topology.defer_mount(result.clone());
        let mut clones = vec![(self.clone(), result.clone())];
        Self::clone_children_from(self, &result, false, None, &mut clones, topology);
        Self::rebuild_cloned_relations(&clones, mode, topology);
        (result, clones)
    }

    /// Clone this mount tree into an independent namespace-local topology.
    ///
    /// The returned tree shares underlying directory entries and filesystem
    /// objects, but all `Mountpoint` nodes and parent/child links are private
    /// to the clone.
    pub fn clone_tree(self: &Arc<Self>) -> Arc<Self> {
        let mut topology = TopologyUpdate::new(self.domain());
        let (result, _) = self.clone_tree_locked(MountNamespaceCloneMode::Preserve, &mut topology);
        self.domain().topology_changed();
        result
    }

    pub fn root_location(self: &Arc<Self>) -> Location {
        Location::new(self.clone(), self.root.clone())
    }

    /// Returns live child mountpoints in this namespace-local mount tree.
    pub fn children(&self) -> Vec<Arc<Self>> {
        self.children.lock().values().cloned().collect()
    }

    /// Pivot the mount tree: the old root (`self`) is detached and re-attached
    /// at `put_old` under `new_root_mp`, which becomes the global root.
    ///
    /// This implements the mount-tree portion of Linux `pivot_root(2)`.
    ///
    /// The mutation acquires one mount-tree lock at a time: first detach the
    /// new root from the old root, then attach the old root below `put_old`.
    /// Do not hold these locks in the inverse order elsewhere, or path walkers
    /// can deadlock while observing a partially rearranged tree.
    pub fn pivot_mount(
        self: &Arc<Self>,        // old root mountpoint
        new_root_mp: &Arc<Self>, // new root mountpoint
        put_old: &Location,      // directory under new_root_mp where old root goes
    ) -> VfsResult<()> {
        self.pivot_mount_scoped(new_root_mp, put_old, None)
    }

    /// Pivots only while all three mounts belong to this namespace.
    pub fn pivot_mount_in(
        self: &Arc<Self>,
        namespace: &MountNamespace,
        new_root_mp: &Arc<Self>,
        put_old: &Location,
    ) -> VfsResult<()> {
        self.pivot_mount_scoped(new_root_mp, put_old, Some(namespace))
    }

    fn pivot_mount_scoped(
        self: &Arc<Self>,
        new_root_mp: &Arc<Self>,
        put_old: &Location,
        namespace: Option<&MountNamespace>,
    ) -> VfsResult<()> {
        self.check_domain(new_root_mp)?;
        let mut topology = TopologyUpdate::new(self.domain());
        if namespace.is_some_and(|ns| {
            !ns.contains_mountpoint_locked(self)
                || !ns.contains_mountpoint_locked(new_root_mp)
                || !ns.contains_mountpoint_locked(put_old.mountpoint())
        }) || new_root_mp.mount_locks().contains(MountLocks::ATTACHMENT)
        {
            return Err(VfsError::InvalidInput);
        }
        let new_root = new_root_mp.root_location();
        topology.defer_location(new_root.clone());
        let old_root_location = self.root_location();
        topology.defer_location(old_root_location.clone());
        if Arc::ptr_eq(self, new_root_mp)
            || !Arc::ptr_eq(put_old.mountpoint(), new_root_mp)
            || !put_old.is_descendant_of(&new_root)
            || !new_root.is_descendant_of(&old_root_location)
        {
            return Err(VfsError::InvalidInput);
        }
        // put_old must be a directory and not already a mountpoint.
        put_old.check_is_dir()?;
        if put_old.is_mountpoint() {
            return Err(VfsError::ResourceBusy);
        }

        let new_parent = new_root_mp
            .location_locked(&mut topology)
            .ok_or(VfsError::InvalidInput)?;
        let old_parent = self.location_locked(&mut topology);
        topology.defer_location(new_parent.clone());
        if let Some(parent) = &old_parent {
            topology.defer_location(parent.clone());
        }
        if put_old.mountpoint().is_shared()
            || new_parent.mountpoint().is_shared()
            || old_parent
                .as_ref()
                .is_some_and(|parent| parent.mountpoint().is_shared())
        {
            return Err(VfsError::InvalidInput);
        }
        let removed_new = new_parent
            .mountpoint
            .children
            .lock()
            .remove(&new_parent.entry.key());
        let removed_old = old_parent.as_ref().and_then(|parent| {
            parent
                .mountpoint
                .children
                .lock()
                .remove(&parent.entry.key())
        });
        if let Some(parent) = &old_parent {
            parent
                .mountpoint
                .children
                .lock()
                .insert(parent.entry.key(), new_root_mp.clone());
        }
        if old_parent.is_none() {
            *new_root_mp.owner_scope.lock() = self.owner_scope.lock().clone();
            let namespaces = core::mem::take(&mut *self.namespaces.lock());
            for namespace in namespaces.iter().filter_map(Weak::upgrade) {
                namespace.set_root(new_root_mp.clone(), &mut topology);
                topology.defer_namespace(namespace);
            }
            *new_root_mp.namespaces.lock() = namespaces;
        }
        if self.mount_locks().contains(MountLocks::ATTACHMENT) {
            new_root_mp
                .mount_locks
                .lock()
                .insert(MountLocks::ATTACHMENT);
            self.mount_locks.lock().remove(MountLocks::ATTACHMENT);
        }
        new_root_mp.set_location_locked(old_parent.as_ref(), &mut topology);
        self.set_location_locked(Some(put_old), &mut topology);
        new_root_mp
            .children
            .lock()
            .insert(put_old.entry.key(), self.clone());
        self.domain().topology_changed();
        topology.changed_at(new_root_mp);
        for removed in [removed_new, removed_old].into_iter().flatten() {
            topology.defer_mount(removed);
        }
        topology.defer_location(new_parent);
        if let Some(parent) = old_parent {
            topology.defer_location(parent);
        }
        Ok(())
    }

    /// Returns the effective mountpoint.
    ///
    /// For example, first `mount /dev/sda1 /mnt` and then `mount /dev/sda2
    /// /mnt`. After the second mount is completed, the content of the first
    /// mount will be overridden (root mount -> mnt1 -> mnt2). We need to
    /// return `mnt2` for `mnt1.effective_mountpoint()`.
    pub(crate) fn effective_mountpoint(self: &Arc<Self>) -> Arc<Mountpoint> {
        let mut mountpoint = self.clone();
        while let Some(mount) = {
            mountpoint
                .children
                .lock()
                .get(&mountpoint.root.key())
                .cloned()
        } {
            mountpoint = mount;
        }
        mountpoint
    }

    pub fn device(self: &Arc<Self>) -> u64 {
        self.device
    }

    /// Returns the source name supplied when this mount was created.
    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn mount_id(&self) -> u64 {
        self.mount_id
    }

    pub fn peer_group_id(&self) -> u64 {
        self.peer_group_id.load(Ordering::Acquire)
    }

    /// Walk the mount tree rooted at `self`, collecting `(mount_id, parent_id,
    /// mountpoint)` tuples in DFS order.
    ///
    /// `mount_id` is the mount's independent identifier. `device()` is the
    /// filesystem device number and may be shared by bind mounts or selected
    /// explicitly for a physical root.
    /// `parent_id` for the root mount is itself (Linux convention:
    /// `mount_id == parent_id` for the root mount); for non-root mounts it is
    /// the parent mount's `mount_id()`.
    ///
    /// Lock safety: children are collected into a `Vec` by cloning the `Arc`s
    /// outside the lock before recursion, so no `RawSpinLock` guard is held during
    /// the recursive call.
    pub fn walk_tree(self: &Arc<Self>) -> Vec<(u64, u64, Arc<Mountpoint>)> {
        let mut result = Vec::new();
        self.walk_tree_inner(&mut result);
        result
    }

    fn walk_tree_inner(self: &Arc<Self>, result: &mut Vec<(u64, u64, Arc<Mountpoint>)>) {
        let mount_id = self.mount_id();
        // Root mount (location == None) is its own parent per Linux convention.
        let parent_id = self.parent_mount_id().unwrap_or(mount_id);
        result.push((mount_id, parent_id, self.clone()));

        // Collect children outside the lock to avoid holding it during recursion.
        let children: Vec<Arc<Self>> = self.children.lock().values().cloned().collect();
        for child in children {
            child.walk_tree_inner(result);
        }
    }

    pub fn is_readonly(&self) -> bool {
        self.mount_options.load(Ordering::Acquire) & MountFlags::READ_ONLY.bits() != 0
    }

    /// Returns the superblock write restriction shared across namespace copies.
    pub fn is_filesystem_readonly(&self) -> bool {
        self.filesystem_state.is_readonly()
    }

    /// Updates the shared VFS superblock state, not a bind mount's local flags.
    pub fn set_filesystem_readonly(&self, readonly: bool) {
        self.filesystem_state.set_readonly(readonly);
    }

    /// Changes the local write restriction without bypassing inherited locks.
    pub fn set_readonly(&self, readonly: bool) -> VfsResult<()> {
        self.update_mount_options(|options| options.flags.set(MountFlags::READ_ONLY, readonly))
    }

    /// Reads one consistent snapshot of this mount's options.
    pub fn mount_options(&self) -> MountOptions {
        MountOptions::decode(self.mount_options.load(Ordering::Acquire))
    }

    /// Returns a snapshot of inherited constraints. Mutation rechecks topology.
    pub fn mount_locks(&self) -> MountLocks {
        *self.mount_locks.lock()
    }

    /// Returns OS state shared by every alias of this filesystem instance.
    pub fn filesystem_extension<T: Any + Send + Sync>(
        &self,
        initialize: impl FnOnce() -> T,
    ) -> Arc<T> {
        self.filesystem_state.extension(initialize)
    }

    /// Checks local options before preparing a backend reconfiguration. The
    /// final update repeats the check when publishing the options.
    pub fn check_mount_options(&self, requested: MountOptions) -> VfsResult<()> {
        let _topology = self.domain().topology.lock();
        self.check_mount_options_locked(requested)
    }

    fn initialize_mount_options(&self, options: MountOptions) {
        self.mount_options
            .store(options.encode(), Ordering::Release);
    }

    /// Replaces the local options, respecting inherited attribute locks.
    pub fn set_mount_options(&self, options: MountOptions) -> VfsResult<()> {
        self.update_mount_options(|current| *current = options)
    }

    /// Updates options in the same topology transaction as lock admission.
    /// The closure may only edit options and must not call back into the VFS.
    pub fn update_mount_options(&self, update: impl Fn(&mut MountOptions)) -> VfsResult<()> {
        let mut topology = TopologyUpdate::new(self.domain());
        self.update_mount_options_locked(update)?;
        topology.changed_at(self);
        Ok(())
    }

    fn update_mount_options_locked(&self, update: impl Fn(&mut MountOptions)) -> VfsResult<()> {
        let previous = self.mount_options();
        let mut requested = previous;
        update(&mut requested);
        self.check_mount_options_locked(requested)?;
        self.initialize_mount_options(requested);
        Ok(())
    }

    fn check_mount_options_locked(&self, requested: MountOptions) -> VfsResult<()> {
        let locks = self.mount_locks();
        if locks.bits() & MountFlags::all().bits() & !requested.flags.bits() != 0
            || locks.contains(MountLocks::ATIME) && requested.atime != self.mount_options().atime
        {
            return Err(VfsError::OperationNotPermitted);
        }
        Ok(())
    }

    /// Freezes inherited restrictions while preserving the copied root edge.
    fn lock_inherited_tree_locked(self: &Arc<Self>) {
        let mut frontier = vec![self.clone()];
        while let Some(mountpoint) = frontier.pop() {
            let mut inherited =
                MountLocks::from_bits_truncate(mountpoint.mount_options().flags.bits())
                    | MountLocks::ATIME;
            if !Arc::ptr_eq(self, &mountpoint) {
                inherited |= MountLocks::ATTACHMENT;
            }
            *mountpoint.mount_locks.lock() |= inherited;
            frontier.extend(mountpoint.children());
        }
    }

    fn owner_scope_locked(&self, topology: &mut TopologyUpdate<'_>) -> Option<MountOwnerScope> {
        let mut parent = self.location_locked(topology);
        let mut scope = self.owner_scope.lock().clone();
        while let Some(location) = parent {
            scope = location.mountpoint().owner_scope.lock().clone();
            parent = location.mountpoint().location_locked(topology);
        }
        scope
    }

    pub fn mark_expired(&self) -> bool {
        self.expired.swap(true, Ordering::AcqRel)
    }

    pub fn clear_expired(&self) {
        self.expired.store(false, Ordering::Release);
    }

    fn propagation(&self) -> PropagationType {
        *self.propagation.lock()
    }

    pub fn move_to(self: &Arc<Self>, new_location: &Location) -> VfsResult<()> {
        self.move_to_scoped(new_location, None)
    }

    fn move_to_scoped(
        self: &Arc<Self>,
        new_location: &Location,
        namespace: Option<&MountNamespace>,
    ) -> VfsResult<()> {
        self.check_domain(new_location.mountpoint())?;
        let mut topology = TopologyUpdate::new(self.domain());
        if namespace.is_some_and(|ns| {
            !ns.contains_mountpoint_locked(self)
                || !ns.contains_mountpoint_locked(new_location.mountpoint())
        }) {
            return Err(VfsError::InvalidInput);
        }
        if self.is_root() || self.mount_locks().contains(MountLocks::ATTACHMENT) {
            return Err(VfsError::InvalidInput);
        }
        if new_location.is_mountpoint() {
            return Err(VfsError::ResourceBusy);
        }
        new_location.check_is_dir()?;
        let root_location = self.root_location();
        topology.defer_location(root_location.clone());
        let mut current = Some(new_location.clone());
        while let Some(location) = current {
            if location.ptr_eq(&root_location) {
                return Err(VfsError::FilesystemLoop);
            }
            current = location.parent();
        }

        let Some(old_location) = self.location_locked(&mut topology) else {
            return Err(VfsError::InvalidInput);
        };
        topology.defer_location(old_location.clone());
        if old_location.mountpoint().is_shared() {
            return Err(VfsError::InvalidInput);
        }
        let destinations = Self::plan_child_propagation(new_location, self, &mut topology)?;

        let removed_child = {
            let mut children = old_location.mountpoint.children.lock();
            children.remove(&old_location.entry.key())
        };
        if let Some(removed) = removed_child {
            topology.defer_mount(removed);
        }

        let replaced_child = {
            let mut children = new_location.mountpoint.children.lock();
            children.insert(new_location.entry.key(), self.clone())
        };
        if let Some(replaced) = replaced_child {
            topology.defer_mount(replaced);
        }

        self.set_location_locked(Some(new_location), &mut topology);
        topology.changed_at(old_location.mountpoint());
        self.domain().topology_changed();
        topology.changed_at(new_location.mountpoint());
        Self::publish_child_propagation(self, destinations, &mut topology);
        Ok(())
    }

    fn attach_detached_scoped(
        self: &Arc<Self>,
        new_location: &Location,
        namespace: Option<&MountNamespace>,
        attached: &AtomicBool,
    ) -> VfsResult<()> {
        self.check_domain(new_location.mountpoint())?;
        let mut topology = TopologyUpdate::new(self.domain());
        if attached.load(Ordering::Acquire) {
            return Err(VfsError::InvalidInput);
        }
        if namespace.is_some_and(|ns| !ns.contains_mountpoint_locked(new_location.mountpoint())) {
            return Err(VfsError::InvalidInput);
        }
        if self.active_uses.lock().normally_unmounted
            || !self.is_root()
            || self.mount_locks().contains(MountLocks::ATTACHMENT)
            || self
                .namespaces
                .lock()
                .iter()
                .any(|namespace| namespace.strong_count() != 0)
        {
            return Err(VfsError::InvalidInput);
        }
        if new_location.is_mountpoint() {
            return Err(VfsError::ResourceBusy);
        }
        if self.root.is_dir() != new_location.entry.is_dir() {
            return Err(VfsError::NotADirectory);
        }

        let root_location = self.root_location();
        topology.defer_location(root_location.clone());
        let mut current = Some(new_location.clone());
        while let Some(location) = current {
            if location.ptr_eq(&root_location) {
                return Err(VfsError::FilesystemLoop);
            }
            current = location.parent();
        }

        let destinations = Self::plan_child_propagation(new_location, self, &mut topology)?;
        let locks = self.visibility_locks_at_locked(new_location, namespace, &mut topology)?;
        *self.mount_locks.lock() |= locks;
        self.set_location_locked(Some(new_location), &mut topology);
        new_location
            .mountpoint
            .children
            .lock()
            .insert(new_location.entry.key(), self.clone());
        self.domain().topology_changed();
        topology.changed_at(new_location.mountpoint());
        Self::publish_child_propagation(self, destinations, &mut topology);
        attached.store(true, Ordering::Release);
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Location {
    // Entries retire before the path lease can release its filesystem owner.
    entry: DirEntry,
    mountpoint: Arc<Mountpoint>,
    _tree_lease: Arc<MountTreeLease>,
}

#[inherit_methods(from = "self.entry")]
impl Location {
    pub fn inode(&self) -> u64;

    pub fn filesystem(&self) -> &dyn FilesystemOps;

    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> VfsResult<u64>;

    pub fn sync(&self, data_only: bool) -> VfsResult<()>;

    pub fn is_file(&self) -> bool;

    pub fn is_dir(&self) -> bool;

    pub fn node_type(&self) -> NodeType;

    pub fn read_link(&self) -> VfsResult<String>;

    pub fn flags(&self) -> NodeFlags;

    pub fn user_data(&self) -> RawSpinLockGuard<'_, TypeMap>;

    pub fn get_xattr(&self, name: &[u8]) -> VfsResult<Vec<u8>>;

    pub fn list_xattrs(&self) -> VfsResult<Vec<Vec<u8>>>;
}

impl Location {
    /// Retains a backing path independently of its original mount namespace.
    /// This internal binding omits parent, child and propagation relations.
    /// The original mount root is retained so related backing paths can share
    /// rename identity; the returned path still denotes exactly this entry.
    /// It is not a user mount clone.
    pub fn clone_private_backing(&self) -> VfsResult<Self> {
        let private = self.private_backing_mount(&[])?;
        Ok(Self::new(private, self.entry.clone()))
    }

    /// Binds two paths from the same mount to one private backing mount.
    pub fn clone_private_backing_with(&self, sibling: &Self) -> VfsResult<(Self, Self)> {
        if !Arc::ptr_eq(self.mountpoint(), sibling.mountpoint()) {
            return Err(VfsError::CrossesDevices);
        }
        let private = self.private_backing_mount(&[sibling])?;
        Ok((
            Self::new(private.clone(), self.entry.clone()),
            Self::new(private, sibling.entry.clone()),
        ))
    }

    fn private_backing_mount(&self, siblings: &[&Self]) -> VfsResult<Arc<Mountpoint>> {
        let source = self.mountpoint();
        // Resource callbacks run before taking topology exclusion.
        let private = Mountpoint::new_with_root_and_source(
            source.root.clone(),
            None,
            source.device(),
            source.source.clone(),
            source.filesystem_state.clone(),
        );
        let mut topology = TopologyUpdate::new(source.domain());
        if source.is_unbindable() {
            return Err(VfsError::InvalidInput);
        }
        Mountpoint::validate_bind_copy_locked(self, false, &mut topology)?;
        for sibling in siblings {
            Mountpoint::validate_bind_copy_locked(sibling, false, &mut topology)?;
        }
        private.initialize_mount_options(source.mount_options());
        *private.mount_locks.lock() = source.mount_locks() - MountLocks::ATTACHMENT;
        Ok(private)
    }

    pub fn new(mountpoint: Arc<Mountpoint>, entry: DirEntry) -> Self {
        let tree_lease = mountpoint.tree_lease();
        Self {
            entry,
            mountpoint,
            _tree_lease: tree_lease,
        }
    }

    fn wrap(&self, entry: DirEntry) -> Self {
        Self {
            entry,
            mountpoint: self.mountpoint.clone(),
            _tree_lease: self._tree_lease.clone(),
        }
    }

    pub fn mountpoint(&self) -> &Arc<Mountpoint> {
        &self.mountpoint
    }

    pub fn is_readonly(&self) -> bool {
        self.mountpoint.is_readonly() || self.mountpoint.is_filesystem_readonly()
    }

    pub fn entry(&self) -> &DirEntry {
        &self.entry
    }

    pub fn is_root_of_mount(&self) -> bool {
        self.entry.ptr_eq(&self.mountpoint.root)
    }

    pub fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        if self.is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        self.entry.update_metadata(update)
    }

    pub fn set_xattr(&self, name: &[u8], value: &[u8], mode: XattrSetMode) -> VfsResult<()> {
        if self.is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        self.entry.set_xattr(name, value, mode)
    }

    pub fn remove_xattr(&self, name: &[u8]) -> VfsResult<()> {
        if self.is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        self.entry.remove_xattr(name)
    }

    /// Returns the entry name.
    ///
    /// For mount roots the name is derived from the parent location (where this
    /// mount was attached). Because `location` lives behind a `RawSpinLock`, the
    /// mount-root case returns an owned `Cow::Owned`; the common non-root case
    /// returns a borrowed `Cow::Borrowed`.
    pub fn name(&self) -> Cow<'_, str> {
        if self.is_root_of_mount() {
            self.mountpoint
                .location()
                .map_or(Cow::Borrowed(""), |loc| Cow::Owned(loc.name().into_owned()))
        } else {
            Cow::Borrowed(self.entry.name())
        }
    }

    pub fn parent(&self) -> Option<Self> {
        if !self.is_root_of_mount() {
            return Some(self.wrap(self.entry.parent().unwrap()));
        }
        self.mountpoint.location()?.parent()
    }

    pub fn is_root(&self) -> bool {
        self.mountpoint.is_root() && self.is_root_of_mount()
    }

    pub fn check_is_dir(&self) -> VfsResult<()> {
        self.entry.as_dir().map(|_| ())
    }

    pub fn check_is_file(&self) -> VfsResult<()> {
        self.entry.as_file().map(|_| ())
    }

    pub fn metadata(&self) -> VfsResult<Metadata> {
        let mut metadata = self.entry.metadata()?;
        metadata.device = self.mountpoint.device();
        Ok(metadata)
    }

    pub fn absolute_path(&self) -> VfsResult<PathBuf> {
        let mut components = vec![];
        let mut cur = self.clone();
        loop {
            while !cur.is_root_of_mount() {
                components.push(cur.entry.name().to_owned());
                let parent = cur.entry.parent().ok_or(VfsError::InvalidInput)?;
                cur = cur.wrap(parent);
            }
            cur = match cur.mountpoint.location() {
                Some(loc) => loc,
                None => break,
            }
        }
        Ok(iter::once("/")
            .chain(components.iter().map(String::as_str).rev())
            .collect())
    }

    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.mountpoint, &other.mountpoint) && self.entry.ptr_eq(&other.entry)
    }

    /// Returns the visible absolute path within a process root.
    pub fn path_from(&self, root: &Self) -> VfsResult<PathBuf> {
        let mut components = Vec::new();
        let mut current = self.clone();
        while !current.ptr_eq(root) {
            if current.is_root_of_mount() {
                // Check the covered location against the process root before
                // walking to its parent; a mount can cover that root itself.
                current = current
                    .mountpoint
                    .location()
                    .ok_or(VfsError::InvalidInput)?;
            } else {
                components.push(current.entry.name().to_owned());
                let parent = current.entry.parent().ok_or(VfsError::InvalidInput)?;
                current = current.wrap(parent);
            }
        }
        Ok(iter::once("/")
            .chain(components.iter().map(String::as_str).rev())
            .collect())
    }

    /// Returns whether this resolved location is equal to or below `ancestor`.
    ///
    /// The walk follows [`Self::parent`], which crosses from a mount root into
    /// the location where that mount is attached. This keeps containment checks
    /// correct across mount boundaries instead of relying on path spelling.
    pub fn is_descendant_of(&self, ancestor: &Self) -> bool {
        let mut current = Some(self.clone());
        while let Some(location) = current {
            if location.ptr_eq(ancestor) {
                return true;
            }
            current = location.parent();
        }
        false
    }

    pub fn is_mountpoint(&self) -> bool {
        self.mountpoint
            .children
            .lock()
            .contains_key(&self.entry.key())
    }

    /// Follows mounts stacked directly over this location.
    pub fn resolve_mountpoint(self) -> Self {
        let Some(mountpoint) = self
            .mountpoint
            .children
            .lock()
            .get(&self.entry.key())
            .cloned()
        else {
            return self;
        };
        let mountpoint = mountpoint.effective_mountpoint();
        let entry = mountpoint.root.clone();
        Self::new(mountpoint, entry)
    }

    pub fn lookup_no_follow(&self, name: &str) -> VfsResult<Self> {
        Ok(match name {
            DOT => self.clone(),
            DOTDOT => self.parent().unwrap_or_else(|| self.clone()),
            _ => {
                let loc = Self::new(self.mountpoint.clone(), self.entry.as_dir()?.lookup(name)?);
                loc.resolve_mountpoint()
            }
        })
    }

    pub fn create(&self, name: &str, spec: CreateSpec<'_>, attr: CreateAttr) -> VfsResult<Self> {
        if self.is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        let entry = self.entry.as_dir()?.create(name, spec, attr)?;
        Ok(self.wrap(entry))
    }

    /// Creates an in-memory directory entry that exists only as a mount target.
    ///
    /// This is intended for early boot auto-mount recovery: if the root
    /// filesystem is forced read-only because its on-disk state is dirty or
    /// inconsistent, other partitions still need stable mount targets such as
    /// `/boot` or `/userdata`. The placeholder is inserted only into the parent
    /// dentry cache and does not mutate the backing filesystem. If the backing
    /// filesystem has a non-directory entry with the same name, this helper
    /// deliberately shadows it so the mount can cover the bad root entry.
    pub fn create_transient_mount_dir(
        &self,
        name: &str,
        permission: NodePermission,
        uid: u32,
        gid: u32,
    ) -> VfsResult<Self> {
        ValidatedName::parse(name)?;
        if !self.is_readonly() {
            return Err(VfsError::InvalidInput);
        }
        let dir = self.entry.as_dir()?;
        if let Some(entry) = dir.lookup_cache(name)
            && entry.node_type() == NodeType::Directory
        {
            return Ok(self.wrap(entry).resolve_mountpoint());
        }
        match dir.lookup(name) {
            Ok(entry) if entry.node_type() == NodeType::Directory => {
                return Ok(self.wrap(entry).resolve_mountpoint());
            }
            Ok(_) => {}
            Err(VfsError::NotFound) => {}
            Err(err) => return Err(err),
        }

        let parent = self.entry.clone();
        let reference = Reference::new(Some(parent.clone()), name.to_owned());
        let entry = DirEntry::new_dir(
            |this| {
                DirNode::new(Arc::new(SyntheticMountDir::new(
                    parent,
                    this,
                    self.mountpoint
                        .domain()
                        .next_synthetic_inode
                        .fetch_add(1, Ordering::Relaxed),
                    permission,
                    uid,
                    gid,
                )))
            },
            reference,
        );
        dir.insert_cache(name.to_owned(), entry.clone());
        Ok(self.wrap(entry))
    }

    pub fn link(&self, name: &str, node: &Self) -> VfsResult<Self> {
        if self.is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        if !Arc::ptr_eq(&self.mountpoint, &node.mountpoint) {
            return Err(VfsError::CrossesDevices);
        }
        let entry = self.entry.as_dir()?.link(name, &node.entry)?;
        Ok(self.wrap(entry))
    }

    pub fn rename(&self, src_name: &str, dst_dir: &Self, dst_name: &str) -> VfsResult<()> {
        self.rename_with_options(src_name, dst_dir, dst_name, RenameOptions::REPLACE)
    }

    pub fn rename_with_options(
        &self,
        src_name: &str,
        dst_dir: &Self,
        dst_name: &str,
        options: RenameOptions,
    ) -> VfsResult<()> {
        if self.is_readonly() || dst_dir.is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        if !Arc::ptr_eq(&self.mountpoint, &dst_dir.mountpoint) {
            return Err(VfsError::CrossesDevices);
        }
        let src_loc = self.lookup_no_follow(src_name)?;
        // Disallow moving a directory into one of its own descendants. Regular
        // files may still be renamed into child directories (e.g. Redis AOF
        // `temp-rewriteaof-*.aof` -> `appendonlydir/...`).
        if src_loc.node_type() == NodeType::Directory
            && !self.ptr_eq(dst_dir)
            && src_loc.entry.is_ancestor_of(&dst_dir.entry)?
        {
            return Err(VfsError::InvalidInput);
        }
        if options.exchange() {
            let dst_loc = dst_dir.lookup_no_follow(dst_name)?;
            if dst_loc.node_type() == NodeType::Directory
                && !self.ptr_eq(dst_dir)
                && dst_loc.entry.is_ancestor_of(&self.entry)?
            {
                return Err(VfsError::InvalidInput);
            }
        }
        self.entry.as_dir()?.rename_with_options(
            src_name,
            dst_dir.entry.as_dir()?,
            dst_name,
            options,
        )?;
        Ok(())
    }

    pub fn unlink(&self, name: &str, is_dir: bool) -> VfsResult<()> {
        if self.is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        self.entry.as_dir()?.unlink(name, is_dir)
    }

    pub fn open_file(&self, name: &str, options: &OpenOptions) -> VfsResult<Location> {
        self.open_file_with_status(name, options)
            .map(|(location, _)| location)
    }

    /// Opens (or creates) a file and reports whether this call created it.
    pub fn open_file_with_status(
        &self,
        name: &str,
        options: &OpenOptions,
    ) -> VfsResult<(Location, bool)> {
        if self.is_readonly() && (options.create || options.create_new) {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        let opened = self.entry.as_dir()?.open_file_with_status(name, options)?;
        Ok((self.wrap(opened.0).resolve_mountpoint(), opened.1))
    }

    pub fn read_dir(
        &self,
        cursor: DirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        self.entry.as_dir()?.read_dir(cursor, sink)
    }

    /// Creates filesystem-private state for this open directory description.
    pub fn open_directory_read_state(&self) -> VfsResult<Box<dyn DirectoryReadState>> {
        self.entry.as_dir()?.open_directory_read_state()
    }

    /// Reads directory entries with state owned by the open description.
    pub fn read_dir_with_state(
        &self,
        state: &mut dyn DirectoryReadState,
        cursor: DirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        self.entry
            .as_dir()?
            .read_dir_with_state(state, cursor, sink)
    }

    pub fn directory_end_cursor(&self) -> VfsResult<DirectoryCursor> {
        self.entry.as_dir()?.inner().directory_end_cursor()
    }

    pub fn mount(&self, fs: &Filesystem) -> VfsResult<Arc<Mountpoint>> {
        self.mount_with_source(fs, "none")
    }

    /// Mounts a filesystem with the source name exposed through mount metadata.
    pub fn mount_with_source(&self, fs: &Filesystem, source: &str) -> VfsResult<Arc<Mountpoint>> {
        let mut options = MountOptions::default();
        options.flags.set(MountFlags::READ_ONLY, fs.is_readonly());
        self.mount_with_options(fs, source, options)
    }

    /// Publishes a mount and its options together, including propagated copies.
    pub fn mount_with_options(
        &self,
        fs: &Filesystem,
        source: &str,
        options: MountOptions,
    ) -> VfsResult<Arc<Mountpoint>> {
        self.mount_with_device_options(fs, fs.mount_state.anonymous_device, source, options, None)
    }

    /// Publishes a mount only while the target belongs to this namespace.
    pub fn mount_with_options_in(
        &self,
        namespace: &MountNamespace,
        fs: &Filesystem,
        source: &str,
        options: MountOptions,
    ) -> VfsResult<Arc<Mountpoint>> {
        self.mount_with_device_options(
            fs,
            fs.mount_state.anonymous_device,
            source,
            options,
            Some(namespace),
        )
    }

    /// Mounts a filesystem, proposing its device number on first publication.
    /// An already published instance and bind mounts keep their existing number.
    pub fn mount_with_device_source(
        &self,
        fs: &Filesystem,
        device: u64,
        source: &str,
    ) -> VfsResult<Arc<Mountpoint>> {
        let mut options = MountOptions::default();
        options.flags.set(MountFlags::READ_ONLY, fs.is_readonly());
        self.mount_with_device_options(fs, device, source, options, None)
    }

    fn mount_with_device_options(
        &self,
        fs: &Filesystem,
        device: u64,
        source: &str,
        options: MountOptions,
        namespace: Option<&MountNamespace>,
    ) -> VfsResult<Arc<Mountpoint>> {
        if !Arc::ptr_eq(self.mountpoint.domain(), &fs.mount_state.domain) {
            return Err(VfsError::CrossesDevices);
        }
        // Filesystem callbacks may acquire sleepable locks. Prepare the
        // unpublished mount before taking the topology lock.
        let result = Mountpoint::new_with_device_source(fs, Some(self.clone()), device, source);
        result.initialize_mount_options(options);
        let mut topology = TopologyUpdate::new(self.mountpoint.domain());
        if namespace.is_some_and(|ns| !ns.contains_mountpoint_locked(self.mountpoint())) {
            return Err(VfsError::InvalidInput);
        }
        self.check_is_dir()?;
        let destinations = Mountpoint::plan_child_propagation(self, &result, &mut topology)?;
        let locks = result.visibility_locks_at_locked(self, namespace, &mut topology)?;
        {
            let mut children = self.mountpoint.children.lock();
            if children.contains_key(&self.entry.key()) {
                return Err(VfsError::ResourceBusy);
            }
            children.insert(self.entry.key(), result.clone());
        }
        *result.mount_locks.lock() |= locks;
        self.mountpoint.domain().topology_changed();
        topology.changed_at(self.mountpoint());
        Mountpoint::publish_child_propagation(&result, destinations, &mut topology);
        Ok(result)
    }

    /// Copies the mount at this path without attaching it to a destination.
    pub fn clone_detached_mount(&self, recursive: bool) -> VfsResult<DetachedMount> {
        self.clone_detached_scoped(recursive, None, None)
    }

    /// Clones a mount in this namespace or the exact fresh root owned by
    /// `detached`. Admission and copying share topology exclusion so a
    /// concurrently attached handle cannot admit a foreign tree.
    pub fn clone_detached_mount_in(
        &self,
        namespace: &MountNamespace,
        detached: Option<&DetachedMount>,
        recursive: bool,
    ) -> VfsResult<DetachedMount> {
        self.clone_detached_scoped(recursive, Some(namespace), detached)
    }

    fn clone_detached_scoped(
        &self,
        recursive: bool,
        namespace: Option<&MountNamespace>,
        detached: Option<&DetachedMount>,
    ) -> VfsResult<DetachedMount> {
        let domain = self.mountpoint.domain();
        if let Some(namespace) = namespace {
            namespace.root_mount().check_domain(self.mountpoint())?;
        }
        let mut topology = TopologyUpdate::new(domain);
        if namespace.is_some_and(|ns| !ns.contains_mountpoint_locked(self.mountpoint()))
            && !detached.is_some_and(|handle| {
                self.is_root_of_mount() && handle.is_anonymous_root_locked(self.mountpoint())
            })
        {
            return Err(VfsError::InvalidInput);
        }
        if self.mountpoint.is_unbindable() {
            return Err(VfsError::InvalidInput);
        }
        let root = Mountpoint::bind(self, None, recursive, &mut topology)?;
        domain.topology_changed();
        Ok(DetachedMount::from_root(root))
    }

    pub fn bind_mount(&self, source: &Self, recursive: bool) -> VfsResult<Arc<Mountpoint>> {
        self.bind_mount_scoped(source, recursive, None)
    }

    /// Binds only while both paths belong to the supplied namespace.
    pub fn bind_mount_in(
        &self,
        namespace: &MountNamespace,
        source: &Self,
        recursive: bool,
    ) -> VfsResult<Arc<Mountpoint>> {
        self.bind_mount_scoped(source, recursive, Some(namespace))
    }

    fn bind_mount_scoped(
        &self,
        source: &Self,
        recursive: bool,
        namespace: Option<&MountNamespace>,
    ) -> VfsResult<Arc<Mountpoint>> {
        self.mountpoint.check_domain(source.mountpoint())?;
        let mut topology = TopologyUpdate::new(self.mountpoint.domain());
        if namespace.is_some_and(|ns| {
            !ns.contains_mountpoint_locked(self.mountpoint())
                || !ns.contains_mountpoint_locked(source.mountpoint())
        }) {
            return Err(VfsError::InvalidInput);
        }
        if source.mountpoint().is_unbindable() {
            return Err(VfsError::InvalidInput);
        }
        if self.entry.is_dir() != source.entry.is_dir() {
            return Err(VfsError::NotADirectory);
        }

        if self
            .mountpoint
            .children
            .lock()
            .contains_key(&self.entry.key())
        {
            return Err(VfsError::ResourceBusy);
        }
        let result = Mountpoint::bind(source, Some(self.clone()), recursive, &mut topology)?;
        let destinations = Mountpoint::plan_child_propagation(self, &result, &mut topology)?;
        self.mountpoint
            .children
            .lock()
            .insert(self.entry.key(), result.clone());
        self.mountpoint.domain().topology_changed();
        topology.changed_at(self.mountpoint());
        Mountpoint::publish_child_propagation(&result, destinations, &mut topology);
        Ok(result)
    }

    pub fn move_mount(&self, target: &Self) -> VfsResult<()> {
        self.move_mount_scoped(target, None)
    }

    /// Moves only while source and target belong to the supplied namespace.
    pub fn move_mount_in(&self, namespace: &MountNamespace, target: &Self) -> VfsResult<()> {
        self.move_mount_scoped(target, Some(namespace))
    }

    fn move_mount_scoped(
        &self,
        target: &Self,
        namespace: Option<&MountNamespace>,
    ) -> VfsResult<()> {
        if !self.is_root_of_mount() {
            return Err(VfsError::InvalidInput);
        }
        self.mountpoint.move_to_scoped(target, namespace)
    }

    pub fn unmount(&self) -> VfsResult<()> {
        if !self.is_root_of_mount() {
            return Err(VfsError::InvalidInput);
        }
        assert!(self.entry.ptr_eq(&self.mountpoint.root));

        let plan = self.mountpoint.plan_unmount(UnmountKind::Normal)?;
        self.commit_unmount(plan)
    }

    /// Flushes this mount once and commits an already admitted normal unmount.
    ///
    /// The original attachments and complete propagation set must still match
    /// admission. Unrelated namespace mutations do not invalidate the plan.
    pub fn commit_unmount(&self, plan: UnmountPlan) -> VfsResult<()> {
        if !self.is_root_of_mount()
            || !plan
                .targets()
                .any(|mountpoint| Arc::ptr_eq(mountpoint, &self.mountpoint))
        {
            return Err(VfsError::InvalidInput);
        }
        self.filesystem().flush()?;
        self.mountpoint.commit_normal_after_flush(plan)?;
        self.mountpoint.clear_expired();
        Ok(())
    }

    pub fn detach_mount(&self) -> VfsResult<()> {
        if !self.is_root_of_mount() {
            return Err(VfsError::InvalidInput);
        }
        self.mountpoint.detach()
    }

    pub fn unmount_all(&self) -> VfsResult<()> {
        if !self.is_root_of_mount() {
            return Err(VfsError::InvalidInput);
        }
        let children = self.mountpoint.children();
        for child in children {
            child.root_location().unmount_all()?;
        }
        self.unmount()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use alloc::{
        boxed::Box,
        string::{String, ToString},
    };
    use core::{
        any::Any,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::StatFs;

    struct MockFs;
    struct ContextCheckingFs(Arc<VfsDomain>);
    enum MockNode {
        Plain,
        Leased,
        Metadata,
        ReleasePeer(Arc<RawSpinLock<Option<Arc<Mountpoint>>>>),
    }

    struct PeerReleaseFs(Arc<RawSpinLock<Option<Arc<Mountpoint>>>>);

    #[derive(Debug)]
    struct UnlockedDropLease {
        domain: Arc<VfsDomain>,
        drops: Arc<AtomicUsize>,
    }

    impl FilesystemMountLease for UnlockedDropLease {}

    impl Drop for UnlockedDropLease {
        fn drop(&mut self) {
            assert!(
                !self.domain.topology.is_owned_by_current(),
                "final filesystem owners must retire outside topology"
            );
            self.drops.fetch_add(1, Ordering::Relaxed);
        }
    }
    struct MetadataMockFs;
    static METADATA_MOCK_FS: MetadataMockFs = MetadataMockFs;
    struct LeasedMockFs;
    #[derive(Debug)]
    struct MockBackendLease;
    impl FilesystemMountLease for MockBackendLease {}
    static LEASED_MOCK_FS: LeasedMockFs = LeasedMockFs;
    struct SymlinkDir {
        symlink_create_calls: Arc<AtomicUsize>,
    }
    struct SymlinkFile {
        target: String,
    }
    struct TopologyChangingFs {
        self_ref: Weak<Self>,
        topology_change: Box<dyn Fn() + Send + Sync>,
        flushes: AtomicUsize,
    }
    struct TopologyChangingNode {
        filesystem: Arc<TopologyChangingFs>,
    }
    #[derive(Debug)]
    struct LifetimeGuard(Arc<AtomicUsize>);

    impl FilesystemMountLease for LifetimeGuard {}

    impl Drop for LifetimeGuard {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    static MOCK_FS: MockFs = MockFs;

    impl FilesystemOps for MockFs {
        fn name(&self) -> &str {
            "mock"
        }
        fn root_dir(&self) -> DirEntry {
            let node: Arc<dyn DirNodeOps> = Arc::new(MockNode::Plain);
            DirEntry::new_dir(|_| DirNode::new(node), Reference::root())
        }
        fn stat(&self) -> VfsResult<StatFs> {
            Err(VfsError::InvalidInput)
        }
    }

    impl FilesystemOps for MetadataMockFs {
        fn name(&self) -> &str {
            "metadata-mock"
        }
        fn root_dir(&self) -> DirEntry {
            let node: Arc<dyn DirNodeOps> = Arc::new(MockNode::Metadata);
            DirEntry::new_dir(|_| DirNode::new(node), Reference::root())
        }
        fn stat(&self) -> VfsResult<StatFs> {
            Err(VfsError::InvalidInput)
        }
    }

    impl FilesystemOps for PeerReleaseFs {
        fn name(&self) -> &str {
            "peer-release"
        }

        fn root_dir(&self) -> DirEntry {
            let node: Arc<dyn DirNodeOps> = Arc::new(MockNode::ReleasePeer(self.0.clone()));
            DirEntry::new_dir(|_| DirNode::new(node), Reference::root())
        }

        fn stat(&self) -> VfsResult<StatFs> {
            Err(VfsError::InvalidInput)
        }
    }

    impl FilesystemOps for LeasedMockFs {
        fn name(&self) -> &str {
            "leased-mock"
        }
        fn root_dir(&self) -> DirEntry {
            let node: Arc<dyn DirNodeOps> = Arc::new(MockNode::Leased);
            DirEntry::new_dir(|_| DirNode::new(node), Reference::root())
        }
        fn stat(&self) -> VfsResult<StatFs> {
            Err(VfsError::InvalidInput)
        }
        fn mount_lease(&self) -> Option<Arc<dyn FilesystemMountLease>> {
            Some(Arc::new(MockBackendLease))
        }
    }

    impl FilesystemOps for ContextCheckingFs {
        fn name(&self) -> &str {
            "context-checking"
        }

        fn root_dir(&self) -> DirEntry {
            assert!(
                !self.0.topology.is_owned_by_current(),
                "filesystem callbacks must run outside the mount topology guard"
            );
            make_dir_entry("mounted-root")
        }

        fn stat(&self) -> VfsResult<StatFs> {
            Err(VfsError::InvalidInput)
        }
    }

    impl FilesystemOps for TopologyChangingFs {
        fn name(&self) -> &str {
            "topology-changing"
        }

        fn root_dir(&self) -> DirEntry {
            let filesystem = self
                .self_ref
                .upgrade()
                .expect("test filesystem must remain alive");
            let node: Arc<dyn DirNodeOps> = Arc::new(TopologyChangingNode { filesystem });
            DirEntry::new_dir(|_| DirNode::new(node), Reference::root())
        }

        fn stat(&self) -> VfsResult<StatFs> {
            Err(VfsError::InvalidInput)
        }

        fn flush(&self) -> VfsResult<()> {
            if self.flushes.fetch_add(1, Ordering::AcqRel) == 0 {
                (self.topology_change)();
            }
            Ok(())
        }
    }

    impl NodeOps for MockNode {
        fn inode(&self) -> u64 {
            0
        }
        fn metadata(&self) -> VfsResult<Metadata> {
            match self {
                Self::Metadata => Ok(mock_metadata(0, NodeType::Directory, 0)),
                Self::Plain | Self::Leased | Self::ReleasePeer(_) => Err(VfsError::InvalidInput),
            }
        }
        fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
            Err(VfsError::InvalidInput)
        }
        fn filesystem(&self) -> &dyn FilesystemOps {
            match self {
                Self::Plain | Self::ReleasePeer(_) => &MOCK_FS,
                Self::Leased => &LEASED_MOCK_FS,
                Self::Metadata => &METADATA_MOCK_FS,
            }
        }
        fn sync(&self, _data_only: bool) -> VfsResult<()> {
            Err(VfsError::InvalidInput)
        }
        fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
            self
        }
    }

    impl DirNodeOps for MockNode {
        fn read_dir(
            &self,
            _cursor: DirectoryCursor,
            _sink: &mut dyn DirEntrySink,
        ) -> VfsResult<usize> {
            Ok(0)
        }
        fn lookup(&self, _name: ValidatedName<'_>) -> VfsResult<DirEntry> {
            if let Self::ReleasePeer(owner) = self {
                // The real propagation planner has already upgraded this peer.
                // Simulate its external owner leaving at the I/O boundary.
                let peer = owner
                    .lock()
                    .take()
                    .expect("release the last external peer owner");
                drop(peer);
            }
            Err(VfsError::NotFound)
        }

        fn mut_ops(&self) -> VfsResult<&dyn DirMutOps> {
            Err(VfsError::ReadOnlyFilesystem)
        }
    }

    impl NodeOps for TopologyChangingNode {
        fn inode(&self) -> u64 {
            0
        }

        fn metadata(&self) -> VfsResult<Metadata> {
            Err(VfsError::InvalidInput)
        }

        fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
            Err(VfsError::InvalidInput)
        }

        fn filesystem(&self) -> &dyn FilesystemOps {
            self.filesystem.as_ref()
        }

        fn sync(&self, _data_only: bool) -> VfsResult<()> {
            Ok(())
        }

        fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
            self
        }
    }

    impl DirNodeOps for TopologyChangingNode {
        fn read_dir(
            &self,
            _cursor: DirectoryCursor,
            _sink: &mut dyn DirEntrySink,
        ) -> VfsResult<usize> {
            Ok(0)
        }

        fn lookup(&self, _name: ValidatedName<'_>) -> VfsResult<DirEntry> {
            Err(VfsError::NotFound)
        }

        fn mut_ops(&self) -> VfsResult<&dyn DirMutOps> {
            Err(VfsError::ReadOnlyFilesystem)
        }
    }

    impl NodeOps for SymlinkDir {
        fn inode(&self) -> u64 {
            1
        }

        fn metadata(&self) -> VfsResult<Metadata> {
            Ok(mock_metadata(1, NodeType::Directory, 0))
        }

        fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
            Ok(())
        }

        fn filesystem(&self) -> &dyn FilesystemOps {
            &MOCK_FS
        }

        fn sync(&self, _data_only: bool) -> VfsResult<()> {
            Ok(())
        }

        fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
            self
        }
    }

    impl DirNodeOps for SymlinkDir {
        fn read_dir(
            &self,
            _cursor: DirectoryCursor,
            _sink: &mut dyn DirEntrySink,
        ) -> VfsResult<usize> {
            Ok(0)
        }

        fn lookup(&self, _name: ValidatedName<'_>) -> VfsResult<DirEntry> {
            Err(VfsError::NotFound)
        }

        fn mut_ops(&self) -> VfsResult<&dyn DirMutOps> {
            Ok(self)
        }
    }

    impl DirMutOps for SymlinkDir {
        fn create(
            &self,
            name: ValidatedName<'_>,
            spec: CreateSpec<'_>,
            _attr: CreateAttr,
        ) -> VfsResult<DirEntry> {
            let CreateSpec::Symlink { target } = spec else {
                return Err(VfsError::InvalidInput);
            };
            self.symlink_create_calls.fetch_add(1, Ordering::Relaxed);
            Ok(DirEntry::new_symlink(
                Arc::new(SymlinkFile {
                    target: target.to_string(),
                }),
                Reference::new(None, name.as_str().to_string()),
            ))
        }

        fn link(&self, _name: &str, _node: &DirEntry) -> VfsResult<DirEntry> {
            Err(VfsError::OperationNotSupported)
        }

        fn unlink(&self, _name: &str, _is_dir: bool) -> VfsResult<()> {
            Err(VfsError::OperationNotSupported)
        }

        fn rename(
            &self,
            _src: &str,
            _dst_dir: &DirNode,
            _dst: &str,
            _options: RenameOptions,
        ) -> VfsResult<()> {
            Err(VfsError::OperationNotSupported)
        }
    }

    impl NodeOps for SymlinkFile {
        fn inode(&self) -> u64 {
            2
        }

        fn metadata(&self) -> VfsResult<Metadata> {
            Ok(mock_metadata(
                2,
                NodeType::Symlink,
                self.target.len() as u64,
            ))
        }

        fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
            Ok(())
        }

        fn filesystem(&self) -> &dyn FilesystemOps {
            &MOCK_FS
        }

        fn sync(&self, _data_only: bool) -> VfsResult<()> {
            Ok(())
        }

        fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
            self
        }
    }

    impl crate::SymlinkOps for SymlinkFile {
        fn read_link(&self) -> VfsResult<String> {
            Ok(self.target.clone())
        }
    }

    fn mock_metadata(inode: u64, node_type: NodeType, size: u64) -> Metadata {
        Metadata {
            device: 0,
            inode,
            nlink: 1,
            mode: NodePermission::default(),
            node_type,
            uid: 0,
            gid: 0,
            size,
            block_size: 4096,
            blocks: 0,
            rdev: DeviceId::default(),
            atime: Duration::ZERO,
            mtime: Duration::ZERO,
            ctime: Duration::ZERO,
        }
    }

    fn mock_filesystem() -> Filesystem {
        Filesystem::new(&VfsDomain::new(), Arc::new(MockFs))
    }

    fn make_dir_entry(name: &str) -> DirEntry {
        make_child_dir_entry(None, name)
    }

    pub(crate) fn make_child_dir_entry(parent: Option<DirEntry>, name: &str) -> DirEntry {
        let node: Arc<dyn DirNodeOps> = Arc::new(MockNode::Plain);
        DirEntry::new_dir(
            |_| DirNode::new(node),
            Reference::new(parent, name.to_string()),
        )
    }

    #[test]
    fn mount_invokes_filesystem_callbacks_outside_topology_guard() {
        let root = Mountpoint::new_root(&mock_filesystem());
        let root_location = root.root_location();
        let target_entry =
            make_child_dir_entry(Some(root_location.entry().clone()), "mount-target");
        let target = Location::new(root.clone(), target_entry);
        let mounted = Filesystem::new(
            root.domain(),
            Arc::new(ContextCheckingFs(root.domain().clone())),
        );

        target.mount(&mounted).expect("mount succeeds");
    }

    #[test]
    fn symlink_creation_uses_atomic_typed_operation() {
        let symlink_create_calls = Arc::new(AtomicUsize::new(0));
        let ops: Arc<dyn DirNodeOps> = Arc::new(SymlinkDir {
            symlink_create_calls: symlink_create_calls.clone(),
        });
        let root = DirEntry::new_dir(|_| DirNode::new(ops), Reference::root());
        let directory = root.as_dir().expect("root directory");

        let link = directory
            .create(
                "link",
                CreateSpec::Symlink {
                    target: "/complete-target",
                },
                CreateAttr::new(NodePermission::default(), 1000, 1001),
            )
            .expect("atomic symlink create");
        assert_eq!(
            link.read_link().expect("read final target"),
            "/complete-target"
        );
        assert_eq!(symlink_create_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn filesystem_mounts_share_device_identity_independently_of_mount_ids() {
        let domain = VfsDomain::new();
        let device = DeviceId::new(7, 15);
        let filesystem = Filesystem::new(&domain, Arc::new(MetadataMockFs))
            .with_device(device)
            .unwrap();
        let first = Mountpoint::new_root(&filesystem);
        assert_eq!(first.root_location().metadata().unwrap().device, device.0);
        assert!(filesystem.clone().with_device(device).is_ok());
        assert!(matches!(
            filesystem.clone().with_device(DeviceId::new(7, 16)),
            Err(VfsError::ResourceBusy),
        ));
        let second = Mountpoint::new_root(&filesystem.clone());
        assert_eq!(
            first.root_location().metadata().unwrap().device,
            second.root_location().metadata().unwrap().device,
            "mounts of one filesystem must report the same device"
        );
        assert_ne!(first.mount_id(), second.mount_id());
        let independent = Mountpoint::new_root(&Filesystem::new(&domain, Arc::new(MetadataMockFs)));
        assert_ne!(
            first.root_location().metadata().unwrap().device,
            independent.root_location().metadata().unwrap().device
        );
    }

    #[test]
    fn shared_mount_leases_release_backend_owned_directory_cache() {
        let domain = VfsDomain::new();
        let fs = Filesystem::new(&domain, Arc::new(LeasedMockFs));
        let first = Mountpoint::new_root(&fs);
        let second = Mountpoint::new_root(&fs);
        let root = first.root_location().entry().clone();
        let child = make_child_dir_entry(Some(root.clone()), "child");
        let weak_root = root.downgrade();
        let weak_child = child.downgrade();
        root.as_dir()
            .unwrap()
            .insert_cache("child".into(), child.clone());
        drop(child);
        drop(root);
        drop(first);
        assert!(weak_root.upgrade().is_some());
        assert!(weak_child.upgrade().is_some());
        drop(second);
        assert!(weak_root.upgrade().is_none());
        assert!(weak_child.upgrade().is_none());
    }

    #[test]
    fn unmounting_bind_alias_preserves_nested_mount_lookup() {
        let root = Mountpoint::new_root(&mock_filesystem());
        let root_location = root.root_location();
        let parent = make_child_dir_entry(Some(root_location.entry().clone()), "parent");
        let anchor = make_child_dir_entry(Some(parent.clone()), "anchor");
        root_location
            .entry()
            .as_dir()
            .unwrap()
            .insert_cache("parent".into(), parent.clone());
        parent
            .as_dir()
            .unwrap()
            .insert_cache("anchor".into(), anchor.clone());
        let nested = Location::new(root.clone(), anchor)
            .mount(&Filesystem::new(root.domain(), Arc::new(MockFs)))
            .unwrap();
        let alias = make_child_dir_entry(Some(root_location.entry().clone()), "alias");
        let bound = Location::new(root, alias)
            .bind_mount(&root_location, false)
            .unwrap();

        bound.root_location().unmount().unwrap();
        drop(bound);

        let reached = root_location
            .lookup_no_follow("parent")
            .unwrap()
            .lookup_no_follow("anchor")
            .unwrap();
        assert!(reached.ptr_eq(&nested.root_location()));
        reached.unmount().unwrap();
    }

    #[test]
    fn topology_guard_ownership_check_is_thread_local() {
        struct ReleaseTopologyGuard(std::sync::mpsc::Sender<()>);

        impl Drop for ReleaseTopologyGuard {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }

        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let domain = VfsDomain::new();
        std::thread::scope(|scope| {
            let thread_domain = domain.clone();
            scope.spawn(move || {
                let _topology = thread_domain.topology.lock();
                locked_tx.send(()).expect("publish topology lock ownership");
                release_rx.recv().expect("release topology lock");
            });

            locked_rx.recv().expect("observe topology lock ownership");
            let _release = ReleaseTopologyGuard(release_tx);
            assert!(
                !domain.topology.is_owned_by_current(),
                "another test thread must not look like the current topology owner"
            );
        });
    }

    #[test]
    fn unmount_replans_after_unrelated_topology_change_during_flush() {
        let parent_fs = mock_filesystem();
        let parent = Mountpoint::new_root(&parent_fs);
        let parent_root = parent.root_location();
        let target_entry = make_child_dir_entry(Some(parent_root.entry().clone()), "mount-target");
        let target = Location::new(parent.clone(), target_entry.clone());
        let unrelated_mount = Mountpoint::new_root(&parent_fs);
        let filesystem_ops = Arc::new_cyclic(|self_ref| TopologyChangingFs {
            self_ref: self_ref.clone(),
            topology_change: Box::new(move || unrelated_mount.set_shared()),
            flushes: AtomicUsize::new(0),
        });
        let mounted_fs = Filesystem::new(parent.domain(), filesystem_ops.clone());
        let mounted = target.mount(&mounted_fs).expect("mount succeeds");

        mounted
            .root_location()
            .unmount()
            .expect("unmount replans after unrelated topology changes");

        assert_eq!(filesystem_ops.flushes.load(Ordering::Acquire), 1);
        assert!(!parent.children.lock().contains_key(&target_entry.key()));
    }

    #[test]
    fn unmount_rejects_a_replan_that_adds_an_unflushed_peer() {
        let parent_fs = mock_filesystem();
        let source_parent = Mountpoint::new_root(&parent_fs);
        let peer_parent = Mountpoint::new_root(&parent_fs);
        source_parent.set_shared();

        let source_parent_root = source_parent.root_location();
        let source_entry =
            make_child_dir_entry(Some(source_parent_root.entry().clone()), "mount-target");
        let source_target = Location::new(source_parent.clone(), source_entry.clone());
        let peer_parent_root = peer_parent.root_location();
        let peer_entry =
            make_child_dir_entry(Some(peer_parent_root.entry().clone()), "mount-target");
        let peer_target = Location::new(peer_parent.clone(), peer_entry.clone());

        let source_parent_for_flush = source_parent.clone();
        let peer_parent_for_flush = peer_parent.clone();
        let source_ops = Arc::new_cyclic(|self_ref| TopologyChangingFs {
            self_ref: self_ref.clone(),
            topology_change: Box::new(move || {
                peer_parent_for_flush
                    .join_shared_group(&source_parent_for_flush)
                    .unwrap();
            }),
            flushes: AtomicUsize::new(0),
        });
        let peer_ops = Arc::new_cyclic(|self_ref| TopologyChangingFs {
            self_ref: self_ref.clone(),
            topology_change: Box::new(|| {}),
            flushes: AtomicUsize::new(0),
        });
        let source_mount = source_target
            .mount(&Filesystem::new(source_parent.domain(), source_ops.clone()))
            .expect("source mount succeeds");
        let peer_mount = peer_target
            .mount(&Filesystem::new(peer_parent.domain(), peer_ops.clone()))
            .expect("peer mount succeeds");

        assert_eq!(
            source_mount.root_location().unmount(),
            Err(VfsError::ResourceBusy)
        );

        assert_eq!(source_ops.flushes.load(Ordering::Acquire), 1);
        assert_eq!(peer_ops.flushes.load(Ordering::Acquire), 0);
        assert!(source_mount.location().is_some());
        assert!(peer_mount.location().is_some());
        assert!(
            source_parent
                .children
                .lock()
                .contains_key(&source_entry.key())
        );
        assert!(peer_parent.children.lock().contains_key(&peer_entry.key()));
    }

    /// The global root is unattached (its mount `location` is `None`), so the
    /// final `self.unmount()` inside `unmount_all()` is rejected as a root
    /// unmount and the whole call returns `Err(InvalidInput)` - unconditionally,
    /// for any root, with or without extra mounts. The kernel shutdown path
    /// relies on this being non-fatal (best-effort log-and-continue) rather than
    /// panicking, which is what the shutdown-teardown fix depends on.
    #[test]
    fn unmount_all_on_root_returns_invalid_input() {
        let fs = mock_filesystem();
        let root = Mountpoint::new_root(&fs);
        assert!(matches!(
            root.root_location().unmount_all(),
            Err(VfsError::InvalidInput)
        ));
    }

    #[test]
    fn bind_and_namespace_clone_preserve_mount_source() {
        let fs = mock_filesystem();
        let root = Mountpoint::new_root_with_source(&fs, "/dev/vda");
        let root_loc = root.root_location();
        let bind_target = Location::new(
            root.clone(),
            make_child_dir_entry(Some(root_loc.entry().clone()), "bind"),
        );

        let bound = {
            let mut topology = TopologyUpdate::new(root.domain());
            Mountpoint::bind(&root_loc, Some(bind_target), false, &mut topology).unwrap()
        };
        assert_eq!(bound.source(), "/dev/vda");

        let cloned = root.clone_tree();
        assert_eq!(cloned.source(), "/dev/vda");
    }

    #[test]
    fn recursive_bind_clones_only_mounts_below_source() {
        let fs = mock_filesystem();
        let root = Mountpoint::new_root(&fs);
        let root_loc = root.root_location();
        let source_entry = make_child_dir_entry(Some(root_loc.entry().clone()), "source");
        let source = Location::new(root.clone(), source_entry.clone());
        let source_child_entry = make_child_dir_entry(Some(source_entry), "child");
        let source_child = Location::new(root.clone(), source_child_entry.clone());
        let sibling_entry = make_child_dir_entry(Some(root_loc.entry().clone()), "sibling");
        let sibling = Location::new(root.clone(), sibling_entry.clone());
        let target_entry = make_child_dir_entry(Some(root_loc.entry().clone()), "target");
        let target = Location::new(root.clone(), target_entry);

        source_child
            .mount(&Filesystem::new(
                source_child.mountpoint().domain(),
                Arc::new(MockFs),
            ))
            .unwrap();
        sibling
            .mount(&Filesystem::new(
                sibling.mountpoint().domain(),
                Arc::new(MockFs),
            ))
            .unwrap();
        let bound = target.bind_mount(&source, true).unwrap();

        let children = bound.children();
        assert_eq!(children.len(), 1);
        let location = children[0].location().unwrap();
        assert!(Arc::ptr_eq(location.mountpoint(), &bound));
        assert!(location.entry().ptr_eq(&source_child_entry));
        assert!(!location.entry().ptr_eq(&sibling_entry));
    }

    #[test]
    fn location_descendant_checks_resolved_parent_chain() {
        let fs = mock_filesystem();
        let root = Mountpoint::new_root(&fs);
        let root_loc = root.root_location();
        let child_entry = make_child_dir_entry(Some(root_loc.entry().clone()), "child");
        let sibling_entry = make_child_dir_entry(Some(root_loc.entry().clone()), "sibling");
        let child = Location::new(root.clone(), child_entry);
        let sibling = Location::new(root.clone(), sibling_entry);

        assert!(root_loc.is_descendant_of(&root_loc));
        assert!(child.is_descendant_of(&root_loc));
        assert!(!sibling.is_descendant_of(&child));
        assert!(!root_loc.is_descendant_of(&child));
    }

    #[test]
    fn location_descendant_crosses_mount_boundary_and_stops_at_root() {
        let fs = mock_filesystem();
        let root = Mountpoint::new_root(&fs);
        let root_loc = root.root_location();
        let mount_target_entry = make_child_dir_entry(Some(root_loc.entry().clone()), "mounted");
        let mount_target = Location::new(root.clone(), mount_target_entry);
        let mounted_root_entry = make_dir_entry("mounted-root");
        let mounted = Mountpoint::new_with_root(
            mounted_root_entry.clone(),
            Some(mount_target),
            root.device() + 1,
        );
        let nested_entry = make_child_dir_entry(Some(mounted_root_entry), "nested");
        let nested = Location::new(mounted.clone(), nested_entry);

        assert!(nested.is_descendant_of(&mounted.root_location()));
        assert!(nested.is_descendant_of(&root_loc));
        assert!(!root_loc.is_descendant_of(&nested));
    }

    #[test]
    fn pivot_mount_reparents_old_root_below_put_old() {
        let fs = mock_filesystem();
        let old_root = Mountpoint::new_root(&fs);
        let old_root_loc = old_root.root_location();
        let new_root_target_entry = make_child_dir_entry(Some(old_root_loc.entry().clone()), "new");
        let new_root_target = Location::new(old_root.clone(), new_root_target_entry.clone());
        let new_root_entry = make_dir_entry("new-root");
        let new_root = Mountpoint::new_with_root(
            new_root_entry.clone(),
            Some(new_root_target),
            old_root.device() + 1,
        );
        let put_old_entry = make_child_dir_entry(Some(new_root_entry), "old");
        let put_old = Location::new(new_root.clone(), put_old_entry.clone());

        old_root
            .children
            .lock()
            .insert(new_root_target_entry.key(), new_root.clone());

        old_root
            .pivot_mount(&new_root, &put_old)
            .expect("pivot mount succeeds");

        assert!(new_root.is_root());
        assert!(
            old_root
                .location()
                .is_some_and(|location| location.ptr_eq(&put_old))
        );
        assert!(
            !old_root
                .children
                .lock()
                .contains_key(&new_root_target_entry.key())
        );
        assert!(
            new_root
                .children
                .lock()
                .get(&put_old_entry.key())
                .is_some_and(|mount| Arc::ptr_eq(mount, &old_root))
        );
    }

    #[test]
    fn pivot_mount_detaches_new_root_from_its_immediate_parent() {
        let fs = mock_filesystem();
        let old_root = Mountpoint::new_root(&fs);
        let old_root_loc = old_root.root_location();
        let intermediate_target_entry =
            make_child_dir_entry(Some(old_root_loc.entry().clone()), "intermediate");
        let intermediate_target =
            Location::new(old_root.clone(), intermediate_target_entry.clone());
        let intermediate_entry = make_dir_entry("intermediate-root");
        let intermediate = Mountpoint::new_with_root(
            intermediate_entry.clone(),
            Some(intermediate_target),
            old_root.device() + 1,
        );
        let new_root_target_entry = make_child_dir_entry(Some(intermediate_entry), "new-root");
        let new_root_target = Location::new(intermediate.clone(), new_root_target_entry.clone());
        let new_root_entry = make_dir_entry("new-root");
        let new_root = Mountpoint::new_with_root(
            new_root_entry.clone(),
            Some(new_root_target),
            old_root.device() + 2,
        );
        let put_old_entry = make_child_dir_entry(Some(new_root_entry), "old");
        let put_old = Location::new(new_root.clone(), put_old_entry.clone());

        old_root
            .children
            .lock()
            .insert(intermediate_target_entry.key(), intermediate.clone());
        intermediate
            .children
            .lock()
            .insert(new_root_target_entry.key(), new_root.clone());

        old_root
            .pivot_mount(&new_root, &put_old)
            .expect("pivot mount succeeds");

        assert!(
            !intermediate
                .children
                .lock()
                .contains_key(&new_root_target_entry.key())
        );
        assert!(
            new_root
                .children
                .lock()
                .get(&put_old_entry.key())
                .is_some_and(|mount| Arc::ptr_eq(mount, &old_root))
        );
    }

    #[test]
    fn walk_tree_root_only() {
        let fs = mock_filesystem();
        let root = Mountpoint::new_root(&fs);
        let result = root.walk_tree();
        assert_eq!(result.len(), 1);
        let (mount_id, parent_id, mp) = &result[0];
        assert_eq!(*mount_id, root.mount_id());
        assert_eq!(*parent_id, root.mount_id());
        assert!(Arc::ptr_eq(mp, &root));
    }

    #[test]
    fn walk_tree_root_two_children_one_grandchild() {
        let fs = mock_filesystem();
        let root = Mountpoint::new_root(&fs);
        let root_id = root.mount_id();

        let child1_entry = make_dir_entry("child1");
        let child2_entry = make_dir_entry("child2");
        let grandchild_entry = make_dir_entry("grandchild");

        let child1 = Mountpoint::new_with_root(
            child1_entry.clone(),
            Some(root.root_location()),
            root.device() + 1,
        );
        let child2 = Mountpoint::new_with_root(
            child2_entry.clone(),
            Some(root.root_location()),
            root.device() + 2,
        );
        let grandchild = Mountpoint::new_with_root(
            grandchild_entry.clone(),
            Some(child1.root_location()),
            root.device() + 3,
        );

        root.children
            .lock()
            .insert(child1_entry.key(), child1.clone());
        root.children
            .lock()
            .insert(child2_entry.key(), child2.clone());
        child1
            .children
            .lock()
            .insert(grandchild_entry.key(), grandchild.clone());

        let result = root.walk_tree();
        assert_eq!(result.len(), 4);

        let child1_id = child1.mount_id();
        let child2_id = child2.mount_id();
        let grandchild_id = grandchild.mount_id();

        let ids: Vec<u64> = result.iter().map(|(id, ..)| *id).collect();
        for expected in [root_id, child1_id, child2_id, grandchild_id] {
            assert!(
                ids.contains(&expected),
                "missing mount_id {expected} in {ids:?}"
            );
        }

        for (mount_id, parent_id, _) in &result {
            let expected_parent = match *mount_id {
                id if id == root_id => root_id,
                id if id == child1_id || id == child2_id => root_id,
                id if id == grandchild_id => child1_id,
                _ => panic!("unexpected mount_id {mount_id}"),
            };
            assert_eq!(*parent_id, expected_parent, "mount_id {mount_id}");
        }
    }

    #[test]
    fn detaching_shared_mount_preserves_unrelated_peer() {
        let fs = mock_filesystem();
        let root = Mountpoint::new_root(&fs);

        let shared_entry = make_dir_entry("shared");
        let peer_entry = make_dir_entry("peer");

        let shared = Mountpoint::new_with_root(
            shared_entry.clone(),
            Some(Location::new(root.clone(), shared_entry.clone())),
            root.device() + 1,
        );
        let peer = Mountpoint::new_with_root(
            peer_entry.clone(),
            Some(Location::new(root.clone(), peer_entry.clone())),
            root.device() + 2,
        );

        root.children
            .lock()
            .insert(shared_entry.key(), shared.clone());
        root.children.lock().insert(peer_entry.key(), peer.clone());

        shared.set_shared();
        peer.join_shared_group(&shared).unwrap();

        assert_eq!(shared.peer_group_id(), peer.peer_group_id());
        assert!(!shared.peers.lock().is_empty());
        assert!(!peer.peers.lock().is_empty());

        shared.detach().expect("detach succeeds");

        assert!(
            root.children.lock().get(&shared_entry.key()).is_none(),
            "shared should be detached from root"
        );
        assert!(root.children.lock().contains_key(&peer_entry.key()));
        assert!(shared.peers.lock().is_empty());
        assert!(peer.peers.lock().is_empty());
    }

    #[test]
    fn detach_private_mount_does_not_propagate() {
        let fs = mock_filesystem();
        let root = Mountpoint::new_root(&fs);

        let private_entry = make_dir_entry("private");
        let neighbor_entry = make_dir_entry("neighbor");

        let private = Mountpoint::new_with_root(
            private_entry.clone(),
            Some(Location::new(root.clone(), private_entry.clone())),
            root.device() + 1,
        );
        let neighbor = Mountpoint::new_with_root(
            neighbor_entry.clone(),
            Some(Location::new(root.clone(), neighbor_entry.clone())),
            root.device() + 2,
        );

        root.children
            .lock()
            .insert(private_entry.key(), private.clone());
        root.children
            .lock()
            .insert(neighbor_entry.key(), neighbor.clone());

        private.detach().expect("detach succeeds");

        assert!(
            root.children.lock().get(&private_entry.key()).is_none(),
            "private should be detached"
        );
        assert!(
            root.children.lock().contains_key(&neighbor_entry.key()),
            "neighbor should remain — no propagation without peer group"
        );
    }

    #[test]
    fn detach_retains_the_filesystem_lease_until_the_last_mount_reference() {
        let fs = mock_filesystem();
        let root = Mountpoint::new_root(&fs);
        let drops = Arc::new(AtomicUsize::new(0));
        let mounted = Filesystem::new_with_mount_lease(
            root.domain(),
            Arc::new(MockFs),
            Some(Arc::new(LifetimeGuard(drops.clone()))),
        );
        let target = Location::new(root.clone(), make_dir_entry("guarded"));
        let mountpoint = target.mount(&mounted).unwrap();
        drop(mounted);

        mountpoint.detach().unwrap();

        assert_eq!(drops.load(Ordering::Relaxed), 0);
        assert!(mountpoint.location().is_none());
        drop(mountpoint);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn clone_tree_reconnects_shared_clone_to_source_peer_group() {
        let fs = mock_filesystem();
        let source = Mountpoint::new_root(&fs);
        source.set_shared();

        let cloned = source.clone_tree();

        assert_ne!(source.mount_id(), cloned.mount_id());
        assert_eq!(source.peer_group_id(), cloned.peer_group_id());
        assert!(
            source
                .peers
                .lock()
                .iter()
                .filter_map(Weak::upgrade)
                .any(|peer| Arc::ptr_eq(&peer, &cloned)),
            "source must retain the cloned namespace mount as a live peer"
        );
        assert!(
            cloned
                .peers
                .lock()
                .iter()
                .filter_map(Weak::upgrade)
                .any(|peer| Arc::ptr_eq(&peer, &source)),
            "cloned namespace mount must retain the source as a live peer"
        );
    }

    #[test]
    fn clone_tree_rebuilds_slave_master_directionality() {
        let fs = mock_filesystem();
        let master = Mountpoint::new_root(&fs);
        let slave = Mountpoint::new_root(&fs);
        master.set_shared();
        slave.join_shared_group(&master).unwrap();
        slave.set_slave();

        let cloned_slave = slave.clone_tree();

        assert!(cloned_slave.is_slave());
        assert_eq!(
            cloned_slave.first_master_peer_group_id(),
            Some(master.peer_group_id())
        );
        assert!(
            master
                .slaves
                .lock()
                .iter()
                .filter_map(Weak::upgrade)
                .any(|candidate| Arc::ptr_eq(&candidate, &cloned_slave)),
            "master must retain the cloned slave as a downstream mount"
        );
        cloned_slave.set_shared();
        assert!(cloned_slave.is_shared() && cloned_slave.is_slave());
        assert_eq!(
            cloned_slave.first_master_peer_group_id(),
            Some(master.peer_group_id())
        );
    }

    #[test]
    fn namespace_copy_enforces_attributes_and_preserves_detached_locked_subtree() {
        let fs = mock_filesystem();
        let root = Mountpoint::new_root(&fs);
        let target = Location::new(
            root.clone(),
            make_child_dir_entry(Some(root.root.clone()), "restricted"),
        );
        let restricted = target
            .mount_with_options(
                &fs,
                "restricted",
                MountOptions {
                    flags: MountFlags::NO_DEV | MountFlags::NO_EXEC,
                    atime: AtimePolicy::Never,
                },
            )
            .unwrap();
        let namespace = MountNamespace::from_location(&root.root_location());
        let original_owner = Arc::new(1u8);
        namespace
            .bind_owner_scope(MountOwnerScope::new(original_owner.clone(), false))
            .unwrap();
        let duplicate_wrapper = MountNamespace::from_location(&root.root_location());
        assert!(matches!(
            duplicate_wrapper.bind_owner_scope(MountOwnerScope::new(Arc::new(2u8), false)),
            Err(VfsError::InvalidInput)
        ));
        let inherited = namespace
            .clone_with_locations_in(
                &mut [],
                MountNamespaceCloneMode::SlaveAndLock,
                MountOwnerScope::new(Arc::new(2u8), false),
            )
            .unwrap();
        let inherited_root = inherited.root_mount();
        let inherited_child = inherited_root.children().pop().unwrap();
        inherited
            .set_propagation(&inherited_root, MountPropagation::Private, true)
            .unwrap();
        assert!(matches!(
            inherited_child.detach(),
            Err(VfsError::InvalidInput)
        ));
        assert!(matches!(
            inherited.update_mount_options(&inherited_child, None, |options| options
                .flags
                .remove(MountFlags::NO_DEV)),
            Err(VfsError::OperationNotPermitted)
        ));
        assert!(matches!(
            inherited.update_mount_options(&inherited_child, None, |options| options.atime =
                AtimePolicy::Strict),
            Err(VfsError::OperationNotPermitted)
        ));
        inherited
            .update_mount_options(&inherited_child, None, |options| {
                options.flags.insert(MountFlags::NO_SUID)
            })
            .unwrap();
        assert!(
            restricted
                .mount_options()
                .flags
                .contains(MountFlags::NO_DEV)
        );
        assert!(
            !restricted
                .mount_options()
                .flags
                .contains(MountFlags::NO_SUID)
        );
        assert!(matches!(
            inherited_root
                .root_location()
                .clone_detached_mount_in(&inherited, None, false),
            Err(VfsError::InvalidInput)
        ));
        let detached = inherited_root
            .root_location()
            .clone_detached_mount_in(&inherited, None, true)
            .unwrap();
        let copied_root = detached.root_location().mountpoint().clone();
        let copied_child = copied_root.children().pop().unwrap();
        assert!(matches!(
            detached
                .root_location()
                .clone_detached_mount_in(&inherited, None, true),
            Err(VfsError::InvalidInput)
        ));
        assert!(matches!(
            Location::new(
                copied_root.clone(),
                make_child_dir_entry(Some(copied_root.root.clone()), "ordinary-child"),
            )
            .clone_detached_mount_in(&inherited, Some(&detached), false),
            Err(VfsError::InvalidInput)
        ));
        let anonymous_alias = detached
            .root_location()
            .clone_detached_mount_in(&inherited, Some(&detached), true)
            .unwrap();
        assert_eq!(
            anonymous_alias
                .root_location()
                .mountpoint()
                .children()
                .len(),
            1
        );
        drop(anonymous_alias);
        assert!(!copied_root.mount_locks().contains(MountLocks::ATTACHMENT));
        assert!(matches!(
            copied_child.set_mount_options(MountOptions::default()),
            Err(VfsError::OperationNotPermitted)
        ));
        let destination = Location::new(
            inherited_root.clone(),
            make_child_dir_entry(Some(inherited_root.root.clone()), "detached-tree"),
        );
        detached.attach_in(&inherited, &destination).unwrap();
        copied_root.detach_in(&inherited).unwrap();
        assert!(
            matches!(
                detached.attach_in(&inherited, &destination),
                Err(VfsError::InvalidInput)
            ),
            "an attached handle cannot become an anonymous mount again"
        );
        assert!(!inherited.contains_mountpoint(&copied_root));
        assert!(matches!(
            detached
                .root_location()
                .clone_detached_mount_in(&inherited, Some(&detached), true),
            Err(VfsError::InvalidInput)
        ));
        assert!(
            copied_child
                .location()
                .is_some_and(|location| Arc::ptr_eq(location.mountpoint(), &copied_root))
        );
        assert_eq!(copied_root.children().len(), 1);
        let retained_child = copied_child.root_location();
        let retired_root = Arc::downgrade(&copied_root);
        drop(detached);
        drop(copied_root);
        drop(copied_child);
        assert!(
            retired_root.upgrade().is_some(),
            "a child path retains its detached ancestors"
        );
        drop(retained_child);
        assert!(
            retired_root.upgrade().is_none(),
            "the last path releases the detached tree without a cycle"
        );
        drop(destination);
        let retained_inherited = inherited_child.root_location();
        let inherited_weak = Arc::downgrade(&inherited_root);
        drop(inherited);
        drop(inherited_root);
        drop(inherited_child);
        assert!(
            retained_inherited.mountpoint().location().is_some(),
            "namespace teardown preserves locked internal attachments"
        );
        drop(retained_inherited);
        assert!(
            inherited_weak.upgrade().is_none(),
            "the last path releases a retired namespace tree"
        );
    }

    #[test]
    fn cloned_relations_do_not_depend_on_slave_master_rebuild_order() {
        let fs = mock_filesystem();
        let master = Mountpoint::new_root(&fs);
        let slave = Mountpoint::new_root(&fs);
        master.set_shared();
        slave.join_shared_group(&master).unwrap();
        slave.set_slave();

        let cloned_master = Mountpoint::clone_shallow(&master, None);
        let cloned_slave = Mountpoint::clone_shallow(&slave, None);
        {
            let mut topology = TopologyUpdate::new(master.domain());
            Mountpoint::rebuild_cloned_relations(
                &[
                    (slave, cloned_slave.clone()),
                    (master.clone(), cloned_master.clone()),
                ],
                MountNamespaceCloneMode::Preserve,
                &mut topology,
            );
        }

        assert!(
            master
                .slaves
                .lock()
                .iter()
                .filter_map(Weak::upgrade)
                .any(|candidate| Arc::ptr_eq(&candidate, &cloned_slave)),
            "a copied slave retains its original upstream master"
        );
        assert!(
            cloned_slave
                .masters
                .lock()
                .iter()
                .filter_map(Weak::upgrade)
                .any(|candidate| Arc::ptr_eq(&candidate, &master)),
            "rebuilding a slave preserves the original master across namespace copies"
        );
    }

    #[test]
    fn recursive_propagation_change_reaches_every_descendant() {
        let fs = mock_filesystem();
        let root = Mountpoint::new_root(&fs);
        let child_entry = make_dir_entry("child");
        let child = Mountpoint::new_with_root(
            child_entry.clone(),
            Some(Location::new(root.clone(), child_entry.clone())),
            root.device() + 1,
        );
        let grandchild_entry = make_dir_entry("grandchild");
        let grandchild = Mountpoint::new_with_root(
            grandchild_entry.clone(),
            Some(Location::new(child.clone(), grandchild_entry.clone())),
            root.device() + 2,
        );
        root.children
            .lock()
            .insert(child_entry.key(), child.clone());
        child
            .children
            .lock()
            .insert(grandchild_entry.key(), grandchild.clone());

        root.set_shared_recursive();
        assert!(root.is_shared());
        assert!(child.is_shared());
        assert!(grandchild.is_shared());

        root.set_private_recursive();
        assert_eq!(root.propagation(), PropagationType::Private);
        assert_eq!(child.propagation(), PropagationType::Private);
        assert_eq!(grandchild.propagation(), PropagationType::Private);

        root.set_unbindable_recursive();
        assert!(root.is_unbindable());
        assert!(child.is_unbindable());
        assert!(grandchild.is_unbindable());

        root.set_slave_recursive();
        assert!(root.is_unbindable() && !root.is_slave());
        assert!(child.is_unbindable() && !child.is_slave());
        assert!(grandchild.is_unbindable() && !grandchild.is_slave());
    }

    #[test]
    fn recursive_private_change_removes_descendant_relations_symmetrically() {
        let fs = mock_filesystem();
        let root = Mountpoint::new_root(&fs);
        let child_entry = make_dir_entry("child");
        let child = Mountpoint::new_with_root(
            child_entry.clone(),
            Some(Location::new(root.clone(), child_entry.clone())),
            root.device() + 1,
        );
        root.children
            .lock()
            .insert(child_entry.key(), child.clone());

        let root_peer = Mountpoint::new_root(&fs);
        root.set_shared();
        root_peer.join_shared_group(&root).unwrap();

        let child_master = Mountpoint::new_root(&fs);
        child_master.set_shared();
        child.join_shared_group(&child_master).unwrap();
        child.set_slave();

        root.set_private_recursive();

        assert_eq!(root.propagation(), PropagationType::Private);
        assert_eq!(child.propagation(), PropagationType::Private);
        assert!(root.peers.lock().is_empty());
        assert!(root_peer.peers.lock().is_empty());
        assert!(child.masters.lock().is_empty());
        assert!(child_master.slaves.lock().is_empty());
    }

    #[test]
    fn propagated_child_has_destination_specific_mount_identity() {
        let fs = mock_filesystem();
        let source_parent = Mountpoint::new_root(&fs);
        let peer_parent = Mountpoint::new_root(&fs);
        source_parent.set_shared();
        peer_parent.join_shared_group(&source_parent).unwrap();

        #[derive(Default)]
        struct EventCount(AtomicU64);

        impl MountEventObserver for EventCount {
            fn mount_changed(&self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let peer_namespace = MountNamespace::from_location(&peer_parent.root_location());
        let unrelated_namespace =
            MountNamespace::from_location(&Mountpoint::new_root(&fs).root_location());
        let peer_events = Arc::new(EventCount::default());
        let unrelated_events = Arc::new(EventCount::default());
        peer_namespace.observe(&(peer_events.clone() as Arc<dyn MountEventObserver>));
        unrelated_namespace.observe(&(unrelated_events.clone() as Arc<dyn MountEventObserver>));

        let source_location = source_parent.root_location();
        let child = Mountpoint::new_with_root(
            make_dir_entry("child-root"),
            Some(source_location.clone()),
            source_parent.device() + 1,
        );
        source_parent
            .children
            .lock()
            .insert(source_location.entry.key(), child.clone());

        let mut topology = TopologyUpdate::new(source_parent.domain());
        let destinations =
            Mountpoint::plan_child_propagation(&source_location, &child, &mut topology).unwrap();
        Mountpoint::publish_child_propagation(&child, destinations, &mut topology);
        assert_eq!(peer_events.0.load(Ordering::Relaxed), 0);
        drop(topology);
        assert_eq!(peer_events.0.load(Ordering::Relaxed), 1);
        assert_eq!(unrelated_events.0.load(Ordering::Relaxed), 0);

        let peer_child = peer_parent
            .children
            .lock()
            .get(&peer_parent.root.key())
            .cloned()
            .expect("peer receives a propagated child");
        assert!(!Arc::ptr_eq(&child, &peer_child));
        assert_ne!(child.mount_id(), peer_child.mount_id());
        assert!(
            peer_child
                .location()
                .is_some_and(|location| Arc::ptr_eq(location.mountpoint(), &peer_parent)),
            "propagated child location must belong to its destination parent"
        );
    }

    #[test]
    fn propagation_plan_failure_releases_last_peer_owner_outside_topology() {
        let domain = VfsDomain::new();
        let source_fs = Filesystem::new(&domain, Arc::new(MockFs));
        let source = Mountpoint::new_root(&source_fs);
        source.set_shared();
        let owner = Arc::new(RawSpinLock::new(None));
        let drops = Arc::new(AtomicUsize::new(0));
        let peer_fs = Filesystem::new_with_mount_lease(
            &domain,
            Arc::new(PeerReleaseFs(owner.clone())),
            Some(Arc::new(UnlockedDropLease {
                domain: domain.clone(),
                drops: drops.clone(),
            })),
        );
        let peer = Mountpoint::new_root(&peer_fs);
        drop(peer_fs);
        peer.join_shared_group(&source).unwrap();
        let weak_peer = Arc::downgrade(&peer);
        *owner.lock() = Some(peer);

        let slot = make_child_dir_entry(Some(source.root.clone()), "slot");
        let target = Location::new(source.clone(), slot);
        let child_fs = Filesystem::new(&domain, Arc::new(MockFs));
        assert!(matches!(target.mount(&child_fs), Err(VfsError::NotFound)));
        assert!(
            owner.lock().is_none(),
            "the receiver lookup ran and released its owner"
        );
        assert_eq!(
            drops.load(Ordering::Relaxed),
            1,
            "failure releases the final peer filesystem owner"
        );
        assert!(weak_peer.upgrade().is_none());
        assert!(
            source.children().is_empty(),
            "failed propagation publishes no mount"
        );
    }

    #[test]
    fn propagate_new_child_reaches_slave_of_slave() {
        let fs = mock_filesystem();
        let source_parent = Mountpoint::new_root(&fs);
        let middle_parent = Mountpoint::new_root(&fs);
        let leaf_parent = Mountpoint::new_root(&fs);

        source_parent.set_shared();
        middle_parent.join_shared_group(&source_parent).unwrap();
        middle_parent.set_slave();
        middle_parent.set_shared();
        leaf_parent.join_shared_group(&middle_parent).unwrap();
        leaf_parent.set_slave();

        let source_location = source_parent.root_location();
        let child = Mountpoint::new_with_root(
            make_dir_entry("child-root"),
            Some(source_location.clone()),
            source_parent.device() + 1,
        );
        source_parent
            .children
            .lock()
            .insert(source_location.entry.key(), child.clone());

        let mut topology = TopologyUpdate::new(source_parent.domain());
        let destinations =
            Mountpoint::plan_child_propagation(&source_location, &child, &mut topology).unwrap();
        Mountpoint::publish_child_propagation(&child, destinations, &mut topology);
        drop(topology);

        let middle_child = middle_parent
            .children
            .lock()
            .get(&middle_parent.root.key())
            .cloned()
            .expect("middle slave receives a propagated child");
        let leaf_child = leaf_parent
            .children
            .lock()
            .get(&leaf_parent.root.key())
            .cloned()
            .expect("leaf slave-of-slave must also receive the propagated child");

        assert!(!Arc::ptr_eq(&child, &middle_child));
        assert!(!Arc::ptr_eq(&child, &leaf_child));
        assert_ne!(child.mount_id(), middle_child.mount_id());
        assert_ne!(child.mount_id(), leaf_child.mount_id());
        assert!(
            leaf_child
                .location()
                .is_some_and(|location| Arc::ptr_eq(location.mountpoint(), &leaf_parent)),
            "leaf propagated child must live under the leaf parent"
        );
    }

    #[test]
    fn propagation_change_removes_master_slave_edges_symmetrically() {
        let fs = mock_filesystem();
        let master = Mountpoint::new_root(&fs);
        let slave = Mountpoint::new_root(&fs);
        master.set_shared();
        slave.join_shared_group(&master).unwrap();
        slave.set_slave();

        master.set_private();

        assert!(master.slaves.lock().is_empty());
        assert!(slave.masters.lock().is_empty());
        assert_eq!(slave.first_master_peer_group_id(), None);
    }

    #[test]
    fn detaching_slave_removes_master_slave_edges_symmetrically() {
        let fs = mock_filesystem();
        let root = Mountpoint::new_root(&fs);
        let master = Mountpoint::new_root(&fs);
        let slave_entry = make_dir_entry("slave");
        let slave = Mountpoint::new_with_root(
            slave_entry.clone(),
            Some(Location::new(root.clone(), slave_entry.clone())),
            root.device() + 1,
        );
        root.children
            .lock()
            .insert(slave_entry.key(), slave.clone());
        master.set_shared();
        slave.join_shared_group(&master).unwrap();
        slave.set_slave();

        slave.detach().expect("detach succeeds");

        assert!(master.slaves.lock().is_empty());
        assert!(slave.masters.lock().is_empty());
    }

    #[test]
    fn propagated_detach_includes_downstream_slaves() {
        let fs = mock_filesystem();
        let source_parent = Mountpoint::new_root(&fs);
        let slave_parent = Mountpoint::new_root(&fs);
        source_parent.set_shared();
        slave_parent.join_shared_group(&source_parent).unwrap();
        slave_parent.set_slave();

        let source_slot = make_child_dir_entry(Some(source_parent.root.clone()), "slot");
        let slave_slot = make_child_dir_entry(Some(slave_parent.root.clone()), "slot");
        let source_child = Mountpoint::new_with_root(
            make_dir_entry("source-child"),
            Some(Location::new(source_parent.clone(), source_slot.clone())),
            source_parent.device() + 1,
        );
        let slave_child = Mountpoint::new_with_root(
            make_dir_entry("slave-child"),
            Some(Location::new(slave_parent.clone(), slave_slot.clone())),
            source_parent.device() + 2,
        );
        source_parent
            .children
            .lock()
            .insert(source_slot.key(), source_child.clone());
        slave_parent
            .children
            .lock()
            .insert(slave_slot.key(), slave_child.clone());

        source_child.detach().expect("propagated detach succeeds");

        assert!(source_parent.children.lock().is_empty());
        assert!(slave_parent.children.lock().is_empty());
        assert!(source_child.location().is_none());
        assert!(slave_child.location().is_none());
    }

    #[test]
    fn propagated_detach_is_all_or_nothing_when_a_target_cannot_detach() {
        let fs = mock_filesystem();
        let source_parent = Mountpoint::new_root(&fs);
        let peer_parent = Mountpoint::new_root(&fs);
        source_parent.set_shared();
        peer_parent.join_shared_group(&source_parent).unwrap();

        let source_slot = make_child_dir_entry(Some(source_parent.root.clone()), "slot");
        let peer_slot = make_child_dir_entry(Some(peer_parent.root.clone()), "slot");
        let source_child = Mountpoint::new_with_root(
            make_dir_entry("source-child"),
            Some(Location::new(source_parent.clone(), source_slot.clone())),
            source_parent.device() + 1,
        );
        let peer_child = Mountpoint::new_with_root(
            make_dir_entry("peer-child"),
            Some(Location::new(peer_parent.clone(), peer_slot.clone())),
            source_parent.device() + 2,
        );
        source_parent
            .children
            .lock()
            .insert(source_slot.key(), source_child.clone());
        peer_parent
            .children
            .lock()
            .insert(peer_slot.key(), peer_child.clone());

        let plan = source_child
            .plan_unmount(UnmountKind::Detach)
            .expect("plan succeeds");
        let unrelated = Mountpoint::new_root(&fs);
        unrelated.set_shared();

        assert_eq!(plan.commit(), Err(UnmountCommitError::TopologyChanged));
        assert!(
            source_parent
                .children
                .lock()
                .contains_key(&source_slot.key())
        );
        assert!(peer_parent.children.lock().contains_key(&peer_slot.key()));
        assert!(source_child.location().is_some());
        assert!(peer_child.location().is_some());
    }

    #[test]
    fn normal_unmount_plan_rejects_corresponding_child_subtree_without_mutation() {
        let fs = mock_filesystem();
        let source_parent = Mountpoint::new_root(&fs);
        let peer_parent = Mountpoint::new_root(&fs);
        source_parent.set_shared();
        peer_parent.join_shared_group(&source_parent).unwrap();

        let source_slot = make_child_dir_entry(Some(source_parent.root.clone()), "slot");
        let peer_slot = make_child_dir_entry(Some(peer_parent.root.clone()), "slot");
        let source = Mountpoint::new_with_root(
            make_dir_entry("source-root"),
            Some(Location::new(source_parent.clone(), source_slot.clone())),
            source_parent.device() + 1,
        );
        let peer = Mountpoint::new_with_root(
            make_dir_entry("peer-root"),
            Some(Location::new(peer_parent.clone(), peer_slot.clone())),
            source_parent.device() + 2,
        );
        source_parent
            .children
            .lock()
            .insert(source_slot.key(), source.clone());
        peer_parent
            .children
            .lock()
            .insert(peer_slot.key(), peer.clone());

        let child_entry = make_dir_entry("child");
        let child = Mountpoint::new_with_root(
            make_dir_entry("child-root"),
            Some(Location::new(peer.clone(), child_entry.clone())),
            source_parent.device() + 3,
        );
        peer.children
            .lock()
            .insert(child_entry.key(), child.clone());

        assert!(matches!(
            source.plan_unmount(UnmountKind::Normal),
            Err(VfsError::ResourceBusy)
        ));
        assert!(
            source_parent
                .children
                .lock()
                .get(&source_slot.key())
                .is_some_and(|mount| Arc::ptr_eq(mount, &source))
        );
        assert!(
            peer_parent
                .children
                .lock()
                .get(&peer_slot.key())
                .is_some_and(|mount| Arc::ptr_eq(mount, &peer))
        );
        assert!(
            peer.children
                .lock()
                .get(&child_entry.key())
                .is_some_and(|mount| Arc::ptr_eq(mount, &child))
        );
    }

    #[test]
    fn lazy_detach_removes_complete_propagated_subtrees_child_first() {
        let fs = mock_filesystem();
        let source_parent = Mountpoint::new_root(&fs);
        let peer_parent = Mountpoint::new_root(&fs);
        source_parent.set_shared();
        peer_parent.join_shared_group(&source_parent).unwrap();

        let source_entry = make_child_dir_entry(Some(source_parent.root.clone()), "slot");
        let peer_entry = make_child_dir_entry(Some(peer_parent.root.clone()), "slot");
        let source = Mountpoint::new_with_root(
            make_dir_entry("source-root"),
            Some(Location::new(source_parent.clone(), source_entry.clone())),
            source_parent.device() + 1,
        );
        let peer = Mountpoint::new_with_root(
            make_dir_entry("peer-root"),
            Some(Location::new(peer_parent.clone(), peer_entry.clone())),
            source_parent.device() + 2,
        );
        source_parent
            .children
            .lock()
            .insert(source_entry.key(), source.clone());
        peer_parent
            .children
            .lock()
            .insert(peer_entry.key(), peer.clone());

        let source_child_entry = make_dir_entry("source-child");
        let peer_child_entry = make_dir_entry("peer-child");
        let source_child = Mountpoint::new_with_root(
            make_dir_entry("source-child-root"),
            Some(Location::new(source.clone(), source_child_entry.clone())),
            source_parent.device() + 3,
        );
        let peer_child = Mountpoint::new_with_root(
            make_dir_entry("peer-child-root"),
            Some(Location::new(peer.clone(), peer_child_entry.clone())),
            source_parent.device() + 4,
        );
        source
            .children
            .lock()
            .insert(source_child_entry.key(), source_child.clone());
        peer.children
            .lock()
            .insert(peer_child_entry.key(), peer_child.clone());
        source.detach().expect("lazy detach succeeds");

        assert!(source.children.lock().is_empty());
        assert!(peer.children.lock().is_empty());
        assert!(source_parent.children.lock().is_empty());
        assert!(peer_parent.children.lock().is_empty());
        assert!(source_child.location().is_none());
        assert!(peer_child.location().is_none());
        assert!(source_child.peers.lock().is_empty());
        assert!(peer_child.peers.lock().is_empty());
    }

    #[test]
    fn stale_unmount_plan_reports_topology_change_without_detaching() {
        let fs = mock_filesystem();
        let root = Mountpoint::new_root(&fs);
        let source_entry = make_dir_entry("source");
        let source = Mountpoint::new_with_root(
            make_dir_entry("source-root"),
            Some(Location::new(root.clone(), source_entry.clone())),
            root.device() + 1,
        );
        root.children
            .lock()
            .insert(source_entry.key(), source.clone());

        let plan = source
            .plan_unmount(UnmountKind::Normal)
            .expect("plan succeeds");
        let unrelated = Mountpoint::new_root(&fs);
        unrelated.set_shared();

        assert_eq!(plan.commit(), Err(UnmountCommitError::TopologyChanged));
        assert!(
            root.children
                .lock()
                .get(&source_entry.key())
                .is_some_and(|mount| Arc::ptr_eq(mount, &source))
        );
        assert!(source.location().is_some());
    }

    #[test]
    fn joining_shared_group_prunes_dead_and_duplicate_peer_edges() {
        let fs = mock_filesystem();
        let source = Mountpoint::new_root(&fs);
        let peer = Mountpoint::new_root(&fs);
        source.set_shared();
        peer.join_shared_group(&source).unwrap();

        let dead = Arc::downgrade(&Mountpoint::new_root(&fs));
        source.peers.lock().push(dead);
        source.peers.lock().push(Arc::downgrade(&peer));
        peer.join_shared_group(&source).unwrap();

        let source_peers: Vec<_> = source
            .peers
            .lock()
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        let peer_sources: Vec<_> = peer
            .peers
            .lock()
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|candidate| Arc::ptr_eq(candidate, &source))
            .collect();
        assert_eq!(source_peers.len(), 1);
        assert!(Arc::ptr_eq(&source_peers[0], &peer));
        assert_eq!(peer_sources.len(), 1);
    }
}
