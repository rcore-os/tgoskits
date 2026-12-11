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
#[cfg(feature = "vfs")]
use axfs_ng_vfs::MountNamespace;
use axfs_ng_vfs::{
    AccessPolicy, CreateAttr, CreateSpec, DirectoryCursor, DirectoryReadState, Location, Metadata,
    NamespaceOutcome, NodePermission, NodeType, PinnedLocation, RenameEffect, RenameOptions,
    RenameReport, RenameSlotEffect, VfsError, VfsResult,
    path::{Path, PathBuf},
};

use super::{
    DefaultLinkResolver, LinkResolver, ResolveFlags,
    walk::{PathWalk, PreparedPath, WalkIntent, lookup_result},
};
use crate::{
    file::File,
    os::sync::{Mutex, RawSpinLock},
};

type SearchCheck<'a> = Option<&'a dyn Fn(&Location) -> VfsResult<()>>;

#[derive(Default)]
pub(super) struct SearchObserver<'a, 'trace> {
    check: SearchCheck<'a>,
    trace: Option<&'trace mut Vec<Location>>,
}

impl SearchObserver<'_, '_> {
    pub(super) fn search(&mut self, directory: &Location) -> VfsResult<()> {
        directory.check_is_dir()?;
        if let Some(check) = self.check {
            check(directory)?;
        }
        if let Some(trace) = &mut self.trace {
            trace.push(directory.clone());
        }
        Ok(())
    }
}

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
    #[cfg(feature = "vfs")]
    mnt_ns: Arc<MountNamespace>,
    root_dir: PinnedLocation,
    current_dir: PinnedLocation,
    /// Changes with every publication of root, cwd, or namespace. Shared
    /// contexts publish these paths and their generation under one mutex.
    paths_generation: u64,
    /// The directory at which relative-path permission checks must stop.
    ///
    /// A context created for an `*at` call carries its directory fd here. This
    /// is deliberately separate from `root_dir`: the fd supplies a path-walk
    /// starting point, not a process root or a `..`-containment boundary.
    permission_root: Option<PinnedLocation>,
    link_resolver: Option<fn() -> Box<dyn LinkResolver>>,
}

impl FsContext {
    /// Publishes a shared context for pivot-root updates.
    ///
    /// Every independently owned context, including an unshared replacement,
    /// must enter through this method. Clones of the returned Arc share the
    /// same registration; its weak entry expires after the last owner leaves.
    pub fn into_shared(self) -> Arc<Mutex<Self>> {
        let pivot = self
            .root_dir
            .mountpoint()
            .domain()
            .extension::<PivotContexts>();
        let context = Arc::new(Mutex::new(self));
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
                root_dir: root_dir.clone(),
                current_dir: root_dir,
                paths_generation: 0,
                permission_root: None,
                link_resolver: None,
            })
        }
    }

    #[cfg(feature = "vfs")]
    fn new_in_namespace(mnt_ns: Arc<MountNamespace>, root_dir: PinnedLocation) -> Self {
        Self {
            root_dir: root_dir.clone(),
            current_dir: root_dir,
            paths_generation: 0,
            permission_root: None,
            link_resolver: None,
            mnt_ns,
        }
    }

    /// Returns the mount namespace backing this filesystem context.
    #[cfg(feature = "vfs")]
    pub fn mount_namespace(&self) -> &Arc<MountNamespace> {
        &self.mnt_ns
    }

    /// Returns a reference to the root directory.
    pub fn root_dir(&self) -> &Location {
        &self.root_dir
    }

    /// Returns a reference to the current working directory.
    pub fn current_dir(&self) -> &Location {
        &self.current_dir
    }

    /// Checks a snapshot taken from this context before publishing an update.
    ///
    /// Returns `WouldBlock` if this context published root, cwd, or namespace
    /// changes since `snapshot`, even when the original paths were restored.
    /// Call under the same context lock used for the update. This does not
    /// validate the topology of the referenced mounts or dentries.
    pub fn check_snapshot(&self, snapshot: &Self) -> VfsResult<()> {
        if self.paths_generation != snapshot.paths_generation
            || !self.root_dir.ptr_eq(&snapshot.root_dir)
            || !self.current_dir.ptr_eq(&snapshot.current_dir)
        {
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
        self.paths_changed();
        Ok(core::mem::replace(&mut self.root_dir, target.clone()))
    }

    fn paths_changed(&mut self) {
        // A single snapshot cannot survive 2^64 context publications.
        self.paths_generation = self.paths_generation.wrapping_add(1);
    }

    fn replace_current_dir(&mut self, target: PinnedLocation) -> PinnedLocation {
        self.paths_changed();
        core::mem::replace(&mut self.current_dir, target)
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
            root_dir: self.root_dir.clone(),
            current_dir: PinnedLocation::new(current_dir)?,
            paths_generation: self.paths_generation,
            permission_root: self.permission_root.clone(),
            link_resolver: self.link_resolver,
            #[cfg(feature = "vfs")]
            mnt_ns: self.mnt_ns.clone(),
        })
    }

    /// Returns a context whose relative paths and permission checks start at
    /// an already opened directory.
    pub fn with_dirfd(&self, dirfd: Location) -> VfsResult<Self> {
        let mut context = self.with_current_dir(dirfd)?;
        context.permission_root = Some(context.current_dir.clone());
        Ok(context)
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

    /// Returns the directory boundary used for relative-path permissions.
    pub fn permission_boundary(&self) -> Option<&Location> {
        self.permission_root.as_deref()
    }

    /// Rebind this context to a freshly cloned mount namespace.
    #[cfg(feature = "vfs")]
    pub fn unshare_mount_namespace(&mut self) -> VfsResult<()> {
        let mut root = self.root_dir.clone();
        let mut cwd = self.current_dir.clone();
        let mut boundary = self.permission_root.clone();
        let namespace = match &mut boundary {
            Some(boundary) => self
                .mnt_ns
                .clone_with_locations(&mut [&mut root, &mut cwd, boundary]),
            None => self.mnt_ns.clone_with_locations(&mut [&mut root, &mut cwd]),
        }?;
        self.mnt_ns = namespace;
        self.root_dir = root;
        self.current_dir = cwd;
        self.permission_root = boundary;
        self.paths_changed();
        Ok(())
    }

    /// Enters an existing mount namespace at its root.
    #[cfg(feature = "vfs")]
    pub fn set_mount_namespace(&mut self, new_ns: Arc<MountNamespace>) -> VfsResult<()> {
        if !Arc::ptr_eq(
            self.mnt_ns.root_mount().domain(),
            new_ns.root_mount().domain(),
        ) {
            return Err(VfsError::CrossesDevices);
        }
        let new_root = new_ns.pin_root()?;
        let mut replacement = Self::new_in_namespace(new_ns, new_root);
        replacement.paths_generation = self.paths_generation;
        replacement.paths_changed();
        *self = replacement;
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
        let mut walk = PathWalk::new(
            self,
            ResolveFlags::empty(),
            resolver,
            SearchObserver {
                check: Some(&check_search),
                ..Default::default()
            },
        )?;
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
        walk: &mut PathWalk<'_, '_, '_>,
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
        observer: SearchObserver<'_, '_>,
    ) -> VfsResult<Location> {
        let mut custom = self.link_resolver.map(|make| make());
        let mut default = DefaultLinkResolver;
        let resolver = custom.as_deref_mut().unwrap_or(&mut default);
        let mut walk = PathWalk::new(self, ResolveFlags::empty(), resolver, observer)?;
        lookup_result(walk.resolve(path, follow_final))
    }

    fn resolve_traced(
        &self,
        path: &Path,
        follow_final: bool,
        check: SearchCheck<'_>,
    ) -> VfsResult<(Location, Vec<Location>)> {
        let mut trace = Vec::new();
        let observer = SearchObserver {
            check,
            trace: Some(&mut trace),
        };
        let location = self.resolve_entry(path, follow_final, observer)?;
        Ok((location, trace))
    }

    /// Resolves a path starting from the current directory.
    pub fn resolve(&self, path: impl AsRef<Path>) -> VfsResult<Location> {
        self.resolve_entry(path.as_ref(), true, SearchObserver::default())
    }

    /// Resolves a path without following its final symlink unless the path
    /// requires a directory.
    pub fn resolve_no_follow(&self, path: impl AsRef<Path>) -> VfsResult<Location> {
        self.resolve_entry(path.as_ref(), false, SearchObserver::default())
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
        let observer = SearchObserver {
            check: Some(&check_search),
            ..Default::default()
        };
        let mut walk = PathWalk::new(self, flags, resolver, observer)?;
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
        let observer = SearchObserver {
            check: Some(&check_search),
            ..Default::default()
        };
        let mut walk = PathWalk::new(self, flags, resolver, observer)?;
        lookup_result(walk.resolve(path.as_ref(), false))
    }

    /// Resolves and traces directory searches, accepting a caller-owned terminal
    /// object only when no path components or directory requirements remain.
    /// `Break` owns the object; it must not be looked up again by name.
    pub fn resolve_with_terminal<T>(
        &self,
        path: impl AsRef<Path>,
        flags: ResolveFlags,
        follow_final: bool,
        resolver: &mut dyn LinkResolver<T>,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<(ControlFlow<T, Location>, Vec<Location>)> {
        let mut trace = Vec::new();
        let observer = SearchObserver {
            check: Some(&check_search),
            trace: Some(&mut trace),
        };
        let result =
            PathWalk::new(self, flags, resolver, observer)?.resolve(path.as_ref(), follow_final)?;
        Ok((result, trace))
    }

    /// Prepares a path without creating, pinning, opening or truncating it.
    /// Search policy and the typed resolver run outside the namespace gate.
    pub fn prepare_path<T>(
        &self,
        path: impl AsRef<Path>,
        flags: ResolveFlags,
        intent: WalkIntent,
        resolver: &mut dyn LinkResolver<T>,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<PreparedPath<T>> {
        let observer = SearchObserver {
            check: Some(&check_search),
            trace: None,
        };
        PathWalk::new(self, flags, resolver, observer)?.prepare(path.as_ref(), intent)
    }

    /// Resolves a path and records every directory searched during traversal.
    pub fn resolve_with_search(
        &self,
        path: impl AsRef<Path>,
    ) -> VfsResult<(Location, Vec<Location>)> {
        self.resolve_traced(path.as_ref(), true, None)
    }

    /// Resolves a path without following its final symlink and records each
    /// directory searched during traversal.
    pub fn resolve_no_follow_with_search(
        &self,
        path: impl AsRef<Path>,
    ) -> VfsResult<(Location, Vec<Location>)> {
        self.resolve_traced(path.as_ref(), false, None)
    }

    /// Resolves a path's parent and records every directory searched during traversal.
    pub fn resolve_parent_with_search<'a>(
        &self,
        path: &'a Path,
    ) -> VfsResult<(Location, Cow<'a, str>, Vec<Location>)> {
        self.resolve_parent_with_search_checked(path, |_| Ok(()))
    }

    /// Resolves a path's parent while checking each directory immediately
    /// before it is searched. The trace can also enforce a dirfd boundary.
    pub fn resolve_parent_with_search_checked<'a>(
        &self,
        path: &'a Path,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<(Location, Cow<'a, str>, Vec<Location>)> {
        if path.as_str().is_empty() {
            return Err(VfsError::NotFound);
        }
        let mut trace = Vec::new();
        let mut custom = self.link_resolver.map(|make| make());
        let mut default = DefaultLinkResolver;
        let resolver = custom.as_deref_mut().unwrap_or(&mut default);
        let observer = SearchObserver {
            check: Some(&check_search),
            trace: Some(&mut trace),
        };
        let mut walk = PathWalk::new(self, ResolveFlags::empty(), resolver, observer)?;
        let (dir, name) = Self::walk_parent(path, &mut walk)?;
        if name.is_some() {
            walk.observer.search(&dir)?;
        }
        let (parent, name) = self.named_parent(dir, name, false)?;
        Ok((parent, name, trace))
    }

    /// Resolves and records the searched directories, checking each before lookup.
    pub fn resolve_with_search_checked(
        &self,
        path: impl AsRef<Path>,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<(Location, Vec<Location>)> {
        self.resolve_traced(path.as_ref(), true, Some(&check_search))
    }

    /// Resolves without following the final symlink, checking and recording
    /// each searched directory.
    pub fn resolve_no_follow_with_search_checked(
        &self,
        path: impl AsRef<Path>,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<(Location, Vec<Location>)> {
        self.resolve_traced(path.as_ref(), false, Some(&check_search))
    }

    /// Resolves a path while checking each searched directory before traversal.
    pub fn resolve_checked(
        &self,
        path: impl AsRef<Path>,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<Location> {
        self.resolve_entry(
            path.as_ref(),
            true,
            SearchObserver {
                check: Some(&check_search),
                ..Default::default()
            },
        )
    }

    /// Resolves with search checks while leaving the final symlink intact
    /// unless a directory is required.
    pub fn resolve_no_follow_checked(
        &self,
        path: impl AsRef<Path>,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<Location> {
        self.resolve_entry(
            path.as_ref(),
            false,
            SearchObserver {
                check: Some(&check_search),
                ..Default::default()
            },
        )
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
        scoped: bool,
    ) -> VfsResult<(Location, Cow<'a, str>)> {
        if let Some(name) = name {
            return Ok((dir, Cow::Borrowed(name)));
        }
        if scoped && Self::at_lookup_root(&dir, self.current_dir()) {
            return Ok((dir, Cow::Borrowed(".")));
        }
        if !scoped && Self::at_lookup_root(&dir, self.root_dir()) {
            return Err(VfsError::InvalidInput);
        }
        let parent = dir.parent().ok_or(VfsError::InvalidInput)?;
        Ok((parent, dir.name().into_owned().into()))
    }

    /// Resolves a path starting from the current directory and returns its
    /// parent with the final name.
    pub fn resolve_parent<'a>(&self, path: &'a Path) -> VfsResult<(Location, Cow<'a, str>)> {
        let mut custom = self.link_resolver.map(|make| make());
        let mut default = DefaultLinkResolver;
        let resolver = custom.as_deref_mut().unwrap_or(&mut default);
        let mut walk = PathWalk::new(
            self,
            ResolveFlags::empty(),
            resolver,
            SearchObserver::default(),
        )?;
        let (dir, name) = Self::walk_parent(path, &mut walk)?;
        self.named_parent(dir, name, false)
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
        let observer = SearchObserver {
            check: Some(&check_search),
            ..Default::default()
        };
        let mut walk = PathWalk::new(self, flags, resolver, observer)?;
        let (dir, name) = Self::walk_parent(path, &mut walk)?;
        if name.is_some() {
            walk.observer.search(&dir)?;
        }
        self.named_parent(dir, name, walk.scoped())
    }

    /// Resolves the parent of a path that must include a final filename.
    /// Does not check whether the final entry already exists.
    pub fn resolve_nonexistent<'a>(&self, path: &'a Path) -> VfsResult<(Location, &'a str)> {
        let mut custom = self.link_resolver.map(|make| make());
        let mut default = DefaultLinkResolver;
        let resolver = custom.as_deref_mut().unwrap_or(&mut default);
        let mut walk = PathWalk::new(
            self,
            ResolveFlags::empty(),
            resolver,
            SearchObserver::default(),
        )?;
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

    /// Checks one DAC permission class for a filesystem location.
    pub fn check_permission(
        location: &Location,
        policy: &dyn AccessPolicy,
        required: NodePermission,
    ) -> VfsResult<()> {
        policy.check_access(location, required)
    }

    /// Check execute/search permission up to the selected path boundary.
    pub fn check_search_path(
        &self,
        directory: &Location,
        boundary: Option<&Location>,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        let is_boundary = |location: &Location| {
            boundary.is_some_and(|boundary| location.ptr_eq(boundary))
                || location.ptr_eq(&self.root_dir)
        };
        let mut current = directory.clone();
        loop {
            Self::check_permission(&current, policy, NodePermission::OTHER_EXEC)?;
            if is_boundary(&current) {
                return Ok(());
            }
            if current.is_root_of_mount() {
                // A mount can cover the saved process root or dirfd boundary.
                // Check those identities before parent() skips past them, but
                // do not require search permission on hidden covered inodes.
                let mut covered = current.mountpoint().location();
                while let Some(location) = covered {
                    if is_boundary(&location) {
                        return Ok(());
                    }
                    if !location.is_root_of_mount() {
                        break;
                    }
                    covered = location.mountpoint().location();
                }
            }
            current = current.parent().ok_or(VfsError::InvalidInput)?;
        }
    }

    fn check_mutation_parent_with_boundary(
        &self,
        directory: &Location,
        boundary: Option<&Location>,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        self.check_search_path(directory, boundary, policy)?;
        Self::check_permission(directory, policy, NodePermission::OTHER_WRITE)
    }

    /// Check search permission for every directory visited by path lookup.
    pub(crate) fn check_search_trace(
        &self,
        searched: &[Location],
        boundary: Option<&Location>,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        for directory in searched {
            self.check_search_path(directory, boundary, policy)?;
        }
        Ok(())
    }

    fn check_mutation_parent_with_boundary_and_search(
        &self,
        directory: &Location,
        searched: &[Location],
        boundary: Option<&Location>,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        self.check_search_trace(searched, boundary, policy)?;
        self.check_mutation_parent_with_boundary(directory, boundary, policy)
    }

    /// Check a mutation parent and every directory traversed to reach it.
    pub(crate) fn check_mutation_parent_with_search(
        &self,
        directory: &Location,
        searched: &[Location],
        policy: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        self.check_mutation_parent_with_boundary_and_search(
            directory,
            searched,
            self.permission_root.as_deref(),
            policy,
        )
    }

    /// Removes a file from the filesystem.
    pub fn remove_file(&self, path: impl AsRef<Path>, policy: &dyn AccessPolicy) -> VfsResult<()> {
        let (entry, searched) = self
            .resolve_no_follow_with_search_checked(path.as_ref(), |directory| {
                self.check_search_path(directory, self.permission_root.as_deref(), policy)
            })?;
        if entry.ptr_eq(&self.root_dir) {
            return Err(VfsError::IsADirectory);
        }
        // The final entry is already known to be a directory. Classify this
        // before consulting its physical parent: an opened dirfd may remain
        // usable after that parent loses search permission.
        if entry.is_dir() {
            return Err(VfsError::IsADirectory);
        }
        let directory = entry.parent().ok_or(VfsError::IsADirectory)?;
        self.check_mutation_parent_with_search(&directory, &searched, policy)?;
        policy.check_sticky_delete(&directory, &entry)?;
        directory.unlink(&entry.name(), false)
    }

    /// Removes a directory from the filesystem.
    pub fn remove_dir(&self, path: impl AsRef<Path>, policy: &dyn AccessPolicy) -> VfsResult<()> {
        let path = path.as_ref();
        // Path components normalize away trailing dots. Linux classifies the
        // final component before normalization, after resolving its parent.
        let trimmed = path.as_str().trim_end_matches('/');
        let last = trimmed.rsplit('/').next().unwrap_or("");
        if matches!(last, "." | "..") {
            // For an exact dirfd-relative `.`/`..`, the final object is
            // determined at the open directory boundary. Do not walk its
            // physical parent, which may have become unsearchable after the
            // dirfd was opened.
            if matches!(trimmed, "." | "..") {
                return Err(if last == "." {
                    VfsError::InvalidInput
                } else {
                    VfsError::DirectoryNotEmpty
                });
            }
            let (_, searched) = self.resolve_no_follow_with_search_checked(path, |directory| {
                self.check_search_path(directory, self.permission_root.as_deref(), policy)
            })?;
            self.check_search_trace(&searched, self.permission_root.as_deref(), policy)?;
            return Err(if last == "." {
                VfsError::InvalidInput
            } else {
                VfsError::DirectoryNotEmpty
            });
        }

        let (entry, searched) = self.resolve_no_follow_with_search_checked(path, |directory| {
            self.check_search_path(directory, self.permission_root.as_deref(), policy)
        })?;
        if entry.ptr_eq(&self.root_dir) || entry.is_root_of_mount() {
            return Err(VfsError::ResourceBusy);
        }
        let directory = entry.parent().ok_or(VfsError::ResourceBusy)?;
        self.check_mutation_parent_with_search(&directory, &searched, policy)?;
        policy.check_sticky_delete(&directory, &entry)?;
        let dir = entry.entry().as_dir()?;
        if dir.has_children()? {
            return Err(VfsError::DirectoryNotEmpty);
        }
        directory.unlink(&entry.name(), true)
    }

    /// Renames a file or directory to a new name, replacing the original file
    /// if `to` already exists.
    pub fn rename(
        &self,
        from: impl AsRef<Path>,
        to: impl AsRef<Path>,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        self.rename_with_options(from, to, RenameOptions::REPLACE, policy)
    }

    /// Renames a path with typed `renameat2` behavior.
    pub fn rename_with_options(
        &self,
        from: impl AsRef<Path>,
        to: impl AsRef<Path>,
        options: RenameOptions,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        let (src_dir, src_name, src_searched) = self
            .resolve_parent_with_search_checked(from.as_ref(), |directory| {
                Self::check_permission(directory, policy, NodePermission::OTHER_EXEC)
            })?;
        let (dst_dir, dst_name, dst_searched) = self
            .resolve_parent_with_search_checked(to.as_ref(), |directory| {
                Self::check_permission(directory, policy, NodePermission::OTHER_EXEC)
            })?;
        self.rename_locations_with_boundaries_and_search(
            (&src_dir, &src_name),
            (&dst_dir, &dst_name),
            options,
            (
                self.permission_root.as_deref(),
                self.permission_root.as_deref(),
            ),
            (&src_searched, &dst_searched),
            policy,
        )
    }

    /// Rename already resolved entries after applying directory authorization.
    pub fn rename_locations(
        &self,
        src_dir: &Location,
        src_name: &str,
        dst_dir: &Location,
        dst_name: &str,
        options: RenameOptions,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        self.rename_locations_with_boundaries(
            (src_dir, src_name),
            (dst_dir, dst_name),
            options,
            (
                self.permission_root.as_deref(),
                self.permission_root.as_deref(),
            ),
            policy,
        )
    }

    /// Compatibility entry retaining the caller's path-boundary parameters.
    /// Admission checks actual searches and selected parents, not ancestors
    /// which the request never traversed.
    pub fn rename_locations_with_boundaries(
        &self,
        source: (&Location, &str),
        destination: (&Location, &str),
        options: RenameOptions,
        boundaries: (Option<&Location>, Option<&Location>),
        policy: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        let (src_dir, src_name) = source;
        let (dst_dir, dst_name) = destination;
        self.rename_locations_with_boundaries_and_search(
            (src_dir, src_name),
            (dst_dir, dst_name),
            options,
            boundaries,
            (&[], &[]),
            policy,
        )
    }

    pub fn rename_locations_with_boundaries_and_search(
        &self,
        source: (&Location, &str),
        destination: (&Location, &str),
        options: RenameOptions,
        boundaries: (Option<&Location>, Option<&Location>),
        searches: (&[Location], &[Location]),
        policy: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        self.rename_locations_with_effect(
            source,
            destination,
            options,
            boundaries,
            searches,
            policy,
        )?
        .status
    }

    /// Returns the authoritative namespace effect after one checked rename.
    /// Policy runs outside the gate; the writer verifies the observed epoch
    /// before reselecting canonical slots and publishing the native effect.
    pub fn rename_locations_with_effect(
        &self,
        source: (&Location, &str),
        destination: (&Location, &str),
        options: RenameOptions,
        _boundaries: (Option<&Location>, Option<&Location>),
        searches: (&[Location], &[Location]),
        policy: &dyn AccessPolicy,
    ) -> VfsResult<NamespaceOutcome<RenameEffect>> {
        let (src_dir, src_name) = source;
        let (dst_dir, dst_name) = destination;
        for (directory, searched) in [(src_dir, searches.0), (dst_dir, searches.1)] {
            for actual in searched {
                Self::check_permission(actual, policy, NodePermission::OTHER_EXEC)?;
            }
            Self::check_permission(directory, policy, NodePermission::OTHER_EXEC)?;
        }

        let src_node = src_dir.entry().as_dir()?;
        let dst_node = dst_dir.entry().as_dir()?;
        let domain = src_dir.mountpoint().domain().clone();
        let (epoch, source, destination) = {
            let read = domain.read_namespace();
            src_dir.validate_namespace_origin_in(read.access())?;
            dst_dir.validate_namespace_origin_in(read.access())?;
            // Namespace mutation addresses the backing slots, not a covering
            // mount root selected by a pathname lookup.
            let source = src_node.lookup_in(read.access(), src_name);
            let destination = dst_node.lookup_in(read.access(), dst_name);
            (read.epoch(), source, destination)
        };
        // All selected owners outlive the read guard, including lookup errors.
        let source = source?;
        let destination = match destination {
            Ok(entry) => Some(entry),
            Err(VfsError::NotFound) => None,
            Err(error) => return Err(error),
        };
        if options.no_replace() && destination.is_some() {
            return Err(VfsError::AlreadyExists);
        }
        Self::check_permission(src_dir, policy, NodePermission::OTHER_WRITE)?;
        Self::check_permission(dst_dir, policy, NodePermission::OTHER_WRITE)?;

        // Native same-filesystem inode equality is used only for the ordinary
        // hardlink no-op's sticky-rule ordering, never to infer dentry moves.
        // The VFS still determines and returns the actual effect under writer.
        let same_inode_noop = options == RenameOptions::REPLACE
            && Arc::ptr_eq(src_dir.mountpoint(), dst_dir.mountpoint())
            && destination
                .as_ref()
                .is_some_and(|target| target.inode() == source.inode());
        if !same_inode_noop {
            let selected = Location::new(src_dir.mountpoint().clone(), source);
            policy.check_sticky_delete(src_dir, &selected)?;
            if !options.no_replace()
                && let Some(target) = destination
            {
                let selected = Location::new(dst_dir.mountpoint().clone(), target);
                policy.check_sticky_delete(dst_dir, &selected)?;
            }
        }

        let mut write = domain.write_if_epoch(epoch)?;
        src_dir.validate_namespace_origin_in(write.access())?;
        dst_dir.validate_namespace_origin_in(write.access())?;
        // Admit normal unmount exactly once while the writer excludes mount
        // publication; both parents must use the very same mount lease.
        let source_pin = PinnedLocation::new(src_dir.clone())?;
        let target_pin = source_pin.with_same_mount(dst_dir.clone())?;
        let outcome = source_pin.rename_in(&mut write, src_name, &target_pin, dst_name, options);
        drop(write);
        drop(target_pin);
        drop(source_pin);
        outcome
    }

    /// Migration bridge for the remaining legacy report consumer.
    ///
    /// Stable dentry positions have already been published by the real writer.
    /// No legacy slot or move evidence is reconstructed from that effect.
    pub fn rename_locations_with_report(
        &self,
        source: (&Location, &str),
        destination: (&Location, &str),
        options: RenameOptions,
        boundaries: (Option<&Location>, Option<&Location>),
        searches: (&[Location], &[Location]),
        policy: &dyn AccessPolicy,
    ) -> VfsResult<RenameReport<Location>> {
        let outcome = self.rename_locations_with_effect(
            source,
            destination,
            options,
            boundaries,
            searches,
            policy,
        )?;
        Ok(RenameReport {
            status: outcome.status,
            commit: None,
            slots: [RenameSlotEffect::Unknown, RenameSlotEffect::Unknown],
            moves: [None, None],
        })
    }

    /// Creates a new, empty directory at the provided path.
    pub fn create_dir(
        &self,
        path: impl AsRef<Path>,
        mode: NodePermission,
        uid: u32,
        gid: u32,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        let path = path.as_ref();
        if path.as_str().is_empty() {
            return Err(VfsError::NotFound);
        }
        self.create_node(
            path,
            CreateSpec::Directory,
            CreateAttr::new(mode, uid, gid),
            policy,
        )
    }

    /// Creates a new hard link on the filesystem.
    pub fn link(
        &self,
        old_path: impl AsRef<Path>,
        new_path: impl AsRef<Path>,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        let (old, old_searched) = self
            .resolve_with_search_checked(old_path.as_ref(), |directory| {
                self.check_search_path(directory, self.permission_root.as_deref(), policy)
            })?;
        let (new_dir, new_name, new_searched) = self
            .resolve_parent_with_search_checked(new_path.as_ref(), |directory| {
                self.check_search_path(directory, self.permission_root.as_deref(), policy)
            })?;
        self.link_locations_with_boundaries_and_search(
            (&old, &old_searched),
            (&new_dir, &new_name, &new_searched),
            (
                self.permission_root.as_deref(),
                self.permission_root.as_deref(),
            ),
            policy,
        )
    }

    /// Create a hard link between already resolved locations.
    pub fn link_locations(
        &self,
        old: &Location,
        new_dir: &Location,
        new_name: &str,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        self.link_locations_with_boundaries_and_search(
            (old, &[]),
            (new_dir, new_name, &[]),
            (
                self.permission_root.as_deref(),
                self.permission_root.as_deref(),
            ),
            policy,
        )
    }

    /// Create a hard link with independent source and destination path
    /// permission boundaries.
    pub fn link_locations_with_boundaries(
        &self,
        old: &Location,
        new_dir: &Location,
        new_name: &str,
        old_boundary: Option<&Location>,
        new_boundary: Option<&Location>,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        self.link_locations_with_boundaries_and_search(
            (old, &[]),
            (new_dir, new_name, &[]),
            (old_boundary, new_boundary),
            policy,
        )
    }

    pub fn link_locations_with_boundaries_and_search(
        &self,
        source: (&Location, &[Location]),
        destination: (&Location, &str, &[Location]),
        boundaries: (Option<&Location>, Option<&Location>),
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        let (old, old_search) = source;
        let (new_dir, new_name, new_search) = destination;
        let (old_boundary, new_boundary) = boundaries;
        // A directory cannot be hard-linked. Check this before inspecting
        // the source parent: `linkat(dirfd, ".", ...)` must not re-walk a
        // parent outside the dirfd permission boundary.
        if old.is_dir() {
            return Err(VfsError::OperationNotPermitted);
        }
        self.check_search_trace(old_search, old_boundary, policy)?;
        self.check_search_trace(new_search, new_boundary, policy)?;
        // An existing target takes precedence over an unwritable parent.
        match new_dir.lookup_no_follow(new_name) {
            Ok(_) => return Err(VfsError::AlreadyExists),
            Err(VfsError::NotFound) => {}
            Err(error) => return Err(error),
        }
        self.check_mutation_parent_with_boundary_and_search(
            new_dir,
            new_search,
            new_boundary,
            policy,
        )?;
        policy.check_hard_link(old)?;
        new_dir.link(new_name, old)
    }

    /// Creates a new symbolic link on the filesystem.
    pub fn symlink(
        &self,
        target: impl AsRef<str>,
        link_path: impl AsRef<Path>,
        uid: u32,
        gid: u32,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        self.create_node(
            link_path,
            CreateSpec::Symlink {
                target: target.as_ref(),
            },
            CreateAttr::new(NodePermission::default(), uid, gid),
            policy,
        )
    }

    /// Creates a node after checking the parent directory permissions.
    pub fn create_node(
        &self,
        path: impl AsRef<Path>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        let (dir, name, searched) = self
            .resolve_parent_with_search_checked(path.as_ref(), |directory| {
                self.check_search_path(directory, self.permission_root.as_deref(), policy)
            })?;
        match dir.lookup_no_follow(&name) {
            Ok(_) => return Err(VfsError::AlreadyExists),
            Err(VfsError::NotFound) => {}
            Err(error) => return Err(error),
        }
        self.check_mutation_parent_with_search(&dir, &searched, policy)?;
        dir.create(&name, spec, attr)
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
        let old_root = self.root_dir.clone();
        let old_root_mp = self.root_dir.mountpoint().clone();
        let new_root_mp = new_root.mountpoint().clone();
        let new_root_loc = PinnedLocation::new(new_root_mp.root_location())?;
        old_root_mp.pivot_mount(&new_root_mp, &put_old)?;
        self.root_dir = new_root_loc.clone();
        // Only replace cwd if it was pointing at the old root — mirrors
        // Linux's chroot_fs_refs / replace_path semantics.
        if old_root.ptr_eq(&self.current_dir) {
            self.current_dir = new_root_loc.clone();
        }
        self.paths_changed();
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

            let update_root = old_root.ptr_eq(&ctx.root_dir);
            let update_cwd = old_root.ptr_eq(&ctx.current_dir);

            if update_root {
                ctx.root_dir = new_root.clone();
            }
            if update_cwd {
                ctx.current_dir = new_root.clone();
            }
            if update_root || update_cwd {
                ctx.paths_changed();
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
    use axfs_ng_vfs::Mountpoint;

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
        let latest = context.clone();
        let original = PinnedLocation::new(root.clone()).unwrap();
        context.commit_current_dir(&latest, &original).unwrap();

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
