//! Evidence from one relative walk, including ordinary link expansions.

use alloc::{
    borrow::{Cow, ToOwned},
    string::String,
    sync::Arc,
    vec::Vec,
};

use super::{
    AncestorStart, TerminalAncestor, TerminalBinding, TerminalCoveredStart, TerminalPathBinding,
    TerminalPathTrace, TerminalSlotError, TerminalStart,
};
use crate::{
    DentryPosition, Location, MountNamespace, Mountpoint, VfsError, VfsResult,
    mount::MountAnchor,
    node::ReferenceKey,
    path::{Component, Components, Path, PathDirectoryRequirement, ValidatedName},
};

/// The visible result of one component lookup, with optional backing evidence.
pub struct TerminalComponent {
    parent: Location,
    name: String,
    backing: Location,
    visible: Location,
    admissible_binding: bool,
    covers: Vec<ObservedMountEdge>,
}

impl TerminalComponent {
    /// Uses the normal no-follow lookup, including mount visibility. A result
    /// without backing evidence is still the selected visible object.
    pub fn lookup(parent: &Location, name: &str) -> VfsResult<Self> {
        let name = ValidatedName::parse(name)?;
        let backing = parent.wrap(parent.entry().as_dir()?.lookup(name.as_str())?);
        let admissible_binding = backing
            .has_admissible_binding(parent, name.as_str())
            .map_err(|error| match error {
                TerminalSlotError::Reobserve => VfsError::WouldBlock,
                TerminalSlotError::Unsupported => VfsError::OperationNotSupported,
                TerminalSlotError::Rejected(error)
                | TerminalSlotError::Committed(error)
                | TerminalSlotError::Indeterminate(error) => error,
            })?;
        let mut covers = Vec::new();
        let visible = backing
            .clone()
            .resolve_mountpoint_with(|parent, key, child| {
                if admissible_binding {
                    covers.push(ObservedMountEdge {
                        parent: parent.clone(),
                        key: key.clone(),
                        child: child.clone(),
                    });
                }
            });
        Ok(Self {
            parent: parent.clone(),
            name: name.as_str().to_owned(),
            backing,
            visible,
            admissible_binding,
            covers,
        })
    }

    /// Borrows the visible object selected by this component lookup.
    pub fn location(&self) -> &Location {
        &self.visible
    }

    /// Keeps the visible object when no backing evidence is needed.
    pub fn into_location(self) -> Location {
        self.visible
    }

    /// Keeps this lookup's exact directory binding, without another lookup.
    pub fn into_directory_edge(self) -> Option<TerminalAncestor<'static>> {
        (self.admissible_binding && self.visible.ptr_eq(&self.backing) && self.visible.is_dir())
            .then_some(TerminalAncestor {
                parent: self.parent,
                name: Cow::Owned(self.name),
                child: self.visible,
            })
    }

    /// Keeps this lookup's ordinary descent or its selected mount crossing.
    /// The caller must first apply its existing crossing and search policy to
    /// `location()`. An unsupported crossing does not change that location.
    pub fn into_path_step(self) -> Option<TerminalPathStep<'static>> {
        if self.covers.is_empty() {
            return self.into_directory_edge().map(TerminalPathStep::Descend);
        }
        (self.admissible_binding && self.backing.is_dir() && self.visible.is_dir()).then_some(
            TerminalPathStep::CrossMount(TerminalMountCrossing {
                parent: self.parent,
                name: self.name,
                backing: self.backing,
                visible: self.visible,
                covers: self.covers,
            }),
        )
    }

    /// Call only when policy selects the ordinary VFS link read, never as a
    /// fallback after invoking a resolver. Consumes this lookup's observation.
    /// `None` performs no read; `Some` contains the only text to use even if
    /// its syntax cannot be certified. Keep `location()` first if needed for
    /// the no-evidence resolver path.
    pub fn read_ordinary_symlink<'a>(
        self,
        scope: &'a TerminalPathScope<'a>,
    ) -> VfsResult<Option<TerminalSymlink<'a>>> {
        if !self.admissible_binding || !self.visible.ptr_eq(&self.backing) {
            return Ok(None);
        }
        let Ok(link) = self.visible.entry().as_symlink() else {
            return Ok(None);
        };
        if !link.has_immutable_target() {
            return Ok(None);
        }
        let target = link.read_link()?;
        Ok(Some(TerminalSymlink {
            scope,
            parent: self.parent,
            name: self.name,
            link: self.visible,
            target,
        }))
    }
}

pub(in crate::mount) struct ObservedMountEdge {
    pub(in crate::mount) parent: Arc<Mountpoint>,
    pub(in crate::mount) key: ReferenceKey,
    pub(in crate::mount) child: Arc<Mountpoint>,
}

/// One downward component that selected a mount over an ordered backing
/// directory. It retains every physical edge followed during that lookup.
pub struct TerminalMountCrossing {
    parent: Location,
    name: String,
    backing: Location,
    visible: Location,
    pub(in crate::mount) covers: Vec<ObservedMountEdge>,
}

impl TerminalMountCrossing {
    fn slot(&self) -> TerminalBinding<'_> {
        let name = ValidatedName::parse(&self.name).expect("previously validated name");
        (&self.parent, name, &self.backing)
    }
}

pub(in crate::mount) struct ObservedParentEdge {
    pub(in crate::mount) child: Arc<Mountpoint>,
    pub(in crate::mount) anchor: Arc<MountAnchor>,
    pub(in crate::mount) parent: Arc<Mountpoint>,
}

/// One `..` from a mount root. The returned directory and the edges were
/// selected by the same parent operation, including any stacked root edges.
/// This is not authority to leave the logical root or cross a mount.
pub struct TerminalMountAscent {
    child: Location,
    backing: Option<Location>,
    pub(in crate::mount) parent: Location,
    pub(in crate::mount) edges: Vec<ObservedParentEdge>,
}

impl TerminalMountAscent {
    /// Performs the ordinary parent operation once. The caller must still
    /// enforce its root, mount and search policies before consuming the token.
    pub fn lookup(current: &Location) -> (Option<Location>, Option<Self>) {
        let mut edges = Vec::new();
        let visible = current.parent_with(|child, anchor, parent| {
            edges.push(ObservedParentEdge {
                child: child.clone(),
                anchor: anchor.clone(),
                parent: parent.clone(),
            });
        });
        // The actual final anchor supplies the covered binding. This is
        // neither a lookup by name nor a downward path operation.
        let backing = edges.last().and_then(|edge| {
            edge.anchor
                .name()
                .map(|_| Location::new(edge.parent.clone(), edge.anchor.covered.clone()))
        });
        let evidence = visible
            .as_ref()
            .filter(|_| !edges.is_empty())
            .map(|parent| Self {
                child: current.clone(),
                backing,
                parent: parent.clone(),
                edges,
            });
        (visible, evidence)
    }

    fn backing_binding(&self) -> Result<TerminalBinding<'_>, TerminalSlotError> {
        let backing = self
            .backing
            .as_ref()
            .ok_or(TerminalSlotError::Unsupported)?;
        let name = self
            .edges
            .last()
            .and_then(|edge| edge.anchor.name())
            .ok_or(TerminalSlotError::Unsupported)?;
        let name = ValidatedName::parse(name).map_err(TerminalSlotError::Rejected)?;
        if !backing
            .entry()
            .is_ordered_backing_at(self.parent.entry(), name.as_str())
        {
            return Err(TerminalSlotError::Unsupported);
        }
        Ok((&self.parent, name, backing))
    }

    fn reverses(&self, crossing: &TerminalMountCrossing, current: &Location) -> bool {
        current.ptr_eq(&crossing.visible)
            && self.child.ptr_eq(current)
            && self.parent.ptr_eq(&crossing.parent)
            && self.edges.len() == crossing.covers.len()
            && self
                .edges
                .iter()
                .zip(crossing.covers.iter().rev())
                .all(|(up, down)| {
                    Arc::ptr_eq(&up.child, &down.child)
                        && Arc::ptr_eq(&up.parent, &down.parent)
                        && up.anchor.key() == &down.key
                })
    }
}

/// The immutable target read from the exact backing symlink selected by a
/// lookup in this request. This token alone does not authorize any operation.
pub struct TerminalSymlink<'a> {
    scope: &'a TerminalPathScope<'a>,
    parent: Location,
    name: String,
    link: Location,
    target: String,
}

impl<'a> TerminalSymlink<'a> {
    /// The actual text read from the selected backing object.
    pub fn target(&self) -> &str {
        &self.target
    }

    /// An unsupported target can still be used by the ordinary walker,
    /// without carrying this token into terminal admission.
    pub fn supports_relative_target(&self) -> bool {
        !self.target.is_empty() && !self.target.starts_with('/') && supports_names(&self.target)
    }

    /// Records the root actually selected for this absolute link expansion.
    /// Use only after the walker applies its ordinary-link, search, and
    /// resolve checks and executes the IN_ROOT root component. No path or
    /// mount is looked up here.
    pub fn into_in_root_step(
        self,
        selected_root: &Location,
    ) -> Result<TerminalPathStep<'a>, TerminalSlotError> {
        if self.scope.root_policy != RootPolicy::InRoot || !supports_absolute_target(&self.target) {
            return Err(TerminalSlotError::Unsupported);
        }
        if !selected_root.ptr_eq(self.scope.start.location()) {
            return Err(TerminalSlotError::Reobserve);
        }
        Ok(TerminalPathStep::FollowInRoot(TerminalInRootSymlink {
            link: self,
            root: selected_root.clone(),
        }))
    }

    fn slot(&self) -> TerminalBinding<'_> {
        let name = ValidatedName::parse(&self.name).expect("previously validated name");
        (&self.parent, name, &self.link)
    }
}

/// An ordinary absolute link read and the IN_ROOT selection of its root.
/// Constructed only by [`TerminalSymlink::into_in_root_step`].
pub struct TerminalInRootSymlink<'a> {
    link: TerminalSymlink<'a>,
    root: Location,
}

/// An ordinary parent operation that observed the reverse of a descent.
/// Admission must still match it against the current top of the descent stack.
pub struct TerminalAscent {
    child: Location,
    parent: Location,
    name: Arc<str>,
}

impl TerminalAscent {
    /// Performs the parent operation once, returning the same object as
    /// [`Location::parent`]. For a matching recorded descent, the selected
    /// parent and evidence come from the same position snapshot. Other
    /// results carry no same-mount evidence. Use [`TerminalMountAscent`]
    /// when reversing a recorded mount crossing instead.
    ///
    /// Call only when the walker would actually take a parent step. Its
    /// root-clamp, escape, mount and search checks still apply.
    pub fn lookup(
        current: &Location,
        descent: Option<&TerminalAncestor<'_>>,
    ) -> (Option<Location>, Option<Self>) {
        // A native projection can reverse its actual recorded descent too.
        // Admission still reserves/revalidates that descent's owner proofs;
        // an enclosing spelling or a held start alone supplies no edge.
        let Some(edge) =
            descent.filter(|edge| current.ptr_eq(edge.child()) && !current.is_root_of_mount())
        else {
            return (current.parent(), None);
        };

        let position = current.entry().position();
        let visible = position.parent().map(|parent| current.wrap(parent.clone()));
        let evidence = match (&position, &visible) {
            (DentryPosition::Linked { name, .. }, Some(parent))
                if parent.ptr_eq(&edge.parent) && name.as_ref() == edge.name.as_ref() =>
            {
                Some(Self {
                    child: current.clone(),
                    parent: parent.clone(),
                    name: name.clone(),
                })
            }
            _ => None,
        };
        (visible, evidence)
    }

    fn reverses(&self, (parent, name, child): TerminalBinding<'_>) -> bool {
        self.child.ptr_eq(child)
            && self.parent.ptr_eq(parent)
            && self.name.as_ref() == name.as_str()
    }
}

/// The order in which a walk consumed existing bindings. A symlink inserts
/// components ahead of the unconsumed suffix. An ascent reverses the most
/// recent unpaired descent without discarding its binding or mount edges
/// from admission.
pub enum TerminalPathStep<'a> {
    Descend(TerminalAncestor<'a>),
    Follow(TerminalSymlink<'a>),
    FollowInRoot(TerminalInRootSymlink<'a>),
    Ascend(TerminalAscent),
    AscendMount(TerminalMountAscent),
    ClampRoot(TerminalRootClamp<'a>),
    CrossMount(TerminalMountCrossing),
    CheckDirectory(TerminalDirectoryCheck<'a>),
}

/// A directory requirement actually checked at the end of a path segment.
/// Search checks must also be replayed by the caller's access policy.
pub struct TerminalDirectoryCheck<'a> {
    scope: &'a TerminalPathScope<'a>,
    directory: Location,
    required: PathDirectoryRequirement,
}

/// A consumed `..` that kept the walk at the exact IN_ROOT logical root.
/// Constructed only by [`TerminalPathScope::observe_root_clamp`].
pub struct TerminalRootClamp<'a> {
    scope: &'a TerminalPathScope<'a>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RootPolicy {
    RelativeOnly,
    InRoot,
}

/// One relative request from a namespace root or an observed selected start.
/// Keep one instance alive for the walk and use that same instance at admission.
pub struct TerminalPathScope<'a> {
    pub(super) namespace: &'a MountNamespace,
    pub(super) start: AncestorStart<'a>,
    request: &'a str,
    root_policy: RootPolicy,
}

impl<'a> TerminalPathScope<'a> {
    /// Records a relative request from the observed root of this namespace.
    pub fn namespace_root(
        namespace: &'a MountNamespace,
        root: &'a Location,
        request: &'a str,
    ) -> Result<Self, TerminalSlotError> {
        Self::new(
            namespace,
            AncestorStart::NamespaceRoot(root),
            request,
            RootPolicy::RelativeOnly,
        )
    }

    /// Records an IN_ROOT request whose logical root is the namespace's
    /// exact root location. Admission also verifies that root is still current.
    pub fn namespace_in_root(
        namespace: &'a MountNamespace,
        root: &'a Location,
        request: &'a str,
    ) -> Result<Self, TerminalSlotError> {
        Self::new(
            namespace,
            AncestorStart::NamespaceRoot(root),
            request,
            RootPolicy::InRoot,
        )
    }

    /// Records a relative request from a pinned, uncovered selected directory.
    pub fn observed_start(
        start: TerminalStart<'a>,
        request: &'a str,
    ) -> Result<Self, TerminalSlotError> {
        Self::new(
            start.namespace,
            AncestorStart::Selected(start),
            request,
            RootPolicy::RelativeOnly,
        )
    }

    /// Records an IN_ROOT request from the exact pinned logical root selected
    /// by the walk's snapshot. Do not use for BENEATH or unscoped requests.
    /// This supports a relative initial request; only an observed ordinary
    /// absolute link can reset it to this root later.
    pub fn in_root(start: TerminalStart<'a>, request: &'a str) -> Result<Self, TerminalSlotError> {
        Self::new(
            start.namespace,
            AncestorStart::Selected(start),
            request,
            RootPolicy::InRoot,
        )
    }

    /// Traces from the pinned backing directory, not the root of its cover.
    /// The original occupied cover must still match at terminal admission.
    pub fn covered_start(
        start: &'a TerminalCoveredStart<'a>,
        request: &'a str,
        in_root: bool,
    ) -> Result<Self, TerminalSlotError> {
        let policy = if in_root {
            RootPolicy::InRoot
        } else {
            RootPolicy::RelativeOnly
        };
        Self::new(
            start.namespace,
            AncestorStart::Covered(start),
            request,
            policy,
        )
    }

    /// Records a `..` for which the walker kept its current location at the
    /// IN_ROOT boundary. Call after the walk's search and boundary checks,
    /// only when it does not perform a parent operation. This does not
    /// recognize an alias or a covering mount as the root.
    pub fn observe_root_clamp<'b>(&'b self, current: &Location) -> Option<TerminalPathStep<'b>> {
        (self.root_policy == RootPolicy::InRoot && current.ptr_eq(self.start.location())).then_some(
            TerminalPathStep::ClampRoot(TerminalRootClamp { scope: self }),
        )
    }

    /// Records the directory type or search check the walker just performed.
    /// Admission matches it against the unchanged link text and the selected
    /// directory before any unconsumed suffix can be used.
    pub fn observe_directory_check<'b>(
        &'b self,
        directory: &Location,
        required: PathDirectoryRequirement,
    ) -> Option<TerminalPathStep<'b>> {
        (required != PathDirectoryRequirement::None && directory.is_dir()).then(|| {
            TerminalPathStep::CheckDirectory(TerminalDirectoryCheck {
                scope: self,
                directory: directory.clone(),
                required,
            })
        })
    }

    fn new(
        namespace: &'a MountNamespace,
        start: AncestorStart<'a>,
        request: &'a str,
        root_policy: RootPolicy,
    ) -> Result<Self, TerminalSlotError> {
        if request.is_empty()
            || request.starts_with('/')
            || !supports_names(request)
            || Path::new(request).directory_requirement() != PathDirectoryRequirement::None
            || request.rsplit('/').next() == Some("..")
        {
            return Err(TerminalSlotError::Unsupported);
        }
        Ok(Self {
            namespace,
            start,
            request,
            root_policy,
        })
    }

    pub(super) fn check_steps<'b>(
        &'b self,
        steps: &'b [TerminalPathStep<'_>],
        terminal_parent: &Location,
        terminal_name: ValidatedName<'_>,
    ) -> Result<TerminalPathTrace<'b>, TerminalSlotError> {
        enum Descent<'a> {
            Named(TerminalBinding<'a>),
            Mount(&'a TerminalMountCrossing),
        }
        let mut inputs = Vec::new();
        inputs.push(ReplayInput::new(
            self.request,
            PathDirectoryRequirement::None,
        ));
        let mut trace = TerminalPathTrace {
            bindings: Vec::with_capacity(steps.len()),
            ascents: Vec::new(),
        };
        let mut descents = Vec::new();
        let mut directory = self.start.location();
        let mut used_relative_step = false;
        let check_binding = |(parent, name, selected): TerminalBinding<'b>,
                             directory: &Location,
                             input| {
            if !Arc::ptr_eq(parent.mountpoint(), selected.mountpoint())
                || !core::ptr::addr_eq(parent.entry().filesystem(), selected.entry().filesystem())
                || !selected.has_admissible_binding(parent, name.as_str())?
            {
                return Err(TerminalSlotError::Unsupported);
            }
            if !parent.ptr_eq(directory) || input != Some(ReplayOperand::Name(name.as_str())) {
                return Err(TerminalSlotError::Reobserve);
            }
            Ok(())
        };
        for step in steps {
            let input = next_operand(&mut inputs);
            match step {
                TerminalPathStep::Descend(edge) => {
                    let binding = edge.slot();
                    check_binding(binding, directory, input)?;
                    descents.push(Descent::Named(binding));
                    trace.bindings.push(TerminalPathBinding::plain(binding));
                    directory = binding.2;
                }
                TerminalPathStep::Follow(link)
                | TerminalPathStep::FollowInRoot(TerminalInRootSymlink { link, .. }) => {
                    let binding = link.slot();
                    check_binding(binding, directory, input)?;
                    if !core::ptr::addr_eq(self, link.scope) {
                        return Err(TerminalSlotError::Reobserve);
                    }
                    if let TerminalPathStep::FollowInRoot(reset) = step {
                        if self.root_policy != RootPolicy::InRoot
                            || !supports_absolute_target(link.target())
                        {
                            return Err(TerminalSlotError::Unsupported);
                        }
                        if !reset.root.ptr_eq(self.start.location()) {
                            return Err(TerminalSlotError::Reobserve);
                        }
                        directory = self.start.location();
                        // Only the descent cursor resets. Every previously
                        // consumed binding still has to be reserved.
                        descents.clear();
                    } else if !link.supports_relative_target() {
                        return Err(TerminalSlotError::Unsupported);
                    }
                    used_relative_step = true;
                    // A link at the end of its current segment replaces
                    // that segment and inherits its directory requirement.
                    // A link before a pending suffix instead gets its own
                    // segment; its directory check must precede that suffix.
                    let inherited = match inputs.last() {
                        Some(input) if input.next.is_none() => {
                            inputs.pop().expect("last input was present").required
                        }
                        _ => PathDirectoryRequirement::None,
                    };
                    inputs.push(ReplayInput::new(link.target(), inherited));
                    trace.bindings.push(TerminalPathBinding::plain(binding));
                }
                TerminalPathStep::Ascend(ascent) => {
                    if input != Some(ReplayOperand::Name("..")) {
                        return Err(TerminalSlotError::Reobserve);
                    }
                    let Some(Descent::Named(binding)) = descents.pop() else {
                        return Err(TerminalSlotError::Reobserve);
                    };
                    if !ascent.reverses(binding) || !directory.ptr_eq(binding.2) {
                        return Err(TerminalSlotError::Reobserve);
                    }
                    used_relative_step = true;
                    directory = binding.0;
                }
                TerminalPathStep::AscendMount(ascent) => {
                    if input != Some(ReplayOperand::Name("..")) || !ascent.child.ptr_eq(directory) {
                        return Err(TerminalSlotError::Reobserve);
                    }
                    match descents.pop() {
                        Some(Descent::Mount(crossing)) if ascent.reverses(crossing, directory) => {}
                        None if self.root_policy == RootPolicy::RelativeOnly => {
                            // An actual parent operation can start at a held
                            // mount root. Reserve its native anchor binding,
                            // without inventing a preceding descent.
                            trace.bindings.push(TerminalPathBinding {
                                slot: ascent.backing_binding()?,
                                crossing: None,
                                ascent: Some(ascent),
                            });
                        }
                        _ => return Err(TerminalSlotError::Reobserve),
                    }
                    trace.ascents.push(ascent);
                    used_relative_step = true;
                    directory = &ascent.parent;
                }
                TerminalPathStep::ClampRoot(clamp) => {
                    if self.root_policy != RootPolicy::InRoot {
                        return Err(TerminalSlotError::Unsupported);
                    }
                    if input != Some(ReplayOperand::Name(".."))
                        || !core::ptr::addr_eq(self, clamp.scope)
                        || !directory.ptr_eq(self.start.location())
                        || !descents.is_empty()
                    {
                        return Err(TerminalSlotError::Reobserve);
                    }
                    used_relative_step = true;
                }
                TerminalPathStep::CrossMount(crossing) => {
                    let binding = crossing.slot();
                    check_binding(binding, directory, input)?;
                    trace.bindings.push(TerminalPathBinding {
                        slot: binding,
                        crossing: Some(crossing),
                        ascent: None,
                    });
                    descents.push(Descent::Mount(crossing));
                    used_relative_step = true;
                    directory = &crossing.visible;
                }
                TerminalPathStep::CheckDirectory(check) => {
                    if input != Some(ReplayOperand::Check(check.required))
                        || !core::ptr::addr_eq(self, check.scope)
                        || !directory.ptr_eq(&check.directory)
                        || !directory.is_dir()
                    {
                        return Err(TerminalSlotError::Reobserve);
                    }
                }
            }
        }
        if !used_relative_step {
            return Err(TerminalSlotError::Unsupported);
        }
        if !directory.ptr_eq(terminal_parent)
            || next_operand(&mut inputs) != Some(ReplayOperand::Name(terminal_name.as_str()))
            || next_operand(&mut inputs).is_some()
        {
            return Err(TerminalSlotError::Reobserve);
        }
        Ok(trace)
    }
}

fn supports_absolute_target(target: &str) -> bool {
    target.starts_with('/') && supports_names(target)
}

fn supports_names(path: &str) -> bool {
    Path::new(path)
        .components()
        .all(|component| match component {
            Component::Normal(name) => ValidatedName::parse(name).is_ok(),
            _ => true,
        })
}

#[derive(PartialEq, Eq)]
enum ReplayOperand<'a> {
    Name(&'a str),
    Check(PathDirectoryRequirement),
}

struct ReplayInput<'a> {
    components: Components<'a>,
    next: Option<&'a str>,
    required: PathDirectoryRequirement,
}

impl<'a> ReplayInput<'a> {
    fn new(path: &'a str, inherited: PathDirectoryRequirement) -> Self {
        let path = Path::new(path);
        let mut input = Self {
            components: path.components(),
            next: None,
            required: inherited.max(path.directory_requirement()),
        };
        input.advance();
        input
    }

    fn advance(&mut self) {
        self.next = self.components.find_map(|component| match component {
            Component::Normal(name) => Some(name),
            Component::ParentDir => Some(".."),
            _ => None,
        });
    }
}

fn next_operand<'a>(inputs: &mut Vec<ReplayInput<'a>>) -> Option<ReplayOperand<'a>> {
    loop {
        let input = inputs.last_mut()?;
        if let Some(name) = input.next.take() {
            input.advance();
            return Some(ReplayOperand::Name(name));
        }
        let required = inputs.pop()?.required;
        if required != PathDirectoryRequirement::None {
            return Some(ReplayOperand::Check(required));
        }
    }
}
