use std::{fmt, string::String};

/// Result of retiring a VM run, independently of its execution status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunRetirement {
    /// The execution generation has released its run resources.
    Released,
    /// A stopped run still owns physical access and its backing.
    Retained {
        /// Physical access for which DMA retirement could not be proven.
        blocker: crate::HostDmaBlocker,
    },
}

/// Reason recorded when a VM run stops.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// Caller requested a normal stop.
    Clean,
    /// Guest requested system shutdown through an architecture exit.
    SystemDown,
    /// Guest requested a reset through an architecture exit.
    GuestReset,
    /// Host forced the run to stop, such as during manager shutdown.
    Forced,
    /// Runtime or device fault forced the run to stop.
    Fault(
        /// Human-readable detail describing the fault.
        String,
    ),
}

/// Lifecycle state published for one VM instance by its control owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmStatus {
    /// Resources and boot content are prepared, but guest admission is closed.
    Ready,
    /// Initialization or resumption completed and guest admission is open.
    Running,
    /// Admission is closed while vCPUs park and device work becomes quiescent.
    Pausing,
    /// Participating vCPUs are parked, device work is quiescent, and admission is closed.
    Paused,
    /// Stop and resource retirement are in progress.
    Stopping,
    /// The current run retired; the instance remains and can be started again.
    Stopped,
    /// Reserved destruction phase; it does not by itself prove owner task exit.
    Destroying,
    /// The owner committed destruction; unregistering and task exit still finish.
    Destroyed,
    /// An operation or rollback failed; admission is closed and resources remain owned.
    Failed,
}

impl VmStatus {
    /// Returns the stable lowercase status string used in snapshots and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            VmStatus::Ready => "ready",
            VmStatus::Running => "running",
            VmStatus::Pausing => "pausing",
            VmStatus::Paused => "paused",
            VmStatus::Stopping => "stopping",
            VmStatus::Stopped => "stopped",
            VmStatus::Destroying => "destroying",
            VmStatus::Destroyed => "destroyed",
            VmStatus::Failed => "failed",
        }
    }

    /// Returns whether this status is terminal (`Destroyed` or `Failed`).
    pub const fn is_terminal(self) -> bool {
        matches!(self, VmStatus::Destroyed | VmStatus::Failed)
    }

    /// Returns a status label with a bracketed tag for human-readable output.
    pub const fn as_str_with_icon(self) -> &'static str {
        match self {
            VmStatus::Ready => "[OK] ready",
            VmStatus::Running => "[RUN] running",
            VmStatus::Pausing => "[..] pausing",
            VmStatus::Paused => "[PAUSE] paused",
            VmStatus::Stopping => "[..] stopping",
            VmStatus::Stopped => "[STOP] stopped",
            VmStatus::Destroying => "[..] destroying",
            VmStatus::Destroyed => "[DEL] destroyed",
            VmStatus::Failed => "[ERR] failed",
        }
    }
}

impl fmt::Display for VmStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
