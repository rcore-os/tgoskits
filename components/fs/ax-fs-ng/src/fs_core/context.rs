use alloc::{
    borrow::{Cow, ToOwned},
    boxed::Box,
    collections::vec_deque::VecDeque,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::ops::ControlFlow;

use ax_io::{Read, Write};
use ax_lazyinit::OnceLock;
use axfs_ng_vfs::{
    DirectoryCursor, DirectoryReadState, Location, Metadata, NodeType, PinnedLocation, VfsError,
    VfsResult,
    path::{Path, PathBuf},
};
#[cfg(feature = "vfs")]
use axfs_ng_vfs::{MountNamespace, MountNamespaceCloneMode, MountOwnerScope};

use super::{
    DefaultLinkResolver, LinkResolver, ResolveFlags,
    walk::{PathWalk, PreparedPath, WalkIntent, lookup_result},
};
use crate::{
    file::File,
    os::sync::{Mutex, RawSpinLock},
};

/// Maximum number of symlinks that will be followed during path resolution.
pub const SYMLINKS_MAX: usize = 40;

/// Global root filesystem context, initialized once during [`init_filesystems`](crate::init_filesystems).
pub static ROOT_FS_CONTEXT: OnceLock<Arc<Mutex<FsContext>>> = OnceLock::new();

/// Shared process contexts eligible for pivot-root replacement in one domain.
#[derive(Default)]
struct PivotContexts(RawSpinLock<Vec<Weak<Mutex<FsContext>>>>);

impl PivotContexts {
    fn register(&self, context: &Arc<Mutex<FsContext>>) {
        let mut contexts = self.0.lock_irqsave();
        contexts.retain(|weak| weak.strong_count() != 0);
        contexts.push(Arc::downgrade(context));
    }

    fn snapshot(&self) -> Vec<Arc<Mutex<FsContext>>> {
        let mut contexts = self.0.lock_irqsave();
        contexts.retain(|weak| weak.strong_count() != 0);
        contexts.iter().filter_map(Weak::upgrade).collect()
    }
}

/// A task's ownership of its filesystem context. Temporary read handles
/// share the context without counting as tasks for namespace admission.
#[derive(Clone)]
pub struct FsContextScope {
    context: Arc<Mutex<FsContext>>,
    #[cfg(feature = "vfs")]
    task_owners: Arc<()>,
}

impl FsContextScope {
    pub fn new(context: FsContext) -> Self {
        Self {
            context: context.into_shared(),
            #[cfg(feature = "vfs")]
            task_owners: Arc::new(()),
        }
    }

    pub fn context(&self) -> Arc<Mutex<FsContext>> {
        self.context.clone()
    }

    #[cfg(feature = "vfs")]
    fn is_exclusive(&self) -> bool {
        Arc::strong_count(&self.task_owners) == 1
    }
}

scope_local::scope_local! {
    /// The active task's filesystem owner. `None` means filesystem teardown
    /// completed; retained task objects must not keep cwd or mounts alive.
    pub static FS_CONTEXT: Option<FsContextScope> = Some(FsContextScope::new(
        ROOT_FS_CONTEXT
            .get()
            .expect("Root FS context not initialized")
            .lock()
            .clone()
    ));
}

/// Returns an owned reference to the filesystem context of the active scope.
///
/// CPU pinning only covers the `Arc` clone. Callers may therefore acquire the
/// sleepable filesystem lock after preemption has been restored. This entry
/// must not be used after the task has released its filesystem owner on exit.
pub fn current_fs_context() -> Arc<Mutex<FsContext>> {
    FS_CONTEXT.with(|scope| {
        scope
            .as_ref()
            .expect("filesystem context already released")
            .context()
    })
}

/// Gets the active filesystem context if it belongs to just one task.
#[cfg(feature = "vfs")]
pub fn exclusive_fs_context() -> VfsResult<Arc<Mutex<FsContext>>> {
    FS_CONTEXT.with(|scope| {
        let scope = scope.as_ref().ok_or(VfsError::BadState)?;
        if !scope.is_exclusive() {
            return Err(VfsError::InvalidInput);
        }
        Ok(scope.context())
    })
}

/// A single entry returned by [`FsContext::read_dir`].
pub struct ReadDirEntry {
    /// Entry name (file or directory name, not the full path).
    pub name: String,
    /// Inode number.
    pub ino: u64,
    /// Type of the node (file, directory, symlink, etc.).
    pub node_type: NodeType,
    /// Byte offset inside the directory (used for seeking).
    pub offset: u64,
}

/// Provides `std::fs`-like interface.
#[derive(Debug, Clone)]
pub struct FsContext {
    paths: Arc<FsPaths>,
    link_resolver: Option<fn() -> Box<dyn LinkResolver>>,
}

/// One published set of paths. Snapshots retain the pins without taking
/// additional dentry locks. A writer detaches only if a snapshot is live.
#[derive(Debug, Clone)]
struct FsPaths {
    #[cfg(feature = "vfs")]
    mnt_ns: Arc<MountNamespace>,
    root_dir: PinnedLocation,
    current_dir: PinnedLocation,
}

impl FsContext {
    /// Publishes a shared context for pivot-root updates.
    ///
    /// Every independently owned context, including an unshared replacement,
    /// must enter through this method. Clones of the returned Arc share the
    /// same registration; its weak entry expires after the last owner leaves.
    pub fn into_shared(self) -> Arc<Mutex<Self>> {
        let pivot = self
            .paths
            .root_dir
            .mountpoint()
            .domain()
            .extension::<PivotContexts>();
        let context = Arc::new(Mutex::new_initialized(self));
        pivot.register(&context);
        context
    }

    /// Creates a new context with `root_dir` as both root and current directory.
    pub fn new(root_dir: Location) -> VfsResult<Self> {
        root_dir.check_is_dir()?;
        let root_dir = PinnedLocation::new(root_dir)?;
        #[cfg(feature = "vfs")]
        {
            let mnt_ns = MountNamespace::from_location(&root_dir);
            Ok(Self::new_in_namespace(mnt_ns, root_dir))
        }
        #[cfg(not(feature = "vfs"))]
        {
            Ok(Self {
                paths: Arc::new(FsPaths {
                    root_dir: root_dir.clone(),
                    current_dir: root_dir,
                }),
                link_resolver: None,
            })
        }
    }

    #[cfg(feature = "vfs")]
    fn new_in_namespace(mnt_ns: Arc<MountNamespace>, root_dir: PinnedLocation) -> Self {
        Self {
            paths: Arc::new(FsPaths {
                root_dir: root_dir.clone(),
                current_dir: root_dir,
                mnt_ns,
            }),
            link_resolver: None,
        }
    }

    /// Returns the mount namespace backing this filesystem context.
    #[cfg(feature = "vfs")]
    pub fn mount_namespace(&self) -> &Arc<MountNamespace> {
        &self.paths.mnt_ns
    }

    /// Returns a reference to the root directory.
    pub fn root_dir(&self) -> &Location {
        &self.paths.root_dir
    }

    /// Returns a reference to the current working directory.
    pub fn current_dir(&self) -> &Location {
        &self.paths.current_dir
    }

    /// Checks a snapshot taken from this context before publishing an update.
    ///
    /// Returns `WouldBlock` if this context published root, cwd, or namespace
    /// changes since `snapshot`, even when the original paths were restored.
    /// Call under the same context lock used for the update. This does not
    /// validate the topology of the referenced mounts or dentries.
    pub fn check_snapshot(&self, snapshot: &Self) -> VfsResult<()> {
        // The retained Arc prevents reuse, even after changing away and back.
        if !Arc::ptr_eq(&self.paths, &snapshot.paths) {
            return Err(VfsError::WouldBlock);
        }
        Ok(())
    }

    /// Changes the cwd if the shared context still matches `snapshot`.
    ///
    /// Resolve and pin `target` outside the context lock. On success the caller
    /// owns the old pin and should release it after unlocking.
    pub fn commit_current_dir(
        &mut self,
        snapshot: &Self,
        target: &PinnedLocation,
    ) -> VfsResult<PinnedLocation> {
        self.check_snapshot(snapshot)?;
        target.check_is_dir()?;
        Ok(self.replace_current_dir(target.clone()))
    }

    /// Changes the process root if the shared context still matches `snapshot`.
    ///
    /// Like [`Self::commit_current_dir`], this neither resolves nor pins under
    /// the context lock. It does not change the cwd or mount namespace.
    pub fn commit_root_dir(
        &mut self,
        snapshot: &Self,
        target: &PinnedLocation,
    ) -> VfsResult<PinnedLocation> {
        self.check_snapshot(snapshot)?;
        target.check_is_dir()?;
        Ok(core::mem::replace(
            &mut Arc::make_mut(&mut self.paths).root_dir,
            target.clone(),
        ))
    }

    fn replace_current_dir(&mut self, target: PinnedLocation) -> PinnedLocation {
        core::mem::replace(&mut Arc::make_mut(&mut self.paths).current_dir, target)
    }

    /// Changes the current working directory to `current_dir`.
    pub fn set_current_dir(&mut self, current_dir: Location) -> VfsResult<()> {
        current_dir.check_is_dir()?;
        let target = PinnedLocation::new(current_dir)?;
        drop(self.replace_current_dir(target));
        Ok(())
    }

    /// Returns a new context that shares the same root but uses `current_dir` as
    /// the working directory.
    pub fn with_current_dir(&self, current_dir: Location) -> VfsResult<Self> {
        current_dir.check_is_dir()?;
        Ok(Self {
            paths: Arc::new(FsPaths {
                root_dir: self.paths.root_dir.clone(),
                current_dir: PinnedLocation::new(current_dir)?,
                #[cfg(feature = "vfs")]
                mnt_ns: self.paths.mnt_ns.clone(),
            }),
            link_resolver: self.link_resolver,
        })
    }

    /// Installs a per-walk resolver factory on this owned context.
    ///
    /// Use on a snapshot after releasing the shared context lock. Explicit
    /// resolver arguments take precedence over the configured default.
    pub fn with_link_resolver(mut self, factory: fn() -> Box<dyn LinkResolver>) -> Self {
        self.link_resolver = Some(factory);
        self
    }

    pub(crate) fn link_resolver(&self) -> Box<dyn LinkResolver> {
        self.link_resolver
            .map_or_else(|| Box::new(DefaultLinkResolver) as _, |make| make())
    }

    /// Rebind this context to a freshly cloned mount namespace.
    #[cfg(feature = "vfs")]
    pub fn unshare_mount_namespace(&mut self) -> VfsResult<()> {
        self.clone_mount_namespace(None)
    }

    /// Clones into an explicitly selected ownership and propagation boundary.
    #[cfg(feature = "vfs")]
    pub fn unshare_mount_namespace_in(
        &mut self,
        mode: MountNamespaceCloneMode,
        owner: MountOwnerScope,
    ) -> VfsResult<()> {
        self.clone_mount_namespace(Some((mode, owner)))
    }

    #[cfg(feature = "vfs")]
    fn clone_mount_namespace(
        &mut self,
        policy: Option<(MountNamespaceCloneMode, MountOwnerScope)>,
    ) -> VfsResult<()> {
        let mut paths = self.paths.as_ref().clone();
        let mut locations = [&mut paths.root_dir, &mut paths.current_dir];
        paths.mnt_ns = match policy {
            Some((mode, owner)) => {
                paths
                    .mnt_ns
                    .clone_with_locations_in(&mut locations, mode, owner)
            }
            None => paths.mnt_ns.clone_with_locations(&mut locations),
        }?;
        self.paths = Arc::new(paths);
        Ok(())
    }

    /// Enters an existing mount namespace at its root.
    #[cfg(feature = "vfs")]
    pub fn set_mount_namespace(&mut self, new_ns: Arc<MountNamespace>) -> VfsResult<()> {
        if !Arc::ptr_eq(
            self.paths.mnt_ns.root_mount().domain(),
            new_ns.root_mount().domain(),
        ) {
            return Err(VfsError::CrossesDevices);
        }
        let new_root = new_ns.pin_root()?;
        self.paths = Arc::new(FsPaths {
            mnt_ns: new_ns,
            root_dir: new_root.clone(),
            current_dir: new_root,
        });
        Ok(())
    }

    /// Attempts to resolve a possible symlink relative to the current directory.
    pub fn try_resolve_symlink(
        &self,
        loc: Location,
        follow_count: &mut usize,
    ) -> VfsResult<Location> {
        self.try_resolve_symlink_checked(loc, follow_count, |_| Ok(()))
    }

    /// Resolves a possible symlink while checking each directory it searches.
    pub fn try_resolve_symlink_checked(
        &self,
        loc: Location,
        follow_count: &mut usize,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<Location> {
        let mut custom = self.link_resolver.map(|make| make());
        let mut default = DefaultLinkResolver;
        let resolver = custom.as_deref_mut().unwrap_or(&mut default);
        let mut walk = PathWalk::new(self, ResolveFlags::empty(), resolver, &check_search)?;
        walk.followed = *follow_count;
        let result = walk.resolve_link_from_cwd(loc);
        *follow_count = walk.followed;
        result
    }

    /// Recognizes a saved root through covering mounts.
    pub(super) fn at_lookup_root(directory: &Location, root: &Location) -> bool {
        if directory.ptr_eq(root) {
            return true;
        }
        if !directory.is_root_of_mount() {
            return false;
        }
        let mut covered = directory.mountpoint().location();
        while let Some(location) = covered {
            if location.ptr_eq(root) {
                return true;
            }
            if !location.is_root_of_mount() {
                break;
            }
            covered = location.mountpoint().location();
        }
        false
    }

    fn walk_parent<'a>(
        path: &'a Path,
        walk: &mut PathWalk<'_, '_>,
    ) -> VfsResult<(Location, Option<&'a str>)> {
        let name = path.file_name();
        let prefix = if name.is_some() {
            path.parent().ok_or(VfsError::InvalidInput)?
        } else {
            path
        };
        let dir = lookup_result(walk.resolve(prefix, true))?;
        dir.check_is_dir()?;
        Ok((dir, name))
    }

    fn resolve_entry(
        &self,
        path: &Path,
        follow_final: bool,
        check_search: &dyn Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<Location> {
        let mut custom = self.link_resolver.map(|make| make());
        let mut default = DefaultLinkResolver;
        let resolver = custom.as_deref_mut().unwrap_or(&mut default);
        let mut walk = PathWalk::new(self, ResolveFlags::empty(), resolver, check_search)?;
        lookup_result(walk.resolve(path, follow_final))
    }

    /// Resolves a path starting from the current directory.
    pub fn resolve(&self, path: impl AsRef<Path>) -> VfsResult<Location> {
        self.resolve_entry(path.as_ref(), true, &|_| Ok(()))
    }

    /// Resolves a path without following its final symlink unless the path
    /// requires a directory.
    pub fn resolve_no_follow(&self, path: impl AsRef<Path>) -> VfsResult<Location> {
        self.resolve_entry(path.as_ref(), false, &|_| Ok(()))
    }

    /// Resolves a path with restrictions and a per-walk link resolver.
    pub fn resolve_with_options(
        &self,
        path: impl AsRef<Path>,
        flags: ResolveFlags,
        resolver: &mut dyn LinkResolver,
    ) -> VfsResult<Location> {
        self.resolve_with_options_checked(path, flags, resolver, |_| Ok(()))
    }

    /// Resolves a path with restrictions, checking each directory immediately
    /// before it is searched.
    pub fn resolve_with_options_checked(
        &self,
        path: impl AsRef<Path>,
        flags: ResolveFlags,
        resolver: &mut dyn LinkResolver,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<Location> {
        let mut walk = PathWalk::new(self, flags, resolver, &check_search)?;
        lookup_result(walk.resolve(path.as_ref(), true))
    }

    /// Resolves a path with restrictions while leaving the final link intact,
    /// unless the path requires it to be a directory.
    pub fn resolve_no_follow_with_options(
        &self,
        path: impl AsRef<Path>,
        flags: ResolveFlags,
        resolver: &mut dyn LinkResolver,
    ) -> VfsResult<Location> {
        self.resolve_no_follow_with_options_checked(path, flags, resolver, |_| Ok(()))
    }

    /// Resolves without following the final link, unless a directory is
    /// required, and checks each directory immediately before searching it.
    pub fn resolve_no_follow_with_options_checked(
        &self,
        path: impl AsRef<Path>,
        flags: ResolveFlags,
        resolver: &mut dyn LinkResolver,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<Location> {
        let mut walk = PathWalk::new(self, flags, resolver, &check_search)?;
        lookup_result(walk.resolve(path.as_ref(), false))
    }

    /// Checks each directory before traversal and accepts a caller-owned terminal
    /// object only when no path components or directory requirements remain.
    /// `Break` owns the object; it must not be looked up again by name.
    pub fn resolve_with_terminal<T>(
        &self,
        path: impl AsRef<Path>,
        flags: ResolveFlags,
        follow_final: bool,
        resolver: &mut dyn LinkResolver<T>,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<ControlFlow<T, Location>> {
        PathWalk::new(self, flags, resolver, &check_search)?.resolve(path.as_ref(), follow_final)
    }

    /// Prepares a path without creating, pinning, opening or truncating it.
    /// Search policy and the typed resolver run outside the namespace gate.
    pub(crate) fn prepare_path<T>(
        &self,
        path: impl AsRef<Path>,
        flags: ResolveFlags,
        intent: WalkIntent,
        mode: super::walk::WalkMode,
        resolver: &mut dyn LinkResolver<T>,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> super::walk::WalkResult<PreparedPath<T>> {
        PathWalk::new(self, flags, resolver, &check_search)?.prepare(path.as_ref(), intent, mode)
    }

    /// Resolves a path while checking each searched directory before traversal.
    pub fn resolve_checked(
        &self,
        path: impl AsRef<Path>,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<Location> {
        self.resolve_entry(path.as_ref(), true, &check_search)
    }

    /// Resolves with search checks while leaving the final symlink intact
    /// unless a directory is required.
    pub fn resolve_no_follow_checked(
        &self,
        path: impl AsRef<Path>,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<Location> {
        self.resolve_entry(path.as_ref(), false, &check_search)
    }

    /// Resolves a relative path's parent beneath the current directory,
    /// without following intermediate symlinks.
    pub fn resolve_parent_beneath_no_symlinks<'a>(
        &self,
        path: &'a Path,
    ) -> VfsResult<(Location, Cow<'a, str>)> {
        self.resolve_parent_beneath_no_symlinks_checked(path, |_| Ok(()))
    }

    /// Resolves the parent for `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`
    /// while checking search permission before directory lookups.
    pub fn resolve_parent_beneath_no_symlinks_checked<'a>(
        &self,
        path: &'a Path,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<(Location, Cow<'a, str>)> {
        self.resolve_parent_with_options(
            path,
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
            &mut DefaultLinkResolver,
            check_search,
        )
    }

    fn named_parent<'a>(
        &self,
        dir: Location,
        name: Option<&'a str>,
        flags: ResolveFlags,
    ) -> VfsResult<(Location, Cow<'a, str>)> {
        if let Some(name) = name {
            return Ok((dir, Cow::Borrowed(name)));
        }
        let scoped = flags.requires_single_epoch();
        if scoped && Self::at_lookup_root(&dir, self.current_dir()) {
            return Ok((dir, Cow::Borrowed(".")));
        }
        if flags.contains(ResolveFlags::CACHED) {
            let domain = dir.mountpoint().domain();
            let epoch = domain.try_stable_epoch().ok_or(VfsError::WouldBlock)?;
            if !dir.has_stable_origin(domain, epoch) {
                return Err(VfsError::WouldBlock);
            }
            if !scoped && Self::at_lookup_root(&dir, self.root_dir()) {
                return Err(VfsError::InvalidInput);
            }
            let parent = dir.parent().ok_or(VfsError::InvalidInput)?;
            let derived = dir.name().into_owned();
            if !parent.has_stable_origin(domain, epoch) {
                return Err(VfsError::WouldBlock);
            }
            return Ok((parent, Cow::Owned(derived)));
        }
        let read = dir.mountpoint().domain().read_namespace();
        dir.validate_namespace_origin_in(read.access())?;
        if !scoped && Self::at_lookup_root(&dir, self.root_dir()) {
            return Err(VfsError::InvalidInput);
        }
        let parent = dir.parent().ok_or(VfsError::InvalidInput)?;
        let derived = dir.name().into_owned();
        drop(read);
        Ok((parent, Cow::Owned(derived)))
    }

    /// Resolves a path starting from the current directory and returns its
    /// parent with the final name.
    pub fn resolve_parent<'a>(&self, path: &'a Path) -> VfsResult<(Location, Cow<'a, str>)> {
        let mut custom = self.link_resolver.map(|make| make());
        let mut default = DefaultLinkResolver;
        let resolver = custom.as_deref_mut().unwrap_or(&mut default);
        let mut walk = PathWalk::new(self, ResolveFlags::empty(), resolver, &|_| Ok(()))?;
        let (dir, name) = Self::walk_parent(path, &mut walk)?;
        self.named_parent(dir, name, ResolveFlags::empty())
    }

    /// Resolves a path's parent with restrictions, a link resolver and search
    /// checks. Returns the final name without looking it up.
    pub fn resolve_parent_with_options<'a>(
        &self,
        path: &'a Path,
        flags: ResolveFlags,
        resolver: &mut dyn LinkResolver,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<(Location, Cow<'a, str>)> {
        if path.as_str().is_empty() {
            return Err(VfsError::NotFound);
        }
        let mut walk = PathWalk::new(self, flags, resolver, &check_search)?;
        let (dir, name) = Self::walk_parent(path, &mut walk)?;
        if name.is_some() {
            walk.search(&dir)?;
        }
        self.named_parent(dir, name, flags)
    }

    /// Resolves the parent of a path that must include a final filename.
    /// Does not check whether the final entry already exists.
    pub fn resolve_nonexistent<'a>(&self, path: &'a Path) -> VfsResult<(Location, &'a str)> {
        let mut custom = self.link_resolver.map(|make| make());
        let mut default = DefaultLinkResolver;
        let resolver = custom.as_deref_mut().unwrap_or(&mut default);
        let mut walk = PathWalk::new(self, ResolveFlags::empty(), resolver, &|_| Ok(()))?;
        let (dir, name) = Self::walk_parent(path, &mut walk)?;
        Ok((dir, name.ok_or(VfsError::InvalidInput)?))
    }

    /// Retrieves metadata for the file.
    pub fn metadata(&self, path: impl AsRef<Path>) -> VfsResult<Metadata> {
        self.resolve(path)?.metadata()
    }

    /// Reads the entire contents of a file into a bytes vector.
    pub fn read(&self, path: impl AsRef<Path>) -> VfsResult<Vec<u8>> {
        let mut buf = Vec::new();
        let file = File::open(self, path.as_ref())?;
        (&file)
            .read_to_end(&mut buf)
            .map_err(crate::io_error_to_vfs_error)?;
        Ok(buf)
    }

    /// Reads the entire contents of a file into a string.
    pub fn read_to_string(&self, path: impl AsRef<Path>) -> VfsResult<String> {
        String::from_utf8(self.read(path)?).map_err(|_| VfsError::InvalidData)
    }

    /// Writes a slice as the entire contents of a file.
    ///
    /// This function will create a file if it does not exist, and will entirely
    /// replace its contents if it does.
    pub fn write(&self, path: impl AsRef<Path>, buf: impl AsRef<[u8]>) -> VfsResult<()> {
        let file = File::create(self, path.as_ref())?;
        (&file)
            .write_all(buf.as_ref())
            .map_err(crate::io_error_to_vfs_error)?;
        Ok(())
    }

    /// Returns an iterator over the entries in a directory.
    pub fn read_dir(&self, path: impl AsRef<Path>) -> VfsResult<ReadDir> {
        ReadDir::from_location(self.resolve(path)?)
    }

    /// Returns the canonical, absolute form of a path.
    pub fn canonicalize(&self, path: impl AsRef<Path>) -> VfsResult<PathBuf> {
        self.resolve(path.as_ref())?.absolute_path()
    }

    /// Pivot the root filesystem to `new_root`, moving the old root to
    /// `put_old` (which must be a directory under `new_root`).
    ///
    /// This follows Linux `pivot_root(2)` semantics: after the call the old
    /// root filesystem is accessible at `put_old`, and can be unmounted from
    /// there.
    ///
    /// Note: this method only updates **this** `FsContext`.  The caller must
    /// invoke [`FsContext::propagate_pivot_root`] afterwards to update every
    /// other task whose root / cwd still points at the old root, mirroring
    /// Linux's `chroot_fs_refs()`.
    pub fn pivot_root(
        &mut self,
        new_root: Location,
        put_old: Location,
    ) -> VfsResult<PinnedLocation> {
        let old_root = self.paths.root_dir.clone();
        let old_root_mp = old_root.mountpoint().clone();
        let new_root_mp = new_root.mountpoint().clone();
        let new_root_loc = PinnedLocation::new(new_root_mp.root_location())?;
        #[cfg(feature = "vfs")]
        old_root_mp.pivot_mount_in(&self.paths.mnt_ns, &new_root_mp, &put_old)?;
        #[cfg(not(feature = "vfs"))]
        old_root_mp.pivot_mount(&new_root_mp, &put_old)?;
        let paths = Arc::make_mut(&mut self.paths);
        paths.root_dir = new_root_loc.clone();
        // Only replace cwd if it was pointing at the old root — mirrors
        // Linux's chroot_fs_refs / replace_path semantics.
        if old_root.ptr_eq(&paths.current_dir) {
            paths.current_dir = new_root_loc.clone();
        }
        Ok(new_root_loc)
    }

    /// After a successful [`pivot_root`](Self::pivot_root), propagate the
    /// root / cwd change to **all** other tasks in the same mount namespace.
    ///
    /// This mirrors `chroot_fs_refs()` in Linux's `fs/namespace.c`:
    /// after `pivot_root(2)` reorganises the mount tree the kernel walks
    /// every thread's `fs_struct` and switches any `root` / `pwd` that
    /// pointed at the old root over to the new root.
    ///
    /// * `old_root` – the `Location` of the old root **before** the pivot
    ///   (obtained from `ctx.root_dir().clone()` before calling
    ///   [`pivot_root`](Self::pivot_root)).
    /// * `new_root` – the pinned root returned by [`pivot_root`](Self::pivot_root).
    ///
    /// # Linux semantics
    ///
    /// For each registered `FsContext`, [`Location::ptr_eq`] is used to
    /// compare both mountpoint **and** dentry, mirroring the kernel's
    /// `replace_path()` check `fs->root.mnt == old_root->mnt &&
    /// fs->root.dentry == old_root->dentry`:
    /// - If `root_dir` is exactly `old_root` → set to `new_root`.
    /// - If `current_dir` is exactly `old_root` → set to `new_root`.
    ///
    /// This avoids incorrectly updating tasks that have chroot'd into a
    /// subdirectory of the old root (same mountpoint, different dentry).
    pub fn propagate_pivot_root(
        #[cfg(feature = "vfs")] mount_namespace: &Arc<MountNamespace>,
        old_root: &Location,
        new_root: &PinnedLocation,
    ) {
        let pivot = old_root.mountpoint().domain().extension::<PivotContexts>();
        // Snapshot before locking contexts so dropping an owner never runs
        // under the raw registry lock.
        for ctx_arc in pivot.snapshot() {
            let mut ctx = ctx_arc.lock();
            #[cfg(feature = "vfs")]
            if !Arc::ptr_eq(ctx.mount_namespace(), mount_namespace) {
                continue;
            }

            let update_root = old_root.ptr_eq(ctx.root_dir());
            let update_cwd = old_root.ptr_eq(ctx.current_dir());
            if !update_root && !update_cwd {
                continue;
            }
            let paths = Arc::make_mut(&mut ctx.paths);
            if update_root {
                paths.root_dir = new_root.clone();
            }
            if update_cwd {
                paths.current_dir = new_root.clone();
            }
        }
    }
}

/// Iterator returned by [`FsContext::read_dir`].
pub struct ReadDir {
    dir: Location,
    state: Box<dyn DirectoryReadState>,
    buf: VecDeque<ReadDirEntry>,
    cursor: DirectoryCursor,
    ended: bool,
}

impl ReadDir {
    /// Maximum number of entries to buffer per `read_dir` syscall.
    // TODO: tune this
    pub const BUF_SIZE: usize = 128;

    pub(crate) fn from_location(dir: Location) -> VfsResult<Self> {
        let state = dir.open_directory_read_state()?;
        Ok(Self {
            dir,
            state,
            buf: VecDeque::new(),
            cursor: DirectoryCursor::START,
            ended: false,
        })
    }
}

impl Iterator for ReadDir {
    type Item = VfsResult<ReadDirEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.ended {
            return None;
        }

        if self.buf.is_empty() {
            self.buf.clear();
            let mut invalid_name = false;
            let result = self.dir.read_dir_with_state(
                &mut *self.state,
                self.cursor,
                &mut |name: &[u8], ino: u64, node_type: NodeType, cursor: DirectoryCursor| {
                    if self.buf.len() == Self::BUF_SIZE {
                        return false;
                    }
                    let Ok(name) = core::str::from_utf8(name) else {
                        invalid_name = true;
                        return false;
                    };
                    self.buf.push_back(ReadDirEntry {
                        name: name.to_owned(),
                        ino,
                        node_type,
                        offset: cursor.offset(),
                    });
                    self.cursor = cursor;
                    true
                },
            );

            // We handle errors only if we didn't get any entries
            if self.buf.is_empty() {
                if invalid_name {
                    return Some(Err(VfsError::InvalidData));
                }
                if let Err(err) = result {
                    return Some(Err(err));
                }
                self.ended = true;
                return None;
            }
        }

        self.buf.pop_front().map(Ok)
    }
}

#[cfg(test)]
mod tests {
    use axfs_ng_vfs::{Mountpoint, NodePermission};

    use super::*;
    use crate::test_memory;

    #[test]
    fn stale_shared_context_snapshot_cannot_replace_current_paths() {
        let root = Mountpoint::new_root(&test_memory::tmpfs()).root_location();
        let mut context = FsContext::new(root.clone()).unwrap();
        let destination = context
            .create_dir(
                "/work",
                NodePermission::from_bits_truncate(0o755),
                0,
                0,
                &axfs_ng_vfs::AllowAllPolicy,
            )
            .unwrap();
        let target = PinnedLocation::new(destination).unwrap();
        let stale = context.clone();

        // Two successful updates restore the original cwd without restoring
        // the original context snapshot.
        context.commit_current_dir(&stale, &target).unwrap();
        assert!(stale.current_dir().ptr_eq(&root));
        let latest = context.clone();
        let original = PinnedLocation::new(root.clone()).unwrap();
        context.commit_current_dir(&latest, &original).unwrap();
        assert!(latest.current_dir().ptr_eq(&target));

        assert!(matches!(
            context.commit_root_dir(&stale, &target),
            Err(VfsError::WouldBlock)
        ));
        assert!(context.root_dir().ptr_eq(&root));
        assert!(context.current_dir().ptr_eq(&root));

        let latest = context.clone();
        context.commit_root_dir(&latest, &target).unwrap();
        assert!(context.root_dir().ptr_eq(&target));
        assert!(context.current_dir().ptr_eq(&root));
    }

    #[test]
    fn private_contexts_keep_mounts_busy_until_root_and_cwd_are_released() {
        let root = Mountpoint::new_root(&test_memory::tmpfs()).root_location();
        let mut cwd = FsContext::new(root.clone()).unwrap();
        let mount_dir = cwd
            .create_dir(
                "/mnt",
                NodePermission::from_bits_truncate(0o755),
                0,
                0,
                &axfs_ng_vfs::AllowAllPolicy,
            )
            .unwrap();
        let mounted = mount_dir
            .mount(&test_memory::tmpfs())
            .unwrap()
            .root_location();
        let chroot = FsContext::new(mounted.clone()).unwrap();
        assert_eq!(mounted.unmount(), Err(VfsError::ResourceBusy));

        cwd.set_current_dir(mounted.clone()).unwrap();
        drop(chroot);
        assert_eq!(mounted.unmount(), Err(VfsError::ResourceBusy));

        cwd.set_current_dir(root).unwrap();
        mounted.unmount().unwrap();
    }
}
