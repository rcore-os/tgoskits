//! OS-independent runtime capabilities used by the ext4 core.

use core::time::Duration;

use crate::{
    disknode::Ext4Timestamp,
    error::{Ext4Error, Ext4Result},
};

/// Wall-clock capability used for on-disk inode timestamps.
pub trait Clock {
    /// Returns the current wall-clock time for metadata updates.
    fn now(&self) -> Ext4Result<Ext4Timestamp>;
}

/// Cryptographically suitable entropy supplied by the embedding runtime.
pub trait EntropySource {
    /// Fills `output` with unpredictable bytes or returns an error.
    fn fill_bytes(&mut self, output: &mut [u8]) -> Ext4Result<()>;
}

impl EntropySource for () {
    fn fill_bytes(&mut self, _output: &mut [u8]) -> Ext4Result<()> {
        Err(Ext4Error::unsupported_capability("runtime:entropy"))
    }
}

/// Blocking delay used only by MMP's synchronous mount-time ownership check.
///
/// Periodic MMP scheduling remains the embedding runtime's responsibility. The
/// core returns the required refresh interval and never creates a task or owns
/// an OS timer.
pub trait Delay {
    /// Blocks the calling task for at least `duration`.
    ///
    /// Returns an error when the runtime cannot provide blocking delay
    /// semantics.
    fn wait(&mut self, duration: Duration) -> Ext4Result<()>;
}

impl Delay for () {
    fn wait(&mut self, _duration: Duration) -> Ext4Result<()> {
        Err(Ext4Error::unsupported_capability("runtime:delay"))
    }
}

/// Pure identity data recorded in the ext4 MMP protection block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MmpIdentity {
    node_name: [u8; 64],
    device_name: [u8; 32],
}

impl MmpIdentity {
    /// Builds a fixed-width Linux MMP identity, truncating overlong names.
    pub fn from_names(node_name: &[u8], device_name: &[u8]) -> Self {
        let mut identity = Self::default();
        let node_len = core::cmp::min(node_name.len(), identity.node_name.len());
        let device_len = core::cmp::min(device_name.len(), identity.device_name.len());
        identity.node_name[..node_len].copy_from_slice(&node_name[..node_len]);
        identity.device_name[..device_len].copy_from_slice(&device_name[..device_len]);
        identity
    }

    pub(crate) const fn node_name(&self) -> &[u8; 64] {
        &self.node_name
    }

    pub(crate) const fn device_name(&self) -> &[u8; 32] {
        &self.device_name
    }
}

impl Default for MmpIdentity {
    fn default() -> Self {
        Self {
            node_name: [0; 64],
            device_name: [0; 32],
        }
    }
}

/// High-value, allocation-free events observable by an embedding runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Filesystem mount or unmount lifecycle transition.
    Mount(
        /// Mount lifecycle event describing the transition.
        MountEvent,
    ),
    /// Filesystem feature compatibility or missing-capability notification.
    Feature(
        /// Feature compatibility or missing-capability diagnostic payload.
        FeatureEvent,
    ),
    /// Journal replay or metadata commit progress notification.
    Journal(
        /// Journal progress event payload.
        JournalEvent,
    ),
    /// Journal recovery state or recovery failure notification.
    Recovery(
        /// Recovery state or failure detail payload.
        RecoveryEvent,
    ),
    /// Checksum or metadata-corruption observation.
    Integrity(
        /// Integrity failure classification payload.
        IntegrityEvent,
    ),
    /// Corrective action taken while repairing inconsistent metadata.
    Repair(
        /// Repair action performed during recovery.
        RepairEvent,
    ),
    /// Durable filesystem growth progress notification.
    Growth(
        /// Growth progress event payload.
        GrowthEvent,
    ),
}

/// Filesystem mount and unmount lifecycle transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountEvent {
    /// Mount validation and recovery have started.
    Started,
    /// Mount completed successfully and the filesystem is ready for use.
    Succeeded,
    /// Mounting failed after it had started.
    Failed,
    /// A mounted filesystem has begun an unmount or sync-shutdown sequence.
    UnmountStarted,
    /// The filesystem has completed unmount and is no longer active.
    Unmounted,
}

/// Feature compatibility events reported during mount validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureEvent {
    /// Incompatible feature bits prevent mounting; the payload contains the bits.
    UnsupportedIncompat(
        /// Raw incompatible feature bits that are unsupported.
        u32,
    ),
    /// Read-only-compatible feature bits are unsupported; the payload contains
    /// the bits that require read-only access.
    ReadOnlyCompat(
        /// Raw read-only-compatible feature bits requiring read-only access.
        u32,
    ),
    /// A capability required by the filesystem was not supplied by the runtime.
    MissingCapability,
}

/// Journal processing events that affect durability and recovery state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalEvent {
    /// Mount requires journal replay before normal filesystem access.
    ReplayRequested,
    /// In-memory metadata changes have been queued for a journal transaction.
    MetadataQueued,
    /// The current journal transaction was durably committed.
    Committed,
    /// The journal encountered an unrecoverable error and was aborted.
    Aborted,
}

/// Stage of a journal replay operation reported in recovery diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalReplayPhase {
    /// Validate journal geometry, block size, and checksum mode.
    Initialize,
    /// Scan journal blocks to identify complete transactions and reject
    /// incomplete tails.
    Scan,
    /// Parse and validate revoke records used to skip rescinded writes.
    Revoke,
    /// Replay the discovered metadata blocks in transaction order.
    Replay,
    /// Persist the recovered journal state and checkpoint the replay position.
    Persist,
}

/// Events emitted while handling a filesystem that may require recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryEvent {
    /// A dirty journal or incomplete operation requires recovery.
    Required,
    /// Replaying the journal failed during a specific phase.
    ReplayFailed {
        /// Replay phase in which the failure occurred.
        phase: JournalReplayPhase,
        /// Primary error that aborted journal replay.
        cause: Ext4Error,
        /// Error encountered while persisting replay state, when applicable.
        persistence_error: Option<Ext4Error>,
    },
    /// The filesystem expects a journal but its inode or backing journal is
    /// missing or invalid.
    JournalMissing,
}

/// Metadata integrity failures detected by validation paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityEvent {
    /// Stored metadata checksum did not match the computed checksum.
    ChecksumMismatch,
    /// A recorded journal or superblock error state indicates possible
    /// corruption.
    CorruptionDetected,
}

/// Recovery actions taken to make essential metadata usable again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairEvent {
    /// The root directory inode or its initial entries were recreated.
    RootRecreated,
    /// The `lost+found` directory was recreated.
    LostFoundRecreated,
    /// The superblock's `lost+found` inode hint was stale, so `/lost+found` was
    /// relocated by path lookup.
    DirectoryIndexFallback,
}

/// Initial and durably committed geometry before the mount is published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrowthEvent {
    /// Begins growth after the complete target has passed preflight.
    Started {
        /// Initial filesystem capacity, in bytes.
        current_bytes: u64,
        /// Preflighted final filesystem capacity, in bytes.
        target_bytes: u64,
    },
    /// Reports a durable batch; runtime rebuild or mount publication may fail later.
    Committed {
        /// Currently committed filesystem capacity, in bytes.
        current_bytes: u64,
    },
}

/// Receives allocation-free lifecycle and recovery events from the filesystem.
pub trait Observer {
    /// Handles one event synchronously in the context that emitted it.
    fn event(&mut self, event: Event);
}

/// Observer used when the embedding runtime does not request events.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopObserver;

impl Observer for NoopObserver {
    fn event(&mut self, _event: Event) {}
}

/// Explicit bundle of small runtime capabilities.
///
/// This is a composition type, not a catch-all runtime trait. Algorithms take
/// the narrow capability they use, which keeps dependencies auditable.
pub struct MountServices<C, E, O, W = ()> {
    /// Wall-clock source used for inode and journal commit timestamps.
    pub clock: C,
    /// Entropy source used for MMP sequence selection and runtime randomness.
    pub entropy: E,
    /// Observer receiving mount, journal, and integrity events.
    pub observer: O,
    /// Blocking delay provider used during synchronous MMP mount checks.
    pub mmp_delay: W,
    /// Identity written to the MMP protection block.
    pub mmp_identity: MmpIdentity,
}

/// Capabilities retained by a mounted filesystem after its clock has moved
/// into the private persistence owner.
///
/// The fields stay private so callers use typed filesystem operations instead
/// of reaching through the mount object to invoke providers directly.
pub struct MountedServices<E, O, W = ()> {
    pub(crate) entropy: E,
    pub(crate) observer: O,
    pub(crate) mmp_delay: W,
    pub(crate) mmp_identity: MmpIdentity,
}

impl<E, O, W> MountedServices<E, O, W> {
    pub(crate) const fn new(
        entropy: E,
        observer: O,
        mmp_delay: W,
        mmp_identity: MmpIdentity,
    ) -> Self {
        Self {
            entropy,
            observer,
            mmp_delay,
            mmp_identity,
        }
    }
}

impl<C, E, O> MountServices<C, E, O, ()> {
    /// Creates mount services without MMP delay or identity support.
    ///
    /// Use `with_mmp` to supply those capabilities when MMP is enabled.
    pub const fn new(clock: C, entropy: E, observer: O) -> Self {
        Self {
            clock,
            entropy,
            observer,
            mmp_delay: (),
            mmp_identity: MmpIdentity {
                node_name: [0; 64],
                device_name: [0; 32],
            },
        }
    }
}

impl<C, E, O, W> MountServices<C, E, O, W> {
    /// Injects the mount-time MMP delay and diagnostic identity capabilities.
    pub fn with_mmp<N>(self, delay: N, identity: MmpIdentity) -> MountServices<C, E, O, N> {
        MountServices {
            clock: self.clock,
            entropy: self.entropy,
            observer: self.observer,
            mmp_delay: delay,
            mmp_identity: identity,
        }
    }
}
