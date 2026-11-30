use alloc::{
    borrow::{Cow, ToOwned},
    boxed::Box,
    collections::vec_deque::VecDeque,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};

use ax_io::{Read, Write};
use ax_lazyinit::OnceLock;
#[cfg(feature = "vfs")]
use axfs_ng_vfs::MountNamespace;
use axfs_ng_vfs::{
    DirectoryCursor, DirectoryReadState, Location, Metadata, MutationCredentials, NodePermission,
    NodeType, PinnedLocation, RenameOptions, VfsError, VfsResult,
    path::{Component, Components, Path, PathBuf},
};

use crate::{
    file::File,
    os::sync::{Mutex, RawSpinLock},
};

type SearchCheck<'a> = Option<&'a dyn Fn(&Location) -> VfsResult<()>>;

#[derive(Clone, Copy)]
enum LookupScope {
    ProcessRoot,
    BeneathNoSymlinks,
}

trait ResolveObserver {
    fn search(&mut self, directory: &Location) -> VfsResult<()>;
}

#[derive(Default)]
struct SearchObserver<'a, 'trace> {
    check: SearchCheck<'a>,
    trace: Option<&'trace mut Vec<Location>>,
}

impl ResolveObserver for SearchObserver<'_, '_> {
    fn search(&mut self, directory: &Location) -> VfsResult<()> {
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
    /// The directory at which relative-path permission checks must stop.
    ///
    /// A context created for an `*at` call carries its directory fd here. This
    /// is deliberately separate from `root_dir`: the fd supplies a path-walk
    /// starting point, not a process root or a `..`-containment boundary.
    permission_root: Option<PinnedLocation>,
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
                permission_root: None,
            })
        }
    }

    #[cfg(feature = "vfs")]
    fn new_in_namespace(mnt_ns: Arc<MountNamespace>, root_dir: PinnedLocation) -> Self {
        Self {
            root_dir: root_dir.clone(),
            current_dir: root_dir,
            permission_root: None,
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

    /// Changes the current working directory to `current_dir`.
    pub fn set_current_dir(&mut self, current_dir: Location) -> VfsResult<()> {
        current_dir.check_is_dir()?;
        self.current_dir = PinnedLocation::new(current_dir)?;
        Ok(())
    }

    /// Changes the process root without changing its cwd or mount namespace.
    pub fn set_root_dir(&mut self, root_dir: Location) -> VfsResult<()> {
        root_dir.check_is_dir()?;
        self.root_dir = PinnedLocation::new(root_dir)?;
        Ok(())
    }

    /// Returns a new context that shares the same root but uses `current_dir` as
    /// the working directory.
    pub fn with_current_dir(&self, current_dir: Location) -> VfsResult<Self> {
        current_dir.check_is_dir()?;
        Ok(Self {
            root_dir: self.root_dir.clone(),
            current_dir: PinnedLocation::new(current_dir)?,
            permission_root: self.permission_root.clone(),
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
        *self = Self::new_in_namespace(new_ns, new_root);
        Ok(())
    }

    /// Attempts to resolve a possible symlink relative to the current directory.
    pub fn try_resolve_symlink(
        &self,
        loc: Location,
        follow_count: &mut usize,
    ) -> VfsResult<Location> {
        self.follow_link(
            &self.current_dir,
            loc,
            follow_count,
            &mut SearchObserver::default(),
        )
    }

    /// Resolves a possible symlink while checking each directory it searches.
    pub fn try_resolve_symlink_checked(
        &self,
        loc: Location,
        follow_count: &mut usize,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<Location> {
        let mut observer = SearchObserver {
            check: Some(&check_search),
            trace: None,
        };
        self.follow_link(&self.current_dir, loc, follow_count, &mut observer)
    }

    fn follow_link(
        &self,
        parent: &Location,
        loc: Location,
        follow_count: &mut usize,
        observer: &mut impl ResolveObserver,
    ) -> VfsResult<Location> {
        if loc.node_type() != NodeType::Symlink {
            return Ok(loc);
        }
        let target = Self::read_symlink_target(&loc, follow_count)?;
        let resolved = self.resolve_core(
            parent.clone(),
            target.components(),
            LookupScope::ProcessRoot,
            follow_count,
            observer,
        )?;
        Self::finish_path(&target, resolved, observer)
    }

    pub(crate) fn read_symlink_target(
        loc: &Location,
        follow_count: &mut usize,
    ) -> VfsResult<PathBuf> {
        if *follow_count >= SYMLINKS_MAX {
            return Err(VfsError::FilesystemLoop);
        }
        *follow_count += 1;
        let target = PathBuf::from(loc.read_link()?);
        if target.as_str().is_empty() {
            return Err(VfsError::NotFound);
        }
        Ok(target)
    }

    pub(crate) fn ends_in_dot(path: &Path) -> bool {
        let path = path.as_str().trim_end_matches('/');
        path == "." || path.ends_with("/.")
    }

    fn finish_path(
        path: &Path,
        resolved: Location,
        observer: &mut impl ResolveObserver,
    ) -> VfsResult<Location> {
        if Self::ends_in_dot(path) {
            observer.search(&resolved)?;
        } else if path.as_str().ends_with('/') {
            resolved.check_is_dir()?;
        }
        Ok(resolved)
    }

    /// Recognizes a saved root through covering mounts without turning a
    /// permission boundary into a containment root.
    fn at_lookup_root(directory: &Location, root: &Location) -> bool {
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

    fn is_process_root(&self, directory: &Location) -> bool {
        Self::at_lookup_root(directory, &self.root_dir)
    }

    fn resolve_core(
        &self,
        mut directory: Location,
        components: Components<'_>,
        scope: LookupScope,
        follow_count: &mut usize,
        observer: &mut impl ResolveObserver,
    ) -> VfsResult<Location> {
        for component in components {
            match component {
                Component::CurDir => {}
                Component::RootDir => match scope {
                    LookupScope::ProcessRoot => directory = self.root_dir().clone(),
                    LookupScope::BeneathNoSymlinks => return Err(VfsError::CrossesDevices),
                },
                Component::ParentDir => {
                    observer.search(&directory)?;
                    match scope {
                        LookupScope::ProcessRoot => {
                            if !self.is_process_root(&directory) {
                                directory = directory
                                    .parent()
                                    .unwrap_or_else(|| self.root_dir().clone());
                            }
                        }
                        LookupScope::BeneathNoSymlinks => {
                            if Self::at_lookup_root(&directory, &self.current_dir) {
                                return Err(VfsError::CrossesDevices);
                            }
                            directory = directory.parent().ok_or(VfsError::CrossesDevices)?;
                            if !Self::at_lookup_root(&directory, &self.current_dir)
                                && !directory.is_descendant_of(&self.current_dir)
                            {
                                return Err(VfsError::CrossesDevices);
                            }
                        }
                    }
                }
                Component::Normal(name) => {
                    observer.search(&directory)?;
                    let next = directory.lookup_no_follow(name)?;
                    directory = match scope {
                        LookupScope::ProcessRoot => {
                            self.follow_link(&directory, next, follow_count, observer)?
                        }
                        LookupScope::BeneathNoSymlinks => {
                            if next.node_type() == NodeType::Symlink {
                                return Err(VfsError::FilesystemLoop);
                            }
                            next
                        }
                    };
                }
            }
        }
        Ok(directory)
    }

    fn resolve_parent_components<'a>(
        &self,
        path: &'a Path,
        scope: LookupScope,
        follow_count: &mut usize,
        observer: &mut impl ResolveObserver,
    ) -> VfsResult<(Location, Option<&'a str>)> {
        let name = path.file_name();
        let mut components = path.components();
        if name.is_some() {
            components.next_back();
        }
        let dir = self.resolve_core(
            self.current_dir().clone(),
            components,
            scope,
            follow_count,
            observer,
        )?;
        dir.check_is_dir()?;
        Ok((dir, name))
    }

    fn resolve_entry(
        &self,
        path: &Path,
        follow_final: bool,
        observer: &mut impl ResolveObserver,
    ) -> VfsResult<Location> {
        let mut followed = 0;
        let (parent, name) = self.resolve_parent_components(
            path,
            LookupScope::ProcessRoot,
            &mut followed,
            observer,
        )?;
        let location = if let Some(name) = name {
            observer.search(&parent)?;
            let location = parent.lookup_no_follow(name)?;
            if follow_final || path.as_str().ends_with('/') || Self::ends_in_dot(path) {
                self.follow_link(&parent, location, &mut followed, observer)?
            } else {
                location
            }
        } else {
            parent
        };
        Self::finish_path(path, location, observer)
    }

    fn resolve_traced(
        &self,
        path: &Path,
        follow_final: bool,
        check: SearchCheck<'_>,
    ) -> VfsResult<(Location, Vec<Location>)> {
        let mut trace = Vec::new();
        let mut observer = SearchObserver {
            check,
            trace: Some(&mut trace),
        };
        let location = self.resolve_entry(path, follow_final, &mut observer)?;
        Ok((location, trace))
    }

    /// Resolves a path starting from the current directory.
    pub fn resolve(&self, path: impl AsRef<Path>) -> VfsResult<Location> {
        self.resolve_entry(path.as_ref(), true, &mut SearchObserver::default())
    }

    /// Resolves a path without following its final symlink unless the path
    /// requires a directory.
    pub fn resolve_no_follow(&self, path: impl AsRef<Path>) -> VfsResult<Location> {
        self.resolve_entry(path.as_ref(), false, &mut SearchObserver::default())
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
        let (dir, name, trace) = self.resolve_open_parent(path, &mut 0, check_search)?;
        let (parent, name) = self.named_parent(dir, name)?;
        Ok((parent, name, trace))
    }

    pub(crate) fn resolve_open_parent<'a>(
        &self,
        path: &'a Path,
        follow_count: &mut usize,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<(Location, Option<&'a str>, Vec<Location>)> {
        if path.as_str().is_empty() {
            return Err(VfsError::NotFound);
        }
        let mut trace = Vec::new();
        let mut observer = SearchObserver {
            check: Some(&check_search),
            trace: Some(&mut trace),
        };
        let (dir, name) = self.resolve_parent_components(
            path,
            LookupScope::ProcessRoot,
            follow_count,
            &mut observer,
        )?;
        // A final ".." resolves its parent without searching that parent.
        if name.is_some() || Self::ends_in_dot(path) {
            observer.search(&dir)?;
        }
        Ok((dir, name, trace))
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
        let mut observer = SearchObserver {
            check: Some(&check_search),
            trace: None,
        };
        self.resolve_entry(path.as_ref(), true, &mut observer)
    }

    /// Resolves with search checks while leaving the final symlink intact
    /// unless a directory is required.
    pub fn resolve_no_follow_checked(
        &self,
        path: impl AsRef<Path>,
        check_search: impl Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<Location> {
        let mut observer = SearchObserver {
            check: Some(&check_search),
            trace: None,
        };
        self.resolve_entry(path.as_ref(), false, &mut observer)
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
        if path.as_str().is_empty() {
            return Err(VfsError::NotFound);
        }
        let mut observer = SearchObserver {
            check: Some(&check_search),
            trace: None,
        };
        let (dir, name) = self.resolve_parent_components(
            path,
            LookupScope::BeneathNoSymlinks,
            &mut 0,
            &mut observer,
        )?;
        if let Some(name) = name {
            observer.search(&dir)?;
            return Ok((dir, Cow::Borrowed(name)));
        }
        if Self::ends_in_dot(path) {
            observer.search(&dir)?;
        }
        if Self::at_lookup_root(&dir, &self.current_dir) {
            return Ok((dir, Cow::Borrowed(".")));
        }
        // Convert a resolved dot component back into (parent, name). The
        // manufactured parent was never searched during the path walk.
        Ok(match dir.parent() {
            Some(parent) => (parent, dir.name().into_owned().into()),
            None => (dir, Cow::Borrowed(".")),
        })
    }

    fn named_parent<'a>(
        &self,
        dir: Location,
        name: Option<&'a str>,
    ) -> VfsResult<(Location, Cow<'a, str>)> {
        if let Some(name) = name {
            return Ok((dir, Cow::Borrowed(name)));
        }
        if self.is_process_root(&dir) {
            return Err(VfsError::InvalidInput);
        }
        let parent = dir.parent().ok_or(VfsError::InvalidInput)?;
        Ok((parent, dir.name().into_owned().into()))
    }

    /// Resolves a path starting from the current directory and returns its
    /// parent with the final name.
    pub fn resolve_parent<'a>(&self, path: &'a Path) -> VfsResult<(Location, Cow<'a, str>)> {
        let (dir, name) = self.resolve_parent_components(
            path,
            LookupScope::ProcessRoot,
            &mut 0,
            &mut SearchObserver::default(),
        )?;
        self.named_parent(dir, name)
    }

    /// Resolves the parent of a path that must include a final filename.
    /// Does not check whether the final entry already exists.
    pub fn resolve_nonexistent<'a>(&self, path: &'a Path) -> VfsResult<(Location, &'a str)> {
        let (dir, name) = self.resolve_parent_components(
            path,
            LookupScope::ProcessRoot,
            &mut 0,
            &mut SearchObserver::default(),
        )?;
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
        credentials: &MutationCredentials<'_>,
        required: NodePermission,
    ) -> VfsResult<()> {
        if credentials.cap_dac_override {
            return Ok(());
        }

        // CAP_DAC_READ_SEARCH bypasses read/search checks, but it does not
        // grant write access to a directory. Keep write bits in the normal
        // DAC path even when a read/search capability is present.
        const READ_SEARCH_PERMISSIONS: NodePermission = NodePermission::OWNER_READ
            .union(NodePermission::GROUP_READ)
            .union(NodePermission::OTHER_READ)
            .union(NodePermission::OWNER_EXEC)
            .union(NodePermission::GROUP_EXEC)
            .union(NodePermission::OTHER_EXEC);
        if credentials.cap_dac_read_search
            && required.difference(READ_SEARCH_PERMISSIONS).is_empty()
        {
            return Ok(());
        }

        let metadata = location.metadata()?;
        let mode = if credentials.fsuid == metadata.uid {
            metadata.mode.bits() >> 6
        } else if credentials.in_group(metadata.gid) {
            metadata.mode.bits() >> 3
        } else {
            metadata.mode.bits()
        };
        if NodePermission::from_bits_truncate(mode).contains(required) {
            Ok(())
        } else {
            Err(VfsError::PermissionDenied)
        }
    }

    /// Check execute/search permission up to the selected path boundary.
    pub fn check_search_path(
        &self,
        directory: &Location,
        boundary: Option<&Location>,
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<()> {
        let is_boundary = |location: &Location| {
            boundary.is_some_and(|boundary| location.ptr_eq(boundary))
                || location.ptr_eq(&self.root_dir)
        };
        let mut current = directory.clone();
        loop {
            Self::check_permission(&current, credentials, NodePermission::OTHER_EXEC)?;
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
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<()> {
        self.check_search_path(directory, boundary, credentials)?;
        Self::check_permission(directory, credentials, NodePermission::OTHER_WRITE)
    }

    /// Check search permission for every directory visited by path lookup.
    pub(crate) fn check_search_trace(
        &self,
        searched: &[Location],
        boundary: Option<&Location>,
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<()> {
        for directory in searched {
            self.check_search_path(directory, boundary, credentials)?;
        }
        Ok(())
    }

    fn check_mutation_parent_with_boundary_and_search(
        &self,
        directory: &Location,
        searched: &[Location],
        boundary: Option<&Location>,
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<()> {
        self.check_search_trace(searched, boundary, credentials)?;
        self.check_mutation_parent_with_boundary(directory, boundary, credentials)
    }

    /// Check a mutation parent and every directory traversed to reach it.
    pub(crate) fn check_mutation_parent_with_search(
        &self,
        directory: &Location,
        searched: &[Location],
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<()> {
        self.check_mutation_parent_with_boundary_and_search(
            directory,
            searched,
            self.permission_root.as_deref(),
            credentials,
        )
    }

    /// Check sticky-directory ownership rules for removing or replacing an entry.
    fn check_sticky(
        directory: &Location,
        target: &Location,
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<()> {
        let directory_metadata = directory.metadata()?;
        if !directory_metadata.mode.contains(NodePermission::STICKY) {
            return Ok(());
        }

        let target_metadata = target.metadata()?;
        if credentials.cap_fowner
            || credentials.fsuid == directory_metadata.uid
            || credentials.fsuid == target_metadata.uid
        {
            Ok(())
        } else {
            Err(VfsError::OperationNotPermitted)
        }
    }

    /// Removes a file from the filesystem.
    pub fn remove_file(
        &self,
        path: impl AsRef<Path>,
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<()> {
        let (entry, searched) =
            self.resolve_no_follow_with_search_checked(path.as_ref(), |directory| {
                self.check_search_path(directory, self.permission_root.as_deref(), credentials)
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
        self.check_mutation_parent_with_search(&directory, &searched, credentials)?;
        Self::check_sticky(&directory, &entry, credentials)?;
        directory.unlink(&entry.name(), false)
    }

    /// Removes a directory from the filesystem.
    pub fn remove_dir(
        &self,
        path: impl AsRef<Path>,
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<()> {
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
                self.check_search_path(directory, self.permission_root.as_deref(), credentials)
            })?;
            self.check_search_trace(&searched, self.permission_root.as_deref(), credentials)?;
            return Err(if last == "." {
                VfsError::InvalidInput
            } else {
                VfsError::DirectoryNotEmpty
            });
        }

        let (entry, searched) = self.resolve_no_follow_with_search_checked(path, |directory| {
            self.check_search_path(directory, self.permission_root.as_deref(), credentials)
        })?;
        if entry.ptr_eq(&self.root_dir) || entry.is_root_of_mount() {
            return Err(VfsError::ResourceBusy);
        }
        let directory = entry.parent().ok_or(VfsError::ResourceBusy)?;
        self.check_mutation_parent_with_search(&directory, &searched, credentials)?;
        Self::check_sticky(&directory, &entry, credentials)?;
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
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<()> {
        self.rename_with_options(from, to, RenameOptions::REPLACE, credentials)
    }

    /// Renames a path with typed `renameat2` behavior.
    pub fn rename_with_options(
        &self,
        from: impl AsRef<Path>,
        to: impl AsRef<Path>,
        options: RenameOptions,
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<()> {
        let (src_dir, src_name, src_searched) =
            self.resolve_parent_with_search_checked(from.as_ref(), |directory| {
                self.check_search_path(directory, self.permission_root.as_deref(), credentials)
            })?;
        let (dst_dir, dst_name, dst_searched) =
            self.resolve_parent_with_search_checked(to.as_ref(), |directory| {
                self.check_search_path(directory, self.permission_root.as_deref(), credentials)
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
            credentials,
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
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<()> {
        self.rename_locations_with_boundaries(
            (src_dir, src_name),
            (dst_dir, dst_name),
            options,
            (
                self.permission_root.as_deref(),
                self.permission_root.as_deref(),
            ),
            credentials,
        )
    }

    /// Rename resolved entries with independent source and destination path
    /// permission boundaries.
    pub fn rename_locations_with_boundaries(
        &self,
        source: (&Location, &str),
        destination: (&Location, &str),
        options: RenameOptions,
        boundaries: (Option<&Location>, Option<&Location>),
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<()> {
        let (src_dir, src_name) = source;
        let (dst_dir, dst_name) = destination;
        self.rename_locations_with_boundaries_and_search(
            (src_dir, src_name),
            (dst_dir, dst_name),
            options,
            boundaries,
            (&[], &[]),
            credentials,
        )
    }

    pub fn rename_locations_with_boundaries_and_search(
        &self,
        source: (&Location, &str),
        destination: (&Location, &str),
        options: RenameOptions,
        boundaries: (Option<&Location>, Option<&Location>),
        searches: (&[Location], &[Location]),
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<()> {
        let (src_dir, src_name) = source;
        let (dst_dir, dst_name) = destination;
        let (src_boundary, dst_boundary) = boundaries;
        let (src_search, dst_search) = searches;
        // Search permission is a prerequisite for looking up either final
        // entry. Keep this inside the VFS operation so callers cannot observe
        // ENOENT/EEXIST from an inaccessible parent before DAC search checks.
        self.check_search_trace(src_search, src_boundary, credentials)?;
        self.check_search_trace(dst_search, dst_boundary, credentials)?;
        let source = src_dir.lookup_no_follow(src_name)?;
        let destination = match dst_dir.lookup_no_follow(dst_name) {
            Ok(destination) => Some(destination),
            Err(VfsError::NotFound) => None,
            Err(error) => return Err(error),
        };

        // Once both final entries have been searched, an existing destination
        // has priority over destination write permission for NOREPLACE.
        if options.no_replace() && destination.is_some() {
            return Err(VfsError::AlreadyExists);
        }

        // Resolve both final entries before checking parent write access. A
        // missing source must remain ENOENT even when either mutation parent
        // is searchable but not writable.
        self.check_mutation_parent_with_boundary_and_search(
            src_dir,
            src_search,
            src_boundary,
            credentials,
        )?;
        self.check_mutation_parent_with_boundary_and_search(
            dst_dir,
            dst_search,
            dst_boundary,
            credentials,
        )?;

        // Match the VFS no-op result before applying sticky-directory removal
        // rules to an unchanged ordinary rename.
        if options == RenameOptions::REPLACE
            && Arc::ptr_eq(src_dir.mountpoint(), dst_dir.mountpoint())
            && destination
                .as_ref()
                .is_some_and(|destination| destination.inode() == source.inode())
        {
            return Ok(());
        }

        Self::check_sticky(src_dir, &source, credentials)?;
        if !options.no_replace()
            && let Some(destination) = &destination
        {
            Self::check_sticky(dst_dir, destination, credentials)?;
        }
        src_dir.rename_with_options(src_name, dst_dir, dst_name, options)
    }

    /// Creates a new, empty directory at the provided path.
    pub fn create_dir(
        &self,
        path: impl AsRef<Path>,
        mode: NodePermission,
        uid: u32,
        gid: u32,
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<Location> {
        let path = path.as_ref();
        if path.as_str().is_empty() {
            return Err(VfsError::NotFound);
        }
        let (dir, name, searched) = self.resolve_parent_with_search_checked(path, |directory| {
            self.check_search_path(directory, self.permission_root.as_deref(), credentials)
        })?;
        match dir.lookup_no_follow(&name) {
            Ok(_) => return Err(VfsError::AlreadyExists),
            Err(VfsError::NotFound) => {}
            Err(error) => return Err(error),
        }
        self.check_mutation_parent_with_search(&dir, &searched, credentials)?;
        dir.create(&name, NodeType::Directory, mode, uid, gid)
    }

    /// Creates a new hard link on the filesystem.
    pub fn link(
        &self,
        old_path: impl AsRef<Path>,
        new_path: impl AsRef<Path>,
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<Location> {
        let (old, old_searched) =
            self.resolve_with_search_checked(old_path.as_ref(), |directory| {
                self.check_search_path(directory, self.permission_root.as_deref(), credentials)
            })?;
        let (new_dir, new_name, new_searched) =
            self.resolve_parent_with_search_checked(new_path.as_ref(), |directory| {
                self.check_search_path(directory, self.permission_root.as_deref(), credentials)
            })?;
        self.link_locations_with_boundaries_and_search(
            (&old, &old_searched),
            (&new_dir, &new_name, &new_searched),
            (
                self.permission_root.as_deref(),
                self.permission_root.as_deref(),
            ),
            credentials,
        )
    }

    /// Create a hard link between already resolved locations.
    pub fn link_locations(
        &self,
        old: &Location,
        new_dir: &Location,
        new_name: &str,
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<Location> {
        self.link_locations_with_boundaries_and_search(
            (old, &[]),
            (new_dir, new_name, &[]),
            (
                self.permission_root.as_deref(),
                self.permission_root.as_deref(),
            ),
            credentials,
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
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<Location> {
        self.link_locations_with_boundaries_and_search(
            (old, &[]),
            (new_dir, new_name, &[]),
            (old_boundary, new_boundary),
            credentials,
        )
    }

    pub fn link_locations_with_boundaries_and_search(
        &self,
        source: (&Location, &[Location]),
        destination: (&Location, &str, &[Location]),
        boundaries: (Option<&Location>, Option<&Location>),
        credentials: &MutationCredentials<'_>,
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
        self.check_search_trace(old_search, old_boundary, credentials)?;
        self.check_search_trace(new_search, new_boundary, credentials)?;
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
            credentials,
        )?;
        let old_metadata = old.metadata()?;
        let can_link_non_owned = credentials.cap_dac_override || {
            let mode = if credentials.fsuid == old_metadata.uid {
                old_metadata.mode.bits() >> 6
            } else if credentials.in_group(old_metadata.gid) {
                old_metadata.mode.bits() >> 3
            } else {
                old_metadata.mode.bits()
            };
            let access = NodePermission::from_bits_truncate(mode);
            access.contains(NodePermission::OTHER_READ.union(NodePermission::OTHER_WRITE))
        };
        if !credentials.cap_fowner && credentials.fsuid != old_metadata.uid && !can_link_non_owned {
            return Err(VfsError::OperationNotPermitted);
        }
        new_dir.link(new_name, old)
    }

    /// Creates a new symbolic link on the filesystem.
    pub fn symlink(
        &self,
        target: impl AsRef<str>,
        link_path: impl AsRef<Path>,
        uid: u32,
        gid: u32,
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<Location> {
        let (dir, name, searched) =
            self.resolve_parent_with_search_checked(link_path.as_ref(), |directory| {
                self.check_search_path(directory, self.permission_root.as_deref(), credentials)
            })?;
        match dir.lookup_no_follow(&name) {
            Ok(_) => return Err(VfsError::AlreadyExists),
            Err(VfsError::NotFound) => {}
            Err(error) => return Err(error),
        }
        self.check_mutation_parent_with_search(&dir, &searched, credentials)?;
        dir.create_symlink(&name, target.as_ref(), NodePermission::default(), uid, gid)
    }

    /// Create a non-directory node after applying parent-directory DAC.
    pub fn create_node(
        &self,
        path: impl AsRef<Path>,
        node_type: NodeType,
        permission: NodePermission,
        uid: u32,
        gid: u32,
        credentials: &MutationCredentials<'_>,
    ) -> VfsResult<Location> {
        let (dir, name, searched) =
            self.resolve_parent_with_search_checked(path.as_ref(), |directory| {
                self.check_search_path(directory, self.permission_root.as_deref(), credentials)
            })?;
        match dir.lookup_no_follow(&name) {
            Ok(_) => return Err(VfsError::AlreadyExists),
            Err(VfsError::NotFound) => {}
            Err(error) => return Err(error),
        }
        self.check_mutation_parent_with_search(&dir, &searched, credentials)?;
        dir.create(&name, node_type, permission, uid, gid)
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
    use crate::MemoryFs;

    #[test]
    fn private_contexts_keep_mounts_busy_until_root_and_cwd_are_released() {
        let root = Mountpoint::new_root(&MemoryFs::new()).root_location();
        let mut cwd = FsContext::new(root.clone()).unwrap();
        let mount_dir = cwd
            .create_dir(
                "/mnt",
                NodePermission::from_bits_truncate(0o755),
                0,
                0,
                &MutationCredentials::root(),
            )
            .unwrap();
        let mounted = mount_dir.mount(&MemoryFs::new()).unwrap().root_location();
        let chroot = FsContext::new(mounted.clone()).unwrap();
        assert_eq!(mounted.unmount(), Err(VfsError::ResourceBusy));

        cwd.set_current_dir(mounted.clone()).unwrap();
        drop(chroot);
        assert_eq!(mounted.unmount(), Err(VfsError::ResourceBusy));

        cwd.set_current_dir(root).unwrap();
        mounted.unmount().unwrap();
    }
}
