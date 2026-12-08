use alloc::sync::Arc;
use core::{convert::Infallible, ops::ControlFlow};

use axfs_ng_vfs::{
    AccessPolicy, AllowAllPolicy, Location, MountFlags, NodeFlags, NodePermission, NodeType,
    OpenCreateKind, VfsError, VfsResult, path::Path,
};

use super::{
    WriteAccess,
    handle::{File, FileBackend},
};
use crate::fs_core::{DefaultLinkResolver, FsContext, LinkResolver, ResolveFlags, walk::WalkEnd};

bitflags::bitflags! {
    /// Flags describing the access mode of an opened file.
    #[derive(Debug, Clone, Copy)]
    pub struct FileFlags: u8 {
        /// Read access.
        const READ = 1;
        /// Write access.
        const WRITE = 2;
        /// Execute access.
        const EXECUTE = 4;
        /// Append mode — writes always go to the end of the file.
        const APPEND = 8;
        /// Path-only handle, no actual I/O is permitted.
        const PATH = 16;
    }
}

/// Results returned by [`OpenOptions::open`].
pub enum OpenResult {
    /// The opened path is a regular file.
    File(File),
    /// The opened path is a directory.
    Dir(Location),
}

impl OpenResult {
    /// Converts into a [`File`], returning an error if this is a directory.
    pub fn into_file(self) -> VfsResult<File> {
        match self {
            Self::File(file) => Ok(file),
            Self::Dir(dir) => {
                drop(dir);
                Err(VfsError::IsADirectory)
            }
        }
    }

    /// Converts into a [`Location`], returning an error if this is a file.
    #[cfg(feature = "vfs")]
    pub fn into_dir(self) -> VfsResult<Location> {
        match self {
            Self::Dir(dir) => Ok(dir),
            Self::File(_) => Err(VfsError::NotADirectory),
        }
    }

    /// Extracts the underlying [`Location`] regardless of variant.
    #[cfg(feature = "vfs")]
    pub fn into_location(self) -> Location {
        match self {
            Self::File(file) => file.location().clone(),
            Self::Dir(dir) => dir,
        }
    }
}

/// Options and flags which can be used to configure how a file is opened.
#[derive(Debug, Clone)]
pub struct OpenOptions {
    // generic
    read: bool,
    write: bool,
    append: bool,
    truncate: bool,
    create: bool,
    create_new: bool,
    directory: bool,
    no_follow: bool,
    direct: bool,
    user: Option<(u32, u32)>,
    path: bool,
    create_kind: OpenCreateKind,
    // system-specific
    mode: u32,
}

impl OpenOptions {
    /// Creates a blank new set of options ready for configuration.
    pub fn new() -> Self {
        Self {
            // generic
            read: false,
            write: false,
            append: false,
            truncate: false,
            create: false,
            create_new: false,
            directory: false,
            no_follow: false,
            direct: false,
            user: None,
            path: false,
            create_kind: OpenCreateKind::Regular,
            // system-specific
            mode: 0o666,
        }
    }

    /// Sets the option for read access.
    pub fn read(&mut self, read: bool) -> &mut Self {
        self.read = read;
        self
    }

    /// Sets the option for write access.
    pub fn write(&mut self, write: bool) -> &mut Self {
        self.write = write;
        self
    }

    /// Sets the option for the append mode.
    pub fn append(&mut self, append: bool) -> &mut Self {
        self.append = append;
        self
    }

    /// Sets the option for truncating a previous file.
    pub fn truncate(&mut self, truncate: bool) -> &mut Self {
        self.truncate = truncate;
        self
    }

    /// Sets the option to create a new file, or open it if it already exists.
    pub fn create(&mut self, create: bool) -> &mut Self {
        self.create = create;
        self
    }

    /// Sets the option to create a new file, failing if it already exists.
    pub fn create_new(&mut self, create_new: bool) -> &mut Self {
        self.create_new = create_new;
        self
    }

    /// Sets the option to open directory instead.
    pub fn directory(&mut self, directory: bool) -> &mut Self {
        self.directory = directory;
        self
    }

    /// Sets the option to not follow symlinks.
    #[cfg(feature = "vfs")]
    pub fn no_follow(&mut self, no_follow: bool) -> &mut Self {
        self.no_follow = no_follow;
        self
    }

    /// Sets the option to open the file with direct I/O.
    pub fn direct(&mut self, direct: bool) -> &mut Self {
        self.direct = direct;
        self
    }

    /// Sets the user and group id to open the file with.
    #[cfg(feature = "vfs")]
    pub fn user(&mut self, uid: u32, gid: u32) -> &mut Self {
        self.user = Some((uid, gid));
        self
    }

    /// Sets the option for path only access.
    #[cfg(feature = "vfs")]
    pub fn path(&mut self, path: bool) -> &mut Self {
        self.path = path;
        self
    }

    /// Sets the node type for the file.
    ///
    /// This will only be used if the file is created.
    #[cfg(feature = "vfs")]
    pub fn create_kind(&mut self, kind: OpenCreateKind) -> &mut Self {
        self.create_kind = kind;
        self
    }

    /// Sets the mode bits that a new file will be created with.
    #[cfg(feature = "vfs")]
    pub fn mode(&mut self, mode: u32) -> &mut Self {
        self.mode = mode;
        self
    }

    fn _open(
        &self,
        loc: Location,
        credentials: &dyn AccessPolicy,
        newly_created: bool,
    ) -> VfsResult<OpenResult> {
        let flags = self.to_flags()?;

        // O_CREAT on an existing directory → EISDIR (Linux behavior;
        // CREAT carries an implicit "create regular file" intent that
        // conflicts with an existing directory regardless of access mode).
        // Fixes bug-open-creat-on-existing-dir-no-eisdir.
        // O_PATH path bypasses this — it doesn't actually open / mutate.
        if self.create && loc.is_dir() && !self.path {
            return Err(VfsError::IsADirectory);
        }

        let node_type = loc.node_type();
        let device = node_type.is_device();
        if device
            && !self.path
            && loc
                .mountpoint()
                .mount_options()
                .flags
                .contains(MountFlags::NO_DEV)
        {
            return Err(VfsError::PermissionDenied);
        }

        if !device
            && loc.is_readonly()
            && (flags.intersects(FileFlags::WRITE | FileFlags::APPEND) || self.truncate)
        {
            return Err(VfsError::ReadOnlyFilesystem);
        }

        if self.directory {
            loc.check_is_dir()?;
        }

        // ENXIO on opening a UNIX-domain-socket file. man 2 open §"ENXIO":
        // "The file is a UNIX domain socket." Two exclusions:
        //   (1) O_PATH bypass: socket file can still be O_PATH-opened to get a
        //       location handle.
        //   (2) Caller intends to create a socket (self.node_type == Socket,
        //       used by axnet UnixSocket::bind which mounts /dev/log etc.)
        //       — opening a freshly-created Socket via the create-then-open
        //       path is internal kernel use, not user open(2).
        // Fixes bug-open-unix-socket-no-enxio.
        if !self.path
            && !matches!(self.create_kind, OpenCreateKind::Socket)
            && loc.metadata()?.node_type == NodeType::Socket
        {
            return Err(VfsError::NoSuchDeviceOrAddress);
        }

        Ok(if loc.is_dir() {
            if self.truncate {
                return Err(VfsError::IsADirectory);
            }
            if flags.contains(FileFlags::WRITE) {
                return Err(VfsError::IsADirectory);
            }
            if !newly_created {
                self.check_open_access(&loc, &flags, credentials)?;
            }
            OpenResult::Dir(loc)
        } else {
            if !newly_created {
                self.check_open_access(&loc, &flags, credentials)?;
            }
            // Acquire before truncation and retain the lease for writable open
            // descriptions. O_RDONLY|O_TRUNC needs only a temporary lease.
            let write_access = if !self.path
                && loc.node_type() == NodeType::RegularFile
                && (flags.contains(FileFlags::WRITE) || self.truncate)
            {
                Some(WriteAccess::acquire(loc.clone())?)
            } else {
                None
            };
            // TODO(mivik): is this correct?
            let regular = node_type == NodeType::RegularFile;
            let node_flags = loc.flags();
            let cache = regular
                && !self.path
                && (node_flags.contains(NodeFlags::ALWAYS_CACHE)
                    || (!self.direct && !node_flags.contains(NodeFlags::NON_CACHEABLE)));
            let backend = if cache {
                FileBackend::new_cached(loc)?
            } else {
                FileBackend::new_direct(loc)
            };
            if self.truncate && !self.path && node_type == NodeType::RegularFile {
                backend.set_len(0)?;
            }
            let mut file = File::new(backend, flags);
            if flags.contains(FileFlags::WRITE) {
                file.write_access = write_access.map(Arc::new);
            }
            OpenResult::File(file)
        })
    }

    /// Opens a file at the given [`Location`] using these options.
    pub fn open_loc(&self, loc: Location) -> VfsResult<OpenResult> {
        self.open_loc_with_credentials(loc, &AllowAllPolicy)
    }

    /// Opens an already-resolved location using the supplied DAC credentials.
    pub fn open_loc_with_credentials(
        &self,
        loc: Location,
        credentials: &dyn AccessPolicy,
    ) -> VfsResult<OpenResult> {
        if !self.is_valid() {
            return Err(VfsError::InvalidInput);
        }
        self._open(loc, credentials, false)
    }

    /// Opens a file at the given path relative to the provided [`FsContext`].
    pub fn open(&self, context: &FsContext, path: impl AsRef<Path>) -> VfsResult<OpenResult> {
        self.open_with_credentials(context, path, &AllowAllPolicy)
    }

    /// Opens a file while authorizing any file creation against its parent.
    pub fn open_with_credentials(
        &self,
        context: &FsContext,
        path: impl AsRef<Path>,
        credentials: &dyn AccessPolicy,
    ) -> VfsResult<OpenResult> {
        let mut resolver = context.link_resolver();
        match self.open_with_options(
            context,
            path,
            credentials,
            ResolveFlags::empty(),
            resolver.as_mut(),
            |_| Ok(None::<Infallible>),
        )? {
            ControlFlow::Continue(opened) => Ok(opened),
            ControlFlow::Break(unreachable) => match unreachable {},
        }
    }

    /// Lets the caller resolve a terminal link to a typed open target.
    /// Search and creation checks have already run when the resolver is called.
    pub fn open_with_link_resolver<T>(
        &self,
        context: &FsContext,
        path: impl AsRef<Path>,
        credentials: &dyn AccessPolicy,
        mut resolve: impl FnMut(&Location) -> VfsResult<Option<T>>,
    ) -> VfsResult<ControlFlow<T, OpenResult>> {
        self.open_with_options(
            context,
            path,
            credentials,
            ResolveFlags::empty(),
            &mut DefaultLinkResolver,
            &mut resolve,
        )
    }

    /// Opens a path with the shared path walker and a per-walk link resolver.
    ///
    /// `non_vfs_target` may supply an opaque target only when following the
    /// terminal link and no directory is required. Return `None` to use
    /// `resolver` instead. Classify such links in `resolver.is_magic_link`
    /// so restrictions can reject them before asking for their target.
    /// The caller opens an opaque target returned as `Break`.
    pub fn open_with_options<T>(
        &self,
        context: &FsContext,
        path: impl AsRef<Path>,
        credentials: &dyn AccessPolicy,
        flags: ResolveFlags,
        resolver: &mut dyn LinkResolver,
        non_vfs_target: impl FnMut(&Location) -> VfsResult<Option<T>>,
    ) -> VfsResult<ControlFlow<T, OpenResult>> {
        self.open_with_options_and_status(
            context,
            path,
            credentials,
            flags,
            resolver,
            non_vfs_target,
        )
        .map(|result| result.map_continue(|(opened, _)| opened))
    }

    /// Opens a path and reports whether this operation created the final
    /// regular file. Opaque targets never create a VFS entry.
    pub fn open_with_options_and_status<T>(
        &self,
        context: &FsContext,
        path: impl AsRef<Path>,
        credentials: &dyn AccessPolicy,
        flags: ResolveFlags,
        resolver: &mut dyn LinkResolver,
        non_vfs_target: impl FnMut(&Location) -> VfsResult<Option<T>>,
    ) -> VfsResult<ControlFlow<T, (OpenResult, bool)>> {
        if !self.is_valid() {
            return Err(VfsError::InvalidInput);
        }
        let end = OpenEnd {
            options: self,
            credentials,
            non_vfs_target,
        };
        match context.walk_open(
            path.as_ref(),
            flags,
            resolver,
            end,
            (credentials, !self.no_follow),
        )? {
            ControlFlow::Break(target) => Ok(ControlFlow::Break(target)),
            ControlFlow::Continue((location, newly_created)) => {
                if self.create_new && !newly_created {
                    return Err(VfsError::AlreadyExists);
                }
                if self.no_follow && !self.path && location.node_type() == NodeType::Symlink {
                    return Err(VfsError::FilesystemLoop);
                }
                self._open(location, credentials, newly_created)
                    .map(|opened| ControlFlow::Continue((opened, newly_created)))
            }
        }
    }

    fn check_open_access(
        &self,
        location: &Location,
        flags: &FileFlags,
        credentials: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        // O_PATH obtains a handle without opening the inode for I/O. Path
        // traversal has already checked search permission separately.
        if self.path {
            return Ok(());
        }

        let mut required = NodePermission::empty();
        if flags.contains(FileFlags::READ) {
            required.insert(NodePermission::OTHER_READ);
        }
        if flags.contains(FileFlags::WRITE) || self.truncate {
            required.insert(NodePermission::OTHER_WRITE);
        }
        if !required.is_empty() {
            FsContext::check_permission(location, credentials, required)?;
        }
        Ok(())
    }

    pub(crate) fn to_flags(&self) -> VfsResult<FileFlags> {
        // Linux semantic: O_APPEND only adds APPEND bit; it does NOT promote
        // read-only fd to read/write. (Previous code merged (true,_,true) →
        // READ|WRITE|APPEND which silently upgraded RDONLY|APPEND to RW —
        // see bug-open-rdonly-append-promotes-rw.)
        Ok(match (self.read, self.write, self.append) {
            (true, false, false) => FileFlags::READ,
            (false, true, false) => FileFlags::WRITE,
            (true, true, false) => FileFlags::READ | FileFlags::WRITE,
            (true, false, true) => FileFlags::READ | FileFlags::APPEND,
            (false, true, true) => FileFlags::WRITE | FileFlags::APPEND,
            (true, true, true) => FileFlags::READ | FileFlags::WRITE | FileFlags::APPEND,
            (false, false, true) => FileFlags::APPEND, // RDONLY-equivalent + APPEND: pure status
            (false, false, false) => return Err(VfsError::InvalidInput),
        } | if self.path {
            FileFlags::PATH
        } else {
            FileFlags::empty()
        })
    }

    pub(crate) fn is_valid(&self) -> bool {
        if !self.read && !self.write && !self.append {
            return false;
        }
        // Linux multi-fs: RDONLY|TRUNC truncates the file (POSIX VERSIONS
        // says effect is "unspecified", but most fs do truncate). Don't
        // reject. Fixes bug-open-rdonly-trunc-einval.
        // RDWR|APPEND|TRUNC is also explicitly allowed by Linux; the prior
        // restriction "(_,true) && truncate && !create_new → false" was too
        // strict. Fixes bug-open-append-trunc-einval.
        true
    }
}

struct OpenEnd<'a, F> {
    options: &'a OpenOptions,
    credentials: &'a dyn AccessPolicy,
    non_vfs_target: F,
}

impl<T, F: FnMut(&Location) -> VfsResult<Option<T>>> WalkEnd for OpenEnd<'_, F> {
    type Target = T;

    fn lookup(
        &mut self,
        directory: &Location,
        name: &str,
        require_dir: bool,
    ) -> VfsResult<(Location, bool)> {
        let options = self.options;
        if !options.create && !options.create_new {
            return directory.lookup_no_follow(name).map(|loc| (loc, false));
        }
        if require_dir {
            // Even an existing entry can disappear before a second lookup.
            // Never pass a regular-file creation intent for this spelling.
            let location = directory.lookup_no_follow(name)?;
            return if options.create_new {
                Err(VfsError::AlreadyExists)
            } else {
                Ok((location, false))
            };
        }
        directory.open_file_with_status_checked(
            name,
            &axfs_ng_vfs::OpenOptions {
                create: options.create,
                create_new: options.create_new,
                create_kind: options.create_kind,
                permission: NodePermission::from_bits_truncate(options.mode as _),
                user: options.user,
            },
            || {
                FsContext::check_permission(
                    directory,
                    self.credentials,
                    NodePermission::OTHER_WRITE,
                )
            },
        )
    }

    fn non_vfs_target(&mut self, link: &Location) -> VfsResult<Option<T>> {
        (self.non_vfs_target)(link)
    }
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use core::{any::Any, time::Duration};

    use axfs_ng_vfs::{
        DeviceId, DirEntry, FileNode, Filesystem, FilesystemOps, Metadata, MetadataUpdate,
        Mountpoint, NodeOps, NodePermission, NodeType, Reference, RegularFileOps, StatFs, VfsError,
    };

    use super::*;

    #[derive(Clone, Copy)]
    struct TestFilesystem;

    struct TestFile {
        metadata: Metadata,
    }

    static TEST_FILESYSTEM: TestFilesystem = TestFilesystem;

    impl FilesystemOps for TestFilesystem {
        fn name(&self) -> &str {
            "open-permission-test"
        }

        fn root_dir(&self) -> DirEntry {
            test_entry(metadata(0, 0, 0, NodePermission::default()))
        }

        fn stat(&self) -> VfsResult<StatFs> {
            Err(VfsError::InvalidInput)
        }
    }

    impl NodeOps for TestFile {
        fn inode(&self) -> u64 {
            self.metadata.inode
        }

        fn metadata(&self) -> VfsResult<Metadata> {
            Ok(self.metadata.clone())
        }

        fn update_metadata(&self, _update: MetadataUpdate) -> VfsResult<()> {
            Ok(())
        }

        fn filesystem(&self) -> &dyn FilesystemOps {
            &TEST_FILESYSTEM
        }

        fn sync(&self, _data_only: bool) -> VfsResult<()> {
            Ok(())
        }

        fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
            self
        }
    }

    impl RegularFileOps for TestFile {
        fn read_at(&self, _buf: &mut [u8], _offset: u64) -> VfsResult<usize> {
            Ok(0)
        }

        fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
            Ok(0)
        }

        fn append(&self, _buf: &[u8]) -> VfsResult<(usize, u64)> {
            Ok((0, self.metadata.size))
        }

        fn set_len(&self, _len: u64) -> VfsResult<()> {
            Ok(())
        }
    }

    fn metadata(uid: u32, gid: u32, inode: u64, mode: NodePermission) -> Metadata {
        Metadata {
            device: 0,
            inode,
            nlink: 1,
            mode,
            node_type: NodeType::RegularFile,
            uid,
            gid,
            size: 0,
            block_size: 4096,
            blocks: 0,
            rdev: DeviceId::default(),
            atime: Duration::ZERO,
            mtime: Duration::ZERO,
            ctime: Duration::ZERO,
        }
    }

    fn test_entry(metadata: Metadata) -> DirEntry {
        DirEntry::new_file(
            FileNode::new(Arc::new(TestFile { metadata })),
            Reference::root(),
        )
    }

    fn test_location(metadata: Metadata) -> Location {
        let filesystem = Filesystem::new(crate::filesystem_domain(), Arc::new(TestFilesystem));
        Location::new(Mountpoint::new_root(&filesystem), test_entry(metadata))
    }

    struct TestPolicy<'a> {
        fsuid: u32,
        fsgid: u32,
        supplementary_gids: &'a [u32],
    }

    impl AccessPolicy for TestPolicy<'_> {
        fn check_access(&self, node: &Location, required: NodePermission) -> VfsResult<()> {
            let metadata = node.metadata()?;
            let shift = if self.fsuid == metadata.uid {
                6
            } else if self.fsgid == metadata.gid || self.supplementary_gids.contains(&metadata.gid)
            {
                3
            } else {
                0
            };
            if NodePermission::from_bits_truncate(metadata.mode.bits() >> shift).contains(required)
            {
                Ok(())
            } else {
                Err(VfsError::PermissionDenied)
            }
        }

        fn check_sticky_delete(&self, parent: &Location, node: &Location) -> VfsResult<()> {
            AllowAllPolicy.check_sticky_delete(parent, node)
        }

        fn check_hard_link(&self, node: &Location) -> VfsResult<()> {
            AllowAllPolicy.check_hard_link(node)
        }
    }

    fn credentials(fsuid: u32, fsgid: u32, supplementary_gids: &[u32]) -> TestPolicy<'_> {
        TestPolicy {
            fsuid,
            fsgid,
            supplementary_gids,
        }
    }

    #[test]
    fn final_access_uses_owner_group_and_other_mode_bits() {
        let location = test_location(metadata(
            1000,
            2000,
            1,
            NodePermission::from_bits_truncate(0o642),
        ));

        assert!(
            OpenOptions::new()
                .write(true)
                .check_open_access(&location, &FileFlags::WRITE, &credentials(1000, 3000, &[]))
                .is_ok()
        );
        assert!(
            OpenOptions::new()
                .read(true)
                .check_open_access(
                    &location,
                    &FileFlags::READ,
                    &credentials(3000, 3001, &[2000])
                )
                .is_ok()
        );
        assert_eq!(
            OpenOptions::new().write(true).check_open_access(
                &location,
                &FileFlags::WRITE,
                &credentials(3000, 3001, &[2000])
            ),
            Err(VfsError::PermissionDenied)
        );
        assert!(
            OpenOptions::new()
                .write(true)
                .check_open_access(&location, &FileFlags::WRITE, &credentials(3000, 3001, &[]))
                .is_ok()
        );
        assert_eq!(
            OpenOptions::new().read(true).check_open_access(
                &location,
                &FileFlags::READ,
                &credentials(3000, 3001, &[])
            ),
            Err(VfsError::PermissionDenied)
        );
    }

    #[test]
    fn truncate_requires_write_and_path_skips_final_access() {
        let location = test_location(metadata(0, 0, 1, NodePermission::from_bits_truncate(0o400)));
        let mut truncate = OpenOptions::new();
        truncate.read(true).truncate(true);
        assert_eq!(
            truncate.check_open_access(&location, &FileFlags::READ, &credentials(1000, 1000, &[]),),
            Err(VfsError::PermissionDenied)
        );

        let mut path = OpenOptions::new();
        path.read(true).write(true).path = true;
        assert!(
            path.check_open_access(
                &location,
                &(FileFlags::READ | FileFlags::WRITE),
                &credentials(1000, 1000, &[]),
            )
            .is_ok()
        );
    }

    #[test]
    fn newly_created_inode_skips_final_access_check() {
        let location = test_location(metadata(0, 0, 1, NodePermission::from_bits_truncate(0)));
        let credentials = credentials(1000, 1000, &[]);
        let mut options = OpenOptions::new();
        options.read(true).direct = true;

        assert!(options._open(location.clone(), &credentials, true).is_ok());
        assert!(matches!(
            options._open(location, &credentials, false),
            Err(VfsError::PermissionDenied)
        ));
    }

    #[test]
    fn open_with_create_only_requires_parent_write_for_a_missing_name() {
        use axfs_ng_vfs::{CreateAttr, CreateSpec};

        let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
        let fs = FsContext::new(root.clone()).unwrap();
        root.create(
            "existing",
            CreateSpec::Regular,
            CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0),
        )
        .unwrap();
        let mut options = OpenOptions::new();
        options.read(true).create(true).direct(true);
        let reader = credentials(1000, 1000, &[]);

        options
            .open_with_credentials(&fs, "/existing", &reader)
            .unwrap();
        assert!(matches!(
            options.open_with_credentials(&fs, "/new", &reader),
            Err(VfsError::PermissionDenied)
        ));
        assert!(matches!(fs.resolve("/new"), Err(VfsError::NotFound)));
        options
            .open_with_credentials(&fs, "/new", &credentials(0, 0, &[]))
            .unwrap();
        assert!(fs.resolve("/new").is_ok());
    }
}
