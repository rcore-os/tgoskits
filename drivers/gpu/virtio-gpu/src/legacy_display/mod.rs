//! Temporary complete-state scanout API for Starry's DRM and fbdev compatibility paths.
//!
//! New display consumers use `rdif_display::transaction`. Remove this module
//! once Starry's KMS and boot framebuffer consumers use native transactions
//! (#3170); it is not a second display interface for new drivers.

mod error;
mod types;

pub use error::DisplayError;
use rdif_base::DriverGeneric;
pub use rdif_base::io;
use rdif_display::OutputId;
pub use types::{DisplayEvent, DisplayState, Framebuffer, Mode, OutputInfo, Rect, ScanoutBuffer};

use crate::render::{Completion, CompletionStatus};

/// Legacy complete-state scanout on the same owner as the VirtIO renderer.
pub trait DisplayController: DriverGeneric {
    /// Report how many scanouts can be addressed.
    fn output_count(&self) -> u32;
    /// Return the current output information.
    fn output(&self, id: OutputId) -> Result<OutputInfo, DisplayError>;
    /// Return the last committed state, if there was a commit.
    fn current_state(&self, id: OutputId) -> Result<Option<DisplayState>, DisplayError>;

    /// Validate the complete state without changing the current scanout,
    /// allocating a hardware resource or submitting a command. This is the
    /// `TEST_ONLY` path. A state with no framebuffer must remain valid after
    /// its output disconnects, so a former scanout can always be disabled.
    fn check(&self, state: &DisplayState) -> Result<(), DisplayError>;

    /// Revalidate `state` under this exclusive access before touching hardware.
    /// On error the previous state and its backing remain active, except when
    /// [`DisplayError::DeviceLost`] reports that the device has stopped using
    /// all scanout backing. On success the driver retains both new and old
    /// resources until the returned completion confirms that the old scanout
    /// is no longer used.
    fn commit(&mut self, state: &DisplayState) -> Result<Completion, DisplayError>;

    /// `DeviceLost` ends every outstanding display completion.
    fn commit_status(&mut self, completion: Completion) -> Result<CompletionStatus, DisplayError>;

    /// Drain one event after the GPU control owner has serviced IRQ work.
    fn poll_event(&mut self) -> Option<DisplayEvent>;
}
