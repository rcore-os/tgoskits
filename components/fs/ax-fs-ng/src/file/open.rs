use alloc::sync::Arc;
use core::ops::ControlFlow;

use axfs_ng_vfs::{
    AccessPolicy, AllowAllPolicy, CreateAttr, CreateSpec, InstallEffect, Location, MountFlags,
    NamespaceRead, NamespaceWrite, NodeFlags, NodePermission, NodeType, OpenAccess, OpenCreateKind,
    PinnedLocation, VfsDomain, VfsError, VfsResult, path::Path,
};

use super::{
    WriteAccess,
    handle::{File, FileBackend},
};
use crate::fs_core::{
    FsContext, LinkResolver, PreparedPath, ResolveFlags, WalkIntent, WalkTarget,
    walk::{ChangeReason, WalkError, WalkMode, WalkResult, retry_walk},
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
    Dir(PinnedLocation),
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

    /// Transfers the directory's existing mount-use lease to the caller.
    #[cfg(feature = "vfs")]
    pub fn into_dir(self) -> VfsResult<PinnedLocation> {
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
            Self::Dir(dir) => dir.location().clone(),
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
    truncate_with: Option<fn(&FileBackend) -> VfsResult<()>>,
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
            truncate_with: None,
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

    /// Replaces truncation on an admitted regular file with an owner operation.
    ///
    /// The operation must truncate to zero or return an error. This lets an
    /// inode policy serialize its checks and the resize under the same lock.
    /// Only [`Self::truncate`] requests truncation.
    pub fn truncate_with(&mut self, truncate: fn(&FileBackend) -> VfsResult<()>) -> &mut Self {
        self.truncate_with = Some(truncate);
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
        pin: PinnedLocation,
        credentials: &dyn AccessPolicy,
        access_checked: bool,
        newly_created: bool,
    ) -> VfsResult<OpenResult> {
        crate::synchronous(self.open_pin::<false>(pin, credentials, access_checked, newly_created))
    }

    async fn open_pin<const ASYNC: bool>(
        &self,
        pin: PinnedLocation,
        credentials: &dyn AccessPolicy,
        access_checked: bool,
        newly_created: bool,
    ) -> VfsResult<OpenResult> {
        let loc = pin.location().clone();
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
                .effective_mount_flags()
                .contains(MountFlags::NO_DEV)
        {
            return Err(VfsError::PermissionDenied);
        }

        if !self.path
            && !device
            && loc.is_readonly()
            && (flags.intersects(FileFlags::WRITE | FileFlags::APPEND) || self.truncate)
        {
            return Err(VfsError::ReadOnlyFilesystem);
        }

        if self.directory {
            loc.check_is_dir()?;
        }

        // The pinned node already fixes the file type. Reading full
        // metadata here would repeat the access check's inode lookup.
        // O_PATH and the socket creator only need the directory entry.
        if node_type == NodeType::Socket
            && !self.path
            && !matches!(self.create_kind, OpenCreateKind::Socket)
        {
            return Err(VfsError::NoSuchDeviceOrAddress);
        }

        if !self.path && loc.is_dir() && (self.truncate || flags.contains(FileFlags::WRITE)) {
            return Err(VfsError::IsADirectory);
        }
        if !access_checked {
            self.check_open_access(&loc, &flags, credentials)?;
        }

        Ok(if loc.is_dir() {
            OpenResult::Dir(pin)
        } else {
            let will_truncate = self.will_truncate(&loc, newly_created);
            // Acquire before truncation and retain the lease for writable open
            // descriptions. O_RDONLY|O_TRUNC needs only a temporary lease.
            let write_access = if !self.path
                && node_type == NodeType::RegularFile
                && (flags.contains(FileFlags::WRITE) || will_truncate)
            {
                Some(WriteAccess::acquire(loc.clone())?)
            } else {
                None
            };
            let backend = if self.path || node_type != NodeType::RegularFile {
                FileBackend::new_direct(loc)
            } else {
                self.regular_backend::<ASYNC>(loc, flags).await?
            };
            if will_truncate {
                match self.truncate_with {
                    Some(truncate) => truncate(&backend)?,
                    None if ASYNC => backend.set_len_async(0).await?,
                    None => backend.set_len(0)?,
                }
            }
            let mut file = File::from_admitted(backend, flags, pin);
            if flags.contains(FileFlags::WRITE) {
                file.write_access = write_access.map(Arc::new);
            }
            OpenResult::File(file)
        })
    }

    // The caller has admitted this exact object and acquired any writer
    // lease. Run the factory before truncation, outside namespace guards.
    async fn regular_backend<const ASYNC: bool>(
        &self,
        loc: Location,
        flags: FileFlags,
    ) -> VfsResult<FileBackend> {
        let access = Self::open_access(&flags);
        let node_flags = loc.flags();
        let always_cache = node_flags.contains(NodeFlags::ALWAYS_CACHE);
        let file = loc.entry().as_file()?;
        if let Some(operations) = if ASYNC {
            file.open_async(access).await?
        } else {
            file.open(access)?
        } {
            // A shared page cache cannot represent per-description data.
            if always_cache || operations.inner().flags().contains(NodeFlags::ALWAYS_CACHE) {
                return Err(VfsError::OperationNotSupported);
            }
            return Ok(FileBackend::OpenedRegular {
                location: loc,
                operations,
            });
        }
        if !always_cache && node_flags.contains(NodeFlags::NON_CACHEABLE) {
            return Ok(FileBackend::new_direct(loc));
        }
        // A regular direct open bypasses page data, but participates in
        // the same inode's dirty-page, EOF and mapping lifetime protocol.
        let cached = if ASYNC {
            super::CachedFile::get_or_create_async(loc).await?
        } else {
            super::CachedFile::get_or_create(loc)?
        };
        Ok(if self.direct && !always_cache {
            FileBackend::DirectRegular(cached)
        } else {
            FileBackend::Cached(cached)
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
        self._open(PinnedLocation::new(loc)?, credentials, false, false)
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
        if (self.create || self.create_new) && self.directory && !self.path {
            return Err(VfsError::InvalidInput);
        }
        let path = path.as_ref();
        let admitted = retry_walk(flags, |mode| {
            let prepared =
                self.prepare_open_in_mode(context, path, credentials, flags, resolver, mode)?;
            self.admit(prepared, credentials)
        })?;
        match admitted {
            ControlFlow::Break(target) => Ok(ControlFlow::Break(target)),
            ControlFlow::Continue(admitted) => {
                let created = admitted.newly_created;
                self.open_admitted(admitted, credentials)
                    .map(|opened| ControlFlow::Continue((opened, created)))
            }
        }
    }

    fn create_attributes(&self) -> CreateAttr {
        let (uid, gid) = self.user.unwrap_or((0, 0));
        CreateAttr::new(NodePermission::from_bits_truncate(self.mode as _), uid, gid)
    }

    #[cfg(test)]
    fn prepare_open<T>(
        &self,
        context: &FsContext,
        path: &Path,
        credentials: &dyn AccessPolicy,
        flags: ResolveFlags,
        resolver: &mut dyn LinkResolver<T>,
    ) -> WalkResult<PreparedPath<T>> {
        self.prepare_open_in_mode(
            context,
            path,
            credentials,
            flags,
            resolver,
            WalkMode::Optimistic,
        )
    }

    fn prepare_open_in_mode<T>(
        &self,
        context: &FsContext,
        path: &Path,
        credentials: &dyn AccessPolicy,
        flags: ResolveFlags,
        resolver: &mut dyn LinkResolver<T>,
        mode: WalkMode,
    ) -> WalkResult<PreparedPath<T>> {
        let intent = self.intent();
        context.prepare_path(path, flags, intent, mode, resolver, |directory| {
            credentials.check_access(directory, NodePermission::OTHER_EXEC)
        })
    }

    fn intent(&self) -> WalkIntent {
        WalkIntent {
            follow_final: !self.no_follow,
            allow_missing: (self.create || self.create_new) && !self.path,
            require_directory: self.directory,
            exclusive: self.create_new && !self.path,
            allow_terminal: (!self.create_new || self.path) && !self.directory,
        }
    }

    /// Opens a path using asynchronous lookup and regular file operations.
    pub async fn open_async(
        &self,
        context: &FsContext,
        path: impl AsRef<Path>,
    ) -> VfsResult<OpenResult> {
        self.open_with_credentials_async(context, path, &AllowAllPolicy)
            .await
    }

    /// Checks search and final access using the supplied policy.
    pub async fn open_with_credentials_async(
        &self,
        context: &FsContext,
        path: impl AsRef<Path>,
        credentials: &dyn AccessPolicy,
    ) -> VfsResult<OpenResult> {
        if !self.is_valid() || ((self.create || self.create_new) && self.directory && !self.path) {
            return Err(VfsError::InvalidInput);
        }
        let mut intent = self.intent();
        let admitted = loop {
            let prepared = context
                .prepare_async(path.as_ref(), intent, credentials)
                .await?;
            match &prepared.target {
                WalkTarget::Missing { parent, name } => {
                    let parent_pin = PinnedLocation::new(parent.clone())?;
                    let created = parent
                        .create_checked_async(
                            name,
                            self.create_kind.into(),
                            self.create_attributes(),
                            credentials,
                        )
                        .await;
                    match created {
                        Err(VfsError::AlreadyExists)
                            if !self.create_new && intent.allow_missing =>
                        {
                            // A concurrent creator won. Authorize the actual winner,
                            // including link traversal, without retrying the mutation.
                            intent.allow_missing = false;
                            continue;
                        }
                        result => {
                            break AdmittedPath {
                                pin: parent_pin.with_same_mount(result?)?,
                                newly_created: true,
                            };
                        }
                    }
                }
                WalkTarget::Existing(_) => match self.admit_existing(&prepared, credentials)? {
                    ControlFlow::Continue(admitted) => break admitted,
                    ControlFlow::Break(never) => match never {},
                },
                WalkTarget::Terminal(never) => match *never {},
            }
        };
        self.finish_admitted::<true>(admitted, credentials).await
    }

    fn acquire_read<'d>(
        domain: &'d VfsDomain,
        epoch: Option<u64>,
    ) -> WalkResult<NamespaceRead<'d>> {
        match epoch {
            Some(epoch) => domain.read_if_epoch(epoch).map_err(WalkError::epoch),
            None => Ok(domain.read_namespace()),
        }
    }

    fn acquire_write<'d>(
        domain: &'d VfsDomain,
        epoch: Option<u64>,
    ) -> WalkResult<NamespaceWrite<'d>> {
        match epoch {
            Some(epoch) => domain.write_if_epoch(epoch).map_err(WalkError::epoch),
            None => Ok(domain.write_namespace()),
        }
    }

    fn admit<T>(
        &self,
        prepared: PreparedPath<T>,
        credentials: &dyn AccessPolicy,
    ) -> WalkResult<ControlFlow<T, AdmittedPath>> {
        match &prepared.target {
            WalkTarget::Existing(_) => self.admit_existing(&prepared, credentials),
            WalkTarget::Missing { .. } => self.admit_missing(&prepared, credentials),
            WalkTarget::Terminal(_) => self.admit_terminal(prepared),
        }
    }

    fn admit_existing<T>(
        &self,
        prepared: &PreparedPath<T>,
        credentials: &dyn AccessPolicy,
    ) -> WalkResult<ControlFlow<T, AdmittedPath>> {
        let WalkTarget::Existing(location) = &prepared.target else {
            unreachable!()
        };
        if self.create_new && !self.path {
            return Err(VfsError::AlreadyExists.into());
        }
        if self.no_follow && !self.path && location.node_type() == NodeType::Symlink {
            return Err(VfsError::FilesystemLoop.into());
        }
        let flags = self.to_flags()?;
        let domain = prepared.start.mountpoint().domain();
        let type_error = if !self.path
            && location.is_dir()
            && (self.create || self.truncate || flags.contains(FileFlags::WRITE))
        {
            Some(VfsError::IsADirectory)
        } else if self.directory && !location.is_dir() {
            Some(VfsError::NotADirectory)
        } else {
            None
        };
        if let Some(error) = type_error {
            let read = Self::acquire_read(domain, prepared.epoch)?;
            prepared.validate_origins_in(read.access())?;
            let status = prepared.validate_target_in(read.access());
            drop(read);
            return match status {
                Ok(()) => Err(error.into()),
                // If an existing directory was concurrently removed before
                // O_CREAT admission, re-walk so O_CREAT can create the file
                // instead of reporting a spurious ENOENT.
                Err(VfsError::NotFound) if self.create && !self.path && location.is_dir() => {
                    Err(WalkError::Changed(ChangeReason::SlotRace))
                }
                Err(other) => Err(other.into()),
            };
        }
        // OS policy can reenter pathname services. Authorize this held object
        // outside the gate, then validate under the mode's read transaction.
        self.check_open_access(location, &flags, credentials)?;
        let read = Self::acquire_read(domain, prepared.epoch)?;
        prepared.validate_in(read.access())?;
        let pin = PinnedLocation::new(location.clone())?;
        drop(read);
        Ok(ControlFlow::Continue(AdmittedPath {
            pin,
            newly_created: false,
        }))
    }

    fn admit_missing<T>(
        &self,
        prepared: &PreparedPath<T>,
        credentials: &dyn AccessPolicy,
    ) -> WalkResult<ControlFlow<T, AdmittedPath>> {
        let WalkTarget::Missing { parent, name } = &prepared.target else {
            unreachable!()
        };
        let domain = prepared.start.mountpoint().domain();

        // Confirm the final slot is still vacant before charging parent write
        // permission or read-only checks; an already-installed entry must go
        // through the unified Existing admission path.
        parent.prepare_namespace_lookup(name)?;
        {
            let read = Self::acquire_read(domain, prepared.epoch)?;
            prepared.validate_in(read.access())?;
            let probe = parent.lookup_no_follow_in(read.access(), name);
            drop(read);
            match probe {
                Ok(existing) => {
                    return self.admit_raced_existing(prepared, parent, existing, credentials);
                }
                Err(VfsError::NotFound) => {}
                Err(error) => return Err(error.into()),
            }
        }

        let spec = match self.create_kind {
            OpenCreateKind::Regular => CreateSpec::Regular,
            OpenCreateKind::Socket => CreateSpec::Socket,
        };
        // Search was checked at each real component during prepare.
        // Check the actual held parent outside the namespace gate, never its
        // untraversed ancestors.
        credentials.check_access(parent, NodePermission::OTHER_EXEC)?;
        credentials.check_access(parent, NodePermission::OTHER_WRITE)?;
        parent.prepare_namespace_lookup(name)?;

        let mut write = Self::acquire_write(domain, prepared.epoch)?;
        prepared.validate_in(write.access())?;
        match parent.lookup_no_follow_in(write.access(), name) {
            Ok(existing) => {
                drop(write);
                return self.admit_raced_existing(prepared, parent, existing, credentials);
            }
            Err(VfsError::NotFound) => {}
            Err(error) => {
                drop(write);
                return Err(error.into());
            }
        }
        if parent.is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem.into());
        }
        credentials.check_create(parent, spec)?;
        // Acquire a mount use before mutation. A successful installation
        // uses exactly this mount, never a covering mount or fresh lookup.
        let parent_pin = PinnedLocation::new(parent.clone())?;
        let outcome = parent.create_in(&mut write, name, spec, self.create_attributes());
        // Publication has already happened. Preserve the original
        // status, and retain the effect until the writer is released.
        let admitted = match (&outcome.status, &outcome.effect) {
            (Err(error), _) => Err(*error),
            (Ok(()), InstallEffect::Installed(entry)) => parent_pin
                .with_same_mount(Location::new(parent.mountpoint().clone(), entry.clone()))
                .map(|pin| AdmittedPath {
                    pin,
                    newly_created: true,
                }),
            (Ok(()), InstallEffect::Unchanged | InstallEffect::Indeterminate) => Err(VfsError::Io),
        };
        drop(write);
        drop(outcome);
        drop(parent_pin);
        Ok(ControlFlow::Continue(admitted?))
    }

    fn admit_raced_existing<T>(
        &self,
        prepared: &PreparedPath<T>,
        parent: &Location,
        existing: Location,
        credentials: &dyn AccessPolicy,
    ) -> WalkResult<ControlFlow<T, AdmittedPath>> {
        if prepared.flags.contains(ResolveFlags::NO_XDEV)
            && !Arc::ptr_eq(parent.mountpoint(), existing.mountpoint())
        {
            return Err(VfsError::CrossesDevices.into());
        }
        if self.create_new {
            return Err(VfsError::AlreadyExists.into());
        }
        if existing.node_type() == NodeType::Symlink && !self.no_follow {
            if prepared.flags.contains(ResolveFlags::NO_SYMLINKS) {
                return Err(VfsError::FilesystemLoop.into());
            }
            // Re-walk so symlink expansion, loop budget, and ResolveFlags are
            // enforced uniformly by the path walker.
            return Err(WalkError::Changed(ChangeReason::SlotRace));
        }
        let existing_prepared = PreparedPath {
            start: prepared.start.clone(),
            effective_root: prepared.effective_root.clone(),
            flags: prepared.flags,
            epoch: prepared.epoch,
            target: WalkTarget::Existing(existing),
        };
        self.admit_existing(&existing_prepared, credentials)
    }

    fn admit_terminal<T>(
        &self,
        prepared: PreparedPath<T>,
    ) -> WalkResult<ControlFlow<T, AdmittedPath>> {
        let domain = prepared.start.mountpoint().domain();
        let read = Self::acquire_read(domain, prepared.epoch)?;
        prepared.validate_in(read.access())?;
        drop(read);
        let WalkTarget::Terminal(target) = prepared.target else {
            unreachable!()
        };
        Ok(ControlFlow::Break(target))
    }

    fn open_admitted(
        &self,
        admitted: AdmittedPath,
        credentials: &dyn AccessPolicy,
    ) -> VfsResult<OpenResult> {
        crate::synchronous(self.finish_admitted::<false>(admitted, credentials))
    }

    async fn finish_admitted<const ASYNC: bool>(
        &self,
        admitted: AdmittedPath,
        credentials: &dyn AccessPolicy,
    ) -> VfsResult<OpenResult> {
        if admitted.newly_created {
            let flags = self.to_flags()?;
            self.authorize_open_policy(admitted.pin.location(), &flags, true, credentials)?;
        }
        // No pathname operation or second DAC admission after this point.
        // The pin stays live throughout factory preparation and truncation.
        self.open_pin::<ASYNC>(admitted.pin, credentials, true, admitted.newly_created)
            .await
    }

    fn will_truncate(&self, location: &Location, newly_created: bool) -> bool {
        self.truncate
            && !self.path
            && !newly_created
            && location.node_type() == NodeType::RegularFile
    }

    fn open_access(flags: &FileFlags) -> OpenAccess {
        let mut access = OpenAccess::empty();
        access.set(OpenAccess::READ, flags.contains(FileFlags::READ));
        access.set(OpenAccess::WRITE, flags.contains(FileFlags::WRITE));
        access
    }

    fn authorize_open_policy(
        &self,
        location: &Location,
        flags: &FileFlags,
        newly_created: bool,
        credentials: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        if self.path {
            return Ok(());
        }
        credentials.check_open(
            location,
            Self::open_access(flags),
            self.will_truncate(location, newly_created),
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
            credentials.check_access(location, required)?;
        }
        self.authorize_open_policy(location, flags, false, credentials)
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

impl Default for OpenOptions {
    fn default() -> Self {
        Self::new()
    }
}

struct AdmittedPath {
    pin: PinnedLocation,
    newly_created: bool,
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use core::any::Any;

    use axfs_ng_vfs::{
        DeviceId, DirEntry, FileNode, FileTime, Filesystem, FilesystemOps, Metadata,
        MetadataUpdate, Mountpoint, NodeOps, NodePermission, NodeType, Reference, RegularFileOps,
        StatFs, VfsError,
    };

    use super::*;

    mod admission;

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
        fn read_at_async<'a>(
            &'a self,
            buf: &'a mut [u8],
            offset: u64,
        ) -> axfs_ng_vfs::VfsFuture<'a, usize> {
            alloc::boxed::Box::pin(async move {
                let mut pending = true;
                core::future::poll_fn(|cx| {
                    if core::mem::take(&mut pending) {
                        cx.waker().wake_by_ref();
                        core::task::Poll::Pending
                    } else {
                        core::task::Poll::Ready(())
                    }
                })
                .await;
                buf[0] = offset as u8;
                Ok(1)
            })
        }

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
            atime: FileTime::ZERO,
            mtime: FileTime::ZERO,
            ctime: FileTime::ZERO,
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

    #[test]
    fn positioned_async_read_suspends_without_advancing_the_cursor() {
        use core::{
            pin::pin,
            task::{Context, Poll, Waker},
        };

        let location = test_location(metadata(0, 0, 90, NodePermission::default()));
        let file = OpenOptions::new()
            .read(true)
            .direct(true)
            .open_loc(location)
            .unwrap()
            .into_file()
            .unwrap();
        let mut bytes = [0; 1];
        {
            let mut operation = pin!(file.read_at_async(&mut bytes, 7));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(operation.as_mut().poll(&mut cx).is_pending());
            assert_eq!(file.position(), Some(0));
            assert_eq!(operation.as_mut().poll(&mut cx), Poll::Ready(Ok(1)));
        }
        assert_eq!(bytes, [7]);
        assert_eq!(file.position(), Some(0));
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

        assert!(
            options
                ._open(
                    PinnedLocation::new(location.clone()).unwrap(),
                    &credentials,
                    true,
                    true,
                )
                .is_ok()
        );
        assert!(matches!(
            options._open(
                PinnedLocation::new(location).unwrap(),
                &credentials,
                false,
                false,
            ),
            Err(VfsError::PermissionDenied)
        ));
    }

    #[test]
    fn open_with_create_only_requires_parent_write_for_a_missing_name() {
        use axfs_ng_vfs::{CreateAttr, CreateSpec};

        let root = crate::test_memory::isolated_root();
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
            let root = crate::test_memory::isolated_root();
            let fs = FsContext::new(root.clone()).unwrap();
            let mut options = OpenOptions::new();
            options.read(true).write(true).create(true);
            options.no_follow = true;
            let prepare = |options: &OpenOptions, path| {
                options
                    .prepare_open(
                        &fs,
                        Path::new(path),
                        &AllowAllPolicy,
                        ResolveFlags::empty(),
                        fs.link_resolver().as_mut(),
                    )
                    .map_err(VfsError::from)
            };

            assert!(matches!(
                prepare(&options, "/file"),
                Ok(PreparedPath { target: WalkTarget::Missing { parent, name }, .. })
                    if parent.ptr_eq(&root) && name.as_ref() == "file"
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
                Ok(PreparedPath { target: WalkTarget::Existing(location), .. })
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

        let root = crate::test_memory::isolated_root();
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
            options
                .prepare_open(
                    &fs,
                    Path::new(path),
                    &AllowAllPolicy,
                    flags,
                    fs.link_resolver().as_mut(),
                )
                .map_err(VfsError::from)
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
                    Ok(PreparedPath { target: WalkTarget::Missing { parent, name }, .. })
                        if parent.ptr_eq(expected_parent) && name.as_ref() == expected_name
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
                    Ok(PreparedPath { target: WalkTarget::Existing(location), .. })
                        if location.ptr_eq(&target)
                            && location.parent().is_some_and(|parent| parent.ptr_eq(expected_parent))
                            && location.name().as_ref() == expected_name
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

        let root = crate::test_memory::isolated_root();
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
            options
                .prepare_open(&fs, Path::new(path), &AllowAllPolicy, flags, resolver)
                .map_err(VfsError::from)
        };
        let mut resolver = MagicTerminal(0);
        assert!(matches!(
            prepare("link", ResolveFlags::NO_MAGICLINKS, &mut resolver),
            Err(VfsError::FilesystemLoop)
        ));
        assert_eq!(resolver.0, 0);
        assert!(matches!(
            prepare("link", ResolveFlags::empty(), &mut resolver),
            Ok(PreparedPath {
                target: WalkTarget::Terminal(17),
                ..
            })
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
