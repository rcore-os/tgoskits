//! Thread APIs for multi-threading configuration.

extern crate alloc;

use alloc::{string::String, sync::Arc};
use core::{cell::UnsafeCell, num::NonZeroU64};

use ax_api::task::{
    self as api, AxCpuMask, AxSchedulePolicy, AxTaskHandle,
};
pub use ax_api::task::{
    AxCpuMask as CpuMask, AxDeadlineFlags as DeadlineFlags, AxDeadlinePolicy as DeadlinePolicy,
    AxFairMode as FairMode, AxNice as Nice, AxRtPriority as RtPriority,
    AxSchedulePolicy as SchedulePolicy,
};

use crate::{StdError, StdResult};

/// A unique identifier for a running thread.
#[derive(Eq, PartialEq, Clone, Copy, Debug)]
pub struct ThreadId(NonZeroU64);

/// A handle to a thread.
pub struct Thread {
    id: ThreadId,
}

impl ThreadId {
    /// This returns a numeric identifier for the thread identified by this
    /// `ThreadId`.
    pub fn as_u64(&self) -> NonZeroU64 {
        self.0
    }
}

impl Thread {
    fn from_id(id: u64) -> Self {
        Self {
            id: ThreadId(NonZeroU64::new(id).unwrap()),
        }
    }

    /// Gets the thread's unique identifier.
    pub fn id(&self) -> ThreadId {
        self.id
    }
}

/// Thread factory, which can be used in order to configure the properties of
/// a new thread.
///
/// Methods can be chained on it in order to configure it.
#[derive(Debug)]
pub struct Builder {
    // A name for the thread-to-be, for identification in panic messages
    name: Option<String>,
    // The size of the stack for the spawned thread in bytes
    stack_size: Option<usize>,
    // Optional explicit scheduling policy (Fair, FIFO, RoundRobin, or Deadline)
    policy: Option<AxSchedulePolicy>,
    // Optional initial CPU affinity mask
    affinity: Option<AxCpuMask>,
}

impl Builder {
    /// Generates the base configuration for spawning a thread, from which
    /// configuration methods can be chained.
    pub const fn new() -> Builder {
        Builder {
            name: None,
            stack_size: None,
            policy: None,
            affinity: None,
        }
    }

    /// Names the thread-to-be.
    pub fn name(mut self, name: String) -> Builder {
        self.name = Some(name);
        self
    }

    /// Sets the size of the stack (in bytes) for the new thread.
    pub fn stack_size(mut self, size: usize) -> Builder {
        self.stack_size = Some(size);
        self
    }

    /// Sets the initial scheduling policy (Fair, FIFO, RoundRobin, or Deadline).
    pub fn policy(mut self, policy: AxSchedulePolicy) -> Builder {
        self.policy = Some(policy);
        self
    }

    /// Restricts initial and subsequent CPU placement for the new thread.
    pub fn affinity(mut self, affinity: AxCpuMask) -> Builder {
        self.affinity = Some(affinity);
        self
    }

    /// Spawns a new thread by taking ownership of the `Builder`, and returns an
    /// [`StdResult`] to its [`JoinHandle`].
    ///
    /// The spawned thread may outlive the caller (unless the caller thread
    /// is the main thread; the whole process is terminated when the main
    /// thread finishes). The join handle can be used to block on
    /// termination of the spawned thread.
    pub fn spawn<F, T>(self, f: F) -> StdResult<JoinHandle<T>>
    where
        F: FnOnce() -> T,
        F: Send + 'static,
        T: Send + 'static,
    {
        unsafe { self.spawn_unchecked(f) }
    }

    unsafe fn spawn_unchecked<F, T>(self, f: F) -> StdResult<JoinHandle<T>>
    where
        F: FnOnce() -> T,
        F: Send + 'static,
        T: Send + 'static,
    {
        let name = self.name.unwrap_or_default();
        let stack_size = self.stack_size.unwrap_or(ax_api::config::TASK_STACK_SIZE);

        let my_packet = Arc::new(Packet {
            result: UnsafeCell::new(None),
        });
        let their_packet = my_packet.clone();

        let main = move || {
            let ret = f();
            // SAFETY: `their_packet` as been built just above and moved by the
            // closure (it is an Arc<...>) and `my_packet` will be stored in the
            // same `JoinHandle` as this closure meaning the mutation will be
            // safe (not modify it and affect a value far away).
            unsafe { *their_packet.result.get() = Some(ret) };
            drop(their_packet);
        };

        let task = match (self.policy, self.affinity) {
            (None, None) => api::ax_spawn(main, name, stack_size),
            (policy, affinity) => api::ax_spawn_with_policy(
                main,
                name,
                stack_size,
                policy.unwrap_or_default(),
                affinity,
            )?,
        };
        Ok(JoinHandle {
            thread: Thread::from_id(task.id()),
            native: task,
            packet: my_packet,
        })
    }
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

/// Gets a handle to the thread that invokes it.
pub fn current() -> Thread {
    let id = api::ax_current_task_id();
    Thread::from_id(id)
}

/// Updates the scheduling policy of the calling thread.
pub fn set_current_policy(policy: AxSchedulePolicy) -> StdResult<()> {
    api::ax_set_current_policy(policy)?;
    Ok(())
}

/// Returns the base scheduling policy of the calling thread.
pub fn current_policy() -> StdResult<AxSchedulePolicy> {
    Ok(api::ax_current_policy()?)
}

/// Returns the effective scheduling policy of the calling thread (including PI boost).
pub fn current_effective_policy() -> StdResult<AxSchedulePolicy> {
    Ok(api::ax_current_effective_policy()?)
}

/// Spawns a new thread, returning a [`JoinHandle`] for it.
///
/// The join handle provides a [`join`] method that can be used to join the
/// spawned thread.
///
/// The default task name is an empty string. The default thread stack size is
/// [`ax_api::config::TASK_STACK_SIZE`].
///
/// [`join`]: JoinHandle::join
pub fn spawn<T, F>(f: F) -> JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    Builder::new().spawn(f).expect("failed to spawn thread")
}

struct Packet<T> {
    result: UnsafeCell<Option<T>>,
}

unsafe impl<T> Sync for Packet<T> {}

/// An owned permission to join on a thread (block on its termination).
///
/// A `JoinHandle` *detaches* the associated thread when it is dropped, which
/// means that there is no longer any handle to the thread and no way to `join`
/// on it.
pub struct JoinHandle<T> {
    native: AxTaskHandle,
    thread: Thread,
    packet: Arc<Packet<T>>,
}

unsafe impl<T> Send for JoinHandle<T> {}
unsafe impl<T> Sync for JoinHandle<T> {}

impl<T> JoinHandle<T> {
    /// Extracts a handle to the underlying thread.
    pub fn thread(&self) -> &Thread {
        &self.thread
    }

    /// Updates the scheduling policy of this thread.
    pub fn set_policy(&self, policy: AxSchedulePolicy) -> StdResult<()> {
        api::ax_set_task_policy(&self.native, policy)?;
        Ok(())
    }

    /// Returns the effective scheduling policy of this thread (including PI boost).
    pub fn effective_policy(&self) -> StdResult<AxSchedulePolicy> {
        Ok(api::ax_task_effective_policy(&self.native)?)
    }

    /// Waits for the associated thread to finish.
    ///
    /// This function will return immediately if the associated thread has
    /// already finished.
    #[track_caller]
    pub fn join(mut self) -> StdResult<T> {
        api::ax_wait_for_exit(self.native);
        Arc::get_mut(&mut self.packet)
            .unwrap()
            .result
            .get_mut()
            .take()
            .ok_or(StdError::ThreadResultUnavailable)
    }
}
