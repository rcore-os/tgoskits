//! Evidence from one relative walk, including ordinary link expansions.

use alloc::{
    borrow::{Cow, ToOwned},
    string::String,
    sync::Arc,
    vec::Vec,
};
use core::str::Split;

use super::{AncestorStart, TerminalAncestor, TerminalBinding, TerminalSlotError, TerminalStart};
use crate::{Location, MountNamespace, VfsResult, path::ValidatedName};

/// The visible result of one component lookup, with optional backing evidence.
pub struct TerminalComponent {
    parent: Location,
    name: String,
    visible: Location,
    ordered_backing: bool,
}

impl TerminalComponent {
    /// Uses the normal no-follow lookup, including mount visibility. A result
    /// without backing evidence is still the selected visible object.
    pub fn lookup(parent: &Location, name: &str) -> VfsResult<Self> {
        let name = ValidatedName::parse(name)?.as_str();
        let visible = parent.lookup_no_follow(name)?;
        let ordered_backing = Arc::ptr_eq(parent.mountpoint(), visible.mountpoint())
            && visible.entry().is_ordered_backing_at(parent.entry(), name);
        Ok(Self {
            parent: parent.clone(),
            name: name.to_owned(),
            visible,
            ordered_backing,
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
        (self.ordered_backing && self.visible.is_dir()).then_some(TerminalAncestor {
            parent: self.parent,
            name: Cow::Owned(self.name),
            child: self.visible,
        })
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
        if !self.ordered_backing
            || !Arc::ptr_eq(
                scope.start.location().mountpoint(),
                self.parent.mountpoint(),
            )
        {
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

/// The immutable target read from the exact backing symlink selected by a
/// lookup in this request. This token alone does not authorize any operation.
pub struct TerminalSymlink<'a> {
    scope: &'a TerminalPathScope<'a>,
    parent: Location,
    name: String,
    link: Location,
    target: String,
}

impl TerminalSymlink<'_> {
    /// The actual text read from the selected backing object.
    pub fn target(&self) -> &str {
        &self.target
    }

    /// An unsupported target can still be used by the ordinary walker,
    /// without carrying this token into terminal admission.
    pub fn supports_relative_target(&self) -> bool {
        self.target == "." || supports_relative_path(&self.target)
    }

    fn slot(&self) -> TerminalBinding<'_> {
        let name = ValidatedName::parse(&self.name).expect("previously validated name");
        (&self.parent, name, &self.link)
    }
}

/// The order in which a walk consumed existing bindings. A symlink inserts
/// components ahead of the unconsumed suffix; it never advances the directory.
pub enum TerminalPathStep<'a> {
    Descend(TerminalAncestor<'a>),
    Follow(TerminalSymlink<'a>),
}

/// One relative request from a namespace root or an observed selected start.
/// Keep one instance alive for the walk and use that same instance at admission.
pub struct TerminalPathScope<'a> {
    pub(super) namespace: &'a MountNamespace,
    pub(super) start: AncestorStart<'a>,
    request: &'a str,
}

impl<'a> TerminalPathScope<'a> {
    /// Records a relative request from the observed root of this namespace.
    pub fn namespace_root(
        namespace: &'a MountNamespace,
        root: &'a Location,
        request: &'a str,
    ) -> Result<Self, TerminalSlotError> {
        Self::new(namespace, AncestorStart::NamespaceRoot(root), request)
    }

    /// Records a relative request from a pinned, uncovered selected directory.
    pub fn observed_start(
        start: TerminalStart<'a>,
        request: &'a str,
    ) -> Result<Self, TerminalSlotError> {
        Self::new(start.namespace, AncestorStart::Selected(start), request)
    }

    fn new(
        namespace: &'a MountNamespace,
        start: AncestorStart<'a>,
        request: &'a str,
    ) -> Result<Self, TerminalSlotError> {
        if !supports_relative_path(request) {
            return Err(TerminalSlotError::Unsupported);
        }
        Ok(Self {
            namespace,
            start,
            request,
        })
    }

    pub(super) fn check_steps<'b>(
        &'b self,
        steps: &'b [TerminalPathStep<'_>],
        terminal_parent: &Location,
        terminal_name: ValidatedName<'_>,
    ) -> Result<Vec<TerminalBinding<'b>>, TerminalSlotError> {
        let mut inputs = Vec::new();
        inputs.push(self.request.split('/'));
        let mut bindings = Vec::with_capacity(steps.len());
        let mut directory = self.start.location();
        let mut followed = false;
        let mount = directory.mountpoint();
        let filesystem = directory.entry().filesystem();
        for step in steps {
            let (parent, name, selected) = match step {
                TerminalPathStep::Descend(edge) => edge.slot(),
                TerminalPathStep::Follow(link) => link.slot(),
            };
            if !Arc::ptr_eq(mount, selected.mountpoint())
                || !core::ptr::addr_eq(filesystem, selected.entry().filesystem())
                || !selected.entry().has_ordered_backing_binding()
            {
                return Err(TerminalSlotError::Unsupported);
            }
            if !parent.ptr_eq(directory) || next_name(&mut inputs) != Some(name.as_str()) {
                return Err(TerminalSlotError::Reobserve);
            }
            match step {
                TerminalPathStep::Descend(_) => directory = selected,
                TerminalPathStep::Follow(link) => {
                    if !core::ptr::addr_eq(self, link.scope) {
                        return Err(TerminalSlotError::Reobserve);
                    }
                    if !link.supports_relative_target() {
                        return Err(TerminalSlotError::Unsupported);
                    }
                    followed = true;
                    inputs.push(link.target().split('/'));
                }
            }
            bindings.push((parent, name, selected));
        }
        if !followed {
            return Err(TerminalSlotError::Unsupported);
        }
        if !directory.ptr_eq(terminal_parent)
            || next_name(&mut inputs) != Some(terminal_name.as_str())
            || next_name(&mut inputs).is_some()
        {
            return Err(TerminalSlotError::Reobserve);
        }
        Ok(bindings)
    }
}

// No upward steps, root resets, or trailing directory requirements. Interior
// separators and dots are ignored by the walk. A bare "." link is handled
// separately: it consumes only the link and then resumes the original suffix.
fn supports_relative_path(path: &str) -> bool {
    !path.is_empty()
        && path != "."
        && !path.starts_with('/')
        && !path.ends_with('/')
        && !path.ends_with("/.")
        && path
            .split('/')
            .all(|name| name.is_empty() || name == "." || ValidatedName::parse(name).is_ok())
}

fn next_name<'a>(inputs: &mut Vec<Split<'a, char>>) -> Option<&'a str> {
    loop {
        if let Some(name) = inputs
            .last_mut()?
            .find(|name| !name.is_empty() && *name != ".")
        {
            return Some(name);
        }
        inputs.pop();
    }
}
