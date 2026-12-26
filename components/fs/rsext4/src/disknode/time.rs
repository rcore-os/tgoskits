/// Ext4 timestamp with second and nanosecond components.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Ext4Timestamp {
    /// Seconds since the Unix epoch, signed to represent pre-1970 timestamps.
    pub sec: i64,
    /// Nanosecond component in the range `0..=999_999_999`.
    pub nsec: u32,
}

impl Ext4Timestamp {
    /// Timestamp at the Unix epoch (`1970-01-01T00:00:00Z`).
    pub const UNIX_EPOCH: Self = Self { sec: 0, nsec: 0 };
    /// Largest valid nanosecond component for an ext4 timestamp.
    pub const MAX_NSEC: u32 = 999_999_999;

    /// Creates a timestamp, clamping `nsec` to [`Self::MAX_NSEC`].
    pub fn new(sec: i64, nsec: u32) -> Self {
        Self {
            sec,
            nsec: core::cmp::min(nsec, Self::MAX_NSEC),
        }
    }
}

/// POSIX-like timestamp selector for utimens style APIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Ext4TimeSpec {
    /// Set the timestamp to the supplied absolute value.
    Set(Ext4Timestamp),
    /// Set the timestamp to the current wall-clock time.
    Now,
    /// Leave the timestamp unchanged.
    #[default]
    Omit,
}
