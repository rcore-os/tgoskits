//! Guest boot and management contract for an Axvisor virtualization backend.

use alloc::{string::String, vec::Vec};

pub use anyhow::Result as GuestResult;
pub use axvmconfig::GuestConfig;

pub use crate::{builtin::BuiltinCatalog, startup::StartupSelection};

/// An operation completed by the owner of a guest's lifecycle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuestOperation {
    /// Opens guest execution, preparing a catalog guest on demand if necessary.
    Start,
    /// Quiesces the guest while retaining its execution state.
    Pause,
    /// Resumes a paused guest.
    Resume,
    /// Retires the run while retaining the guest instance.
    Stop,
    /// Resets the guest to its boot state according to the backend's reset policy.
    Reset,
    /// Retires the guest and releases the resources owned by its instance.
    Destroy,
}

/// A copied guest listing for an operator interface.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuestInfo {
    /// Guest identifier from its configuration.
    pub id: usize,
    /// Configured guest name.
    pub name: String,
    /// Lifecycle label reported by the backend.
    pub state: String,
}

/// Owns guest execution and hardware resources for an assembled Axvisor system.
///
/// The platform supplies one implementation. Configuration and boot selection
/// use the same Axvisor catalog with any backend. Resource ownership, vCPU
/// execution, device setup and retirement remain the backend's responsibility.
pub trait GuestBackend {
    /// Receives the validated catalog before any configured guest starts.
    fn install_builtin_catalog(&self, catalog: BuiltinCatalog) -> GuestResult<()>;

    /// Prepares and starts the selected guests.
    ///
    /// Complete all requested preparations while their boot assets remain
    /// available. Guests in `selection.prepare()` must stay stopped.
    fn start_builtin_guests(&self, selection: &StartupSelection) -> GuestResult<()>;

    /// Creates a guest from validated configuration and returns its identifier.
    fn create_guest(&self, config: &GuestConfig) -> GuestResult<usize>;

    /// Completes a lifecycle request or reports a failure from the owner.
    fn control_guest(&self, id: usize, operation: GuestOperation) -> GuestResult<()>;

    /// Reports snapshots of the backend's currently registered guests.
    fn guests(&self) -> Vec<GuestInfo>;
}

/// Validates host startup arguments before publishing the guest catalog.
pub fn prepare_builtin_guests(
    backend: &(impl GuestBackend + ?Sized),
    catalog: BuiltinCatalog,
    bootargs: Option<&str>,
) -> GuestResult<StartupSelection> {
    let selection = crate::startup::startup_selection(bootargs, |id| catalog.get(id).is_some())?;
    backend.install_builtin_catalog(catalog)?;
    Ok(selection)
}

/// Prepares the host root, loads the configured guest catalog, and runs startup.
///
/// Call from the platform application entry after the runtime initializes the
/// host filesystem. A backend failure may occur after root selection and catalog
/// installation. Retain `backend` to inspect the result and issue lifecycle
/// requests without repeating catalog installation.
#[cfg(target_env = "musl")]
pub fn boot_guests(backend: &(impl GuestBackend + ?Sized)) -> GuestResult<()> {
    crate::builtin::prepare_root()?;
    let catalog = crate::builtin::load_catalog(&ax_fs_ng::current_fs_context().lock())?;
    let selection = prepare_builtin_guests(backend, catalog, ax_plat::boot::bootargs())?;
    backend.start_builtin_guests(&selection)
}
