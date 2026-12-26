//! Runtime lock dependency diagnostics, independent of lock acquisition.

use trait_ffi::def_extern_trait;

/// Access to the active runtime's lock dependency recorder.
///
/// # Safety
/// A binding must synchronize concurrent recording and trace reads and must
/// not consult or modify a different runtime's lock ownership state.
#[def_extern_trait(mod_path = "lockdep")]
pub unsafe trait LockdepOps {
    /// Enables or disables runtime trace recording.
    fn set_trace_enabled(enabled: bool);
    /// Dumps a diagnostic snapshot of the runtime trace.
    fn dump_trace();
}

/// Enables or disables runtime lockdep trace recording.
pub fn set_lockdep_trace_enabled(enabled: bool) {
    lockdep_ops::set_trace_enabled(enabled);
}

/// Dumps the runtime lockdep trace buffer.
pub fn dump_lockdep_trace() {
    lockdep_ops::dump_trace();
}
