//! Optional master-side PTY packet control; ordinary terminals have no packet mode.

/// One PTY pair owns the mode and pending slave-side control flags.
pub trait PacketModeControl: Send + Sync {
    fn enabled(&self) -> bool;

    /// Re-enabling an already enabled mode preserves pending flags. A new
    /// transition to enabled discards flags from the previous session.
    fn set_enabled(&self, enabled: bool);

    /// Atomically snapshots the mode and consumes pending status. `None`
    /// means disabled; `Some(0)` means a framed data read may proceed.
    fn read_status(&self) -> Option<u8>;

    fn status_ready(&self) -> bool;
}
