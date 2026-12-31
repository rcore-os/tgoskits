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
    sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
};

use hashbrown::{HashMap, HashSet};
use inherit_methods_macro::inherit_methods;

use crate::{
    CreateAttr, CreateSpec, DeviceId, DirEntry, DirEntrySink, DirNode, DirNodeOps, DirectoryCursor,
    DirectoryReadState, FileTime, Filesystem, FilesystemMountLease, FilesystemMountState,
    FilesystemOps, Metadata, MetadataUpdate, NodeFlags, NodeOps, NodePermission, NodeType,
    RawSpinLock, RawSpinLockGuard, Reference, ReferenceKey, RenameOptions, TimeUpdate, TypeMap,
    VfsDomain, VfsError, VfsResult, XattrSetMode,
    path::{DOT, DOTDOT, PathBuf, ValidatedName},
};

mod admission;
mod anchor;
mod namespace;
mod options;
mod propagation;
mod readonly;
mod reconfigure;
mod transaction;

mod unmount;

use anchor::MountAnchor;
use namespace::TopologyUpdate;
pub use namespace::{
    MountEventObserver, MountNamespace, MountNamespaceCloneMode, MountOwnerScope, NamespaceId,
};
pub use options::{AtimePolicy, MountFlags, MountLocks, MountOptions};
pub use transaction::{RemoveReport, RemovedEntry};
pub use unmount::*;

struct SyntheticMountDir {
    parent: DirEntry,

    inode: u64,
    mode: NodePermission,
    uid: u32,
    gid: u32,
}

impl SyntheticMountDir {
    fn new(parent: DirEntry, inode: u64, mode: NodePermission, uid: u32, gid: u32) -> Self {
        Self {
            parent,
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
            atime: FileTime::ZERO,
            mtime: FileTime::ZERO,
            ctime: FileTime::ZERO,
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
    fn namespace_mut_ops(&self) -> VfsResult<&dyn crate::NamespaceDirMutOps> {
        Err(VfsError::ReadOnlyFilesystem)
    }

    fn lookup_in(
        &self,
        access: crate::NamespaceAccess<'_>,
        _key: &crate::NameKey,
    ) -> VfsResult<DirEntry> {
        access.check_domain(self.filesystem().domain())?;
        Err(VfsError::NotFound)
    }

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
}

/// A requested change to how a mount propagates child mounts and unmounts.
/// A shared mount can also receive events from an upstream master.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountPropagation {
    /// Disconnect the mount from its peers and upstream master.
    Private,
    /// Share events with a peer group while retaining any upstream master.
    Shared,
    /// Leave the peer group and receive events from a remaining peer or existing master, if any.
    Slave,
    /// Make the mount private and exclude it from bind copies.
    Unbindable,
}

#[derive(Debug, Default)]
struct MountUseState {
    users: usize,
    normally_unmounted: bool,
}

// Private backing paths share the source's live restrictions without owning
// its topology. User binds and namespace copies start with independent policy.
#[derive(Debug)]
struct MountAccess {
    options: AtomicU8,
    // Only accessed while holding the shared filesystem write policy lock.
    namespace_writers: AtomicUsize,
}

impl MountAccess {
    fn new(options: MountOptions) -> Arc<Self> {
        Arc::new(Self {
            options: AtomicU8::new(options.encode()),
            namespace_writers: AtomicUsize::new(0),
        })
    }
}

/// Owns one counted mount use, released automatically on drop.
///
/// Unlike an ordinary `Arc<Mountpoint>`, this guard prevents normal unmount
/// while an operation or open file is active. Lazy detachment remains allowed.
#[derive(Debug)]
pub struct MountUseGuard {
    mountpoint: Arc<Mountpoint>,
    _locked_root: Option<Arc<Mountpoint>>,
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
#[derive(Debug)]
pub struct PinnedLocation {
    location: Location,
    _mount_use: Arc<MountUseGuard>,
    // A proof belongs to this immutable (mount, entry) pair. Another
    // location sharing the mount lease must start with no proof.
    origin_epoch: AtomicU64,
}

impl PinnedLocation {
    /// Retains the location and prevents normal unmount of its mount.
    pub fn new(location: Location) -> VfsResult<Self> {
        let mount_use = location.mountpoint().acquire_use()?;
        Self::with_mount_use(location, Arc::new(mount_use))
    }

    fn new_locked(location: Location) -> VfsResult<Self> {
        let mount_use = location.mountpoint().acquire_use_locked()?;
        Self::with_mount_use(location, Arc::new(mount_use))
    }

    fn with_mount_use(location: Location, mount_use: Arc<MountUseGuard>) -> VfsResult<Self> {
        location.entry.acquire_user()?;
        Ok(Self {
            location,
            _mount_use: mount_use,
            origin_epoch: AtomicU64::new(1), // Odd epochs are never stable.
        })
    }

    /// Confirms this pinned starting point and its permanent ancestors in
    /// the requested namespace epoch. An unchanged pin can reuse the proof
    /// until the next namespace publication. A miss needs guarded validation.
    ///
    /// This checks neither search permission nor any child name. The caller
    /// must still confirm the epoch after lookup and guard final admission.
    pub fn confirms_origin(&self, domain: &VfsDomain, epoch: u64) -> bool {
        if epoch & 1 != 0 || !core::ptr::eq(self.mountpoint().domain().as_ref(), domain) {
            return false;
        }
        if self.origin_epoch.load(Ordering::Acquire) == epoch {
            return domain.confirms_epoch(epoch);
        }
        if !self.location.has_stable_origin(domain, epoch) {
            return false;
        }
        // A concurrent validator can only replace this with another proven
        // epoch. Publication never reuses an epoch, so a late store costs a miss.
        self.origin_epoch.store(epoch, Ordering::Release);
        true
    }

    /// Shares this existing mount-use lease with another location on the
    /// exact same mount. This does not perform pathname admission or acquire
    /// another mount use; the caller must validate the selected object.
    pub fn with_same_mount(&self, location: Location) -> VfsResult<Self> {
        if !Arc::ptr_eq(self.location.mountpoint(), location.mountpoint()) {
            return Err(VfsError::CrossesDevices);
        }
        Self::with_mount_use(location, self._mount_use.clone())
    }

    /// Returns the pinned location.
    ///
    /// The mount stays protected from normal unmount while the pinned handle is alive.
    pub fn location(&self) -> &Location {
        &self.location
    }
}

impl Clone for PinnedLocation {
    fn clone(&self) -> Self {
        // An existing pin prevents entry into the retiring state.
        Self::with_mount_use(self.location.clone(), self._mount_use.clone())
            .expect("a pinned object cannot be retiring")
    }
}

impl Drop for PinnedLocation {
    fn drop(&mut self) {
        self.location.entry.release_user();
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
    /// Creates an unattached mount tree for `filesystem` with `source` and `options`.
    ///
    /// The tree is not visible in any namespace and is released on drop unless
    /// it is attached to a target location.
    pub fn new(filesystem: &Filesystem, source: &str, options: MountOptions) -> Self {
        let root = Mountpoint::new_with_source(filesystem, source, options);
        Self::from_root(root)
    }

    fn from_root(root: Arc<Mountpoint>) -> Self {
        root.anonymous_root.store(true, Ordering::Release);
        Self {
            root,
            attached: AtomicBool::new(false),
        }
    }

    /// Returns the root location of this detached mount tree.
    pub fn root_location(&self) -> Location {
        self.root.root_location()
    }

    fn is_anonymous_root_locked(&self, mountpoint: &Arc<Mountpoint>) -> bool {
        Arc::ptr_eq(&self.root, mountpoint)
            && !self.attached.load(Ordering::Acquire)
            && self.root.is_root()
    }

    /// Attaches this detached tree at the directory `target`.
    ///
    /// Fails if the tree was already attached or normally unmounted, if
    /// `target` belongs to another VFS domain or is already a mountpoint, if
    /// node types differ, or if attaching would create a mount loop.
    pub fn attach(&self, target: &Location) -> VfsResult<()> {
        self.root.attach_child(target, None, Some(&self.attached))
    }

    /// Attaches and consumes the anonymous root in one topology transaction.
    pub fn attach_in(&self, namespace: &MountNamespace, target: &Location) -> VfsResult<()> {
        self.root
            .attach_child(target, Some(namespace), Some(&self.attached))
    }
}

impl Drop for DetachedMount {
    fn drop(&mut self) {
        if self.attached.load(Ordering::Acquire) {
            return;
        }
        let domain = self.root.domain();
        let mut topology = TopologyUpdate::publication(domain);
        let mut unlinked = vec![self.root.clone()];
        let mut retired_anchors = Vec::new();
        let mut index = 0;
        while index < unlinked.len() {
            let mount = unlinked[index].clone();
            mount.children.lock().retain(|_, child| {
                unlinked.push(child.clone());
                child.mount_locks().contains(MountLocks::ATTACHMENT)
            });
            if !mount.mount_locks().contains(MountLocks::ATTACHMENT) {
                retired_anchors.extend(mount.anchor.lock().take());
            }
            mount.leave_propagation_relations_locked(&mut topology);
            index += 1;
        }
        domain.topology_changed();
        drop(topology);
        // Releasing final filesystem owners may invoke sleepable callbacks.
        drop((retired_anchors, unlinked));
    }
}

type MountCopies = Vec<(Arc<Mountpoint>, Arc<Mountpoint>)>;

/// One mounted filesystem attachment in a namespace-local mount tree.
///
/// A mountpoint owns its root entry, child mountpoints, mount-local options,
/// active-use accounting, and propagation relationships.
#[derive(Debug)]
pub struct Mountpoint {
    /// Root dir entry in the mountpoint.
    root: DirEntry,
    /// Registered attachment; replaced only by topology writers.
    anchor: RawSpinLock<Option<Arc<MountAnchor>>>,
    anonymous_root: AtomicBool,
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
    attach_intents: RawSpinLock<HashSet<ReferenceKey>>,
    /// Per-mount restrictions and access time policy published together.
    access: Arc<MountAccess>,
    mount_locks: RawSpinLock<MountLocks>,
    owner_scope: RawSpinLock<Option<MountOwnerScope>>,
    _cache_lease: Option<crate::fs::MountedCacheLease>,
    /// Expire mark for umount2(MNT_EXPIRE).
    expired: AtomicBool,
    /// Mount propagation type.
    propagation: RawSpinLock<MountPropagation>,
    /// Other shared peers in the same propagation group.
    peers: RawSpinLock<Vec<Weak<Self>>>,
    /// Slave mounts that receive propagation events from this shared mount.
    slaves: RawSpinLock<Vec<Weak<Self>>>,
    /// Shared masters that this slave receives propagation events from.
    masters: RawSpinLock<Vec<Weak<Self>>>,
    /// Resource ownership tied to the active mount rather than the cached
    /// lifetime of this mountpoint object.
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

    // Inherited edges cannot be moved or detached individually. Their top
    // owner retains the entire locked subtree. Ordinary bind paths must not
    // prolong the lifetime of the containing mount.
    fn locked_root(self: &Arc<Self>) -> Option<Arc<Self>> {
        let mut root = None;
        let mut current = self;
        while current.mount_locks().contains(MountLocks::ATTACHMENT) {
            let Some(parent) = current.parent_mount() else {
                break;
            };
            current = root.insert(parent);
        }
        root
    }

    fn acquire_use_locked(self: &Arc<Self>) -> VfsResult<MountUseGuard> {
        let locked_root = self.locked_root();
        let mut state = self.active_uses.lock();
        if state.normally_unmounted {
            return Err(VfsError::NotFound);
        }
        state.users += 1;
        Ok(MountUseGuard {
            _locked_root: locked_root,
            mountpoint: self.clone(),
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
        let lease = root.filesystem().mount_lease();
        Self::new_with_root_and_source(
            root,
            location_in_parent
                .as_ref()
                .map(|location| MountAnchor::capture(location).unwrap()),
            device,
            "none".into(),
            state,
            lease,
            MountAccess::new(MountOptions::default()),
        )
    }

    fn new_with_root_and_source(
        root: DirEntry,
        anchor: Option<Arc<MountAnchor>>,
        device: u64,
        source: String,
        filesystem_state: Arc<FilesystemMountState>,
        filesystem_lease: Option<Arc<dyn FilesystemMountLease>>,
        access: Arc<MountAccess>,
    ) -> Arc<Self> {
        let device = filesystem_state.device(device);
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

        Arc::new(Self {
            _cache_lease: cache_lease,
            mount_locks: RawSpinLock::default(),
            owner_scope: RawSpinLock::default(),
            root,
            anchor: RawSpinLock::new_initialized(anchor),
            anonymous_root: AtomicBool::new(false),
            children: RawSpinLock::new_initialized(HashMap::default()),
            namespaces: RawSpinLock::new_initialized(Vec::new()),
            device,
            source,
            mount_id: filesystem_state
                .domain
                .next_mount_id
                .fetch_add(1, Ordering::Relaxed),
            peer_group_id: AtomicU64::new(0),
            filesystem_state,
            active_uses: RawSpinLock::new_initialized(MountUseState::default()),
            attach_intents: RawSpinLock::default(),
            access,
            expired: AtomicBool::new(false),
            propagation: RawSpinLock::new_initialized(MountPropagation::Private),
            peers: RawSpinLock::default(),
            slaves: RawSpinLock::default(),
            masters: RawSpinLock::default(),
            _filesystem_lease: filesystem_lease,
        })
    }

    /// Creates an unattached mount with the filesystem's shared device and source name.
    fn new_with_source(fs: &Filesystem, source: &str, options: MountOptions) -> Arc<Self> {
        Self::new_with_device_source(fs, fs.anonymous_device(), source, options)
    }

    /// Creates an unattached mount with an explicitly selected filesystem device
    /// number. The mount identifier remains independently allocated.
    fn new_with_device_source(
        fs: &Filesystem,
        device: u64,
        source: &str,
        options: MountOptions,
    ) -> Arc<Self> {
        let root = fs.root_dir();
        let lease = root.filesystem().mount_lease();
        Self::new_with_root_and_source(
            root,
            None,
            device,
            source.to_owned(),
            fs.mount_state.clone(),
            lease,
            MountAccess::new(options),
        )
    }

    /// Creates a root mountpoint for `fs` with the default source name `"none"`.
    pub fn new_root(fs: &Filesystem) -> Arc<Self> {
        Self::new_root_with_source(fs, "none")
    }

    /// Creates the root mountpoint with the source name exposed through mount metadata.
    pub fn new_root_with_source(fs: &Filesystem, source: &str) -> Arc<Self> {
        Self::new_root_with_device_source(fs, fs.anonymous_device(), source)
    }

    /// Creates a root mountpoint with an explicitly selected filesystem
    /// device number.
    pub fn new_root_with_device_source(fs: &Filesystem, device: u64, source: &str) -> Arc<Self> {
        Self::new_with_device_source(fs, device, source, MountOptions::for_filesystem(fs))
    }

    fn bind(
        source: &Location,
        anchor: Option<Arc<MountAnchor>>,
        recursive: bool,
        topology: &mut TopologyUpdate<'_>,
    ) -> Arc<Self> {
        let result = source.mountpoint.copy_with_root(
            source.entry.clone(),
            anchor,
            MountAccess::new(source.mountpoint.mount_options()),
        );
        *result.mount_locks.lock() = source.mountpoint().mount_locks() - MountLocks::ATTACHMENT;
        if recursive {
            let mut clones = Vec::new();
            Self::clone_children_from(&source.mountpoint, &result, true, Some(source), &mut clones);
            Self::rebuild_cloned_relations(&clones, MountNamespaceCloneMode::Preserve, topology);
        }
        result
    }

    fn validate_bind_copy_locked(
        source: &Location,
        recursive: bool,
        topology: &mut TopologyUpdate<'_>,
    ) -> VfsResult<()> {
        topology.keep_mount(source.mountpoint());
        let mut frontier = vec![source.mountpoint.clone()];
        while let Some(parent) = frontier.pop() {
            for child in parent.children() {
                topology.keep_mount(&child);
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

    fn clone_shallow(source: &Arc<Self>, anchor: Option<Arc<MountAnchor>>) -> Arc<Self> {
        let result = source.copy_with_root(
            source.root.clone(),
            anchor,
            MountAccess::new(source.mount_options()),
        );
        *result.mount_locks.lock() = source.mount_locks();
        result
            .peer_group_id
            .store(source.peer_group_id(), Ordering::Release);
        *result.propagation.lock() = source.propagation();
        result
            .expired
            .store(source.expired.load(Ordering::Acquire), Ordering::Release);
        result
    }

    // Copies always retain the same device and backend lease. Namespace copies
    // snapshot access flags, while private backing paths share live access.
    fn copy_with_root(
        self: &Arc<Self>,
        root: DirEntry,
        anchor: Option<Arc<MountAnchor>>,
        access: Arc<MountAccess>,
    ) -> Arc<Self> {
        Self::new_with_root_and_source(
            root,
            anchor,
            self.device(),
            self.source.clone(),
            self.filesystem_state.clone(),
            self._filesystem_lease.clone(),
            access,
        )
    }

    fn clone_children_from(
        source: &Arc<Self>,
        target: &Arc<Self>,
        skip_unbindable: bool,
        within: Option<&Location>,
        clones: &mut MountCopies,
    ) {
        for child in source.children() {
            if skip_unbindable && child.is_unbindable() {
                continue;
            }
            let Some(anchor) = child.mount_anchor() else {
                continue;
            };
            if within.is_some_and(|ancestor| {
                !ancestor.entry.ptr_eq(&anchor.covered)
                    && !anchor
                        .name()
                        .and_then(|_| anchor.directory(source))
                        .is_some_and(|dir| ancestor.entry.is_ancestor_of(dir.entry()) == Ok(true))
            }) {
                continue;
            }
            let anchor = anchor.in_copy(target);
            let cloned = Self::clone_shallow(&child, Some(anchor.clone()));
            clones.push((child.clone(), cloned.clone()));
            target
                .children
                .lock()
                .insert(anchor.key().clone(), cloned.clone());
            Self::clone_children_from(&child, &cloned, skip_unbindable, None, clones);
        }
    }

    fn clone_tree_locked(
        self: &Arc<Self>,
        mode: MountNamespaceCloneMode,
        topology: &mut TopologyUpdate<'_>,
    ) -> (Arc<Self>, MountCopies) {
        let result = Self::clone_shallow(self, None);
        let mut clones = vec![(self.clone(), result.clone())];
        Self::clone_children_from(self, &result, false, None, &mut clones);
        Self::rebuild_cloned_relations(&clones, mode, topology);
        (result, clones)
    }

    /// Clone this mount tree into an independent namespace-local topology.
    ///
    /// The returned tree shares underlying directory entries and filesystem
    /// objects, but all `Mountpoint` nodes and parent/child links are private
    /// to the clone.
    pub fn clone_tree(self: &Arc<Self>) -> Arc<Self> {
        let mut topology = TopologyUpdate::publication(self.domain());
        let (result, _) = self.clone_tree_locked(MountNamespaceCloneMode::Preserve, &mut topology);
        self.domain().topology_changed();
        result
    }

    /// Returns the root directory location of this mountpoint.
    pub fn root_location(self: &Arc<Self>) -> Location {
        Location::new(self.clone(), self.root.clone())
    }

    /// Returns live child mountpoints in this namespace-local mount tree.
    pub fn children(&self) -> Vec<Arc<Self>> {
        self.children.lock().values().cloned().collect()
    }

    fn mount_anchor(&self) -> Option<Arc<MountAnchor>> {
        self.anchor.lock().clone()
    }

    fn parent_mount(&self) -> Option<Arc<Self>> {
        self.anchor.lock().as_ref()?.parent.upgrade()
    }

    fn binding(&self) -> Option<(Arc<Self>, Arc<MountAnchor>)> {
        let anchor = self.mount_anchor()?;
        Some((anchor.parent.upgrade()?, anchor))
    }

    /// Returns the covered object if the containing mount is still alive.
    /// The object does not define the key of the registered attachment.
    pub fn location(&self) -> Option<Location> {
        let (parent, anchor) = self.binding()?;
        Some(anchor.location(parent))
    }

    /// Returns whether this mountpoint has no parent attachment.
    pub fn is_root(&self) -> bool {
        self.anchor
            .lock()
            .as_ref()
            .is_none_or(|anchor| anchor.parent.strong_count() == 0)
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
        let mut topology = TopologyUpdate::publication(self.domain());
        if namespace.is_some_and(|ns| {
            !ns.contains_mountpoint_locked(self)
                || !ns.contains_mountpoint_locked(new_root_mp)
                || !ns.contains_mountpoint_locked(put_old.mountpoint())
        }) || new_root_mp.mount_locks().contains(MountLocks::ATTACHMENT)
        {
            return Err(VfsError::InvalidInput);
        }
        topology.pin_lineage(self);
        topology.pin_lineage(new_root_mp);
        let new_root = new_root_mp.root_location();
        if Arc::ptr_eq(self, new_root_mp)
            || !Arc::ptr_eq(put_old.mountpoint(), new_root_mp)
            || !put_old.is_descendant_of(&new_root)
            || !new_root.is_descendant_of(&self.root_location())
        {
            return Err(VfsError::InvalidInput);
        }
        // put_old must be a directory and not already a mountpoint.
        put_old.check_is_dir()?;
        if put_old.is_mountpoint() {
            return Err(VfsError::ResourceBusy);
        }

        let (new_parent, new_anchor) = new_root_mp.binding().ok_or(VfsError::InvalidInput)?;
        let old_binding = self.binding();
        if put_old.mountpoint().is_shared()
            || new_parent.is_shared()
            || old_binding
                .as_ref()
                .is_some_and(|(parent, _)| parent.is_shared())
        {
            return Err(VfsError::InvalidInput);
        }
        let put_old_anchor = MountAnchor::capture(put_old)?;
        new_root_mp.check_cover_locked(&put_old_anchor)?;
        let removed_new = new_parent.children.lock().remove(new_anchor.key());
        let removed_old = old_binding
            .as_ref()
            .and_then(|(parent, anchor)| parent.children.lock().remove(anchor.key()));
        if let Some((parent, anchor)) = &old_binding {
            parent
                .children
                .lock()
                .insert(anchor.key().clone(), new_root_mp.clone());
        } else {
            let namespaces = core::mem::take(&mut *self.namespaces.lock());
            for namespace in namespaces.iter().filter_map(Weak::upgrade) {
                namespace.set_root(new_root_mp.clone());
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
        *new_root_mp.owner_scope.lock() = self.owner_scope.lock().take();
        let inherited = old_binding.map(|(_, anchor)| anchor);
        let previous_new = core::mem::replace(&mut *new_root_mp.anchor.lock(), inherited);
        let previous_old = self.anchor.lock().replace(put_old_anchor.clone());
        new_root_mp
            .children
            .lock()
            .insert(put_old_anchor.key().clone(), self.clone());
        self.domain().topology_changed();
        topology.changed_at(new_root_mp);
        drop(topology);
        // Final mount leases can clear caches and release pages; never run
        // those destructors while serializing topology mutations.
        drop((removed_new, removed_old, previous_new, previous_old));
        Ok(())
    }

    fn effective_mountpoint_with(
        self: &Arc<Self>,
        mut selected: impl FnMut(&Arc<Self>, &Arc<Self>),
    ) -> Arc<Self> {
        let mut mountpoint = self.clone();
        loop {
            let child = mountpoint
                .children
                .lock()
                .get(&MountAnchor::ROOT_KEY)
                .cloned();
            let Some(mount) = child else {
                break;
            };
            selected(&mountpoint, &mount);
            mountpoint = mount;
        }
        mountpoint
    }

    /// Returns the filesystem device number exposed in metadata and mountinfo.
    pub fn device(self: &Arc<Self>) -> u64 {
        self.device
    }

    /// Returns the source name supplied when this mount was created.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Returns this mount's domain-unique mount identifier.
    pub fn mount_id(&self) -> u64 {
        self.mount_id
    }

    /// Returns the shared peer-group identifier, or zero when the mount is not shared.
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
        // A mount without a live containing mount is its own parent here.
        let parent_id = self
            .parent_mount()
            .map_or(mount_id, |parent| parent.mount_id());
        result.push((mount_id, parent_id, self.clone()));

        // Collect children outside the lock to avoid holding it during recursion.
        let children: Vec<Arc<Self>> = self.children.lock().values().cloned().collect();
        for child in children {
            child.walk_tree_inner(result);
        }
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

    fn check_mount_options_locked(&self, requested: MountOptions) -> VfsResult<()> {
        if !self.permits_options(self.mount_locks(), requested) {
            return Err(VfsError::OperationNotPermitted);
        }
        Ok(())
    }

    fn permits_options(&self, locks: MountLocks, requested: MountOptions) -> bool {
        requested
            .flags
            .contains(MountFlags::from_bits_truncate(locks.bits()))
            && (!locks.contains(MountLocks::ATIME) || requested.atime == self.mount_options().atime)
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
        topology
            .pin_lineage(self)
            .as_deref()
            .unwrap_or(self)
            .owner_scope
            .lock()
            .clone()
    }

    fn location_locked(&self, topology: &mut TopologyUpdate<'_>) -> Option<Location> {
        let location = self.location()?;
        topology.keep_mount(location.mountpoint());
        Some(location)
    }

    /// Sets the expiration mark used by `MNT_EXPIRE` and returns its previous value.
    pub fn mark_expired(&self) -> bool {
        self.expired.swap(true, Ordering::AcqRel)
    }

    /// Clears the expiration mark set by [`Self::mark_expired`].
    pub fn clear_expired(&self) {
        self.expired.store(false, Ordering::Release);
    }

    fn propagation(&self) -> MountPropagation {
        *self.propagation.lock()
    }

    /// Moves this attached mount to the directory `new_location`.
    ///
    /// The mount must not be a root mount, and `new_location` must be a
    /// directory in the same domain, must not already be a mountpoint, and
    /// must not lie inside this mount.
    pub fn move_to(self: &Arc<Self>, new_location: &Location) -> VfsResult<()> {
        self.move_to_scoped(new_location, None)
    }

    fn move_to_scoped(
        self: &Arc<Self>,
        new_location: &Location,
        namespace: Option<&MountNamespace>,
    ) -> VfsResult<()> {
        self.check_domain(new_location.mountpoint())?;
        let _publication = self.domain().admit_mount(None)?;
        let mut topology = TopologyUpdate::publication(self.domain());
        if namespace.is_some_and(|ns| {
            !ns.contains_mountpoint_locked(self)
                || !ns.contains_mountpoint_locked(new_location.mountpoint())
        }) {
            return Err(VfsError::InvalidInput);
        }
        if self.is_root() || self.mount_locks().contains(MountLocks::ATTACHMENT) {
            return Err(VfsError::InvalidInput);
        }
        topology.pin_lineage(self);
        topology.pin_lineage(new_location.mountpoint());
        let (old_parent, old_anchor) = self.binding().ok_or(VfsError::InvalidInput)?;
        if new_location.is_mountpoint() {
            return Err(VfsError::ResourceBusy);
        }
        new_location.check_is_dir()?;
        let root_location = self.root_location();
        let mut current = Some(new_location.clone());
        while let Some(location) = current {
            if location.ptr_eq(&root_location) {
                return Err(VfsError::FilesystemLoop);
            }
            current = location.parent();
        }

        let new_anchor = MountAnchor::capture(new_location)?;
        new_location.mountpoint().check_cover_locked(&new_anchor)?;
        let removed = old_parent.children.lock().remove(old_anchor.key());
        let replaced = new_location
            .mountpoint()
            .children
            .lock()
            .insert(new_anchor.key().clone(), self.clone());
        let retired = self.anchor.lock().replace(new_anchor);
        topology.changed_at(&old_parent);
        self.domain().topology_changed();
        topology.changed_at(new_location.mountpoint());
        drop(topology);
        drop((removed, replaced, retired));
        Ok(())
    }

    /// Attaches a detached mount tree at `new_location`.
    ///
    /// Unlike [`Self::move_to`], the source has no old parent entry to remove.
    /// Callers must only expose this operation for mount handles created as
    /// detached trees; the namespace root also has no parent but is not a
    /// movable mount handle.
    ///
    /// A changed propagation plan returns `ResourceBusy` before any attachment
    /// is published.
    pub fn attach_detached(self: &Arc<Self>, new_location: &Location) -> VfsResult<()> {
        self.check_domain(new_location.mountpoint())?;
        let _publication = self.domain().admit_mount(None)?;
        self.attach_child(new_location, None, None)
    }
}

/// Inode-owned sleeping mutex serializing logical metadata transactions.
///
/// Backends store one `InodeLock` inside their canonical inode owner (for
/// example `ramfs::Inode`, ext4 `InodeAccessState`, overlay `InodeOwner`,
/// [`crate::tree::SimpleFsNode`], or a proven single-dentry owner) and expose
/// it by reference via [`NodeOps::metadata_lock`].
///
/// # Lock Ordering
///
/// Always acquire `InodeLock` via [`Location::with_metadata_transaction`]
/// **before** any namespace copy-up lock, backend backing/content lock,
/// operation admission guard, or filesystem-wide mutex:
///
/// `inode transaction -> namespace (overlay copy-up) -> backing/content -> admission -> fs`
///
/// Callbacks running inside a metadata transaction must not re-enter
/// [`Location::with_metadata_transaction`] on the same inode and must never
/// acquire this sleeping lock from an atomic or IRQ-disabled context.
pub struct InodeLock {
    gate: ax_sync::Mutex<()>,
    pending: AtomicBool,
}

struct MetadataReservation<'a>(&'a InodeLock);

impl Drop for MetadataReservation<'_> {
    fn drop(&mut self) {
        self.0.pending.store(false, Ordering::Release);
    }
}

/// Scoped RAII transaction bound to one [`Location`]'s [`InodeLock`].
///
/// Obtained exclusively inside [`Location::with_metadata_transaction`]. Cannot
/// be moved across locations or used outside the callback scope, and releases
/// the inode lock automatically on every normal return or early error exit.
pub struct MetadataTransaction<'a> {
    location: &'a Location,
    _guard: ax_sync::MutexGuard<'a, ()>,
}

impl MetadataTransaction<'_> {
    /// Reads the inode's current metadata snapshot while holding its lock.
    pub fn metadata(&self) -> VfsResult<Metadata> {
        self.location.metadata()
    }

    /// Applies `update` to the locked inode's storage metadata.
    ///
    /// Mount and filesystem read-only checks have already been enforced when
    /// entering [`Location::with_metadata_transaction`].
    pub fn update(&mut self, update: MetadataUpdate) -> VfsResult<()> {
        self.location.entry.apply_metadata_raw(update)
    }
}

impl InodeLock {
    /// Creates a new inode-owned metadata lock.
    #[track_caller]
    pub fn new() -> Self {
        Self {
            gate: ax_sync::Mutex::new_initialized(()),
            pending: AtomicBool::new(false),
        }
    }

    #[track_caller]
    pub(crate) fn lock(&self) -> ax_sync::MutexGuard<'_, ()> {
        self.gate.lock()
    }
}

impl Default for InodeLock {
    #[track_caller]
    fn default() -> Self {
        Self::new()
    }
}

/// A resolved location pairing a directory entry with the mountpoint used to reach it.
///
/// Cloning a location does not pin its mount; use [`PinnedLocation`] when the
/// mount must remain normally mounted for the lifetime of the reference.
#[derive(Debug, Clone)]
pub struct Location {
    _locked_root: Option<Arc<Mountpoint>>,
    mountpoint: Arc<Mountpoint>,
    entry: DirEntry,
}

#[inherit_methods(from = "self.entry")]
impl Location {
    /// Returns the entry's inode number.
    pub fn inode(&self) -> u64;

    /// Returns the filesystem that owns the entry.
    pub fn filesystem(&self) -> &dyn FilesystemOps;

    /// Returns the entry's size in bytes.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> VfsResult<u64>;

    /// Flushes entry data, and metadata when `data_only` is false, to storage.
    pub fn sync(&self, data_only: bool) -> VfsResult<()>;

    /// Returns whether the entry is a regular or special file.
    pub fn is_file(&self) -> bool;

    /// Returns whether the entry is a directory.
    pub fn is_dir(&self) -> bool;

    /// Returns the entry's node type.
    pub fn node_type(&self) -> NodeType;

    /// Returns the target of a symbolic-link entry.
    pub fn read_link(&self) -> VfsResult<String>;

    /// Returns the node behavior flags for the entry.
    pub fn flags(&self) -> NodeFlags;

    /// Locks and returns the inode-owned typed user data map.
    pub fn user_data(&self) -> RawSpinLockGuard<'_, TypeMap>;

    /// Reads extended attribute `name` from the entry.
    pub fn get_xattr(&self, name: &[u8]) -> VfsResult<Vec<u8>>;

    /// Lists the names of all extended attributes on the entry.
    pub fn list_xattrs(&self) -> VfsResult<Vec<Vec<u8>>>;
}

/// Namespace binding state of a [`Location`] relative to its parent directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocationBinding {
    /// Root of a filesystem or mount tree with no parent binding.
    Root,
    /// Currently bound to a live name in its parent directory.
    Linked,
    /// Detached from its former parent binding; parent and name are retained for display/events.
    Disconnected,
    /// Former binding could not be proven linked or disconnected after a backend I/O error.
    Indeterminate,
    /// Parentless anonymous entry with no directory binding.
    Anonymous,
}

/// Single-snapshot view of a [`Location`]'s binding state, parent location, and name.
#[derive(Clone, Debug)]
pub struct LocationPosition {
    /// Binding state captured atomically from the entry or mount attachment.
    pub binding: LocationBinding,
    /// Parent directory location, crossing mount roots when attached.
    pub parent: Option<Location>,
    /// Entry name within `parent`, or empty for unattached roots.
    pub name: Arc<str>,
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
        let private = source.copy_with_root(source.root.clone(), None, source.access.clone());
        let mut topology = TopologyUpdate::new(source.domain());
        if source.is_unbindable() {
            return Err(VfsError::InvalidInput);
        }
        Mountpoint::validate_bind_copy_locked(self, false, &mut topology)?;
        for sibling in siblings {
            Mountpoint::validate_bind_copy_locked(sibling, false, &mut topology)?;
        }
        *private.mount_locks.lock() = source.mount_locks() - MountLocks::ATTACHMENT;
        Ok(private)
    }

    /// Creates a location from a mountpoint and a directory entry in that mount.
    ///
    /// Callers are responsible for resolving `entry` under `mountpoint`.
    pub fn new(mountpoint: Arc<Mountpoint>, entry: DirEntry) -> Self {
        Self {
            _locked_root: mountpoint.locked_root(),
            mountpoint,
            entry,
        }
    }

    pub(crate) fn wrap(&self, entry: DirEntry) -> Self {
        Self::new(self.mountpoint.clone(), entry)
    }

    /// Returns the mountpoint that contains this location.
    pub fn mountpoint(&self) -> &Arc<Mountpoint> {
        &self.mountpoint
    }

    /// Returns whether this location is read-only through either its mount or
    /// its filesystem superblock.
    pub fn is_readonly(&self) -> bool {
        self.mountpoint.is_effectively_readonly()
    }

    /// Returns the underlying directory entry.
    pub fn entry(&self) -> &DirEntry {
        &self.entry
    }

    /// Returns whether this location is the root entry of its mountpoint.
    pub fn is_root_of_mount(&self) -> bool {
        self.entry.ptr_eq(&self.mountpoint.root)
    }

    /// Runs `f` inside a serialized metadata transaction bound to this
    /// location's inode-owned [`InodeLock`].
    ///
    /// Returns [`VfsError::ReadOnlyFilesystem`] when the mount or filesystem is
    /// effectively read-only, or [`VfsError::OperationNotSupported`] when the
    /// underlying node does not expose an inode-owned [`InodeLock`] via
    /// [`NodeOps::metadata_lock`].
    ///
    /// # Lock Ordering and Context
    ///
    /// Lock order is strictly
    /// `inode transaction -> namespace (overlay copy-up) -> backing/content -> admission -> fs`.
    /// Callbacks must not re-enter `with_metadata_transaction` on the same
    /// inode and must never call this method from an atomic or IRQ-disabled
    /// context.
    pub fn with_metadata_transaction<R, E>(
        &self,
        f: impl FnOnce(&mut MetadataTransaction<'_>) -> Result<R, E>,
    ) -> Result<R, E>
    where
        E: From<VfsError>,
    {
        if self.is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem.into());
        }
        let lock = self
            .entry
            .metadata_lock()
            .ok_or(VfsError::OperationNotSupported)?;
        let _guard = lock.lock();
        if lock.pending.load(Ordering::Acquire) {
            return Err(VfsError::WouldBlock.into());
        }
        if self.is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem.into());
        }
        let mut tx = MetadataTransaction {
            location: self,
            _guard,
        };
        f(&mut tx)
    }

    /// Updates the entry's metadata inside a serialized metadata transaction
    /// unless the mount or filesystem is read-only.
    pub fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        self.with_metadata_transaction(|tx| tx.update(update))
    }

    /// Applies a metadata update without holding the inode mutex during I/O.
    /// A competing transaction receives WouldBlock until completion or cancellation.
    pub async fn update_metadata_async(&self, update: MetadataUpdate) -> VfsResult<()> {
        let lock = self
            .entry
            .metadata_lock()
            .ok_or(VfsError::OperationNotSupported)?;
        let _reservation = {
            let _guard = lock.gate.try_lock().ok_or(VfsError::WouldBlock)?;
            if self.is_readonly() {
                return Err(VfsError::ReadOnlyFilesystem);
            }
            if lock.pending.swap(true, Ordering::AcqRel) {
                return Err(VfsError::WouldBlock);
            }
            MetadataReservation(lock)
        };
        self.entry.apply_metadata_async(update).await
    }

    /// Synchronizes this inode using its backend's completion contract.
    pub async fn sync_async(&self, data_only: bool) -> VfsResult<()> {
        self.entry.sync_async(data_only).await
    }

    /// Applies an explicit timestamp update transaction (`utimens`-style) under
    /// this inode's [`InodeLock`].
    ///
    /// When both `atime` and `mtime` are [`TimeUpdate::Omit`], returns `Ok(())`
    /// without acquiring locks, sampling `clock`, or updating `ctime`.
    /// Otherwise enters [`Self::with_metadata_transaction`], runs `authorize`
    /// against the locked inode metadata snapshot, samples `clock` once, and
    /// atomically commits `atime`, `mtime`, and `ctime: Some(now)`.
    pub fn set_times_with<E>(
        &self,
        atime: TimeUpdate,
        mtime: TimeUpdate,
        authorize: impl FnOnce(&Metadata) -> Result<(), E>,
        clock: impl FnOnce() -> FileTime,
    ) -> Result<(), E>
    where
        E: From<VfsError>,
    {
        if atime.is_omit() && mtime.is_omit() {
            return Ok(());
        }
        self.with_metadata_transaction(|tx| {
            let meta = tx.metadata()?;
            authorize(&meta)?;
            let now = clock();
            tx.update(MetadataUpdate {
                atime: atime.resolve(now),
                mtime: mtime.resolve(now),
                ctime: Some(now),
                ..Default::default()
            })?;
            Ok(())
        })
    }

    /// Sets an extended attribute unless the mount or filesystem is read-only.
    pub fn set_xattr(&self, name: &[u8], value: &[u8], mode: XattrSetMode) -> VfsResult<()> {
        if self.is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        self.entry.set_xattr(name, value, mode)
    }

    /// Removes an extended attribute unless the mount or filesystem is read-only.
    pub fn remove_xattr(&self, name: &[u8]) -> VfsResult<()> {
        if self.is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        self.entry.remove_xattr(name)
    }

    /// Returns the entry name, or the registered slot name for a mount root.
    pub fn name(&self) -> Cow<'_, str> {
        if !self.is_root_of_mount() {
            return Cow::Owned(self.entry.name().as_ref().to_owned());
        }
        let mut mount = self.mountpoint.clone();
        while let Some((parent, anchor)) = mount.binding() {
            if let Some(name) = anchor.name() {
                return Cow::Owned(name.to_owned());
            }
            mount = parent;
        }
        Cow::Borrowed("")
    }

    /// Captures a single consistent snapshot of this location's binding state,
    /// parent directory (crossing mount roots when attached), and component name.
    pub fn position(&self) -> LocationPosition {
        if !self.is_root_of_mount() {
            return match self.entry.position() {
                crate::DentryPosition::Root => LocationPosition {
                    binding: LocationBinding::Root,
                    parent: None,
                    name: Arc::from(""),
                },
                crate::DentryPosition::Linked { parent, name } => LocationPosition {
                    binding: LocationBinding::Linked,
                    parent: Some(self.wrap(parent)),
                    name,
                },
                crate::DentryPosition::Disconnected { parent, name } => LocationPosition {
                    binding: LocationBinding::Disconnected,
                    parent: Some(self.wrap(parent)),
                    name,
                },
                crate::DentryPosition::Indeterminate { parent, name } => LocationPosition {
                    binding: LocationBinding::Indeterminate,
                    parent: Some(self.wrap(parent)),
                    name,
                },
                crate::DentryPosition::Anonymous { name } => LocationPosition {
                    binding: LocationBinding::Anonymous,
                    parent: None,
                    name,
                },
            };
        }

        let mut mount = self.mountpoint.clone();
        while let Some((parent, anchor)) = mount.binding() {
            if let Some(name) = anchor.name() {
                let binding = match anchor.covered.position() {
                    crate::DentryPosition::Root => LocationBinding::Root,
                    crate::DentryPosition::Linked { .. } => LocationBinding::Linked,
                    crate::DentryPosition::Disconnected { .. } => LocationBinding::Disconnected,
                    crate::DentryPosition::Indeterminate { .. } => LocationBinding::Indeterminate,
                    crate::DentryPosition::Anonymous { .. } => LocationBinding::Anonymous,
                };
                return LocationPosition {
                    binding,
                    parent: anchor.directory(&parent),
                    name: Arc::from(name),
                };
            }
            mount = parent;
        }

        LocationPosition {
            binding: LocationBinding::Root,
            parent: None,
            name: Arc::from(""),
        }
    }

    /// Returns the parent location, crossing mount roots to their attachment
    /// location, or `None` for a mount root with no parent attachment.
    pub fn parent(&self) -> Option<Self> {
        self.parent_with(|_, _, _| {})
    }

    // Report the same bindings that select the returned parent. Neither the
    // observation nor the ordinary parent walk pins topology on its own.
    fn parent_with(
        &self,
        mut selected: impl FnMut(&Arc<Mountpoint>, &Arc<MountAnchor>, &Arc<Mountpoint>),
    ) -> Option<Self> {
        if !self.is_root_of_mount() {
            return self.entry.parent().map(|entry| self.wrap(entry));
        }
        let mut mount = self.mountpoint.clone();
        while let Some((parent, anchor)) = mount.binding() {
            selected(&mount, &anchor, &parent);
            if anchor.name().is_some() {
                return anchor.directory(&parent);
            }
            mount = parent;
        }
        None
    }

    /// Returns whether this location is the root entry of a root mountpoint.
    pub fn is_root(&self) -> bool {
        self.mountpoint.is_root() && self.is_root_of_mount()
    }

    /// Verifies that this location refers to a directory.
    pub fn check_is_dir(&self) -> VfsResult<()> {
        self.entry.as_dir().map(|_| ())
    }

    /// Verifies that this location refers to a regular file.
    pub fn check_is_file(&self) -> VfsResult<()> {
        self.entry.as_file().map(|_| ())
    }

    /// Returns the entry metadata with `device` replaced by this mount's device number.
    pub fn metadata(&self) -> VfsResult<Metadata> {
        let mut metadata = self.entry.metadata()?;
        metadata.device = self.mountpoint.device();
        Ok(metadata)
    }

    /// Retrieves metadata using this mount's device identity.
    pub async fn metadata_async(&self) -> VfsResult<Metadata> {
        let mut metadata = self.entry.metadata_async().await?;
        metadata.device = self.mountpoint.device();
        Ok(metadata)
    }

    /// Reads the target without following it.
    pub async fn read_link_async(&self) -> VfsResult<String> {
        self.entry.as_symlink()?.read_link_async().await
    }

    /// Builds the absolute path of this location by walking parents across mounts.
    ///
    /// Returns [`VfsError::InvalidInput`] if an entry's parent link is missing
    /// before its mount root is reached.
    pub fn absolute_path(&self) -> VfsResult<PathBuf> {
        self.path_with_root(None)
    }

    /// Returns whether both locations refer to the same mountpoint and entry.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.mountpoint, &other.mountpoint) && self.entry.ptr_eq(&other.entry)
    }

    /// Returns the visible absolute path within a process root.
    pub fn path_from(&self, root: &Self) -> VfsResult<PathBuf> {
        self.path_with_root(Some(root))
    }

    /// Returns a path spelling and its binding state without looking up names.
    ///
    /// With a root, an unreachable location retains its absolute spelling and
    /// reports `unreachable`; the caller decides how to present it.
    pub fn display_path(&self, root: Option<&Self>) -> VfsResult<LocationPath> {
        let read = self.mountpoint.domain().read_namespace();
        if let Some(root) = root {
            read.access().check_domain(root.mountpoint.domain())?;
        }
        let deleted = matches!(
            self.entry.position(),
            crate::DentryPosition::Disconnected { .. }
        );
        let (path, unreachable) = match self.path_with_root(root) {
            Ok(path) => (path, false),
            Err(VfsError::InvalidInput) if root.is_some() => (self.path_with_root(None)?, true),
            Err(error) => return Err(error),
        };
        Ok(LocationPath {
            path,
            deleted,
            unreachable,
        })
    }

    fn path_with_root(&self, root: Option<&Self>) -> VfsResult<PathBuf> {
        let mut components = Vec::new();
        let mut current = self.clone();
        loop {
            if root.is_some_and(|root| current.ptr_eq(root)) {
                break;
            }
            if !current.is_root_of_mount() {
                let position = current.entry.position();
                if matches!(position, crate::DentryPosition::Indeterminate { .. }) {
                    return Err(VfsError::Io);
                }
                components.push(position.name().to_owned());
                let parent = position.parent().cloned().ok_or(VfsError::InvalidInput)?;
                current = current.wrap(parent);
                continue;
            }
            let Some((parent, anchor)) = current.mountpoint.binding() else {
                if root.is_some() {
                    return Err(VfsError::InvalidInput);
                }
                break;
            };
            // The process root can itself be covered by an attached mount.
            if root.is_some_and(|root| {
                Arc::ptr_eq(&parent, root.mountpoint()) && anchor.covered.ptr_eq(root.entry())
            }) {
                break;
            }
            if let Some(name) = anchor.name() {
                components.push(name.to_owned());
                current = anchor.directory(&parent).ok_or(VfsError::InvalidInput)?;
            } else {
                current = parent.root_location();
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

    fn mount_key(&self) -> ReferenceKey {
        if self.is_root_of_mount() {
            MountAnchor::ROOT_KEY
        } else {
            self.entry.key()
        }
    }

    /// Returns whether a child mount is directly attached at this location.
    pub fn is_mountpoint(&self) -> bool {
        let key = self.mount_key();
        self.mountpoint.children.lock().contains_key(&key)
    }

    /// Follows mounts stacked directly over this location.
    pub fn resolve_mountpoint(self) -> Self {
        self.resolve_mountpoint_with(|_, _, _| {})
    }

    // Visit each physical edge at selection, after releasing its child-map
    // lock. Callers needing a coherent proof must revalidate under topology.
    fn resolve_mountpoint_with(
        self,
        mut selected: impl FnMut(&Arc<Mountpoint>, &ReferenceKey, &Arc<Mountpoint>),
    ) -> Self {
        let key = self.mount_key();
        let child = self.mountpoint.children.lock().get(&key).cloned();
        let Some(mountpoint) = child else {
            return self;
        };
        selected(&self.mountpoint, &key, &mountpoint);
        let mountpoint = mountpoint.effective_mountpoint_with(|parent, child| {
            selected(parent, &MountAnchor::ROOT_KEY, child);
        });
        let entry = mountpoint.root.clone();
        Self::new(mountpoint, entry)
    }

    /// Looks up one name in this directory without following a final symlink.
    ///
    /// `.` returns this location, `..` returns the parent or stays at a root
    /// with no parent, and a normal name resolves any mount stacked over the child.
    pub fn lookup_no_follow(&self, name: &str) -> VfsResult<Self> {
        self.prepare_namespace_lookup(name)?;
        let read = self.mountpoint.domain().read_namespace();
        self.validate_namespace_origin_in(read.access())?;
        self.lookup_no_follow_in(read.access(), name)
    }

    /// Creates one child entry in this directory with `spec` and `attr`.
    ///
    /// Returns [`VfsError::ReadOnlyFilesystem`] when the location is read-only.
    pub fn create(&self, name: &str, spec: CreateSpec<'_>, attr: CreateAttr) -> VfsResult<Self> {
        self.prepare_namespace_lookup(name)?;
        self.create_in(
            &mut self.mountpoint.domain().write_namespace(),
            name,
            spec,
            attr,
        )
        .into_result()
        .map(|entry| self.wrap(entry))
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
    /// Ordered directories retain the backing identity under the shadow.
    /// Writes to that slot are busy while its placeholder remains cached.
    pub fn create_transient_mount_dir(
        &self,
        name: &str,
        permission: NodePermission,
        uid: u32,
        gid: u32,
    ) -> VfsResult<Self> {
        let validated = ValidatedName::parse(name)?;
        if !self.is_readonly() {
            return Err(VfsError::InvalidInput);
        }
        let dir = self.entry.as_dir()?;
        let parent = self.entry.clone();
        let reference = Reference::transient_mount_slot(parent.clone(), name.to_owned());
        let entry = DirEntry::new_dir(
            |_| {
                DirNode::new(Arc::new(SyntheticMountDir::new(
                    parent,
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
        if let Some(winner) = dir.publish_transient_mount_dir(self, validated, &entry)? {
            return Ok(self.wrap(winner).resolve_mountpoint());
        }
        Ok(self.wrap(entry))
    }

    /// Creates a hard link named `name` in this directory for `node`.
    ///
    /// Both locations must belong to the same mountpoint and writable
    /// filesystem; otherwise [`VfsError::CrossesDevices`] or
    /// [`VfsError::ReadOnlyFilesystem`] is returned.
    pub fn link(&self, name: &str, node: &Self) -> VfsResult<Self> {
        self.prepare_namespace_lookup(name)?;
        self.link_in(&mut self.mountpoint.domain().write_namespace(), name, node)
            .into_result()
            .map(|entry| self.wrap(entry))
    }

    /// Renames `src_name` to `dst_name`, replacing an existing destination.
    pub fn rename(&self, src_name: &str, dst_dir: &Self, dst_name: &str) -> VfsResult<()> {
        self.rename_with_options(src_name, dst_dir, dst_name, RenameOptions::REPLACE)
    }

    /// Renames an entry using the supplied [`RenameOptions`] semantics.
    ///
    /// Source and destination must be in the same mountpoint. Moving a
    /// directory into one of its own descendants is rejected.
    pub fn rename_with_options(
        &self,
        src_name: &str,
        dst_dir: &Self,
        dst_name: &str,
        options: RenameOptions,
    ) -> VfsResult<()> {
        self.prepare_namespace_lookup(src_name)?;
        dst_dir.prepare_namespace_lookup(dst_name)?;
        self.rename_in(
            &mut self.mountpoint.domain().write_namespace(),
            src_name,
            dst_dir,
            dst_name,
            options,
        )?
        .status
    }

    /// Removes `name` from this directory.
    ///
    /// `is_dir` must match whether the target is a directory; mismatches return
    /// [`VfsError::IsADirectory`] or [`VfsError::NotADirectory`]. Removing a
    /// non-empty directory fails with [`VfsError::DirectoryNotEmpty`].
    pub fn unlink(&self, name: &str, is_dir: bool) -> VfsResult<()> {
        self.prepare_namespace_lookup(name)?;
        self.unlink_in(
            &mut self.mountpoint.domain().write_namespace(),
            name,
            is_dir,
        )
        .status
    }

    /// Reads directory entries starting at `cursor` into `sink`.
    ///
    /// Returns the number of entries accepted by the sink.
    pub fn read_dir(
        &self,
        cursor: DirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        self.entry.as_dir()?.read_dir(cursor, sink)
    }

    /// Reads entries without holding a namespace guard during I/O.
    pub async fn read_dir_async(
        &self,
        cursor: DirectoryCursor,
        sink: &mut dyn DirEntrySink,
    ) -> VfsResult<usize> {
        self.entry.as_dir()?.read_dir_async(cursor, sink).await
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

    /// Returns the filesystem's terminal cursor for this directory.
    pub fn directory_end_cursor(&self) -> VfsResult<DirectoryCursor> {
        self.entry.as_dir()?.inner().directory_end_cursor()
    }

    /// Mounts `fs` at this directory with the default source name `"none"`.
    ///
    /// The target must be a directory in the same VFS domain and must not
    /// already have a child mount attached.
    pub fn mount(&self, fs: &Filesystem) -> VfsResult<Arc<Mountpoint>> {
        self.mount_with_source(fs, "none")
    }

    /// Mounts a filesystem with the source name exposed through mount metadata.
    pub fn mount_with_source(&self, fs: &Filesystem, source: &str) -> VfsResult<Arc<Mountpoint>> {
        self.mount_with_device_source(fs, fs.anonymous_device(), source)
    }

    /// Publishes a mount and its options together, including propagated copies.
    pub fn mount_with_options(
        &self,
        fs: &Filesystem,
        source: &str,
        options: MountOptions,
    ) -> VfsResult<Arc<Mountpoint>> {
        self.mount_with_device_options(fs, fs.anonymous_device(), source, options, None)
    }

    /// Mounts a filesystem with an explicitly selected device number and
    /// source name. Bind mounts keep the source mount's device number.
    pub fn mount_with_device_source(
        &self,
        fs: &Filesystem,
        device: u64,
        source: &str,
    ) -> VfsResult<Arc<Mountpoint>> {
        self.mount_with_device_options(fs, device, source, MountOptions::for_filesystem(fs), None)
    }

    /// Publishes a mount only while the target belongs to this namespace.
    pub fn mount_with_options_in(
        &self,
        namespace: &MountNamespace,
        fs: &Filesystem,
        source: &str,
        options: MountOptions,
    ) -> VfsResult<Arc<Mountpoint>> {
        self.mount_with_device_options(fs, fs.anonymous_device(), source, options, Some(namespace))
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
        let _publication = self.mountpoint.domain().admit_mount(Some(fs))?;
        Mountpoint::mount_fresh(self, namespace, || {
            Mountpoint::new_with_device_source(fs, device, source, options)
        })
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
        let mut topology = TopologyUpdate::publication(domain);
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
        Mountpoint::validate_bind_copy_locked(self, recursive, &mut topology)?;
        let root = Mountpoint::bind(self, None, recursive, &mut topology);
        domain.topology_changed();
        Ok(DetachedMount::from_root(root))
    }

    /// Attaches a bind mount of `source` at this directory.
    ///
    /// When `recursive` is true, descendant mounts of `source` are cloned too.
    /// Returns an error for an unbindable source, a domain mismatch, a
    /// directory/file type mismatch, or an already occupied target.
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
        let _publication = self.mountpoint.domain().admit_mount(None)?;
        let mut topology = TopologyUpdate::publication(self.mountpoint.domain());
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

        let anchor = MountAnchor::capture(self)?;
        self.mountpoint.check_cover_locked(&anchor)?;
        if self.mountpoint.children.lock().contains_key(anchor.key()) {
            return Err(VfsError::ResourceBusy);
        }
        Mountpoint::validate_bind_copy_locked(source, recursive, &mut topology)?;
        let result = Mountpoint::bind(source, Some(anchor.clone()), recursive, &mut topology);
        if source.mountpoint().is_shared() {
            result.join_shared_group_locked(source.mountpoint(), &mut topology);
        } else if source.mountpoint().is_slave() {
            *result.propagation.lock() = MountPropagation::Slave;
            let masters = topology.pin_mounts(&source.mountpoint().masters.lock());
            for master in masters {
                Mountpoint::attach_master_locked(&result, &master, &mut topology);
            }
        }
        self.mountpoint
            .children
            .lock()
            .insert(anchor.key().clone(), result.clone());
        self.mountpoint.domain().topology_changed();
        topology.changed_at(self.mountpoint());
        Ok(result)
    }

    /// Moves this mount to the directory `target` in the same VFS domain.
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
    /// Flushes the filesystem and performs a normal unmount of this mount.
    ///
    /// Fails when this location is not a mount root, the mount has active uses
    /// or child mounts, or the filesystem flush fails.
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
        if !plan.is_normal()
            || !self.is_root_of_mount()
            || !plan
                .targets()
                .any(|mountpoint| Arc::ptr_eq(mountpoint, &self.mountpoint))
        {
            return Err(VfsError::InvalidInput);
        }
        plan.check_admission()?;
        self.filesystem().flush()?;
        self.mountpoint.commit_normal_after_flush(plan)?;
        self.finish_unmount();
        Ok(())
    }

    fn finish_unmount(&self) {
        self.mountpoint.clear_expired();
        if let Ok(directory) = self.entry.as_dir() {
            directory.clear_cached_entries();
        }
    }

    /// Lazily detaches this mount and its subtree even while busy.
    ///
    /// This location must be the root of its mount.
    pub fn detach_mount(&self) -> VfsResult<()> {
        if !self.is_root_of_mount() {
            return Err(VfsError::InvalidInput);
        }
        self.mountpoint.detach()
    }

    /// Recursively unmounts all child mounts and then this mount.
    ///
    /// Child mounts are attempted first; the first failure stops the operation.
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

/// Display information for a held location, independent of current name lookup.
#[derive(Debug)]
pub struct LocationPath {
    /// Path spelling built from stored parent and mount links without resolving names.
    ///
    /// Without a root this is the absolute path. With a root it is the visible
    /// absolute path within that root, or the absolute fallback when `unreachable`
    /// is true.
    pub path: PathBuf,
    /// Whether the held entry has been disconnected from its directory binding.
    pub deleted: bool,
    /// Whether the location could not be expressed within the supplied root.
    ///
    /// When true, `path` is the absolute fallback spelling. Always false without a root.
    pub unreachable: bool,
}

#[cfg(test)]
mod tests {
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

    struct MockFs(Arc<VfsDomain>);
    struct ContextCheckingFs(Arc<VfsDomain>);
    struct MockNode(Arc<MockFs>);
    struct SymlinkDir {
        filesystem: Arc<MockFs>,
        symlink_create_calls: Arc<AtomicUsize>,
    }
    struct SymlinkFile {
        filesystem: Arc<MockFs>,
        target: String,
    }
    struct TopologyChangingFs {
        self_ref: Weak<Self>,
        topology_change: Box<dyn Fn() + Send + Sync>,
        flushes: AtomicUsize,
        domain: Arc<VfsDomain>,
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

    #[cfg(feature = "host-test")]
    std::thread_local! {
        static NEXT_MOUNT_TARGET: core::cell::RefCell<Option<(DirEntry, Arc<Mountpoint>)>> =
            const { core::cell::RefCell::new(None) };
    }

    impl FilesystemOps for MockFs {
        fn domain(&self) -> &Arc<VfsDomain> {
            &self.0
        }
        fn name(&self) -> &str {
            "mock"
        }
        fn root_dir(&self) -> DirEntry {
            let node: Arc<dyn DirNodeOps> = Arc::new(MockNode(Arc::new(MockFs(self.0.clone()))));
            DirEntry::new_dir(|_| DirNode::new(node), Reference::root())
        }
        fn stat(&self) -> VfsResult<StatFs> {
            Err(VfsError::InvalidInput)
        }
    }

    impl FilesystemOps for ContextCheckingFs {
        fn domain(&self) -> &Arc<VfsDomain> {
            &self.0
        }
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
        fn domain(&self) -> &Arc<VfsDomain> {
            &self.domain
        }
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
            Err(VfsError::InvalidInput)
        }
        fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
            Err(VfsError::InvalidInput)
        }
        fn filesystem(&self) -> &dyn FilesystemOps {
            &*self.0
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
        fn lookup_in(
            &self,
            _access: crate::NamespaceAccess<'_>,
            _name: &crate::NameKey,
        ) -> VfsResult<DirEntry> {
            #[cfg(feature = "host-test")]
            if let Some((entry, peer)) = NEXT_MOUNT_TARGET.with_borrow_mut(Option::take) {
                assert!(!peer.domain().topology.is_owned_by_current());
                // Change the graph after selection, before propagation commits.
                _access.defer_owned(move || peer.set_private());
                return Ok(entry);
            }
            Err(VfsError::NotFound)
        }

        fn namespace_mut_ops(&self) -> VfsResult<&dyn crate::NamespaceDirMutOps> {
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

        fn lookup_in(
            &self,
            _: crate::NamespaceAccess<'_>,
            _name: &crate::NameKey,
        ) -> VfsResult<DirEntry> {
            Err(VfsError::NotFound)
        }

        fn namespace_mut_ops(&self) -> VfsResult<&dyn crate::NamespaceDirMutOps> {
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
            &*self.filesystem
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

        fn lookup_in(
            &self,
            _: crate::NamespaceAccess<'_>,
            _name: &crate::NameKey,
        ) -> VfsResult<DirEntry> {
            Err(VfsError::NotFound)
        }

        fn namespace_mut_ops(&self) -> VfsResult<&dyn crate::NamespaceDirMutOps> {
            Ok(self)
        }
    }

    impl crate::NamespaceDirMutOps for SymlinkDir {
        fn create_in(
            &self,
            _: &mut crate::NamespaceWrite<'_>,
            slot: &crate::CanonicalSlot<'_>,
            spec: CreateSpec<'_>,
            _: CreateAttr,
        ) -> crate::NamespaceOutcome<crate::InstallEffect> {
            let CreateSpec::Symlink { target } = spec else {
                return crate::NamespaceOutcome::rejected(
                    crate::InstallEffect::Unchanged,
                    VfsError::InvalidInput,
                );
            };
            self.symlink_create_calls.fetch_add(1, Ordering::Relaxed);
            crate::NamespaceOutcome::committed(crate::InstallEffect::Installed(
                DirEntry::new_symlink(
                    Arc::new(SymlinkFile {
                        filesystem: self.filesystem.clone(),
                        target: target.to_string(),
                    }),
                    Reference::new(Some(slot.parent().clone()), slot.key().as_str().to_string()),
                ),
            ))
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
            &*self.filesystem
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
            atime: FileTime::ZERO,
            mtime: FileTime::ZERO,
            ctime: FileTime::ZERO,
        }
    }

    fn mock_filesystem() -> Filesystem {
        let domain = VfsDomain::new();
        Filesystem::new(&domain, Arc::new(MockFs(domain.clone())))
    }

    #[test]
    fn pin_transfer_shares_one_counted_use_and_rejects_other_mounts() {
        let fs = mock_filesystem();
        let mount = Mountpoint::new_root(&fs);
        let other = Mountpoint::new_root(&fs);
        let pin = PinnedLocation::new(mount.root_location()).unwrap();
        let child = Location::new(mount.clone(), make_dir_entry("child"));
        let transferred = pin.with_same_mount(child).unwrap();
        assert!(Arc::ptr_eq(&pin._mount_use, &transferred._mount_use));
        assert_eq!(mount.active_uses.lock().users, 1);
        assert!(matches!(
            pin.with_same_mount(other.root_location()),
            Err(VfsError::CrossesDevices)
        ));
        drop(pin);
        assert_eq!(mount.active_uses.lock().users, 1);
        drop(transferred);
        assert_eq!(mount.active_uses.lock().users, 0);
    }

    #[test]
    fn try_new_with_rejects_backend_owned_by_another_domain() {
        let requested_domain = VfsDomain::new();
        let backend_domain = VfsDomain::new();

        let result = Filesystem::try_new_with(&requested_domain, |_| {
            Ok(Arc::new(MockFs(backend_domain.clone())) as Arc<dyn FilesystemOps>)
        });

        assert_eq!(result.err(), Some(VfsError::CrossesDevices));
    }

    #[test]
    fn detaching_releases_propagation_owners_after_topology_unlock() {
        #[derive(Debug)]
        struct ObserveLeaseDrop {
            domain: Arc<VfsDomain>,
            drops: Arc<AtomicUsize>,
        }
        impl FilesystemMountLease for ObserveLeaseDrop {}
        impl Drop for ObserveLeaseDrop {
            fn drop(&mut self) {
                assert!(!self.domain.topology.is_owned_by_current());
                assert!(!self.domain.namespace.is_owned_by_current());
                self.drops.fetch_add(1, Ordering::Relaxed);
            }
        }

        struct CloseMaster {
            master: RawSpinLock<Option<Arc<Mountpoint>>>,
            domain: Arc<VfsDomain>,
        }
        impl MountEventObserver for CloseMaster {
            fn mount_changed(&self) {
                assert!(!self.domain.topology.is_owned_by_current());
                assert!(!self.domain.namespace.is_owned_by_current());
                let master = self.master.lock().take().unwrap();
                let weak = Arc::downgrade(&master);
                drop(master);
                assert_ne!(
                    weak.strong_count(),
                    0,
                    "the transaction lost its upgraded master"
                );
            }
        }

        let fs = mock_filesystem();
        let root = Mountpoint::new_root(&fs).root_location();
        let namespace = MountNamespace::from_location(&root);
        let slave = root.mount(&fs).unwrap();
        let drops = Arc::new(AtomicUsize::new(0));
        let master_fs = Filesystem::new_with_mount_lease(
            root.mountpoint().domain(),
            Arc::new(MockFs(root.mountpoint().domain().clone())),
            Some(Arc::new(ObserveLeaseDrop {
                domain: root.mountpoint().domain().clone(),
                drops: drops.clone(),
            })),
        );
        let master = Mountpoint::new_root(&master_fs);
        drop(master_fs);
        master.set_shared();
        slave.join_shared_group(&master).unwrap();
        slave.set_slave();
        let domain = root.mountpoint().domain();
        let observer: Arc<dyn MountEventObserver> = Arc::new(CloseMaster {
            master: RawSpinLock::new_initialized(Some(master)),
            domain: domain.clone(),
        });
        namespace.observe(&observer);

        let before = domain.namespace_epoch();
        slave.detach().unwrap();
        assert!(matches!(
            domain.read_if_epoch(before),
            Err(VfsError::WouldBlock)
        ));
        assert!(!root.is_mountpoint());
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    }

    fn make_dir_entry(name: &str) -> DirEntry {
        make_child_dir_entry(None, name)
    }

    fn make_child_dir_entry(parent: Option<DirEntry>, name: &str) -> DirEntry {
        let domain = parent
            .as_ref()
            .map(|parent| parent.filesystem().domain().clone())
            .unwrap_or_else(VfsDomain::new);
        let node: Arc<dyn DirNodeOps> = Arc::new(MockNode(Arc::new(MockFs(domain))));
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

    #[cfg(feature = "host-test")]
    #[test]
    fn mount_propagation_rechecks_graph_after_resolving_destinations() {
        let fs = mock_filesystem();
        let source = Mountpoint::new_root(&fs);
        let peer = Mountpoint::new_root(&fs);
        source.set_shared();
        peer.join_shared_group(&source).unwrap();
        let source_entry = make_child_dir_entry(Some(source.root.clone()), "target");
        let peer_entry = make_child_dir_entry(Some(peer.root.clone()), "target");
        let source_target = Location::new(source.clone(), source_entry);
        let peer_target = Location::new(peer.clone(), peer_entry.clone());

        NEXT_MOUNT_TARGET.with_borrow_mut(|next| *next = Some((peer_entry, peer.clone())));

        assert!(matches!(
            source_target.mount(&fs),
            Err(VfsError::ResourceBusy)
        ));
        assert!(!source_target.is_mountpoint());
        assert!(!peer_target.is_mountpoint());
        assert!(!peer.is_shared());

        // A new receiver can also join after reservation, while the backend
        // is preparing the mount. Publishing only to the source would lose it.
        let changed = Mountpoint::mount_fresh(&source_target, None, || {
            peer.join_shared_group(&source).unwrap();
            Mountpoint::new_root(&fs)
        });
        assert!(matches!(changed, Err(VfsError::ResourceBusy)));
        assert!(!source_target.is_mountpoint());
        assert!(!peer_target.is_mountpoint());

        let child = source_target.mount(&fs).expect("retry with fresh graph");
        assert!(
            source_target
                .resolve_mountpoint()
                .ptr_eq(&child.root_location())
        );
        assert!(peer_target.is_mountpoint());
    }

    #[test]
    fn symlink_creation_uses_atomic_typed_operation() {
        let symlink_create_calls = Arc::new(AtomicUsize::new(0));
        let filesystem = Arc::new(MockFs(VfsDomain::new()));
        let ops: Arc<dyn DirNodeOps> = Arc::new(SymlinkDir {
            filesystem,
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
            domain: parent.domain().clone(),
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
            domain: source_parent.domain().clone(),
        });
        let peer_ops = Arc::new_cyclic(|self_ref| TopologyChangingFs {
            self_ref: self_ref.clone(),
            topology_change: Box::new(|| {}),
            flushes: AtomicUsize::new(0),
            domain: peer_parent.domain().clone(),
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

        let bound = bind_target.bind_mount(&root_loc, false).unwrap();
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
                Arc::new(MockFs(source_child.mountpoint().domain().clone())),
            ))
            .unwrap();
        sibling
            .mount(&Filesystem::new(
                sibling.mountpoint().domain(),
                Arc::new(MockFs(sibling.mountpoint().domain().clone())),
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

        old_root.mount_locks.lock().insert(MountLocks::ATTACHMENT);
        old_root
            .pivot_mount(&new_root, &put_old)
            .expect("pivot mount succeeds");

        assert!(new_root.mount_locks().contains(MountLocks::ATTACHMENT));
        assert!(!old_root.mount_locks().contains(MountLocks::ATTACHMENT));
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

        let shared_entry = make_child_dir_entry(Some(root.root.clone()), "shared");
        let peer_entry = make_child_dir_entry(Some(root.root.clone()), "peer");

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

        let private_entry = make_child_dir_entry(Some(root.root.clone()), "private");
        let neighbor_entry = make_child_dir_entry(Some(root.root.clone()), "neighbor");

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
            Arc::new(MockFs(root.domain().clone())),
            Some(Arc::new(LifetimeGuard(drops.clone()))),
        );
        let target = Location::new(
            root.clone(),
            make_child_dir_entry(Some(root.root.clone()), "guarded"),
        );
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
        let epoch = master.domain().stable_epoch();
        assert_eq!(
            cloned_slave.first_master_peer_group_id(),
            Some(master.peer_group_id())
        );
        assert!(master.domain().confirms_epoch(epoch), "mountinfo is a read");
        assert!(
            master
                .slaves
                .lock()
                .iter()
                .filter_map(Weak::upgrade)
                .any(|candidate| Arc::ptr_eq(&candidate, &cloned_slave)),
            "master must retain the cloned slave as a downstream mount"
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
        let child_entry = make_child_dir_entry(Some(root.root.clone()), "child");
        let child = Mountpoint::new_with_root(
            child_entry.clone(),
            Some(Location::new(root.clone(), child_entry.clone())),
            root.device() + 1,
        );
        let grandchild_entry = make_child_dir_entry(Some(child.root.clone()), "grandchild");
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
        assert_eq!(root.propagation(), MountPropagation::Private);
        assert_eq!(child.propagation(), MountPropagation::Private);
        assert_eq!(grandchild.propagation(), MountPropagation::Private);

        root.set_unbindable_recursive();
        assert!(root.is_unbindable());
        assert!(child.is_unbindable());
        assert!(grandchild.is_unbindable());

        // MS_SLAVE cannot create a master for an unbindable mount.
        root.set_slave_recursive();
        for mount in [&root, &child, &grandchild] {
            assert!(mount.is_unbindable());
            assert!(!mount.is_slave());
        }

        root.set_shared_recursive();
        let peers = root.clone_tree();
        root.set_slave_recursive();
        assert_eq!(
            root.first_master_peer_group_id(),
            Some(peers.peer_group_id())
        );
        assert!(root.is_slave());
        assert!(child.is_slave());
        assert!(grandchild.is_slave());
    }

    #[test]
    fn recursive_private_change_removes_descendant_relations_symmetrically() {
        let fs = mock_filesystem();
        let root = Mountpoint::new_root(&fs);
        let child_entry = make_child_dir_entry(Some(root.root.clone()), "child");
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

        assert_eq!(root.propagation(), MountPropagation::Private);
        assert_eq!(child.propagation(), MountPropagation::Private);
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

        struct EventCount {
            domain: Arc<VfsDomain>,
            count: AtomicU64,
        }

        impl MountEventObserver for EventCount {
            fn mount_changed(&self) {
                assert!(!self.domain.topology.is_owned_by_current());
                self.count.fetch_add(1, Ordering::Relaxed);
            }
        }

        let peer_namespace = MountNamespace::from_location(&peer_parent.root_location());
        let unrelated_namespace =
            MountNamespace::from_location(&Mountpoint::new_root(&fs).root_location());
        let event_count = || {
            Arc::new(EventCount {
                domain: source_parent.domain().clone(),
                count: AtomicU64::new(0),
            })
        };
        let peer_events = event_count();
        let unrelated_events = event_count();
        peer_namespace.observe(&(peer_events.clone() as Arc<dyn MountEventObserver>));
        unrelated_namespace.observe(&(unrelated_events.clone() as Arc<dyn MountEventObserver>));

        let source_location = source_parent.root_location();
        let child = source_location.mount(&fs).unwrap();
        assert_eq!(peer_events.count.load(Ordering::Relaxed), 1);
        assert_eq!(unrelated_events.count.load(Ordering::Relaxed), 0);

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
    fn propagate_new_child_reaches_slave_of_slave() {
        let fs = mock_filesystem();
        let source_parent = Mountpoint::new_root(&fs);
        let middle_parent = Mountpoint::new_root(&fs);
        let leaf_parent = Mountpoint::new_root(&fs);

        source_parent.set_shared();
        middle_parent.join_shared_group(&source_parent).unwrap();
        middle_parent.set_slave();
        leaf_parent.join_shared_group(&middle_parent).unwrap();
        leaf_parent.set_slave();

        let source_location = source_parent.root_location();
        let child = source_location.mount(&fs).unwrap();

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
        let slave_entry = make_child_dir_entry(Some(root.root.clone()), "slave");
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

        let child_entry = make_child_dir_entry(Some(peer.root.clone()), "child");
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

        let source_child_entry = make_child_dir_entry(Some(source.root.clone()), "source-child");
        let peer_child_entry = make_child_dir_entry(Some(peer.root.clone()), "peer-child");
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
        let source_entry = make_child_dir_entry(Some(root.root.clone()), "source");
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

    #[test]
    fn set_times_with_enforces_omit_readonly_auth_and_single_clock_sample() {
        use crate::tree::{DirSchema, SimpleDir, SimpleFile, SimpleFs};

        let domain = VfsDomain::new();
        let mut simple_fs = None;
        let fs = SimpleFs::new_with(&domain, "testfs".into(), 0, |fs| {
            simple_fs = Some(fs.clone());
            SimpleDir::new_maker(fs, Arc::new(DirSchema::new()))
        });
        let simple_fs = simple_fs.unwrap();
        let file = SimpleFile::new_regular(simple_fs.clone(), || Ok::<_, VfsError>(&b"hi"[..]));
        let root_mount = Mountpoint::new_root(&fs);
        let entry1 = DirEntry::new_file(
            crate::FileNode::new(file.clone()),
            Reference::new(Some(root_mount.root.clone()), "a".into()),
        );
        let entry2 = DirEntry::new_file(
            crate::FileNode::new(file),
            Reference::new(Some(root_mount.root.clone()), "b".into()),
        );
        let loc1 = Location::new(root_mount.clone(), entry1);
        let loc2 = Location::new(root_mount.clone(), entry2);
        let other_file = SimpleFile::new_regular(simple_fs, || Ok::<_, VfsError>(&b"yo"[..]));
        let entry3 = DirEntry::new_file(
            crate::FileNode::new(other_file),
            Reference::new(Some(root_mount.root.clone()), "c".into()),
        );
        let loc3 = Location::new(root_mount.clone(), entry3);

        // Two independent dentries backed by the same SimpleFsNode share one
        // inode-owned InodeLock, unaffected by caller mutations to user_data.
        let lock1 = loc1.entry().metadata_lock().unwrap();
        let lock2 = loc2.entry().metadata_lock().unwrap();
        let lock3 = loc3.entry().metadata_lock().unwrap();
        assert!(core::ptr::eq(lock1, lock2));
        assert!(!core::ptr::eq(lock1, lock3));
        *loc1.entry().user_data() = TypeMap::new();
        assert!(core::ptr::eq(
            loc1.entry().metadata_lock().unwrap(),
            loc2.entry().metadata_lock().unwrap()
        ));

        // Baseline timestamps.
        let base_a = FileTime::from_secs(10);
        let base_m = FileTime::from_secs(20);
        let base_c = FileTime::from_secs(30);
        loc1.update_metadata(MetadataUpdate {
            atime: Some(base_a),
            mtime: Some(base_m),
            ctime: Some(base_c),
            ..Default::default()
        })
        .unwrap();

        // Controlled interleaving across two dentries of one inode plus
        // non-blocking isolation against a distinct inode.
        std::thread::scope(|scope| {
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let loc1_ref = &loc1;
            let holder = scope.spawn(move || {
                loc1_ref
                    .with_metadata_transaction(|tx| -> VfsResult<()> {
                        entered_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                        tx.update(MetadataUpdate {
                            mode: Some(NodePermission::from_bits_truncate(0o640)),
                            ..Default::default()
                        })
                    })
                    .unwrap();
            });
            entered_rx.recv().unwrap();

            // Prove deterministically (without sleeping) that the shared
            // inode mutex is actually held while `holder` is inside `f(&mut tx)`.
            assert!(
                loc2.entry()
                    .metadata_lock()
                    .unwrap()
                    .gate
                    .try_lock()
                    .is_none()
            );

            // Distinct inode transaction completes while loc1's lock is held.
            loc3.with_metadata_transaction(|tx| -> VfsResult<()> {
                tx.update(MetadataUpdate {
                    mode: Some(NodePermission::from_bits_truncate(0o600)),
                    ..Default::default()
                })
            })
            .unwrap();
            assert_eq!(loc3.metadata().unwrap().mode.bits(), 0o600);

            // Second dentry of the same inode serializes behind holder and sees
            // the committed mode atomically.
            let loc2_ref = &loc2;
            let waiter = scope.spawn(move || {
                loc2_ref
                    .with_metadata_transaction(|tx| -> VfsResult<()> {
                        assert_eq!(tx.metadata()?.mode.bits(), 0o640);
                        tx.update(MetadataUpdate {
                            mode: Some(NodePermission::from_bits_truncate(0o644)),
                            ..Default::default()
                        })
                    })
                    .unwrap();
            });
            release_tx.send(()).unwrap();
            holder.join().unwrap();
            waiter.join().unwrap();
        });
        assert_eq!(loc1.metadata().unwrap().mode.bits(), 0o644);

        // Early error return inside with_metadata_transaction releases the lock.
        assert_eq!(
            loc1.with_metadata_transaction(|_| -> VfsResult<()> {
                Err(VfsError::PermissionDenied)
            }),
            Err(VfsError::PermissionDenied)
        );
        assert!(
            loc2.entry()
                .metadata_lock()
                .unwrap()
                .gate
                .try_lock()
                .is_some()
        );
        loc2.with_metadata_transaction(|tx| -> VfsResult<()> {
            assert_eq!(tx.metadata()?.mode.bits(), 0o644);
            Ok(())
        })
        .unwrap();

        // A node without an inode-owned lock returns OperationNotSupported.
        let mock_fs = Filesystem::new(&domain, Arc::new(MockFs(domain.clone())));
        let mock_loc = Mountpoint::new_root(&mock_fs).root_location();
        assert_eq!(
            mock_loc.update_metadata(MetadataUpdate::default()),
            Err(VfsError::OperationNotSupported)
        );

        // Both Omit is a no-op that never calls authorize or clock and preserves ctime.
        let mut clock_calls = 0usize;
        loc1.set_times_with(
            TimeUpdate::Omit,
            TimeUpdate::Omit,
            |_| -> VfsResult<()> { panic!("authorize must not run on double-OMIT") },
            || {
                clock_calls += 1;
                FileTime::from_secs(999)
            },
        )
        .unwrap();
        assert_eq!(clock_calls, 0);
        assert_eq!(loc1.metadata().unwrap().ctime, base_c);

        // Failed authorization leaves metadata untouched and never samples clock.
        assert_eq!(
            loc1.set_times_with(
                TimeUpdate::Now,
                TimeUpdate::Omit,
                |_| Err(VfsError::PermissionDenied),
                || {
                    clock_calls += 1;
                    FileTime::from_secs(999)
                },
            ),
            Err(VfsError::PermissionDenied)
        );
        assert_eq!(clock_calls, 0);
        assert_eq!(loc1.metadata().unwrap().atime, base_a);
        assert_eq!(loc1.metadata().unwrap().ctime, base_c);

        // Now + explicit Set shares one clock sample with ctime.
        let pre_epoch = FileTime::new(-100, 250_000_000).unwrap();
        loc1.set_times_with(
            TimeUpdate::Now,
            TimeUpdate::Set(pre_epoch),
            |_| Ok::<(), VfsError>(()),
            || {
                clock_calls += 1;
                FileTime::from_secs(500)
            },
        )
        .unwrap();
        assert_eq!(clock_calls, 1);
        let meta = loc2.metadata().unwrap();
        assert_eq!(meta.atime, FileTime::from_secs(500));
        assert_eq!(meta.mtime, pre_epoch);
        assert_eq!(meta.ctime, FileTime::from_secs(500));

        // Read-only check precedes authorization.
        root_mount.set_readonly(true).unwrap();
        assert_eq!(
            loc1.set_times_with(
                TimeUpdate::Now,
                TimeUpdate::Now,
                |_| Err(VfsError::PermissionDenied),
                || FileTime::from_secs(600),
            ),
            Err(VfsError::ReadOnlyFilesystem)
        );
    }
}
