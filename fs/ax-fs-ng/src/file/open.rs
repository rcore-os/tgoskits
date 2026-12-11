use alloc::sync::Arc;
use core::ops::ControlFlow;

use axfs_ng_vfs::{
    AccessPolicy, AllowAllPolicy, Location, MountFlags, NodeFlags, NodePermission, NodeType,
    OpenCreateKind, VfsError, VfsResult, path::Path,
};
#[cfg(any(test, feature = "vfs"))]
use axfs_ng_vfs::{CreateAttr, MountNamespace, PinnedLocation, TerminalSlotError};
#[cfg(feature = "vfs")]
use axfs_ng_vfs::{FilesystemCapabilities, TerminalObservation};

use super::{
    WriteAccess,
    handle::{File, FileBackend},
};
#[cfg(any(test, feature = "vfs"))]
use crate::fs_core::walk::TerminalName;
#[cfg(feature = "vfs")]
use crate::fs_core::walk::{DirectFromSnapshot, RootAncestry};
use crate::fs_core::{
    FsContext, LinkResolver, ResolveFlags,
    walk::{FinalLookup, WalkEnd, WalkTarget},
};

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
        )? {
            ControlFlow::Continue(opened) => Ok(opened),
            ControlFlow::Break(unreachable) => match unreachable {},
        }
    }

    /// Opens with a per-walk resolver. `Break` returns a terminal object
    /// for the caller to open after path search and link policy checks.
    pub fn open_with_options<T>(
        &self,
        context: &FsContext,
        path: impl AsRef<Path>,
        credentials: &dyn AccessPolicy,
        flags: ResolveFlags,
        resolver: &mut dyn LinkResolver<T>,
    ) -> VfsResult<ControlFlow<T, OpenResult>> {
        self.open_with_options_and_status(context, path, credentials, flags, resolver)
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
        resolver: &mut dyn LinkResolver<T>,
    ) -> VfsResult<ControlFlow<T, (OpenResult, bool)>> {
        if !self.is_valid() {
            return Err(VfsError::InvalidInput);
        }
        let path = path.as_ref();
        // Without resolution restrictions or final-link following, a raced
        // existing entry returned by checked-open needs only the ordinary
        // final open checks. Other creates retain their original walk.
        // This checkpoint does not admit the original lookup atomically:
        // checked-open can select a different binding from the observation.
        let can_create_after_walk = self.creates_regular_without_following() && flags.is_empty();
        let target = if (self.create || self.create_new) && !can_create_after_walk {
            context.walk_open(
                path,
                flags,
                resolver,
                CheckedCreateEnd {
                    options: self,
                    credentials,
                    #[cfg(feature = "vfs")]
                    scoped: flags.intersects(ResolveFlags::IN_ROOT | ResolveFlags::BENEATH),
                },
                (credentials, !self.no_follow),
            )?
        } else {
            let end = OpenEnd::observing(self);
            #[cfg(feature = "vfs")]
            let end = if !self.path && !self.directory {
                OpenEnd {
                    credentials: Some(credentials),
                    ..end
                }
            } else {
                end
            };
            context.walk_open(path, flags, resolver, end, (credentials, !self.no_follow))?
        };
        #[cfg(feature = "vfs")]
        // Library callers can request path-only handles with create flags.
        // Keep their legacy checked-open path, independent of syscall flags.
        let target = if can_create_after_walk && !self.path {
            let mut target = target;
            for reobserved in [false, true] {
                match &target {
                    ControlFlow::Continue(WalkTarget::Missing(terminal)) => {
                        let namespace = match terminal.direct_from_snapshot() {
                            Some(direct @ DirectFromSnapshot::Root(_)) => Some(direct.namespace()),
                            _ => terminal.root_ancestry().map(RootAncestry::namespace),
                        };
                        let Some(namespace) = namespace else {
                            if reobserved {
                                return Err(VfsError::WouldBlock);
                            }
                            break;
                        };
                        match self.create_terminal(namespace, terminal, credentials) {
                            Ok(admitted) => return admitted.open().map(ControlFlow::Continue),
                            // Only this outcome proves no policy or mutation ran.
                            Err(TerminalSlotError::Unsupported) if !reobserved => break,
                            Err(TerminalSlotError::Reobserve) if !reobserved => {
                                target =
                                    self.prepare_open(context, path, credentials, flags, resolver)?;
                            }
                            Err(TerminalSlotError::Reobserve | TerminalSlotError::Unsupported) => {
                                return Err(VfsError::WouldBlock);
                            }
                            Err(
                                TerminalSlotError::Rejected(error)
                                | TerminalSlotError::Committed(error)
                                | TerminalSlotError::Indeterminate(error),
                            ) => {
                                return Err(error);
                            }
                        }
                    }
                    ControlFlow::Continue(WalkTarget::Existing {
                        location,
                        observed_name,
                        ..
                    }) if reobserved => {
                        if !matches!(
                            observed_name
                                .as_ref()
                                .and_then(TerminalName::direct_from_snapshot),
                            Some(DirectFromSnapshot::Root(_))
                        ) {
                            // The pure lookup has already checked readonly
                            // and exclusive create. An unfollowed link can
                            // return ELOOP, but must never reach open.
                            if !self.path
                                && self.no_follow
                                && location.node_type() == NodeType::Symlink
                            {
                                return Err(VfsError::FilesystemLoop);
                            }
                            return Err(VfsError::WouldBlock);
                        }
                        break;
                    }
                    _ if reobserved => return Err(VfsError::WouldBlock),
                    _ => break,
                }
            }
            target
        } else {
            target
        };
        #[cfg(feature = "vfs")]
        if self.observes_truncate_ancestry()
            && let ControlFlow::Continue(WalkTarget::Existing {
                location,
                observed_name: Some(terminal),
                newly_created: false,
            }) = &target
            && location.node_type() == NodeType::RegularFile
            && let Some(chain) = terminal.root_ancestry()
        {
            match self.pin_terminal(chain, terminal, location, credentials) {
                Ok(pinned) => return pinned.open().map(ControlFlow::Continue),
                Err(TerminalSlotError::Unsupported) => {}
                Err(TerminalSlotError::Reobserve) => return Err(VfsError::WouldBlock),
                Err(
                    TerminalSlotError::Rejected(error)
                    | TerminalSlotError::Committed(error)
                    | TerminalSlotError::Indeterminate(error),
                ) => {
                    return Err(error);
                }
            }
        }
        let (location, newly_created) = match target {
            ControlFlow::Break(target) => return Ok(ControlFlow::Break(target)),
            ControlFlow::Continue(WalkTarget::Existing {
                location,
                newly_created,
                ..
            }) => (location, newly_created),
            #[cfg(feature = "vfs")]
            ControlFlow::Continue(WalkTarget::AdmittedCreate(pin)) => {
                return AdmittedTerminal {
                    pin,
                    newly_created: true,
                    options: self,
                    credentials,
                }
                .open()
                .map(ControlFlow::Continue);
            }
            #[cfg(feature = "vfs")]
            ControlFlow::Continue(WalkTarget::AdmittedExisting(pin)) => {
                return AdmittedTerminal {
                    pin,
                    newly_created: false,
                    options: self,
                    credentials,
                }
                .open()
                .map(ControlFlow::Continue);
            }
            ControlFlow::Continue(WalkTarget::Missing(terminal)) => {
                self.open_name_checked(terminal.parent(), &terminal.name, credentials)?
            }
        };
        self.finish_path_open(location, credentials, newly_created)
            .map(ControlFlow::Continue)
    }

    #[cfg(feature = "vfs")]
    fn observes_truncate_ancestry(&self) -> bool {
        self.truncate && !self.path && !self.directory && !self.create && !self.create_new
    }

    #[cfg(feature = "vfs")]
    fn pin_terminal<'a>(
        &'a self,
        chain: &RootAncestry<'_>,
        terminal: &TerminalName<'_>,
        expected: &Location,
        credentials: &'a dyn AccessPolicy,
    ) -> Result<AdmittedTerminal<'a>, TerminalSlotError> {
        let observation = chain
            .namespace()
            .terminal_observation(terminal.parent(), &terminal.name, Some(expected))
            .map_err(TerminalSlotError::Rejected)?;
        let pin = chain
            .bind_existing(observation)?
            .pin_existing(&TerminalCreateAccess {
                credentials,
                ancestry: Some(chain),
                path_search: None,
            })?;

        // The existing object is selected under the VFS reservations. Final
        // open checks and I/O use only that pinned object, not its name.
        Ok(AdmittedTerminal {
            pin,
            newly_created: false,
            options: self,
            credentials,
        })
    }

    fn creates_regular_without_following(&self) -> bool {
        self.create
            && self.no_follow
            && !self.directory
            && matches!(self.create_kind, OpenCreateKind::Regular)
    }

    #[cfg(any(test, feature = "vfs"))]
    fn create_attributes(&self) -> CreateAttr {
        let (uid, gid) = self.user.unwrap_or((0, 0));
        CreateAttr::new(NodePermission::from_bits_truncate(self.mode as _), uid, gid)
    }

    #[cfg(any(test, feature = "vfs"))]
    fn create_terminal<'a>(
        &'a self,
        namespace: &MountNamespace,
        terminal: &TerminalName<'_>,
        credentials: &'a dyn AccessPolicy,
    ) -> Result<AdmittedTerminal<'a>, TerminalSlotError> {
        let observation = namespace
            .terminal_observation(terminal.parent(), &terminal.name, None)
            .map_err(TerminalSlotError::Rejected)?;
        #[cfg(feature = "vfs")]
        let ancestry = terminal.root_ancestry();
        #[cfg(feature = "vfs")]
        let observation = match ancestry {
            Some(chain) => chain.bind_observation(observation)?,
            None => observation,
        };
        let policy = TerminalCreateAccess {
            credentials,
            #[cfg(feature = "vfs")]
            ancestry,
            #[cfg(feature = "vfs")]
            path_search: None,
        };
        let pin = observation.create_missing(self.create_attributes(), &policy)?;
        Ok(AdmittedTerminal {
            pin,
            newly_created: true,
            options: self,
            credentials,
        })
    }

    #[cfg(feature = "vfs")]
    fn pin_covered_terminal(
        &self,
        terminal: &TerminalName<'_>,
        expected: &Location,
        credentials: &dyn AccessPolicy,
    ) -> VfsResult<Option<PinnedLocation>> {
        let Some(chain) = terminal
            .root_ancestry()
            .filter(|chain| chain.is_covered_start())
        else {
            return Ok(None);
        };
        let observation = chain.namespace().terminal_observation(
            terminal.parent(),
            &terminal.name,
            Some(expected),
        )?;
        let result = chain.bind_observation(observation).and_then(|observation| {
            observation.pin_existing(&TerminalCreateAccess {
                credentials,
                ancestry: Some(chain),
                path_search: None,
            })
        });
        match result {
            Ok(pin) => Ok(Some(pin)),
            Err(TerminalSlotError::Unsupported) if !self.truncate => Ok(None),
            Err(TerminalSlotError::Unsupported) => Err(VfsError::OperationNotSupported),
            Err(TerminalSlotError::Reobserve) => Err(VfsError::WouldBlock),
            Err(
                TerminalSlotError::Rejected(error)
                | TerminalSlotError::Committed(error)
                | TerminalSlotError::Indeterminate(error),
            ) => Err(error),
        }
    }

    fn finish_path_open(
        &self,
        location: Location,
        credentials: &dyn AccessPolicy,
        newly_created: bool,
    ) -> VfsResult<(OpenResult, bool)> {
        if self.create_new && !newly_created {
            return Err(VfsError::AlreadyExists);
        }
        if self.no_follow && !self.path && location.node_type() == NodeType::Symlink {
            return Err(VfsError::FilesystemLoop);
        }
        self._open(location, credentials, newly_created)
            .map(|opened| (opened, newly_created))
    }

    // Exercise observation kinds that are not routed to production admission.
    #[cfg(test)]
    fn admit_prepared_terminal<'a>(
        &'a self,
        namespace: &MountNamespace,
        target: &WalkTarget<'_>,
        credentials: &'a dyn AccessPolicy,
    ) -> Result<Option<AdmittedTerminal<'a>>, TerminalSlotError> {
        let (terminal, expected) = match target {
            WalkTarget::Missing(terminal)
                if self.create && matches!(self.create_kind, OpenCreateKind::Regular) =>
            {
                (terminal, None)
            }
            WalkTarget::Existing {
                location,
                observed_name: Some(terminal),
                newly_created: false,
            } => (terminal, Some(location)),
            _ => return Ok(None),
        };
        #[cfg(feature = "vfs")]
        let namespace = match terminal
            .direct_from_snapshot()
            .map(DirectFromSnapshot::namespace)
            .or_else(|| terminal.root_ancestry().map(RootAncestry::namespace))
        {
            Some(observed) if !core::ptr::eq(namespace, observed.as_ref()) => {
                return Ok(None);
            }
            Some(observed) => observed.as_ref(),
            None => namespace,
        };
        let Some(expected) = expected else {
            return self
                .create_terminal(namespace, terminal, credentials)
                .map(Some);
        };
        let pin = namespace
            .terminal_observation(terminal.parent(), &terminal.name, Some(expected))
            .map_err(TerminalSlotError::Rejected)?
            .pin_existing(credentials)?;
        Ok(Some(AdmittedTerminal {
            pin,
            newly_created: false,
            options: self,
            credentials,
        }))
    }

    /// Observes the target using the same link resolver and flags as the open.
    ///
    /// A VFS admission step must take either the observed object or the
    /// observed parent and final name, with VFS evidence for the bindings
    /// (including links and mounts) on which the walk depended. A `Location`
    /// or a missing name alone is not that evidence. Before any effect, a
    /// changed binding must be rejected or handed back to the walk's policy
    /// (e.g. a newly occupied name may need link resolution). After create
    /// commits, admission must report that effect, never ask to retry it.
    #[cfg(any(test, feature = "vfs"))]
    fn prepare_open<'ctx, T>(
        &self,
        context: &'ctx FsContext,
        path: &'ctx Path,
        credentials: &dyn AccessPolicy,
        flags: ResolveFlags,
        resolver: &mut dyn LinkResolver<T>,
    ) -> VfsResult<ControlFlow<T, WalkTarget<'ctx>>> {
        context.walk_open(
            path,
            flags,
            resolver,
            OpenEnd::observing(self),
            (credentials, !self.no_follow),
        )
    }

    fn open_name_checked(
        &self,
        directory: &Location,
        name: &str,
        credentials: &dyn AccessPolicy,
    ) -> VfsResult<(Location, bool)> {
        directory.open_file_with_status_checked(
            name,
            &axfs_ng_vfs::OpenOptions {
                create: self.create,
                create_new: self.create_new,
                create_kind: self.create_kind,
                permission: NodePermission::from_bits_truncate(self.mode as _),
                user: self.user,
            },
            || FsContext::check_permission(directory, credentials, NodePermission::OTHER_WRITE),
        )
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

#[cfg(any(test, feature = "vfs"))]
struct TerminalCreateAccess<'a> {
    credentials: &'a dyn AccessPolicy,
    #[cfg(feature = "vfs")]
    ancestry: Option<&'a RootAncestry<'a>>,
    #[cfg(feature = "vfs")]
    path_search: Option<(&'a FsContext, &'a [Location])>,
}

#[cfg(any(test, feature = "vfs"))]
impl TerminalCreateAccess<'_> {
    fn check_search(&self, parent: &Location) -> VfsResult<()> {
        #[cfg(feature = "vfs")]
        if let Some((snapshot, searched)) = self.path_search {
            // An ascent can leave searched directories out of the terminal
            // parent's ancestry. Recheck the actual searches while the
            // VFS still reserves every walked binding.
            for directory in searched {
                snapshot.check_search_path(
                    directory,
                    snapshot.permission_boundary(),
                    self.credentials,
                )?;
            }
            return Ok(());
        }
        #[cfg(feature = "vfs")]
        if let Some(snapshot) = self
            .ancestry
            .and_then(RootAncestry::selected_start_snapshot)
        {
            // The VFS protects the selected start and the downward chain,
            // not the DAC path above cwd. Use the same cutoff as the walker.
            return snapshot.check_search_path(
                parent,
                snapshot.permission_boundary(),
                self.credentials,
            );
        }
        self.credentials
            .check_access(parent, NodePermission::OTHER_EXEC)?;
        #[cfg(feature = "vfs")]
        if let Some(chain) = self.ancestry.filter(|chain| !chain.edges.is_empty()) {
            // The last child is parent, which has already been checked.
            for edge in chain.edges.iter().rev().skip(1) {
                self.credentials
                    .check_access(edge.child(), NodePermission::OTHER_EXEC)?;
            }
            self.credentials
                .check_access(chain.start(), NodePermission::OTHER_EXEC)?;
        }
        Ok(())
    }
}

#[cfg(any(test, feature = "vfs"))]
impl AccessPolicy for TerminalCreateAccess<'_> {
    fn check_access(&self, parent: &Location, required: NodePermission) -> VfsResult<()> {
        // Search capabilities may satisfy EXEC but not WRITE. Keep the
        // independent checks (in the same order) used by the legacy open.
        let create = NodePermission::OTHER_EXEC | NodePermission::OTHER_WRITE;
        if required.bits() == create.bits() {
            self.check_search(parent)?;
            self.credentials
                .check_access(parent, NodePermission::OTHER_WRITE)
        } else if required.bits() == NodePermission::OTHER_EXEC.bits() {
            self.check_search(parent)
        } else {
            self.credentials.check_access(parent, required)
        }
    }

    fn check_sticky_delete(&self, parent: &Location, target: &Location) -> VfsResult<()> {
        self.credentials.check_sticky_delete(parent, target)
    }

    fn check_hard_link(&self, target: &Location) -> VfsResult<()> {
        self.credentials.check_hard_link(target)
    }
}

#[cfg(any(test, feature = "vfs"))]
struct AdmittedTerminal<'a> {
    pin: PinnedLocation,
    newly_created: bool,
    options: &'a OpenOptions,
    credentials: &'a dyn AccessPolicy,
}

#[cfg(any(test, feature = "vfs"))]
impl AdmittedTerminal<'_> {
    fn open(self) -> VfsResult<(OpenResult, bool)> {
        // The mount pin stays live through open, including any truncation.
        self.options.finish_path_open(
            self.pin.location().clone(),
            self.credentials,
            self.newly_created,
        )
    }
}

// Observes the final name without invoking an open or create operation.
struct OpenEnd<'a> {
    options: &'a OpenOptions,
    #[cfg(feature = "vfs")]
    credentials: Option<&'a dyn AccessPolicy>,
}

impl<'a> OpenEnd<'a> {
    fn observing(options: &'a OpenOptions) -> Self {
        Self {
            options,
            #[cfg(feature = "vfs")]
            credentials: None,
        }
    }

    fn observe_selected(
        &self,
        directory: &Location,
        selected: VfsResult<Location>,
        require_dir: bool,
    ) -> VfsResult<FinalLookup> {
        let location = match selected {
            Err(VfsError::NotFound) if self.options.create && !require_dir => {
                return Ok(FinalLookup::Missing);
            }
            result => result?,
        };
        if !require_dir
            && (self.options.create || self.options.create_new)
            && directory.is_readonly()
        {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        if self.options.create_new {
            return Err(VfsError::AlreadyExists);
        }
        Ok(FinalLookup::Observed(location))
    }
}

impl WalkEnd for OpenEnd<'_> {
    fn lookup(
        &mut self,
        directory: &Location,
        name: &str,
        require_dir: bool,
    ) -> VfsResult<FinalLookup> {
        self.observe_selected(directory, directory.lookup_no_follow(name), require_dir)
    }

    fn accepts_terminal(&self) -> bool {
        !self.options.directory
    }

    #[cfg(feature = "vfs")]
    fn observes_create_ancestry(&self) -> bool {
        self.options.creates_regular_without_following() && !self.options.path
    }

    #[cfg(feature = "vfs")]
    fn observes_scoped_create_ancestry(&self) -> bool {
        self.credentials.is_some() && self.options.creates_regular_without_following()
    }

    #[cfg(feature = "vfs")]
    fn observes_covered_terminal(&self) -> bool {
        self.credentials.is_some()
    }

    #[cfg(feature = "vfs")]
    fn pin_covered_existing(
        &self,
        terminal: &TerminalName<'_>,
        expected: &Location,
    ) -> VfsResult<Option<PinnedLocation>> {
        match self.credentials {
            Some(credentials) => self
                .options
                .pin_covered_terminal(terminal, expected, credentials),
            None => Ok(None),
        }
    }

    #[cfg(feature = "vfs")]
    fn observes_truncate_ancestry(&self) -> bool {
        self.options.observes_truncate_ancestry()
    }

    #[cfg(feature = "vfs")]
    fn lookup_scoped_create(&mut self, terminal: &TerminalName<'_>) -> VfsResult<FinalLookup> {
        match self.credentials {
            Some(credentials) => CheckedCreateEnd {
                options: self.options,
                credentials,
                // Creating with scoped flags uses CheckedCreateEnd directly.
                scoped: false,
            }
            .lookup_scoped_create(terminal),
            None => self.lookup(terminal.parent(), &terminal.name, false),
        }
    }
}

struct CheckedCreateEnd<'a> {
    options: &'a OpenOptions,
    credentials: &'a dyn AccessPolicy,
    #[cfg(feature = "vfs")]
    scoped: bool,
}

#[cfg(feature = "vfs")]
impl CheckedCreateEnd<'_> {
    fn uses_legacy_scoped_create(directory: &Location) -> bool {
        directory
            .filesystem()
            .capabilities()
            .contains(FilesystemCapabilities::LEGACY_SCOPED_CREATE)
    }

    fn reject_unadmitted_create(&self, directory: &Location) -> VfsError {
        if let Err(error) =
            FsContext::check_permission(directory, self.credentials, NodePermission::OTHER_WRITE)
        {
            return error;
        }
        if directory.is_readonly() {
            return VfsError::ReadOnlyFilesystem;
        }
        VfsError::OperationNotSupported
    }

    fn lookup_after_unsupported(
        &mut self,
        directory: &Location,
        name: &str,
    ) -> VfsResult<FinalLookup> {
        if Self::uses_legacy_scoped_create(directory) {
            return self.lookup(directory, name, false);
        }
        // Other backends may reobserve a newly visible existing object,
        // never retry a missing slot as a legacy write.
        let observed = OpenEnd::observing(self.options).lookup(directory, name, false)?;
        if matches!(observed, FinalLookup::Missing) {
            Err(self.reject_unadmitted_create(directory))
        } else {
            Ok(observed)
        }
    }
}

impl WalkEnd for CheckedCreateEnd<'_> {
    fn lookup(
        &mut self,
        directory: &Location,
        name: &str,
        require_dir: bool,
    ) -> VfsResult<FinalLookup> {
        let options = self.options;
        if require_dir {
            // Even an existing entry can disappear before a second lookup.
            // Never pass a regular-file creation intent for this spelling.
            return OpenEnd::observing(options).lookup(directory, name, require_dir);
        }
        options
            .open_name_checked(directory, name, self.credentials)
            .map(|(location, created)| {
                if created {
                    FinalLookup::Created(location)
                } else {
                    FinalLookup::Existing(location)
                }
            })
    }

    fn accepts_terminal(&self) -> bool {
        !self.options.directory
    }

    #[cfg(feature = "vfs")]
    fn observes_scoped_create_ancestry(&self) -> bool {
        self.options.creates_regular_without_following() && !self.options.path
    }

    #[cfg(feature = "vfs")]
    fn observes_relative_path_create(&self) -> bool {
        self.options.create
            && !self.options.directory
            && !self.options.path
            && matches!(self.options.create_kind, OpenCreateKind::Regular)
    }

    #[cfg(feature = "vfs")]
    fn observes_covered_terminal(&self) -> bool {
        self.observes_relative_path_create()
    }

    #[cfg(feature = "vfs")]
    fn pin_covered_existing(
        &self,
        terminal: &TerminalName<'_>,
        expected: &Location,
    ) -> VfsResult<Option<PinnedLocation>> {
        self.options
            .pin_covered_terminal(terminal, expected, self.credentials)
    }

    #[cfg(feature = "vfs")]
    fn observe_path_terminal(
        &self,
        directory: &Location,
        selected: VfsResult<Location>,
        require_dir: bool,
    ) -> VfsResult<FinalLookup> {
        OpenEnd::observing(self.options).observe_selected(directory, selected, require_dir)
    }

    #[cfg(feature = "vfs")]
    fn create_path_terminal(
        &mut self,
        observation: TerminalObservation<'_>,
        directory: &Location,
        name: &str,
        context: &FsContext,
        searched: &[Location],
    ) -> VfsResult<FinalLookup> {
        let policy = TerminalCreateAccess {
            credentials: self.credentials,
            ancestry: None,
            path_search: Some((context, searched)),
        };
        match observation.create_missing(self.options.create_attributes(), &policy) {
            Ok(pin) => Ok(FinalLookup::AdmittedCreate(pin)),
            Err(TerminalSlotError::Unsupported) => self.lookup_after_unsupported(directory, name),
            Err(TerminalSlotError::Reobserve) => Err(VfsError::WouldBlock),
            Err(
                TerminalSlotError::Rejected(error)
                | TerminalSlotError::Committed(error)
                | TerminalSlotError::Indeterminate(error),
            ) => Err(error),
        }
    }

    #[cfg(feature = "vfs")]
    fn lookup_scoped_create(&mut self, terminal: &TerminalName<'_>) -> VfsResult<FinalLookup> {
        if !self.scoped && terminal.root_ancestry().is_none() {
            return self.lookup(terminal.parent(), &terminal.name, false);
        }
        let observed =
            OpenEnd::observing(self.options).lookup(terminal.parent(), &terminal.name, false)?;
        if !matches!(observed, FinalLookup::Missing) {
            return Ok(observed);
        }
        self.create_observed_missing(terminal)
    }

    #[cfg(feature = "vfs")]
    fn create_observed_missing(&mut self, terminal: &TerminalName<'_>) -> VfsResult<FinalLookup> {
        let directory = terminal.parent();
        let name = &terminal.name;
        let Some(chain) = terminal.root_ancestry() else {
            if self.scoped && !Self::uses_legacy_scoped_create(directory) {
                return Err(self.reject_unadmitted_create(directory));
            }
            return self.lookup(directory, name, false);
        };
        match self
            .options
            .create_terminal(chain.namespace(), terminal, self.credentials)
        {
            Ok(admitted) => Ok(FinalLookup::AdmittedCreate(admitted.pin)),
            Err(TerminalSlotError::Unsupported) if self.scoped => {
                self.lookup_after_unsupported(directory, name)
            }
            Err(TerminalSlotError::Unsupported) if chain.is_covered_start() => {
                Err(VfsError::OperationNotSupported)
            }
            // Feed the legacy result back to this walk's normal final checks.
            Err(TerminalSlotError::Unsupported) => self.lookup(directory, name, false),
            Err(TerminalSlotError::Reobserve) => Err(VfsError::WouldBlock),
            Err(
                TerminalSlotError::Rejected(error)
                | TerminalSlotError::Committed(error)
                | TerminalSlotError::Indeterminate(error),
            ) => Err(error),
        }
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

    mod terminal_slot;

    #[derive(Clone)]
    struct TestFilesystem {
        domain: Arc<axfs_ng_vfs::VfsDomain>,
    }

    struct TestFile {
        metadata: Metadata,
    }

    fn test_filesystem() -> &'static TestFilesystem {
        static FILESYSTEM: std::sync::OnceLock<TestFilesystem> = std::sync::OnceLock::new();
        FILESYSTEM.get_or_init(|| TestFilesystem {
            domain: crate::filesystem_domain().clone(),
        })
    }

    impl FilesystemOps for TestFilesystem {
        fn domain(&self) -> &Arc<axfs_ng_vfs::VfsDomain> {
            &self.domain
        }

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
            test_filesystem()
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
        let filesystem = Filesystem::new(
            crate::filesystem_domain(),
            Arc::new(TestFilesystem {
                domain: crate::filesystem_domain().clone(),
            }),
        );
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
        let reader = credentials(1000, 1000, &[]);
        for (no_follow, missing) in [(false, "/follow"), (true, "/no-follow")] {
            let mut options = OpenOptions::new();
            options.read(true).create(true).direct(true);
            options.no_follow = no_follow;
            options
                .open_with_credentials(&fs, "/existing", &reader)
                .unwrap();
            assert!(matches!(
                options.open_with_credentials(&fs, missing, &reader),
                Err(VfsError::PermissionDenied)
            ));
            assert!(matches!(fs.resolve(missing), Err(VfsError::NotFound)));
            options
                .open_with_credentials(&fs, missing, &credentials(0, 0, &[]))
                .unwrap();
            assert!(fs.resolve(missing).is_ok());
        }
    }

    #[test]
    fn preparing_open_does_not_create_or_truncate() {
        use crate::os::memory::test_support::with_test_page_provider;

        with_test_page_provider(true, |_| {
            let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
            let fs = FsContext::new(root.clone()).unwrap();
            let mut options = OpenOptions::new();
            options.read(true).write(true).create(true);
            options.no_follow = true;
            let prepare = |options: &OpenOptions, path| {
                options.prepare_open(
                    &fs,
                    Path::new(path),
                    &AllowAllPolicy,
                    ResolveFlags::empty(),
                    fs.link_resolver().as_mut(),
                )
            };

            assert!(matches!(
                prepare(&options, "/file"),
                Ok(ControlFlow::Continue(WalkTarget::Missing(terminal)))
                    if terminal.parent().ptr_eq(&root) && terminal.name == "file"
            ));
            assert!(matches!(fs.resolve("/file"), Err(VfsError::NotFound)));
            assert!(matches!(
                prepare(&options, "/file/"),
                Err(VfsError::NotFound)
            ));

            let open = |options: &OpenOptions| {
                let ControlFlow::Continue((opened, created)) = options
                    .open_with_options_and_status(
                        &fs,
                        "/file",
                        &AllowAllPolicy,
                        ResolveFlags::empty(),
                        fs.link_resolver().as_mut(),
                    )
                    .unwrap();
                (opened.into_file().unwrap(), created)
            };
            let (file, created) = open(&options);
            assert!(created);
            let data = b"content";
            assert_eq!(file.write_at(&data[..], 0).unwrap(), data.len());

            options.create_new(true);
            assert!(matches!(
                prepare(&options, "/file"),
                Err(VfsError::AlreadyExists)
            ));
            options.create_new(false).truncate(true);
            assert!(matches!(
                prepare(&options, "/file"),
                Ok(ControlFlow::Continue(WalkTarget::Existing { location, .. }))
                    if location.ptr_eq(file.location())
            ));
            let mut bytes = [0; 7];
            assert_eq!(file.read_at(&mut bytes[..], 0).unwrap(), data.len());
            assert_eq!(&bytes, data);

            let (opened, created) = open(&options);
            assert!(!created);
            assert!(opened.location().ptr_eq(file.location()));
            assert_eq!(file.read_at(&mut bytes[..], 0).unwrap(), 0);
        });
    }

    #[test]
    fn preparing_create_observes_the_final_symlink_target_slot() {
        use axfs_ng_vfs::{CreateAttr, CreateSpec};

        let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
        let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);
        let scope = root.create("scope", CreateSpec::Directory, attr).unwrap();
        let links = scope.create("links", CreateSpec::Directory, attr).unwrap();
        let local = scope.create("files", CreateSpec::Directory, attr).unwrap();
        let global = root.create("files", CreateSpec::Directory, attr).unwrap();
        for (name, target) in [
            ("relative", "../files/relative"),
            ("absolute", "/files/absolute"),
            ("directory-required", "../files/absent/"),
            ("missing-parent", "../absent/child"),
        ] {
            links
                .create(name, CreateSpec::Symlink { target }, attr)
                .unwrap();
        }
        let fs = FsContext::new(root)
            .unwrap()
            .with_current_dir(scope)
            .unwrap();
        let mut options = OpenOptions::new();
        options.read(true).create(true);
        let prepare = |options: &OpenOptions, path, flags| {
            options.prepare_open(
                &fs,
                Path::new(path),
                &AllowAllPolicy,
                flags,
                fs.link_resolver().as_mut(),
            )
        };
        let mut exclusive = options.clone();
        exclusive.create_new(true);
        assert!(matches!(
            prepare(&exclusive, "links/relative", ResolveFlags::NO_SYMLINKS),
            Err(VfsError::AlreadyExists)
        ));
        for path in [
            "links/relative/",
            "links/directory-required",
            "links/missing-parent",
        ] {
            assert!(
                matches!(
                    prepare(&options, path, ResolveFlags::empty()),
                    Err(VfsError::NotFound)
                ),
                "{path}"
            );
        }
        assert!(matches!(
            prepare(&options, "links/absolute", ResolveFlags::BENEATH),
            Err(VfsError::CrossesDevices)
        ));

        for (path, flags, expected_parent, expected_name) in [
            (
                "links/relative",
                ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS,
                &local,
                "relative",
            ),
            ("links/absolute", ResolveFlags::empty(), &global, "absolute"),
            ("links/absolute", ResolveFlags::IN_ROOT, &local, "absolute"),
        ] {
            assert!(
                matches!(
                    prepare(&options, path, flags),
                    Ok(ControlFlow::Continue(WalkTarget::Missing(terminal)))
                        if terminal.parent().ptr_eq(expected_parent) && terminal.name == expected_name
                ),
                "{path} {flags:?}"
            );
            assert!(matches!(
                expected_parent.lookup_no_follow(expected_name),
                Err(VfsError::NotFound)
            ));
            let target = expected_parent
                .create(expected_name, CreateSpec::Regular, attr)
                .unwrap();
            assert!(
                matches!(
                    prepare(&options, path, flags),
                    Ok(ControlFlow::Continue(WalkTarget::Existing {
                        location,
                        observed_name: Some(terminal),
                        newly_created: false,
                    })) if location.ptr_eq(&target)
                        && terminal.parent().ptr_eq(expected_parent)
                        && terminal.name == expected_name
                ),
                "{path} {flags:?}"
            );
        }
    }

    #[test]
    fn preparing_create_preserves_terminal_link_policy() {
        use axfs_ng_vfs::{CreateAttr, CreateSpec};

        use crate::fs_core::walk::FollowTarget;

        struct MagicTerminal(usize);

        impl LinkResolver<u8> for MagicTerminal {
            fn is_magic_link(&self, _: &Location) -> bool {
                true
            }

            fn resolve_link(&mut self, _: &Location) -> VfsResult<FollowTarget<u8>> {
                self.0 += 1;
                Ok(FollowTarget::Terminal(17))
            }
        }

        let root = Mountpoint::new_root(&crate::test_memory::tmpfs()).root_location();
        root.create(
            "link",
            CreateSpec::Symlink { target: "unused" },
            CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0),
        )
        .unwrap();
        let fs = FsContext::new(root).unwrap();
        let mut options = OpenOptions::new();
        options.read(true).create(true);
        let prepare = |path, flags, resolver: &mut MagicTerminal| {
            options.prepare_open(&fs, Path::new(path), &AllowAllPolicy, flags, resolver)
        };
        let mut resolver = MagicTerminal(0);
        assert!(matches!(
            prepare("link", ResolveFlags::NO_MAGICLINKS, &mut resolver),
            Err(VfsError::FilesystemLoop)
        ));
        assert_eq!(resolver.0, 0);
        assert!(matches!(
            prepare("link", ResolveFlags::empty(), &mut resolver),
            Ok(ControlFlow::Break(17))
        ));
        assert!(matches!(
            prepare("link/", ResolveFlags::empty(), &mut resolver),
            Err(VfsError::NotADirectory)
        ));
        assert!(matches!(
            prepare("link", ResolveFlags::IN_ROOT, &mut resolver),
            Err(VfsError::CrossesDevices)
        ));

        // The production create path returns the typed target without
        // creating its display name. An exclusive open never calls the resolver.
        assert!(matches!(
            options.open_with_options_and_status(
                &fs,
                "link",
                &AllowAllPolicy,
                ResolveFlags::empty(),
                &mut resolver
            ),
            Ok(ControlFlow::Break(17))
        ));
        let followed = resolver.0;
        options.create_new(true);
        assert!(matches!(
            options.open_with_options_and_status(
                &fs,
                "link",
                &AllowAllPolicy,
                ResolveFlags::empty(),
                &mut resolver
            ),
            Err(VfsError::AlreadyExists)
        ));
        assert_eq!(resolver.0, followed);
        assert!(matches!(fs.resolve("unused"), Err(VfsError::NotFound)));
    }
}
