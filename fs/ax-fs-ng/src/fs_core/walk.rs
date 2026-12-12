use alloc::{borrow::Cow, string::String, sync::Arc, vec::Vec};
use core::{convert::Infallible, ops::ControlFlow};

use axfs_ng_vfs::{
    Location, NodeType, VfsError, VfsResult,
    path::{Component, Path, PathDirectoryRequirement as DirectoryRequirement},
};
#[cfg(feature = "vfs")]
use axfs_ng_vfs::{
    MountNamespace, PinnedLocation, TerminalAncestor, TerminalAscent, TerminalComponent,
    TerminalCoveredStart, TerminalMountAscent, TerminalObservation, TerminalPathScope,
    TerminalPathStep, TerminalSlotError, TerminalStart, TerminalSymlink,
};

use super::{FsContext, SYMLINKS_MAX, context::SearchObserver};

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

pub(crate) trait WalkEnd {
    fn lookup(
        &mut self,
        directory: &Location,
        name: &str,
        _require_dir: bool,
    ) -> VfsResult<FinalLookup> {
        directory.lookup_no_follow(name).map(FinalLookup::Existing)
    }

    fn accepts_terminal(&self) -> bool {
        true
    }

    #[cfg(feature = "vfs")]
    fn observes_create_ancestry(&self) -> bool {
        false
    }

    #[cfg(feature = "vfs")]
    fn observes_scoped_create_ancestry(&self) -> bool {
        false
    }

    #[cfg(feature = "vfs")]
    fn observes_truncate_ancestry(&self) -> bool {
        false
    }

    #[cfg(feature = "vfs")]
    fn observes_relative_path_create(&self) -> bool {
        false
    }

    #[cfg(feature = "vfs")]
    fn observe_path_terminal(
        &self,
        _directory: &Location,
        selected: VfsResult<Location>,
        _require_dir: bool,
    ) -> VfsResult<FinalLookup> {
        selected.map(FinalLookup::Existing)
    }

    #[cfg(feature = "vfs")]
    fn create_path_terminal(
        &mut self,
        _observation: TerminalObservation<'_>,
        _directory: &Location,
        _name: &str,
        _context: &FsContext,
        _searched: &[Location],
    ) -> VfsResult<FinalLookup> {
        Err(VfsError::OperationNotSupported)
    }

    #[cfg(feature = "vfs")]
    fn observes_covered_terminal(&self) -> bool {
        false
    }

    #[cfg(feature = "vfs")]
    fn pin_covered_existing(
        &self,
        _terminal: &TerminalName<'_>,
        _expected: &Location,
    ) -> VfsResult<Option<PinnedLocation>> {
        Ok(None)
    }

    #[cfg(feature = "vfs")]
    fn create_observed_missing(&mut self, terminal: &TerminalName<'_>) -> VfsResult<FinalLookup> {
        self.lookup(terminal.parent(), &terminal.name, false)
    }

    #[cfg(feature = "vfs")]
    fn lookup_scoped_create(&mut self, terminal: &TerminalName<'_>) -> VfsResult<FinalLookup> {
        self.lookup(terminal.parent(), &terminal.name, false)
    }
}

pub(super) struct Lookup;

impl WalkEnd for Lookup {}

pub(crate) enum FinalLookup {
    Existing(Location),
    /// The endpoint selected this object by a read-only name lookup.
    Observed(Location),
    // Only the legacy checked-create endpoint can report an effect.
    Created(Location),
    // The endpoint observed a missing final name that accepts creation.
    Missing,
    // The name was published under terminal admission, not a walk result to recheck.
    #[cfg(feature = "vfs")]
    AdmittedCreate(PinnedLocation),
}

/// The actual parent and spelling used for a terminal lookup.
pub(crate) struct TerminalName<'ctx> {
    parent: TerminalParent<'ctx>,
    pub(crate) name: String,
    #[cfg(feature = "vfs")]
    ancestry: Option<RootAncestry<'ctx>>,
}

#[cfg(feature = "vfs")]
#[derive(Clone)]
enum RootStart<'path> {
    ProcessRoot(&'path FsContext),
    ScopedNamespaceRoot(&'path FsContext),
    ObservedSelected {
        snapshot: &'path FsContext,
        observation: Result<TerminalStart<'path>, TerminalSlotError>,
    },
    ObservedCovered {
        snapshot: &'path FsContext,
        observation: Result<TerminalCoveredStart<'path>, TerminalSlotError>,
    },
}

#[cfg(feature = "vfs")]
pub(crate) struct RootAncestry<'path> {
    start: RootStart<'path>,
    pub(crate) edges: Vec<TerminalAncestor<'path>>,
}

#[cfg(feature = "vfs")]
impl<'path> RootAncestry<'path> {
    pub(crate) fn start(&self) -> &'path Location {
        match &self.start {
            RootStart::ProcessRoot(snapshot) => snapshot.root_dir(),
            RootStart::ScopedNamespaceRoot(snapshot)
            | RootStart::ObservedSelected { snapshot, .. }
            | RootStart::ObservedCovered { snapshot, .. } => snapshot.current_dir(),
        }
    }

    pub(crate) fn namespace(&self) -> &'path Arc<MountNamespace> {
        match &self.start {
            RootStart::ProcessRoot(snapshot)
            | RootStart::ScopedNamespaceRoot(snapshot)
            | RootStart::ObservedSelected { snapshot, .. }
            | RootStart::ObservedCovered { snapshot, .. } => snapshot.mount_namespace(),
        }
    }

    pub(crate) fn selected_start_snapshot(&self) -> Option<&'path FsContext> {
        match &self.start {
            RootStart::ObservedSelected { snapshot, .. }
            | RootStart::ObservedCovered { snapshot, .. } => Some(snapshot),
            _ => None,
        }
    }

    pub(crate) fn is_covered_start(&self) -> bool {
        matches!(&self.start, RootStart::ObservedCovered { .. })
    }

    fn relative_scope<'scope>(
        &'scope self,
        request: &'scope str,
        in_root: bool,
    ) -> Option<TerminalPathScope<'scope>> {
        match &self.start {
            RootStart::ScopedNamespaceRoot(_) if in_root => {
                TerminalPathScope::namespace_in_root(self.namespace(), self.start(), request).ok()
            }
            RootStart::ScopedNamespaceRoot(_) => {
                TerminalPathScope::namespace_root(self.namespace(), self.start(), request).ok()
            }
            RootStart::ObservedSelected {
                observation: Ok(start),
                ..
            } if in_root => TerminalPathScope::in_root(start.clone(), request).ok(),
            RootStart::ObservedSelected {
                observation: Ok(start),
                ..
            } => TerminalPathScope::observed_start(start.clone(), request).ok(),
            RootStart::ObservedCovered {
                observation: Ok(start),
                ..
            } => TerminalPathScope::covered_start(start, request, in_root).ok(),
            _ => None,
        }
    }

    fn has_terminal_chain(&self) -> bool {
        // An empty observed-start chain reserves the terminal slot directly
        // in the selected directory; the mount-root modes still need descent.
        !self.edges.is_empty() || self.selected_start_snapshot().is_some()
    }

    pub(crate) fn bind_observation<'obs>(
        &'obs self,
        observation: TerminalObservation<'obs>,
    ) -> Result<TerminalObservation<'obs>, TerminalSlotError> {
        Ok(match &self.start {
            RootStart::ProcessRoot(_) => observation.with_ancestors(self.start(), &self.edges),
            RootStart::ScopedNamespaceRoot(_) => {
                observation.with_namespace_root_ancestors(self.start(), &self.edges)
            }
            RootStart::ObservedSelected {
                observation: Ok(start),
                ..
            } => observation.with_observed_start(start.clone(), &self.edges),
            RootStart::ObservedCovered {
                observation: Ok(start),
                ..
            } => observation.with_observed_covered_start(start, &self.edges),
            RootStart::ObservedSelected {
                observation: Err(error),
                ..
            }
            | RootStart::ObservedCovered {
                observation: Err(error),
                ..
            } => {
                return Err(match error {
                    TerminalSlotError::Unsupported => TerminalSlotError::Unsupported,
                    TerminalSlotError::Reobserve => TerminalSlotError::Reobserve,
                    TerminalSlotError::Rejected(error) => TerminalSlotError::Rejected(*error),
                    TerminalSlotError::Committed(error) => TerminalSlotError::Committed(*error),
                    TerminalSlotError::Indeterminate(error) => {
                        TerminalSlotError::Indeterminate(*error)
                    }
                });
            }
        })
    }

    pub(crate) fn bind_existing<'obs>(
        &'obs self,
        observation: TerminalObservation<'obs>,
    ) -> Result<TerminalObservation<'obs>, TerminalSlotError> {
        if matches!(&self.start, RootStart::ProcessRoot(_)) {
            return Ok(observation.with_namespace_root_ancestors(self.start(), &self.edges));
        }
        self.bind_observation(observation)
    }

    fn lookup_component(
        ancestry: &mut Option<Self>,
        parent: &Location,
        name: &str,
        original: Option<&'path str>,
    ) -> VfsResult<Location> {
        let (Some(chain), Some(original)) = (ancestry.as_mut(), original) else {
            return parent.lookup_no_follow(name);
        };
        let (visible, edge) = match TerminalAncestor::lookup_component(parent, original) {
            Ok(result) => result,
            Err(
                TerminalSlotError::Rejected(error)
                | TerminalSlotError::Committed(error)
                | TerminalSlotError::Indeterminate(error),
            ) => {
                return Err(error);
            }
            // Preserve native relation changes as well as owner/policy errors.
            // Do not issue another lookup on any observation failure.
            Err(TerminalSlotError::Unsupported) => return Err(VfsError::OperationNotSupported),
            Err(TerminalSlotError::Reobserve) => return Err(VfsError::WouldBlock),
        };
        if let Some(edge) = edge.filter(|edge| {
            core::ptr::addr_eq(
                edge.child().entry().filesystem(),
                chain.start().entry().filesystem(),
            )
        }) {
            chain.edges.push(edge);
        } else {
            // Continue with the same visible object, even without evidence.
            *ancestry = None;
        }
        Ok(visible)
    }
}

#[cfg(feature = "vfs")]
struct RelativeCreateWalk<'a> {
    scope: &'a TerminalPathScope<'a>,
    prefix: Vec<TerminalAncestor<'static>>,
    // The first link, ascent or crossing turns the prefix into path steps.
    steps: Option<Vec<TerminalPathStep<'a>>>,
    in_root: bool,
    pending_root_link: Option<TerminalSymlink<'a>>,
    // Indices survive promotion because it preserves the prefix order.
    descents: Vec<usize>,
    searched: Vec<Location>,
}

#[cfg(feature = "vfs")]
impl<'a> RelativeCreateWalk<'a> {
    fn new(scope: &'a TerminalPathScope<'a>, in_root: bool) -> Self {
        Self {
            scope,
            prefix: Vec::new(),
            steps: None,
            in_root,
            pending_root_link: None,
            descents: Vec::new(),
            searched: Vec::new(),
        }
    }

    fn into_plain_ancestry<'path>(self, start: &RootAncestry<'path>) -> RootAncestry<'path> {
        RootAncestry {
            start: start.start.clone(),
            edges: self.prefix,
        }
    }

    fn descend(&mut self, edge: TerminalAncestor<'static>) {
        if let Some(steps) = &mut self.steps {
            self.descents.push(steps.len());
            steps.push(TerminalPathStep::Descend(edge));
        } else {
            self.descents.push(self.prefix.len());
            self.prefix.push(edge);
        }
    }

    fn record_child(&mut self, component: TerminalComponent) -> bool {
        match component.into_path_step() {
            Some(TerminalPathStep::Descend(edge)) => {
                self.descend(edge);
                true
            }
            Some(TerminalPathStep::CrossMount(crossing)) => {
                self.descents
                    .push(self.steps.as_ref().map_or(self.prefix.len(), Vec::len));
                self.push_step(TerminalPathStep::CrossMount(crossing));
                true
            }
            // Keep the already-selected visible object but discard this
            // request's admission evidence. Do not repeat the lookup.
            _ => false,
        }
    }

    fn push_step(&mut self, step: TerminalPathStep<'a>) {
        let prefix = &mut self.prefix;
        self.steps
            .get_or_insert_with(|| {
                core::mem::take(prefix)
                    .into_iter()
                    .map(|edge| -> TerminalPathStep<'a> { TerminalPathStep::Descend(edge) })
                    .collect()
            })
            .push(step);
    }

    fn record_root_clamp(&mut self, current: &Location) -> bool {
        if !self.descents.is_empty() {
            return false;
        }
        let scope = self.scope;
        let Some(step) = scope.observe_root_clamp(current) else {
            return false;
        };
        self.searched.push(current.clone());
        self.push_step(step);
        true
    }

    fn ascend(&mut self, current: &Location) -> (Option<Location>, bool) {
        let last = self.descents.last();
        let mounted_descent = last.is_some_and(|&index| {
            self.steps.as_ref().is_some_and(|steps| {
                matches!(steps.get(index), Some(TerminalPathStep::CrossMount(_)))
            })
        });
        if mounted_descent || current.is_root_of_mount() {
            let (visible, evidence) = TerminalMountAscent::lookup(current);
            if let Some(ascent) = evidence {
                if mounted_descent {
                    self.descents.pop();
                }
                self.push_step(TerminalPathStep::AscendMount(ascent));
                return (visible, true);
            }
            return (visible, false);
        }
        let descent = last.and_then(|&index| {
            if let Some(steps) = &self.steps {
                match steps.get(index) {
                    Some(TerminalPathStep::Descend(edge)) => Some(edge),
                    _ => None,
                }
            } else {
                self.prefix.get(index)
            }
        });
        let (visible, evidence) = TerminalAscent::lookup(current, descent);
        let certified = if let Some(ascent) = evidence {
            self.descents.pop();
            self.push_step(TerminalPathStep::Ascend(ascent));
            true
        } else {
            false
        };
        (visible, certified)
    }
}

enum TerminalParent<'ctx> {
    Walked(Location),
    Direct(DirectFromSnapshot<'ctx>),
}

/// A direct lookup from the selected root or cwd of this exact snapshot.
/// This does not attest to the live shared context or admit a VFS operation.
#[derive(Clone, Copy)]
pub(crate) enum DirectFromSnapshot<'ctx> {
    Root(&'ctx FsContext),
    Cwd(&'ctx FsContext),
}

impl<'ctx> DirectFromSnapshot<'ctx> {
    fn location(self) -> &'ctx Location {
        match self {
            Self::Root(snapshot) => snapshot.root_dir(),
            Self::Cwd(snapshot) => snapshot.current_dir(),
        }
    }

    #[cfg(feature = "vfs")]
    pub(crate) fn namespace(self) -> &'ctx Arc<axfs_ng_vfs::MountNamespace> {
        match self {
            Self::Root(snapshot) | Self::Cwd(snapshot) => snapshot.mount_namespace(),
        }
    }
}

impl<'ctx> TerminalName<'ctx> {
    fn new(parent: Location, name: &str, direct: Option<DirectFromSnapshot<'ctx>>) -> Self {
        let parent = match direct {
            Some(direct) => TerminalParent::Direct(direct),
            None => TerminalParent::Walked(parent),
        };
        Self {
            parent,
            name: String::from(name),
            #[cfg(feature = "vfs")]
            ancestry: None,
        }
    }

    pub(crate) fn parent(&self) -> &Location {
        match &self.parent {
            TerminalParent::Walked(parent) => parent,
            TerminalParent::Direct(direct) => direct.location(),
        }
    }

    #[cfg(any(test, feature = "vfs"))]
    pub(crate) fn direct_from_snapshot(&self) -> Option<DirectFromSnapshot<'ctx>> {
        match self.parent {
            TerminalParent::Walked(_) => None,
            TerminalParent::Direct(direct) => Some(direct),
        }
    }

    #[cfg(feature = "vfs")]
    pub(crate) fn root_ancestry(&self) -> Option<&RootAncestry<'ctx>> {
        self.ancestry.as_ref()
    }

    #[cfg(feature = "vfs")]
    fn with_root_ancestry(mut self, ancestry: Option<RootAncestry<'ctx>>) -> Self {
        self.ancestry = ancestry.filter(RootAncestry::has_terminal_chain);
        self
    }
}

pub(crate) enum WalkTarget<'ctx> {
    Existing {
        location: Location,
        /// Together with `location`, the result of a same-mount name lookup.
        /// Not proof that a backing slot or any ancestor is still valid.
        observed_name: Option<TerminalName<'ctx>>,
        // Only the legacy checked-create endpoint can set this.
        newly_created: bool,
    },
    // A lookup observation, not permission to create.
    Missing(TerminalName<'ctx>),
    #[cfg(feature = "vfs")]
    AdmittedCreate(PinnedLocation),
    #[cfg(feature = "vfs")]
    AdmittedExisting(PinnedLocation),
}

impl WalkTarget<'_> {
    pub(crate) fn into_existing(self) -> VfsResult<(Location, bool)> {
        match self {
            Self::Existing {
                location,
                observed_name: _observed_name,
                newly_created,
            } => Ok((location, newly_created)),
            Self::Missing(_) => Err(VfsError::NotFound),
            #[cfg(feature = "vfs")]
            Self::AdmittedCreate(_) | Self::AdmittedExisting(_) => {
                unreachable!("lookup-only walks cannot admit open targets")
            }
        }
    }
}

type WalkResult<'ctx, T> = VfsResult<ControlFlow<T, WalkTarget<'ctx>>>;

pub(super) fn lookup_result(result: WalkResult<'_, Infallible>) -> VfsResult<Location> {
    match result? {
        ControlFlow::Continue(target) => target.into_existing().map(|(loc, _)| loc),
        ControlFlow::Break(never) => match never {},
    }
}

pub(super) struct PathWalk<'ctx, 'a, 'trace, T = Infallible> {
    context: &'ctx FsContext,
    flags: ResolveFlags,
    resolver: &'a mut dyn LinkResolver<T>,
    pub(super) observer: SearchObserver<'a, 'trace>,
    pub(super) followed: usize,
}

impl<'ctx, 'a, 'trace, T> PathWalk<'ctx, 'a, 'trace, T> {
    pub(super) fn new(
        context: &'ctx FsContext,
        flags: ResolveFlags,
        resolver: &'a mut dyn LinkResolver<T>,
        observer: SearchObserver<'a, 'trace>,
    ) -> VfsResult<Self> {
        if flags.contains(ResolveFlags::BENEATH | ResolveFlags::IN_ROOT) {
            return Err(VfsError::InvalidInput);
        }
        Ok(Self {
            context,
            flags,
            resolver,
            observer,
            followed: 0,
        })
    }

    pub(super) fn scoped(&self) -> bool {
        self.flags
            .intersects(ResolveFlags::BENEATH | ResolveFlags::IN_ROOT)
    }

    fn root(&self) -> &Location {
        if self.scoped() {
            self.context.current_dir()
        } else {
            self.context.root_dir()
        }
    }

    fn contained(&self, target: &Location) -> bool {
        // A stacked mount's root can cover the boundary itself. Check every
        // ancestor for this case, since Location::parent skips covered nodes.
        let mut current = Some(target.clone());
        while let Some(loc) = current {
            if FsContext::at_lookup_root(&loc, self.root()) {
                return true;
            }
            current = loc.parent();
        }
        false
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

    #[cfg(feature = "vfs")]
    fn selected_create_start(
        &self,
        location: &Location,
        covered: bool,
    ) -> Option<RootAncestry<'ctx>> {
        let cwd = self.context.current_dir();
        if !location.ptr_eq(cwd) {
            return None;
        }
        let namespace_root = self.context.mount_namespace().root_mount();
        let at_namespace_mount = Arc::ptr_eq(cwd.mountpoint(), &namespace_root);
        if cwd.is_root_of_mount() && at_namespace_mount && !covered {
            let search_boundary = self
                .context
                .permission_boundary()
                .unwrap_or_else(|| self.context.root_dir());
            return (self.scoped() && cwd.ptr_eq(search_boundary) && !cwd.is_mountpoint()).then(
                || RootAncestry {
                    start: RootStart::ScopedNamespaceRoot(self.context),
                    edges: Vec::new(),
                },
            );
        }
        if !cwd.is_root_of_mount() && !cwd.entry().is_linked() {
            return None;
        }
        // A visible held mount root can supply its actual upward edges for
        // an unscoped request. Covered/non-root starts keep their old boundary.
        let upward_start = cwd.is_root_of_mount() && !covered;
        if !self.scoped()
            && !upward_start
            && (!at_namespace_mount || namespace_root.root_location().is_mountpoint())
        {
            return None;
        }
        let start = if covered {
            let observation = self.context.observe_current_covered_terminal_start();
            if matches!(&observation, Err(TerminalSlotError::Unsupported)) {
                return None;
            }
            RootStart::ObservedCovered {
                snapshot: self.context,
                observation,
            }
        } else {
            let observation = self.context.observe_current_terminal_start();
            if matches!(&observation, Err(TerminalSlotError::Unsupported)) {
                return None;
            }
            RootStart::ObservedSelected {
                snapshot: self.context,
                observation,
            }
        };
        Some(RootAncestry {
            start,
            edges: Vec::new(),
        })
    }

    pub(super) fn resolve<'walk>(
        &mut self,
        path: &'walk Path,
        follow_final: bool,
        end: &mut impl WalkEnd,
    ) -> WalkResult<'walk, T>
    where
        'ctx: 'walk,
    {
        let direct = (self.flags.is_empty() && self.context.permission_boundary().is_none())
            .then_some(DirectFromSnapshot::Cwd(self.context));
        self.resolve_core(
            self.context.current_dir().clone(),
            Segment::new(
                Cow::Borrowed(path.as_str()),
                WalkTail::initial(follow_final),
            ),
            direct,
            end,
        )
    }

    fn resolve_core<'walk>(
        &mut self,
        mut location: Location,
        mut segment: Segment<'walk>,
        mut direct: Option<DirectFromSnapshot<'walk>>,
        end: &mut impl WalkEnd,
    ) -> WalkResult<'walk, T>
    where
        'ctx: 'walk,
    {
        // Keep only pending suffixes. A chain of terminal links replaces the
        // current segment and never grows the kernel stack.
        let mut suffixes = Vec::new();
        #[cfg(feature = "vfs")]
        let scoped_create = self.scoped()
            && ResolveFlags::all().contains(self.flags)
            && end.observes_scoped_create_ancestry();
        #[cfg(feature = "vfs")]
        let relative_create = self.flags.is_empty() && end.observes_scoped_create_ancestry();
        #[cfg(feature = "vfs")]
        let pin_existing =
            ResolveFlags::all().contains(self.flags) && end.observes_truncate_ancestry();
        #[cfg(feature = "vfs")]
        let covered_start = ResolveFlags::all().contains(self.flags)
            && end.observes_covered_terminal()
            && location.is_mountpoint();
        #[cfg(feature = "vfs")]
        let mut ancestry = None;
        #[cfg(feature = "vfs")]
        let (relative_start, request) = match &segment.text {
            Cow::Borrowed(request)
                if self.scoped()
                    && ResolveFlags::all().contains(self.flags)
                    && end.observes_relative_path_create()
                    && (!request.starts_with('/')
                        || self.flags.contains(ResolveFlags::IN_ROOT)) =>
            {
                (
                    self.selected_create_start(&location, covered_start),
                    *request,
                )
            }
            _ => (None, ""),
        };
        #[cfg(feature = "vfs")]
        let initial_root_request = request.starts_with('/');
        #[cfg(feature = "vfs")]
        let certify_in_root = self.flags.contains(ResolveFlags::IN_ROOT);
        #[cfg(feature = "vfs")]
        // The first RootDir component selects this same logical root; only
        // the remaining names go into the certificate.
        let relative_scope = relative_start.as_ref().and_then(|chain| {
            chain.relative_scope(request.trim_start_matches('/'), certify_in_root)
        });
        #[cfg(feature = "vfs")]
        let mut relative = relative_scope
            .as_ref()
            .map(|scope| RelativeCreateWalk::new(scope, certify_in_root));
        'walk: loop {
            let mut created = false;
            let mut observed_name = None;
            let mut jumped = false;
            while segment.offset < segment.text.len() {
                let offset = segment.offset;
                let remaining = &segment.text[offset..];
                let mut components = Path::new(remaining).components();
                let Some(component) = components.next() else {
                    break;
                };
                let first = offset == 0;
                segment.offset = segment.text.len() - components.as_path().as_str().len();
                #[cfg(feature = "vfs")]
                if !(matches!(&component, Component::Normal(_))
                    || !first && matches!(&component, Component::RootDir))
                {
                    ancestry = None;
                    let resetting = matches!(&component, Component::RootDir)
                        && first
                        && !segment.tail.initial
                        && relative
                            .as_ref()
                            .is_some_and(|walk| walk.pending_root_link.is_some());
                    let initial_root = initial_root_request
                        && first
                        && segment.tail.initial
                        && matches!(&component, Component::RootDir);
                    // A redundant slash or dot does not change the selected
                    // location. End-of-segment requirements still apply.
                    if !matches!(&component, Component::ParentDir | Component::CurDir)
                        && !resetting
                        && !initial_root
                    {
                        relative = None;
                    }
                }
                match component {
                    Component::CurDir => {
                        direct = None;
                        #[cfg(feature = "vfs")]
                        if first && segment.tail.initial && covered_start && relative.is_none() {
                            // The dot did not move away from the held
                            // backing directory selected for this walk.
                            ancestry = self.selected_create_start(&location, true);
                        }
                    }
                    Component::RootDir if !first => {
                        // Only the beginning of each path (not of a resumed
                        // suffix or a repeated slash) can specify a root.
                        direct = None;
                        continue;
                    }
                    Component::RootDir => {
                        if self.flags.contains(ResolveFlags::BENEATH) {
                            return Err(VfsError::CrossesDevices);
                        }
                        let root = self.root();
                        if !segment.tail.initial {
                            self.check_mount(&location, root)?;
                        }
                        location = root.clone();
                        #[cfg(feature = "vfs")]
                        if let Some(walk) = &mut relative
                            && let Some(link) = walk.pending_root_link.take()
                        {
                            match link.into_in_root_step(&location) {
                                Ok(step) => {
                                    // Only the descent cursor restarts. Names
                                    // and searches before the reset remain live.
                                    walk.descents.clear();
                                    walk.push_step(step);
                                }
                                Err(TerminalSlotError::Unsupported) => relative = None,
                                Err(TerminalSlotError::Reobserve) => {
                                    return Err(VfsError::WouldBlock);
                                }
                                Err(
                                    TerminalSlotError::Rejected(error)
                                    | TerminalSlotError::Committed(error)
                                    | TerminalSlotError::Indeterminate(error),
                                ) => return Err(error),
                            }
                        }
                        #[cfg(feature = "vfs")]
                        if (scoped_create
                            || (pin_existing && self.scoped())
                            || (self.scoped() && covered_start))
                            && segment.tail.initial
                            && relative.is_none()
                        {
                            // Only IN_ROOT reaches this branch for scoped create.
                            // Seed from the root just selected by this walk.
                            ancestry = self.selected_create_start(&location, covered_start);
                        }
                        // A nested or resumed segment cannot restore evidence.
                        if direct.is_some() && segment.tail.initial {
                            direct = Some(DirectFromSnapshot::Root(self.context));
                        }
                        #[cfg(feature = "vfs")]
                        if segment.tail.initial
                            && ((direct.is_some() && end.observes_create_ancestry())
                                || (pin_existing
                                    && !self.scoped()
                                    && self.context.permission_boundary().is_none()))
                            && root.is_root_of_mount()
                            && Arc::ptr_eq(
                                root.mountpoint(),
                                &self.context.mount_namespace().root_mount(),
                            )
                        {
                            ancestry = Some(RootAncestry {
                                start: RootStart::ProcessRoot(self.context),
                                edges: Vec::new(),
                            });
                        }
                    }
                    Component::ParentDir => {
                        direct = None;
                        self.observer.search(&location)?;
                        if FsContext::at_lookup_root(&location, self.root()) {
                            if self.flags.contains(ResolveFlags::BENEATH) {
                                return Err(VfsError::CrossesDevices);
                            }
                            #[cfg(feature = "vfs")]
                            if !relative
                                .as_mut()
                                .is_some_and(|walk| walk.record_root_clamp(&location))
                            {
                                relative = None;
                            }
                        } else {
                            #[cfg(feature = "vfs")]
                            let visible = if let Some(walk) = &mut relative {
                                walk.searched.push(location.clone());
                                let (visible, certified) = walk.ascend(&location);
                                if !certified {
                                    relative = None;
                                }
                                visible
                            } else {
                                location.parent()
                            };
                            #[cfg(not(feature = "vfs"))]
                            let visible = location.parent();
                            let parent = visible.unwrap_or_else(|| self.root().clone());
                            self.check_mount(&location, &parent)?;
                            self.check_containment(&parent)?;
                            location = parent;
                        }
                    }
                    Component::Normal(name) => {
                        self.observer.search(&location)?;
                        #[cfg(feature = "vfs")]
                        if segment.tail.initial
                            && let Some(error) =
                                relative_start
                                    .as_ref()
                                    .and_then(|chain| match &chain.start {
                                        RootStart::ObservedSelected { observation, .. } => {
                                            observation.as_ref().err()
                                        }
                                        RootStart::ObservedCovered { observation, .. } => {
                                            observation.as_ref().err()
                                        }
                                        _ => None,
                                    })
                        {
                            // A leading dot or root separator does not
                            // discharge an error from the observed start.
                            match error {
                                TerminalSlotError::Reobserve => return Err(VfsError::WouldBlock),
                                TerminalSlotError::Rejected(error)
                                | TerminalSlotError::Committed(error)
                                | TerminalSlotError::Indeterminate(error) => return Err(*error),
                                TerminalSlotError::Unsupported => {}
                            }
                        }
                        #[cfg(feature = "vfs")]
                        if relative.is_none()
                            && (scoped_create || relative_create || pin_existing || covered_start)
                            && first
                            && segment.tail.initial
                        {
                            ancestry = self.selected_create_start(&location, covered_start);
                        }
                        #[cfg(feature = "vfs")]
                        if relative_start.as_ref().is_some_and(|chain| {
                            chain.selected_start_snapshot().is_none()
                                && location.ptr_eq(self.context.root_dir())
                                && !location.ptr_eq(chain.start())
                        }) {
                            relative = None;
                        }
                        #[cfg(feature = "vfs")]
                        if let Some(walk) = &mut relative {
                            walk.searched.push(location.clone());
                        }
                        let final_component = components.next().is_none();
                        let terminal_component = final_component && segment.tail.terminal;
                        let require_dir = segment.tail.required != DirectoryRequirement::None;
                        // The iterator can normalize trailing slashes and dots.
                        // Only an unmodified last name can keep direct evidence.
                        if !final_component || remaining.len() != name.len() {
                            direct = None;
                        }
                        #[cfg(feature = "vfs")]
                        let original = if let Some(chain) = &ancestry {
                            // An explicit dirfd can be above the process
                            // root. Do not extend DAC rechecks past the
                            // earlier cutoff used by the actual search.
                            let other_search_cutoff = self.scoped()
                                && chain.selected_start_snapshot().is_none()
                                && location.ptr_eq(self.context.root_dir())
                                && !location.ptr_eq(chain.start());
                            let original = if other_search_cutoff {
                                None
                            } else {
                                segment.original_name(offset, name, final_component)
                            };
                            if original.is_none() {
                                ancestry = None;
                            }
                            original
                        } else {
                            None
                        };
                        #[cfg(feature = "vfs")]
                        let (lookup, link_component) = if relative.is_some() {
                            match TerminalComponent::lookup(&location, name) {
                                Ok(component) => {
                                    let selected = component.location().clone();
                                    let lookup = if terminal_component {
                                        end.observe_path_terminal(
                                            &location,
                                            Ok(selected),
                                            require_dir,
                                        )?
                                    } else {
                                        FinalLookup::Existing(selected)
                                    };
                                    (lookup, Some(component))
                                }
                                Err(error) if terminal_component => {
                                    let lookup = end.observe_path_terminal(
                                        &location,
                                        Err(error),
                                        require_dir,
                                    )?;
                                    let lookup = if matches!(lookup, FinalLookup::Missing)
                                        && relative
                                            .as_ref()
                                            .is_some_and(|walk| walk.steps.is_none())
                                        && let Some(walk) = relative.take()
                                    {
                                        // The original last name is missing, not a link.
                                        // Consume the observation with the directory-only
                                        // admission; do not look it up again just to prepare.
                                        self.check_containment(&location)?;
                                        let terminal = TerminalName {
                                            ancestry: relative_start
                                                .as_ref()
                                                .map(|start| walk.into_plain_ancestry(start)),
                                            ..TerminalName::new(location.clone(), name, None)
                                        };
                                        end.create_observed_missing(&terminal)?
                                    } else {
                                        lookup
                                    };
                                    (lookup, None)
                                }
                                Err(error) => return Err(error),
                            }
                        } else if terminal_component {
                            let lookup = if !require_dir
                                && ancestry.as_ref().is_some_and(|chain| {
                                    chain.has_terminal_chain()
                                        && ((!segment.tail.follow
                                            && (scoped_create
                                                || (relative_create
                                                    && chain.selected_start_snapshot().is_some())))
                                            || (chain.is_covered_start()
                                                && (end.observes_relative_path_create()
                                                    || end.observes_scoped_create_ancestry())))
                                }) {
                                let terminal = TerminalName::new(location.clone(), name, None)
                                    .with_root_ancestry(ancestry.take());
                                let lookup = end.lookup_scoped_create(&terminal)?;
                                if matches!(lookup, FinalLookup::Observed(_))
                                    && terminal
                                        .root_ancestry()
                                        .is_some_and(RootAncestry::is_covered_start)
                                {
                                    ancestry = terminal.ancestry;
                                }
                                lookup
                            } else if self.scoped()
                                && end.observes_relative_path_create()
                                && !require_dir
                            {
                                // An existing object does not need this
                                // compatibility create. Keep the original
                                // selection for link policy and final open.
                                let observed = end.observe_path_terminal(
                                    &location,
                                    location.lookup_no_follow(name),
                                    require_dir,
                                )?;
                                if matches!(observed, FinalLookup::Missing) {
                                    self.check_containment(&location)?;
                                    let terminal = TerminalName::new(location.clone(), name, None);
                                    end.create_observed_missing(&terminal)?
                                } else {
                                    observed
                                }
                            } else {
                                end.lookup(&location, name, require_dir)?
                            };
                            (lookup, None)
                        } else {
                            let next = RootAncestry::lookup_component(
                                &mut ancestry,
                                &location,
                                name,
                                original,
                            )?;
                            (FinalLookup::Existing(next), None)
                        };
                        #[cfg(not(feature = "vfs"))]
                        let lookup = if terminal_component {
                            end.lookup(&location, name, require_dir)?
                        } else {
                            FinalLookup::Existing(location.lookup_no_follow(name)?)
                        };
                        #[cfg(feature = "vfs")]
                        let (lookup, link_component) = if matches!(lookup, FinalLookup::Missing)
                            && let Some(walk) = &relative
                            && let Some(steps) = &walk.steps
                        {
                            self.check_containment(&location)?;
                            let observation = self
                                .context
                                .mount_namespace()
                                .terminal_observation(&location, name, None)?
                                .with_path_steps(walk.scope, steps);
                            let selected = end.create_path_terminal(
                                observation,
                                &location,
                                name,
                                self.context,
                                &walk.searched,
                            )?;
                            // A compatible or read-only reobservation no
                            // longer carries the original terminal token.
                            relative = None;
                            (selected, None)
                        } else {
                            (lookup, link_component)
                        };
                        let (next, new, observed) = match lookup {
                            FinalLookup::Existing(loc) => (loc, false, false),
                            FinalLookup::Observed(loc) => (loc, false, true),
                            FinalLookup::Created(loc) => (loc, true, false),
                            #[cfg(feature = "vfs")]
                            FinalLookup::AdmittedCreate(pin) => {
                                // VFS held the ancestry and covers through publication.
                                // A later change cannot undo or restart that operation.
                                return Ok(ControlFlow::Continue(WalkTarget::AdmittedCreate(pin)));
                            }
                            FinalLookup::Missing => {
                                self.check_containment(&location)?;
                                let terminal = TerminalName::new(location, name, direct);
                                #[cfg(feature = "vfs")]
                                let terminal = terminal.with_root_ancestry(ancestry);
                                return Ok(ControlFlow::Continue(WalkTarget::Missing(terminal)));
                            }
                        };
                        self.check_mount(&location, &next)?;
                        let symlink = next.node_type() == NodeType::Symlink;
                        if symlink {
                            direct = None;
                        }
                        if symlink
                            && (!final_component
                                || segment.tail.follow
                                || segment.tail.required != DirectoryRequirement::None)
                        {
                            #[cfg(feature = "vfs")]
                            {
                                ancestry = None;
                            }
                            let tail = if final_component {
                                segment.tail.nested()
                            } else {
                                WalkTail::intermediate()
                            };
                            #[cfg(feature = "vfs")]
                            let target = self.follow_component_link(
                                (&location, &next),
                                tail,
                                end.accepts_terminal(),
                                link_component,
                                &mut relative,
                            )?;
                            #[cfg(not(feature = "vfs"))]
                            let target =
                                self.follow_link(&location, &next, tail, end.accepts_terminal())?;
                            match target {
                                FollowTarget::Path(text) => {
                                    if !final_component {
                                        suffixes.push(segment);
                                    }
                                    segment = Segment::new(Cow::Owned(text), tail);
                                    continue 'walk;
                                }
                                FollowTarget::Jump(target) => {
                                    self.observer.jumped = true;
                                    location = target;
                                    if final_component {
                                        jumped = true;
                                        break;
                                    }
                                }
                                FollowTarget::Terminal(target) => {
                                    return Ok(ControlFlow::Break(target));
                                }
                            }
                        } else {
                            #[cfg(feature = "vfs")]
                            if !terminal_component && let Some(walk) = &mut relative {
                                // Search and NO_XDEV used the visible object.
                                // Check the in-scope target before recording the
                                // optional crossing taken by that same lookup.
                                let crossing =
                                    !Arc::ptr_eq(location.mountpoint(), next.mountpoint());
                                if crossing {
                                    self.check_containment(&next)?;
                                }
                                if !link_component
                                    .is_some_and(|component| walk.record_child(component))
                                {
                                    relative = None;
                                }
                            }
                            #[cfg(feature = "vfs")]
                            if observed
                                && terminal_component
                                && !require_dir
                                && next.node_type() == NodeType::RegularFile
                                && let Some(start) = relative_start
                                    .as_ref()
                                    .filter(|start| start.is_covered_start())
                                && relative.as_ref().is_some_and(|walk| walk.steps.is_none())
                                && let Some(walk) = relative.take()
                            {
                                ancestry = Some(walk.into_plain_ancestry(start));
                            }
                            #[cfg(feature = "vfs")]
                            if observed
                                && terminal_component
                                && !require_dir
                                && next.node_type() == NodeType::RegularFile
                                && Arc::ptr_eq(location.mountpoint(), next.mountpoint())
                                && ancestry
                                    .as_ref()
                                    .is_some_and(RootAncestry::is_covered_start)
                            {
                                self.check_containment(&next)?;
                                let terminal = TerminalName::new(location.clone(), name, None)
                                    .with_root_ancestry(ancestry.take());
                                if let Some(pin) = end.pin_covered_existing(&terminal, &next)? {
                                    return Ok(ControlFlow::Continue(
                                        WalkTarget::AdmittedExisting(pin),
                                    ));
                                }
                            }
                            if observed
                                && segment.tail.required != DirectoryRequirement::Search
                                && Arc::ptr_eq(location.mountpoint(), next.mountpoint())
                            {
                                // A covering mount returns its root, not the
                                // object selected in the parent's name slot.
                                // A trailing `.` is normalized by Components.
                                let terminal = TerminalName::new(location, name, direct);
                                #[cfg(feature = "vfs")]
                                let terminal = if pin_existing {
                                    // For a directly observed mount root the
                                    // final slot itself completes the chain.
                                    TerminalName {
                                        ancestry: ancestry.take(),
                                        ..terminal
                                    }
                                } else {
                                    terminal
                                };
                                observed_name = Some(terminal);
                            }
                            location = next;
                            created = new;
                            if final_component {
                                break;
                            }
                        }
                    }
                }
            }
            match (segment.tail.required, jumped) {
                (DirectoryRequirement::None, _) => {}
                (DirectoryRequirement::Directory, false) => location.check_is_dir()?,
                _ => self.observer.search(&location)?,
            }
            #[cfg(feature = "vfs")]
            if !jumped
                && let Some(walk) = &mut relative
                && let Some(step) = walk
                    .scope
                    .observe_directory_check(&location, segment.tail.required)
            {
                if segment.tail.required == DirectoryRequirement::Search {
                    walk.searched.push(location.clone());
                }
                walk.push_step(step);
            }
            self.check_containment(&location)?;
            match suffixes.pop() {
                Some(suffix) => segment = suffix,
                None => {
                    return Ok(ControlFlow::Continue(WalkTarget::Existing {
                        location,
                        observed_name,
                        newly_created: created,
                    }));
                }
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
        let target = if self.resolver.uses_vfs_symlink_text(link) {
            FollowTarget::Path(link.read_link()?)
        } else {
            self.resolver.resolve_link(link)?
        };
        self.check_follow_target(parent, tail, accepts_terminal, target)
    }

    #[cfg(feature = "vfs")]
    fn follow_component_link(
        &mut self,
        (parent, link): (&Location, &Location),
        tail: WalkTail,
        accepts_terminal: bool,
        component: Option<TerminalComponent>,
        relative: &mut Option<RelativeCreateWalk<'_>>,
    ) -> VfsResult<FollowTarget<T>> {
        if let (Some(component), Some(walk)) = (component, relative.as_mut())
            && self.resolver.uses_vfs_symlink_text(link)
        {
            self.begin_follow_link(link)?;
            let scope = walk.scope;
            let target = match component.read_ordinary_symlink(scope)? {
                Some(token) => {
                    let text = String::from(token.target());
                    if token.supports_relative_target() {
                        walk.push_step(TerminalPathStep::Follow(token));
                    } else if walk.in_root && text.starts_with('/') {
                        // The actual RootDir operation, not the spelling
                        // alone, supplies the selected logical root.
                        walk.pending_root_link = Some(token);
                    } else {
                        *relative = None;
                    }
                    FollowTarget::Path(text)
                }
                None => {
                    *relative = None;
                    // None did not read the link.
                    self.resolver.resolve_link(link)?
                }
            };
            return self.check_follow_target(parent, tail, accepts_terminal, target);
        }
        *relative = None;
        self.follow_link(parent, link, tail, accepts_terminal)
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

impl PathWalk<'_, '_, '_> {
    pub(super) fn resolve_link_from_cwd(&mut self, link: Location) -> VfsResult<Location> {
        if link.node_type() != NodeType::Symlink {
            return Ok(link);
        }
        let parent = self.context.current_dir().clone();
        let tail = WalkTail::initial(true).nested();
        let mut end = Lookup;
        match self.follow_link(&parent, &link, tail, end.accepts_terminal())? {
            FollowTarget::Path(text) => lookup_result(self.resolve_core(
                parent,
                Segment::new(Cow::Owned(text), tail),
                None,
                &mut end,
            )),
            FollowTarget::Jump(target) => Ok(target),
            FollowTarget::Terminal(never) => match never {},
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

    #[cfg(feature = "vfs")]
    fn original_name(&self, offset: usize, name: &str, final_component: bool) -> Option<&'a str> {
        let Cow::Borrowed(text) = &self.text else {
            return None;
        };
        let remaining = (*text).get(offset..)?;
        let (original, tail) = remaining.split_at_checked(name.len())?;
        // A final name that absorbed slashes or a trailing dot is not plain.
        let unchanged = if final_component {
            tail.is_empty()
        } else {
            tail.starts_with('/')
        };
        (original == name && unchanged).then_some(original)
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
        let fs = crate::test_memory::ramfs();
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
            .mount_with_source(&crate::test_memory::ramfs(), "test")
            .unwrap()
            .root_location();
        link(&start, "plain", "/file");
        link(&start, "contained", "file");
        link(&start, "gone", "absent");
        link(&start, "jump-in", "absent");
        link(&start, "jump-out", "absent");
        link(&start, "jump-mount", "absent");
        let fs = fs.with_dirfd(start).unwrap();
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

        let (found, _) = fs
            .resolve_with_terminal("jump", flags, true, &mut terminal, |_| Ok(()))
            .unwrap();
        assert!(matches!(found, ControlFlow::Break(17)));
        assert_eq!(terminal.0, 2);

        let (found, _) = fs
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
