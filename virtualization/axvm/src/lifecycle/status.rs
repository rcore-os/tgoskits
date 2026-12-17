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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopReason {
    Clean,
    SystemDown,
    GuestReset,
    Forced,
    Fault(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmStatus {
    Ready,
    Running,
    Pausing,
    Paused,
    Stopping,
    Stopped,
    Destroying,
    Destroyed,
    Failed,
}

impl VmStatus {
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

    pub const fn is_terminal(self) -> bool {
        matches!(self, VmStatus::Destroyed | VmStatus::Failed)
    }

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
