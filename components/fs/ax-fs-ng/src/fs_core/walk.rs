use alloc::{borrow::Cow, string::String, sync::Arc, vec::Vec};
use core::{convert::Infallible, ops::ControlFlow};

use axfs_ng_vfs::{
    Location, NamespaceAccess, NodeType, VfsError, VfsResult,
    path::{Component, Path, PathDirectoryRequirement as DirectoryRequirement},
};

use super::{FsContext, SYMLINKS_MAX};

bitflags::bitflags! {
    /// Restrictions applied to every component of one path walk.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ResolveFlags: u8 {
        /// Reject mount crossings with `EXDEV`.
        const NO_XDEV = 1 << 0;
        /// Reject following magic links with `ELOOP`.
        const NO_MAGICLINKS = 1 << 1;
        /// Reject following any symbolic link with `ELOOP`.
        const NO_SYMLINKS = 1 << 2;
        /// Reject absolute paths, escapes above the starting directory, and magic jumps.
        const BENEATH = 1 << 3;
        /// Treat the starting directory as the root and reject magic jumps.
        const IN_ROOT = 1 << 4;
        /// Resolve purely from in-memory cached state without blocking, failing with `WouldBlock` otherwise.
        const CACHED = 1 << 5;
    }
}

/// The result of following a symbolic link.
#[derive(Debug)]
pub enum FollowTarget<T = Infallible> {
    /// Resolve path text relative to the directory containing the link.
    Path(String),
    /// Continue at a referenced location without looking up its name or following a covering mount.
    Jump(Location),
    /// A referenced object with no VFS location, only usable as a final target.
    Terminal(T),
}

/// A per-walk hook, called without a VFS directory or mount lock held.
///
/// Callers must not hold higher-level locks that the resolver may itself acquire.
pub trait LinkResolver<T = Infallible> {
    /// Classify a magic link without resolving its target. Classification must
    /// remain true even when the target is gone or has no VFS location.
    fn is_magic_link(&self, _link: &Location) -> bool {
        false
    }

    /// Whether this particular link can be followed by reading its VFS text
    /// directly. Opt in only when resolution is exactly the ordinary VFS read,
    /// with no additional policy, text rewrite, or resolver side effect.
    /// A custom resolver returning `Path` does not imply this opt-in.
    fn uses_vfs_symlink_text(&self, _link: &Location) -> bool {
        false
    }

    /// Follow a link. Return `Path` only for ordinary links. Errors are final;
    /// there is no fallback to display text for a magic link.
    fn resolve_link(&mut self, link: &Location) -> VfsResult<FollowTarget<T>>;
}

/// Follow ordinary links by reading their paths from the VFS.
#[derive(Debug, Default)]
pub struct DefaultLinkResolver;

impl<T> LinkResolver<T> for DefaultLinkResolver {
    fn uses_vfs_symlink_text(&self, _link: &Location) -> bool {
        true
    }

    fn resolve_link(&mut self, link: &Location) -> VfsResult<FollowTarget<T>> {
        link.read_link().map(FollowTarget::Path)
    }
}

/// Decisions made before a side-effect-free path walk.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WalkIntent {
    pub follow_final: bool,
    pub allow_missing: bool,
    pub require_directory: bool,
    pub exclusive: bool,
    pub allow_terminal: bool,
}

impl WalkIntent {
    pub const fn lookup(follow_final: bool) -> Self {
        Self {
            follow_final,
            allow_missing: false,
            require_directory: false,
            exclusive: false,
            allow_terminal: true,
        }
    }
}

/// Why an in-flight path observation could not be admitted without retrying.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChangeReason {
    /// Global namespace epoch advanced during optimistic resolution or admission.
    EpochChanged,
    /// A concurrent same-slot race (e.g., a symlink installed or directory
    /// removed in a racing `O_CREAT` slot) requires a fresh lookup.
    SlotRace,
}

/// Only an invalidated observation can restart a walk. A filesystem, policy
/// or resolver returning WouldBlock must propagate its own error unchanged.
#[derive(Debug)]
pub(crate) enum WalkError {
    Changed(ChangeReason),
    Failure(VfsError),
}

pub(crate) type WalkResult<T> = Result<T, WalkError>;

impl WalkError {
    pub(crate) fn epoch(error: VfsError) -> Self {
        match error {
            VfsError::WouldBlock => Self::Changed(ChangeReason::EpochChanged),
            other => Self::Failure(other),
        }
    }
}

impl From<VfsError> for WalkError {
    fn from(error: VfsError) -> Self {
        Self::Failure(error)
    }
}

impl From<WalkError> for VfsError {
    fn from(error: WalkError) -> Self {
        match error {
            WalkError::Changed(_) => Self::WouldBlock,
            WalkError::Failure(error) => error,
        }
    }
}

/// Number of optimistic epoch-checked attempts before switching to
/// namespace-locked resolution for non-scoped walks.
const OPTIMISTIC_WALK_ATTEMPTS: usize = 2;

/// Bounded retry cap for guarded re-walks triggered by a concurrent same-slot
/// race, preventing starvation or unbounded spinning.
const MAX_GUARDED_RETRIES: usize = 8;

/// Controls whether path resolution requires one unchanged global namespace
/// epoch (`Optimistic`), validates each step under blocking namespace locks
/// (`Guarded`), or resolves strictly from in-memory caches without blocking
/// (`Cached`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WalkMode {
    Optimistic,
    Guarded,
    Cached,
}

impl ResolveFlags {
    /// Whether these flags require a single unchanged namespace epoch to prove
    /// containment under the starting directory (`BENEATH` / `IN_ROOT`).
    ///
    /// Non-scoped restrictions (`NO_XDEV`, `NO_SYMLINKS`, `NO_MAGICLINKS`) are
    /// enforced per component in both optimistic and guarded modes.
    pub(crate) const fn requires_single_epoch(self) -> bool {
        self.intersects(Self::BENEATH.union(Self::IN_ROOT))
    }
}

pub(crate) fn retry_walk<R>(
    flags: ResolveFlags,
    mut attempt: impl FnMut(WalkMode) -> WalkResult<R>,
) -> VfsResult<R> {
    if flags.contains(ResolveFlags::CACHED) {
        return attempt(WalkMode::Cached).map_err(Into::into);
    }
    if flags.requires_single_epoch() {
        return attempt(WalkMode::Optimistic).map_err(Into::into);
    }
    for _ in 0..OPTIMISTIC_WALK_ATTEMPTS {
        match attempt(WalkMode::Optimistic) {
            Err(WalkError::Changed(_)) => continue,
            result => return result.map_err(Into::into),
        }
    }
    for _ in 0..MAX_GUARDED_RETRIES {
        match attempt(WalkMode::Guarded) {
            Err(WalkError::Changed(ChangeReason::SlotRace)) => continue,
            result => return result.map_err(Into::into),
        }
    }
    Err(VfsError::WouldBlock)
}

/// A selected object or vacant final slot, never an admitted operation.
#[derive(Debug)]
pub(crate) enum WalkTarget<T = Infallible> {
    Existing(Location),
    Missing { parent: Location, name: Arc<str> },
    Terminal(T),
}

/// Read-only observations to be validated before pathname admission.
///
/// The epoch covers directory mutations in this domain. Dynamic owners must
/// also validate their live bindings before use.
#[derive(Debug)]
pub(crate) struct PreparedPath<T = Infallible> {
    pub start: Location,
    pub effective_root: Location,
    pub flags: ResolveFlags,
    pub epoch: Option<u64>,
    pub target: WalkTarget<T>,
}

impl<T> PreparedPath<T> {
    /// Validates the held walk origin and effective root under `access`.
    pub(crate) fn validate_origins_in(&self, access: NamespaceAccess<'_>) -> VfsResult<()> {
        self.start.validate_namespace_origin_in(access)?;
        if !self.start.ptr_eq(&self.effective_root) {
            self.effective_root.validate_namespace_origin_in(access)?;
        }
        Ok(())
    }

    /// Validates the selected target binding and scoped containment under `access`.
    pub(crate) fn validate_target_in(&self, access: NamespaceAccess<'_>) -> VfsResult<()> {
        let scoped = self.flags.requires_single_epoch();
        let target = match &self.target {
            WalkTarget::Existing(location) => {
                if scoped {
                    location.validate_namespace_origin_in(access)?;
                } else {
                    location.validate_namespace_object_in(access)?;
                }
                location
            }
            WalkTarget::Missing { parent, .. } => {
                parent.validate_namespace_origin_in(access)?;
                parent
            }
            WalkTarget::Terminal(_) => return Ok(()),
        };
        if scoped && !contained(target, &self.effective_root) {
            return Err(VfsError::CrossesDevices);
        }
        Ok(())
    }

    /// Validates held bindings and scope with the caller's namespace access.
    /// The caller must first acquire `read_if_epoch`/`write_if_epoch(epoch)`
    /// when `self.epoch` is `Some(epoch)`, or `read_namespace`/`write_namespace`
    /// when `self.epoch` is `None`.
    pub(crate) fn validate_in(&self, access: NamespaceAccess<'_>) -> VfsResult<()> {
        self.validate_origins_in(access)?;
        self.validate_target_in(access)
    }

    /// Validates held origins, target, and scoped containment purely from
    /// local spinlocks and `epoch` without acquiring blocking namespace locks.
    pub(crate) fn validate_cached(
        &self,
        domain: &axfs_ng_vfs::VfsDomain,
        epoch: u64,
    ) -> WalkResult<()> {
        if !self.start.has_stable_origin(domain, epoch)
            || (!self.start.ptr_eq(&self.effective_root)
                && !self.effective_root.has_stable_origin(domain, epoch))
        {
            return Err(WalkError::Changed(ChangeReason::EpochChanged));
        }
        let target = match &self.target {
            WalkTarget::Existing(location) => {
                if !location.has_stable_origin(domain, epoch) {
                    return Err(WalkError::Changed(ChangeReason::EpochChanged));
                }
                location
            }
            WalkTarget::Missing { .. } | WalkTarget::Terminal(_) => {
                return Err(WalkError::Failure(VfsError::WouldBlock));
            }
        };
        if self.flags.requires_single_epoch() && !contained(target, &self.effective_root) {
            if !domain.confirms_epoch(epoch) {
                return Err(WalkError::Changed(ChangeReason::EpochChanged));
            }
            return Err(WalkError::Failure(VfsError::CrossesDevices));
        }
        if !domain.confirms_epoch(epoch) {
            return Err(WalkError::Changed(ChangeReason::EpochChanged));
        }
        Ok(())
    }
}

fn contained(target: &Location, root: &Location) -> bool {
    let mut current = Some(target.clone());
    while let Some(location) = current {
        if FsContext::at_lookup_root(&location, root) {
            return true;
        }
        current = location.parent();
    }
    false
}

pub(super) fn lookup_result(
    result: VfsResult<ControlFlow<Infallible, Location>>,
) -> VfsResult<Location> {
    match result? {
        ControlFlow::Continue(location) => Ok(location),
        ControlFlow::Break(never) => match never {},
    }
}

pub(super) struct PathWalk<'ctx, 'a, T = Infallible> {
    context: &'ctx FsContext,
    flags: ResolveFlags,
    resolver: &'a mut dyn LinkResolver<T>,
    check_search: &'a dyn Fn(&Location) -> VfsResult<()>,
    pub(super) followed: usize,
    // A stable origin followed only by permanent, exact cache hits.
    // A guarded step or ".." requires a fresh proof of the final chain.
    stable_prefix: bool,
}

impl<'ctx, 'a, T> PathWalk<'ctx, 'a, T> {
    pub(super) fn new(
        context: &'ctx FsContext,
        flags: ResolveFlags,
        resolver: &'a mut dyn LinkResolver<T>,
        check_search: &'a dyn Fn(&Location) -> VfsResult<()>,
    ) -> VfsResult<Self> {
        if flags.contains(ResolveFlags::BENEATH | ResolveFlags::IN_ROOT) {
            return Err(VfsError::InvalidInput);
        }
        Ok(Self {
            context,
            flags,
            resolver,
            check_search,
            followed: 0,
            stable_prefix: false,
        })
    }

    pub(super) fn search(&self, directory: &Location) -> VfsResult<()> {
        directory.check_is_dir()?;
        (self.check_search)(directory)
    }

    pub(super) fn scoped(&self) -> bool {
        self.flags
            .intersects(ResolveFlags::BENEATH | ResolveFlags::IN_ROOT)
    }

    fn root(&self) -> &'ctx Location {
        if self.scoped() {
            self.context.current_dir()
        } else {
            self.context.root_dir()
        }
    }

    fn contained(&self, target: &Location) -> bool {
        contained(target, self.root())
    }

    fn check_mount(&self, from: &Location, to: &Location) -> VfsResult<()> {
        if self.flags.contains(ResolveFlags::NO_XDEV)
            && !Arc::ptr_eq(from.mountpoint(), to.mountpoint())
        {
            return Err(VfsError::CrossesDevices);
        }
        Ok(())
    }

    fn check_containment(&self, loc: &Location) -> VfsResult<()> {
        if self.scoped() && !self.contained(loc) {
            return Err(VfsError::CrossesDevices);
        }
        Ok(())
    }

    pub(super) fn resolve(
        &mut self,
        path: &Path,
        follow_final: bool,
    ) -> VfsResult<ControlFlow<T, Location>> {
        if path.as_str().is_empty() {
            let selected = self.context.current_dir().clone();
            let domain = selected.mountpoint().domain();
            if self.flags.contains(ResolveFlags::CACHED) {
                let epoch = domain.try_stable_epoch().ok_or(VfsError::WouldBlock)?;
                if !selected.has_stable_origin(domain, epoch) {
                    return Err(VfsError::WouldBlock);
                }
                return Ok(ControlFlow::Continue(selected));
            }
            {
                let read = domain.read_namespace();
                selected.validate_namespace_origin_in(read.access())?;
            }
            return Ok(ControlFlow::Continue(selected));
        }
        let followed = self.followed;
        let target = retry_walk(self.flags, |mode| {
            self.followed = followed;
            let (start, epoch, target) =
                self.select(path, WalkIntent::lookup(follow_final), mode)?;
            // Only ordinary positive lookups can finish optimistically.
            // Open, scoped walks and typed jumps keep their full admission.
            let domain = start.mountpoint().domain();
            if mode == WalkMode::Cached {
                let epoch = epoch.ok_or(VfsError::WouldBlock)?;
                let prepared = self.hold(start, Some(epoch), target);
                prepared.validate_cached(domain, epoch)?;
                return Ok(prepared.target);
            }
            if let Some(epoch) = epoch {
                if self.flags.is_empty()
                    && self.followed == followed
                    && self.stable_prefix
                    && matches!(target, WalkTarget::Existing(_))
                    && domain.confirms_epoch(epoch)
                {
                    return Ok(target);
                }
                let prepared = self.hold(start, Some(epoch), target);
                let read = domain.read_if_epoch(epoch).map_err(WalkError::epoch)?;
                prepared.validate_in(read.access())?;
                drop(read);
                Ok(prepared.target)
            } else {
                let prepared = self.hold(start, None, target);
                let read = domain.read_namespace();
                prepared.validate_in(read.access())?;
                drop(read);
                Ok(prepared.target)
            }
        })?;
        match target {
            WalkTarget::Existing(location) => Ok(ControlFlow::Continue(location)),
            WalkTarget::Missing { .. } => Err(VfsError::NotFound),
            WalkTarget::Terminal(target) => Ok(ControlFlow::Break(target)),
        }
    }

    pub(super) fn prepare(
        &mut self,
        path: &Path,
        intent: WalkIntent,
        mode: WalkMode,
    ) -> WalkResult<PreparedPath<T>> {
        let (start, epoch, target) = self.select(path, intent, mode)?;
        Ok(self.hold(start, epoch, target))
    }

    // Only admissions that outlive selection need their own origin references.
    fn hold(&self, start: &Location, epoch: Option<u64>, target: WalkTarget<T>) -> PreparedPath<T> {
        PreparedPath {
            start: start.clone(),
            effective_root: self.root().clone(),
            flags: self.flags,
            epoch,
            target,
        }
    }

    fn select(
        &mut self,
        path: &Path,
        intent: WalkIntent,
        mode: WalkMode,
    ) -> WalkResult<(&'ctx Location, Option<u64>, WalkTarget<T>)> {
        if path.as_str().is_empty() {
            return Err(VfsError::NotFound.into());
        }
        if path.is_absolute() && self.flags.contains(ResolveFlags::BENEATH) {
            return Err(VfsError::CrossesDevices.into());
        }
        // Absolute requests select the effective root, not the cwd/dirfd.
        // Relative requests retain a covered held start without following its cover.
        let start = if path.is_absolute() {
            self.root()
        } else {
            self.context.current_dir()
        };
        let domain = start.mountpoint().domain();
        let epoch = match mode {
            WalkMode::Optimistic => {
                let sampled = domain.stable_epoch();
                self.stable_prefix = start.has_stable_origin(domain, sampled)
                    && (start.ptr_eq(self.root())
                        || self.root().has_stable_origin(domain, sampled));
                let epoch = if self.stable_prefix {
                    sampled
                } else {
                    let read = domain.read_namespace();
                    start.validate_namespace_origin_in(read.access())?;
                    if !start.ptr_eq(self.root()) {
                        self.root().validate_namespace_origin_in(read.access())?;
                    }
                    read.epoch()
                };
                Some(epoch)
            }
            WalkMode::Guarded => {
                debug_assert!(!self.scoped());
                self.stable_prefix = false;
                let read = domain.read_namespace();
                start.validate_namespace_origin_in(read.access())?;
                if !start.ptr_eq(self.root()) {
                    self.root().validate_namespace_origin_in(read.access())?;
                }
                None
            }
            WalkMode::Cached => {
                let sampled = domain.try_stable_epoch().ok_or(VfsError::WouldBlock)?;
                self.stable_prefix = start.has_stable_origin(domain, sampled)
                    && (start.ptr_eq(self.root())
                        || self.root().has_stable_origin(domain, sampled));
                if !self.stable_prefix {
                    return Err(VfsError::WouldBlock.into());
                }
                Some(sampled)
            }
        };
        let mut tail = WalkTail::initial(intent.follow_final && !intent.exclusive);
        if intent.require_directory {
            tail.required = DirectoryRequirement::Directory;
        }
        let result = self.resolve_core(
            start.clone(),
            Segment::new(Cow::Borrowed(path.as_str()), tail),
            intent,
            mode,
            epoch,
        );
        // Namespace instability can explain topology/lookup errors, not DAC
        // errors or link policy failures. Do not turn arbitrary errors into retries.
        let target = match result {
            Err(WalkError::Failure(
                VfsError::NotFound | VfsError::NotADirectory | VfsError::CrossesDevices,
            )) if (self.scoped() || mode == WalkMode::Cached)
                && epoch.is_some_and(|e| domain.namespace_epoch() != e) =>
            {
                return Err(WalkError::Changed(ChangeReason::EpochChanged));
            }
            other => other?,
        };
        Ok((start, epoch, target))
    }

    fn resolve_core(
        &mut self,
        mut location: Location,
        mut segment: Segment<'_>,
        intent: WalkIntent,
        mode: WalkMode,
        epoch: Option<u64>,
    ) -> WalkResult<WalkTarget<T>> {
        let cached = mode == WalkMode::Cached;
        // This is the original iterative suffix engine. Only pending suffixes
        // are stacked; a chain of terminal links replaces the active segment.
        let mut suffixes = Vec::new();
        'walk: loop {
            while segment.offset < segment.text.len() {
                let offset = segment.offset;
                let mut components = Path::new(&segment.text[offset..]).components();
                let Some(component) = components.next() else {
                    break;
                };
                let first = offset == 0;
                segment.offset = segment.text.len() - components.as_path().as_str().len();
                match component {
                    Component::CurDir => {}
                    Component::RootDir if !first => continue,
                    Component::RootDir => {
                        if self.flags.contains(ResolveFlags::BENEATH) {
                            return Err(VfsError::CrossesDevices.into());
                        }
                        let root = self.root();
                        if !segment.tail.initial {
                            self.check_mount(&location, root)?;
                            location = root.clone();
                        }
                    }
                    Component::ParentDir => {
                        self.stable_prefix = false;
                        self.search(&location)?;
                        let domain = location.mountpoint().domain().clone();
                        if cached {
                            let epoch = epoch.ok_or(VfsError::WouldBlock)?;
                            let parent = if FsContext::at_lookup_root(&location, self.root()) {
                                if !domain.confirms_epoch(epoch) {
                                    return Err(WalkError::Changed(ChangeReason::EpochChanged));
                                }
                                if self.flags.contains(ResolveFlags::BENEATH) {
                                    return Err(VfsError::CrossesDevices.into());
                                }
                                location.clone()
                            } else {
                                location
                                    .lookup_parent_cached_at(epoch)
                                    .ok_or(WalkError::Changed(ChangeReason::EpochChanged))?
                            };
                            self.check_mount(&location, &parent)?;
                            self.check_containment(&parent)?;
                            if !domain.confirms_epoch(epoch) {
                                return Err(WalkError::Changed(ChangeReason::EpochChanged));
                            }
                            location = parent;
                        } else {
                            let read = match epoch {
                                Some(epoch) => {
                                    domain.read_if_epoch(epoch).map_err(WalkError::epoch)?
                                }
                                None => {
                                    let read = domain.read_namespace();
                                    location.validate_namespace_origin_in(read.access())?;
                                    read
                                }
                            };
                            let parent = if FsContext::at_lookup_root(&location, self.root()) {
                                if self.flags.contains(ResolveFlags::BENEATH) {
                                    return Err(VfsError::CrossesDevices.into());
                                }
                                location.clone()
                            } else {
                                location.lookup_no_follow_in(read.access(), "..")?
                            };
                            let check = self
                                .check_mount(&location, &parent)
                                .and_then(|()| self.check_containment(&parent));
                            drop(read);
                            check?;
                            location = parent;
                        }
                    }
                    Component::Normal(name) => {
                        // Policy and resolver hooks may enter OS business state.
                        // Neither is called while a namespace guard is held.
                        self.search(&location)?;
                        let final_component = components.next().is_none();
                        let terminal_component = final_component && segment.tail.terminal;
                        let domain = location.mountpoint().domain();
                        let selected = if cached {
                            let epoch = epoch.ok_or(VfsError::WouldBlock)?;
                            location
                                .lookup_cached_at(name, epoch)
                                .ok_or(VfsError::WouldBlock)
                        } else {
                            location.prepare_namespace_lookup(name)?;
                            match epoch {
                                Some(epoch) => {
                                    if let Some(hit) = location.lookup_cached_at(name, epoch) {
                                        Ok(hit)
                                    } else {
                                        self.stable_prefix = false;
                                        let read = domain
                                            .read_if_epoch(epoch)
                                            .map_err(WalkError::epoch)?;
                                        location.lookup_no_follow_in(read.access(), name)
                                    }
                                }
                                None => {
                                    self.stable_prefix = false;
                                    let read = domain.read_namespace();
                                    location.validate_namespace_origin_in(read.access())?;
                                    location.lookup_no_follow_in(read.access(), name)
                                }
                            }
                        };
                        let next = match selected {
                            Ok(next) => next,
                            Err(VfsError::NotFound)
                                if terminal_component
                                    && intent.allow_missing
                                    && segment.tail.required == DirectoryRequirement::None =>
                            {
                                self.check_containment(&location)?;
                                return Ok(WalkTarget::Missing {
                                    parent: location,
                                    name: Arc::from(name),
                                });
                            }
                            Err(error) => return Err(error.into()),
                        };
                        self.check_mount(&location, &next)?;
                        if terminal_component && intent.exclusive {
                            return Err(VfsError::AlreadyExists.into());
                        }
                        if next.node_type() == NodeType::Symlink
                            && (!final_component
                                || segment.tail.follow
                                || segment.tail.required != DirectoryRequirement::None)
                        {
                            let tail = if final_component {
                                segment.tail.nested()
                            } else {
                                WalkTail::intermediate()
                            };
                            match self.follow_link(&location, &next, tail, intent.allow_terminal)? {
                                FollowTarget::Path(text) => {
                                    if !final_component {
                                        suffixes.push(segment);
                                    }
                                    segment = Segment::new(Cow::Owned(text), tail);
                                    continue 'walk;
                                }
                                FollowTarget::Jump(target) => {
                                    {
                                        let read = match epoch {
                                            Some(epoch) => domain
                                                .read_if_epoch(epoch)
                                                .map_err(WalkError::epoch)?,
                                            None => domain.read_namespace(),
                                        };
                                        // A jump selects an object even when its name is gone.
                                        // Directory requirements belong to suffix processing.
                                        target.validate_namespace_object_in(read.access())?;
                                    }
                                    location = target;
                                    if final_component {
                                        if segment.tail.required == DirectoryRequirement::Directory
                                        {
                                            segment.tail.required = DirectoryRequirement::Search;
                                        }
                                        break;
                                    }
                                }
                                FollowTarget::Terminal(target) => {
                                    return Ok(WalkTarget::Terminal(target));
                                }
                            }
                        } else {
                            location = next;
                            if final_component {
                                break;
                            }
                        }
                    }
                }
            }
            match segment.tail.required {
                DirectoryRequirement::None => {}
                DirectoryRequirement::Directory => location.check_is_dir()?,
                DirectoryRequirement::Search => self.search(&location)?,
            }
            self.check_containment(&location)?;
            match suffixes.pop() {
                Some(suffix) => segment = suffix,
                None => return Ok(WalkTarget::Existing(location)),
            }
        }
    }

    fn begin_follow_link(&mut self, link: &Location) -> VfsResult<()> {
        if self.followed >= SYMLINKS_MAX
            || self.flags.contains(ResolveFlags::NO_SYMLINKS)
            || (self.flags.contains(ResolveFlags::NO_MAGICLINKS)
                && self.resolver.is_magic_link(link))
        {
            return Err(VfsError::FilesystemLoop);
        }
        self.followed += 1;
        Ok(())
    }

    fn follow_link(
        &mut self,
        parent: &Location,
        link: &Location,
        tail: WalkTail,
        accepts_terminal: bool,
    ) -> VfsResult<FollowTarget<T>> {
        self.begin_follow_link(link)?;
        let target = if self.flags.contains(ResolveFlags::CACHED) {
            if !self.resolver.uses_vfs_symlink_text(link) {
                return Err(VfsError::WouldBlock);
            }
            FollowTarget::Path(link.read_link_cached().ok_or(VfsError::WouldBlock)?)
        } else if self.resolver.uses_vfs_symlink_text(link) {
            FollowTarget::Path(link.read_link()?)
        } else {
            self.resolver.resolve_link(link)?
        };
        self.check_follow_target(parent, tail, accepts_terminal, target)
    }

    fn check_follow_target(
        &self,
        parent: &Location,
        tail: WalkTail,
        accepts_terminal: bool,
        target: FollowTarget<T>,
    ) -> VfsResult<FollowTarget<T>> {
        match target {
            FollowTarget::Path(text) if text.is_empty() => Err(VfsError::NotFound),
            FollowTarget::Path(text) => Ok(FollowTarget::Path(text)),
            FollowTarget::Jump(target) => {
                self.check_magic_jump(Some((parent, &target)))?;
                Ok(FollowTarget::Jump(target))
            }
            FollowTarget::Terminal(target) => {
                if !tail.terminal || tail.required != DirectoryRequirement::None {
                    return Err(VfsError::NotADirectory);
                }
                self.check_magic_jump(None)?;
                if !accepts_terminal {
                    return Err(VfsError::NotADirectory);
                }
                Ok(FollowTarget::Terminal(target))
            }
        }
    }

    fn check_magic_jump(&self, mounts: Option<(&Location, &Location)>) -> VfsResult<()> {
        if self.flags.contains(ResolveFlags::NO_MAGICLINKS) {
            return Err(VfsError::FilesystemLoop);
        }
        if let Some((from, to)) = mounts {
            self.check_mount(from, to)?;
        } else if self.flags.contains(ResolveFlags::NO_XDEV) {
            // An opaque target has no mount identity to compare.
            return Err(VfsError::CrossesDevices);
        }
        // Linux nd_jump_link rejects all scoped jumps, even to an in-scope location.
        if self.scoped() {
            return Err(VfsError::CrossesDevices);
        }
        Ok(())
    }
}

impl PathWalk<'_, '_> {
    pub(super) fn resolve_link_from_cwd(&mut self, link: Location) -> VfsResult<Location> {
        if link.node_type() != NodeType::Symlink {
            return Ok(link);
        }
        let parent = self.context.current_dir().clone();
        let domain = parent.mountpoint().domain().clone();
        let followed = self.followed;
        let target = retry_walk(self.flags, |mode| {
            self.followed = followed;
            let epoch = {
                let read = domain.read_namespace();
                parent.validate_namespace_origin_in(read.access())?;
                link.validate_namespace_origin_in(read.access())?;
                (mode == WalkMode::Optimistic).then(|| read.epoch())
            };
            let tail = WalkTail::initial(true).nested();
            let target = match self.follow_link(&parent, &link, tail, true)? {
                FollowTarget::Path(text) => self.resolve_core(
                    parent.clone(),
                    Segment::new(Cow::Owned(text), tail),
                    WalkIntent::lookup(true),
                    mode,
                    epoch,
                )?,
                FollowTarget::Jump(target) => WalkTarget::Existing(target),
                FollowTarget::Terminal(never) => match never {},
            };
            let prepared = PreparedPath {
                start: parent.clone(),
                effective_root: self.root().clone(),
                flags: self.flags,
                epoch,
                target,
            };
            {
                let read = match epoch {
                    Some(epoch) => domain.read_if_epoch(epoch).map_err(WalkError::epoch)?,
                    None => domain.read_namespace(),
                };
                prepared.validate_in(read.access())?;
            }
            Ok(prepared.target)
        })?;
        match target {
            WalkTarget::Existing(location) => Ok(location),
            WalkTarget::Missing { .. } => Err(VfsError::NotFound),
            WalkTarget::Terminal(never) => match never {},
        }
    }
}

struct Segment<'a> {
    text: Cow<'a, str>,
    offset: usize,
    tail: WalkTail,
}

impl<'a> Segment<'a> {
    fn new(text: Cow<'a, str>, mut tail: WalkTail) -> Self {
        tail.required = tail.required.max(Path::new(&text).directory_requirement());
        Self {
            text,
            offset: 0,
            tail,
        }
    }
}

#[derive(Clone, Copy)]
struct WalkTail {
    terminal: bool,
    follow: bool,
    initial: bool,
    required: DirectoryRequirement,
}

impl WalkTail {
    fn initial(follow: bool) -> Self {
        Self {
            terminal: true,
            follow,
            initial: true,
            required: DirectoryRequirement::None,
        }
    }

    fn nested(self) -> Self {
        Self {
            follow: true,
            initial: false,
            ..self
        }
    }

    fn intermediate() -> Self {
        Self {
            terminal: false,
            follow: true,
            initial: false,
            required: DirectoryRequirement::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::format;

    use axfs_ng_vfs::{CreateAttr, CreateSpec, Mountpoint, NodePermission};

    use super::*;

    fn context() -> FsContext {
        let fs = crate::test_memory::tmpfs_in(&axfs_ng_vfs::VfsDomain::new());
        FsContext::new(Mountpoint::new_root(&fs).root_location()).unwrap()
    }

    fn create(at: &Location, name: &str, kind: CreateSpec<'_>) -> Location {
        at.create(
            name,
            kind,
            CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0),
        )
        .unwrap()
    }

    fn link(at: &Location, name: &str, text: &str) -> Location {
        create(at, name, CreateSpec::Symlink { target: text })
    }

    // The text deliberately names nothing: a jump must preserve the target
    // identity rather than perform a second path lookup.
    struct Magic<'a>(&'a [(&'a str, Option<Location>)]);

    impl LinkResolver for Magic<'_> {
        fn is_magic_link(&self, link: &Location) -> bool {
            self.0.iter().any(|(name, _)| link.name() == *name)
        }

        fn resolve_link(&mut self, link: &Location) -> VfsResult<FollowTarget> {
            match self.0.iter().find(|(name, _)| link.name() == *name) {
                Some((_, target)) => target
                    .clone()
                    .map(FollowTarget::Jump)
                    .ok_or(VfsError::NotFound),
                None => DefaultLinkResolver.resolve_link(link),
            }
        }
    }

    #[test]
    fn jumps_keep_location_identity_and_search_only_when_needed() {
        let fs = context();
        let root = fs.root_dir();
        let target = create(root, "target", CreateSpec::Directory);
        let file = create(&target, "file", CreateSpec::Regular);
        link(root, "dir-link", "absent");
        link(root, "file-link", "absent");
        let mut magic = Magic(&[
            ("dir-link", Some(target.clone())),
            ("file-link", Some(file.clone())),
        ]);
        let flags = ResolveFlags::empty();

        assert!(
            fs.resolve_with_options("dir-link/file", flags, &mut magic)
                .unwrap()
                .ptr_eq(&file)
        );
        assert!(
            fs.resolve_with_options("file-link", flags, &mut magic)
                .unwrap()
                .ptr_eq(&file)
        );
        assert!(
            fs.resolve_with_options("dir-link/", flags, &mut magic)
                .unwrap()
                .ptr_eq(&target)
        );
        assert_eq!(
            fs.resolve_with_options("file-link/", flags, &mut magic)
                .unwrap_err(),
            VfsError::NotADirectory
        );
        let deny_target = |location: &Location| {
            if location.ptr_eq(&target) {
                Err(VfsError::PermissionDenied)
            } else {
                Ok(())
            }
        };
        assert!(
            fs.resolve_with_options_checked("dir-link", flags, &mut magic, deny_target)
                .is_ok()
        );
        for path in ["dir-link/file", "dir-link/"] {
            assert_eq!(
                fs.resolve_with_options_checked(path, flags, &mut magic, deny_target)
                    .unwrap_err(),
                VfsError::PermissionDenied
            );
        }
        let (parent, name) = fs
            .resolve_parent_with_options(Path::new("dir-link/new"), flags, &mut magic, |_| Ok(()))
            .unwrap();
        assert!(parent.ptr_eq(&target));
        assert_eq!(name, "new");

        target.unlink("file", false).unwrap();
        assert!(
            fs.resolve_with_options("file-link", flags, &mut magic)
                .unwrap()
                .ptr_eq(&file)
        );
        for path in ["file-link/", "file-link/child"] {
            assert_eq!(
                fs.resolve_with_options(path, flags, &mut magic)
                    .unwrap_err(),
                VfsError::NotADirectory
            );
        }
    }

    #[test]
    fn relative_link_expansion_keeps_pending_suffix_and_resolver_policy() {
        let fs = context();
        let root = fs.root_dir();
        let dir = create(root, "dir", CreateSpec::Directory);
        let child = create(&dir, "child", CreateSpec::Directory);
        let file = create(&child, "file", CreateSpec::Regular);
        link(&dir, "alias", "child");
        link(root, "entry", "dir/alias");

        assert!(
            fs.resolve_with_options(
                "entry/file",
                ResolveFlags::BENEATH,
                &mut DefaultLinkResolver
            )
            .unwrap()
            .ptr_eq(&file)
        );

        struct Remap;
        impl LinkResolver for Remap {
            fn resolve_link(&mut self, _: &Location) -> VfsResult<FollowTarget> {
                Ok(FollowTarget::Path(String::from("alternate")))
            }
        }
        let alternate = create(root, "alternate", CreateSpec::Directory);
        let alternate_file = create(&alternate, "file", CreateSpec::Regular);
        assert!(
            fs.resolve_with_options("entry/file", ResolveFlags::BENEATH, &mut Remap)
                .unwrap()
                .ptr_eq(&alternate_file)
        );
    }

    #[test]
    fn text_and_jump_share_one_budget_across_the_path() {
        let fs = context();
        let root = fs.root_dir();
        let target = create(root, "target", CreateSpec::Directory);
        let file = create(&target, "file", CreateSpec::Regular);
        link(root, "jump", "absent");
        for index in 0..SYMLINKS_MAX - 1 {
            let text = if index == 0 {
                "/jump".into()
            } else {
                format!("step{}", index - 1)
            };
            link(root, &format!("step{index}"), &text);
        }
        let mut magic = Magic(&[("jump", Some(target))]);
        let path = format!("step{}/file", SYMLINKS_MAX - 2);
        assert!(
            fs.resolve_with_options(path.as_str(), ResolveFlags::empty(), &mut magic)
                .unwrap()
                .ptr_eq(&file)
        );
        link(root, "one-more", &path);
        assert_eq!(
            fs.resolve_with_options("one-more", ResolveFlags::empty(), &mut magic)
                .unwrap_err(),
            VfsError::FilesystemLoop
        );
    }

    #[test]
    fn resolution_restrictions_cover_both_text_and_jump() {
        let fs = context();
        let root = fs.root_dir();
        let start = create(root, "start", CreateSpec::Directory);
        let outside = create(root, "file", CreateSpec::Regular);
        let inside = create(&start, "file", CreateSpec::Regular);
        let mount_at = create(&start, "mount", CreateSpec::Directory);
        let mounted = mount_at
            .mount_with_source(
                &crate::test_memory::tmpfs_in(root.mountpoint().domain()),
                "test",
            )
            .unwrap()
            .root_location();
        link(&start, "plain", "/file");
        link(&start, "contained", "file");
        link(&start, "gone", "absent");
        link(&start, "jump-in", "absent");
        link(&start, "jump-out", "absent");
        link(&start, "jump-mount", "absent");
        let fs = fs.with_current_dir(start).unwrap();
        let mut magic = Magic(&[
            ("gone", None),
            ("jump-in", Some(inside.clone())),
            ("jump-out", Some(outside.clone())),
            ("jump-mount", Some(mounted)),
        ]);

        assert!(
            fs.resolve_with_options("plain", ResolveFlags::NO_MAGICLINKS, &mut magic)
                .unwrap()
                .ptr_eq(&outside)
        );
        assert_eq!(
            fs.resolve_with_options("gone", ResolveFlags::empty(), &mut magic)
                .unwrap_err(),
            VfsError::NotFound
        );
        for (path, flags, errno) in [
            (
                "gone",
                ResolveFlags::NO_MAGICLINKS,
                VfsError::FilesystemLoop,
            ),
            ("plain", ResolveFlags::NO_SYMLINKS, VfsError::FilesystemLoop),
            (
                "jump-in",
                ResolveFlags::NO_SYMLINKS,
                VfsError::FilesystemLoop,
            ),
            (
                "jump-mount",
                ResolveFlags::NO_XDEV,
                VfsError::CrossesDevices,
            ),
            ("mount", ResolveFlags::NO_XDEV, VfsError::CrossesDevices),
            ("plain", ResolveFlags::BENEATH, VfsError::CrossesDevices),
            ("../file", ResolveFlags::BENEATH, VfsError::CrossesDevices),
            ("jump-in", ResolveFlags::BENEATH, VfsError::CrossesDevices),
            ("jump-in", ResolveFlags::IN_ROOT, VfsError::CrossesDevices),
            ("jump-out", ResolveFlags::IN_ROOT, VfsError::CrossesDevices),
        ] {
            assert_eq!(
                fs.resolve_with_options(path, flags, &mut magic)
                    .unwrap_err(),
                errno,
                "{path} {flags:?}"
            );
        }
        for (path, flags) in [
            ("jump-in", ResolveFlags::NO_XDEV),
            ("contained", ResolveFlags::BENEATH),
            ("plain", ResolveFlags::IN_ROOT),
            ("/../file", ResolveFlags::IN_ROOT),
        ] {
            assert!(
                fs.resolve_with_options(path, flags, &mut magic)
                    .unwrap()
                    .ptr_eq(&inside),
                "{path} {flags:?}"
            );
        }
    }

    #[cfg(feature = "vfs")]
    #[test]
    fn open_and_lookup_share_typed_link_results() {
        use axfs_ng_vfs::AllowAllPolicy;

        use crate::file::{OpenOptions, OpenResult};

        let fs = context();
        let root = fs.root_dir();
        let dir = create(root, "target", CreateSpec::Directory);
        let file = create(&dir, "file", CreateSpec::Regular);
        let link = link(root, "jump", "absent");
        let mut magic = Magic(&[("jump", Some(dir.clone()))]);
        let mut options = OpenOptions::new();
        options.read(true).direct(true).no_follow(true);
        let flags = ResolveFlags::empty();
        let open = |options: &OpenOptions, path, flags, resolver: &mut Magic<'_>| {
            options.open_with_options(&fs, path, &AllowAllPolicy, flags, resolver)
        };

        assert!(matches!(
            open(&options, "jump", flags, &mut magic),
            Err(VfsError::FilesystemLoop)
        ));
        assert!(
            matches!(open(&options, "jump/", flags, &mut magic), Ok(ControlFlow::Continue(OpenResult::Dir(target))) if target.ptr_eq(&dir))
        );
        assert!(
            matches!(open(&options, "jump/file", flags, &mut magic), Ok(ControlFlow::Continue(OpenResult::File(target))) if target.location().ptr_eq(&file))
        );
        options.path(true);
        assert!(
            matches!(open(&options, "jump", ResolveFlags::NO_SYMLINKS, &mut magic), Ok(ControlFlow::Continue(OpenResult::File(target))) if target.location().ptr_eq(&link))
        );

        struct TerminalResolver(usize);

        impl LinkResolver<u8> for TerminalResolver {
            fn is_magic_link(&self, _: &Location) -> bool {
                true
            }

            fn resolve_link(&mut self, _: &Location) -> VfsResult<FollowTarget<u8>> {
                self.0 += 1;
                Ok(FollowTarget::Terminal(17))
            }
        }

        let mut terminal = TerminalResolver(0);
        options.no_follow(false);
        assert!(matches!(
            options.open_with_options(&fs, "jump", &AllowAllPolicy, flags, &mut terminal),
            Ok(ControlFlow::Break(17))
        ));
        assert_eq!(terminal.0, 1);

        let found = fs
            .resolve_with_terminal("jump", flags, true, &mut terminal, |_| Ok(()))
            .unwrap();
        assert!(matches!(found, ControlFlow::Break(17)));
        assert_eq!(terminal.0, 2);

        let found = fs
            .resolve_with_terminal("jump", flags, false, &mut terminal, |_| Ok(()))
            .unwrap();
        assert!(matches!(found, ControlFlow::Continue(location) if location.ptr_eq(&link)));
        assert!(matches!(
            options.open_with_options(
                &fs,
                "jump",
                &AllowAllPolicy,
                ResolveFlags::NO_MAGICLINKS,
                &mut terminal,
            ),
            Err(VfsError::FilesystemLoop)
        ));
        assert_eq!(terminal.0, 2);

        for (path, flags, expected) in [
            ("jump/", flags, VfsError::NotADirectory),
            ("jump/file", flags, VfsError::NotADirectory),
            ("jump", ResolveFlags::NO_XDEV, VfsError::CrossesDevices),
        ] {
            assert!(matches!(
                options.open_with_options(&fs, path, &AllowAllPolicy, flags, &mut terminal),
                Err(error) if error == expected
            ));
        }
        options.directory(true);
        assert!(matches!(
            options.open_with_options(&fs, "jump", &AllowAllPolicy, flags, &mut terminal),
            Err(VfsError::NotADirectory)
        ));
    }
}
