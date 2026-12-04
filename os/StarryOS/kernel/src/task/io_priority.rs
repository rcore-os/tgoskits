//! Thread-owned Linux I/O priority requests (not a device scheduling policy).

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU16, Ordering};

use ax_std::os::arceos::task::sched::{FairMode, SchedulePolicy};

use super::{Cred, Thread, UserTaskRef};
use crate::{StarryError, StarryResult, sync::Mutex};

/// A validated Linux request, including the ten hint bits.
#[derive(Clone, Copy)]
pub(crate) struct IoPriority(u16);

impl IoPriority {
    pub(crate) fn parse(raw: i32) -> StarryResult<Self> {
        match (raw >> 13) & 7 {
            0 if raw & 7 == 0 => Ok(Self(raw as u16)),
            1..=3 => Ok(Self(raw as u16)),
            _ => Err(StarryError::InvalidInput),
        }
    }

    pub(crate) fn is_realtime(self) -> bool {
        self.class() == 1
    }

    fn class(self) -> u16 {
        (self.0 >> 13) & 7
    }

    fn effective(self, fallback: Self) -> Self {
        if self.class() == 0 { fallback } else { self }
    }

    pub(crate) fn raw(self) -> u16 {
        self.0
    }

    fn from_cpu(policy: SchedulePolicy, nice: i32) -> Self {
        let class = match policy {
            SchedulePolicy::Fair {
                mode: FairMode::Idle,
                ..
            } => 3,
            SchedulePolicy::Fifo { .. }
            | SchedulePolicy::RoundRobin { .. }
            | SchedulePolicy::Deadline(_) => 1,
            _ => 2,
        };
        Self((class << 13) | ((nice + 20) / 5) as u16)
    }
}

struct IoContext {
    // This scalar publishes no accompanying data. Its atomic modification
    // order is shared across CLONE_IO owners; each owner's mutex protects
    // attachment and retirement independently.
    priority: AtomicU16,
}

impl IoContext {
    fn new(priority: IoPriority) -> Self {
        Self {
            priority: AtomicU16::new(priority.0),
        }
    }
}

enum IoState {
    Active(Option<Arc<IoContext>>),
    Retired,
}

/// Serializes lazy attachment with exit; an explicit zero still owns a context.
pub(super) struct ThreadIoState(Mutex<IoState>);

impl ThreadIoState {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(IoState::Active(None)))
    }

    fn raw(&self) -> IoPriority {
        match &*self.0.lock() {
            IoState::Active(Some(context)) => IoPriority(context.priority.load(Ordering::Relaxed)),
            _ => IoPriority(0),
        }
    }

    fn set(&self, priority: IoPriority, exiting: impl FnOnce() -> bool) -> StarryResult<()> {
        {
            let state = self.0.lock();
            match &*state {
                IoState::Retired => return Ok(()),
                IoState::Active(Some(context)) => {
                    context.priority.store(priority.0, Ordering::Relaxed);
                    return Ok(());
                }
                IoState::Active(None) => {}
            }
        }
        // Allocate without the owner lock, then recheck exit and competing
        // first setters. No late setter can reattach a retired context.
        let candidate = super::allocation::try_arc(IoContext::new(priority))?;
        let mut state = self.0.lock();
        // Like Linux PF_EXITING, the existing signal teardown claim prevents
        // first attachment even before exit_io_context detaches old ownership.
        if exiting() {
            return Ok(());
        }
        match &mut *state {
            IoState::Retired => {}
            IoState::Active(Some(context)) => context.priority.store(priority.0, Ordering::Relaxed),
            IoState::Active(context @ None) => *context = Some(candidate),
        }
        Ok(())
    }
}

/// Minimal immutable observation retained with a retired PID generation.
#[derive(Clone)]
pub(crate) struct IoPriorityExit {
    cred: Arc<Cred>,
    initial_user_ns: bool,
    fallback: IoPriority,
}

/// One PID-locked snapshot; no identity lock is held while using this value.
pub(crate) enum IoPriorityTarget {
    Live(UserTaskRef),
    Retired(IoPriorityExit),
}

impl IoPriorityTarget {
    pub(crate) fn cred(&self) -> Arc<Cred> {
        match self {
            Self::Live(task) => task.as_thread().cred(),
            Self::Retired(exit) => exit.cred.clone(),
        }
    }

    pub(crate) fn in_initial_user_ns(&self) -> bool {
        match self {
            Self::Live(task) => task
                .as_thread()
                .proc_data
                .namespace_snapshot()
                .in_initial_user_ns(),
            Self::Retired(exit) => exit.initial_user_ns,
        }
    }

    pub(crate) fn raw(&self) -> IoPriority {
        match self {
            Self::Live(task) => task.as_thread().io_priority.raw(),
            Self::Retired(_) => IoPriority(0),
        }
    }

    pub(crate) fn effective(&self) -> IoPriority {
        match self {
            Self::Live(task) => self.raw().effective(IoPriority::from_cpu(
                task.base_policy(),
                task.as_thread().nice(),
            )),
            Self::Retired(exit) => exit.fallback,
        }
    }

    pub(crate) fn set(&self, priority: IoPriority) -> StarryResult<()> {
        match self {
            Self::Live(task) => {
                let thread = task.as_thread();
                thread
                    .io_priority
                    .set(priority, || thread.signal().is_exiting())
            }
            Self::Retired(_) => Ok(()),
        }
    }
}

impl Thread {
    /// Initializes an unpublished child's context, preserving Linux's distinction
    /// between no context and a context whose stored request is NONE.
    pub(crate) fn inherit_io_priority(&self, parent: &Self, share: bool) -> StarryResult<()> {
        let inherited = match &*parent.io_priority.0.lock() {
            IoState::Active(context) => context.clone(),
            IoState::Retired => None,
        };
        let context = if share {
            inherited
        } else if let Some(context) = inherited {
            let priority = IoPriority(context.priority.load(Ordering::Relaxed));
            if priority.class() != 0 {
                Some(super::allocation::try_arc(IoContext::new(priority))?)
            } else {
                None
            }
        } else {
            None
        };
        *self.io_priority.0.lock() = IoState::Active(context);
        Ok(())
    }

    /// Detaches before PID retirement. The identity owner publishes this view
    /// together with its runtime-link removal; it never retains a Thread or IOC.
    pub(crate) fn retire_io_priority(&self, policy: SchedulePolicy) -> IoPriorityExit {
        let exit = IoPriorityExit {
            cred: self.cred(),
            initial_user_ns: self.proc_data.namespace_snapshot().in_initial_user_ns(),
            fallback: IoPriority::from_cpu(policy, self.nice()),
        };
        let previous = core::mem::replace(&mut *self.io_priority.0.lock(), IoState::Retired);
        drop(previous);
        exit
    }
}
