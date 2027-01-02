use alloc::sync::{Arc, Weak};

use axpoll::{IoEvents, Readiness, Source};

use super::RawSpinLock;
use crate::{
    StarryError, StarryResult,
    task::{ProcessGroup, Session, current_user_task},
};

pub struct JobControl {
    state: RawSpinLock<JobControlState>,
    poll_fg: Source,
}

struct JobControlState {
    foreground: Weak<ProcessGroup>,
    session: Weak<Session>,
}

impl Default for JobControl {
    fn default() -> Self {
        Self::new()
    }
}

impl JobControl {
    pub fn new() -> Self {
        Self {
            state: RawSpinLock::new(JobControlState {
                foreground: Weak::new(),
                session: Weak::new(),
            }),
            poll_fg: Source::new(),
        }
    }

    pub fn current_in_foreground(&self) -> bool {
        // `Process::group` takes a sleeping mutex, so compare only after the
        // IRQ-saving job-control lock has been released.
        self.foreground().is_none_or(|pg| {
            Arc::ptr_eq(&current_user_task().as_thread().proc_data.proc.group(), &pg)
        })
    }

    pub fn foreground(&self) -> Option<Arc<ProcessGroup>> {
        self.state.lock_irqsave().foreground.upgrade()
    }

    pub fn session(&self) -> Option<Arc<Session>> {
        self.state.lock_irqsave().session.upgrade()
    }

    pub fn set_foreground(&self, pg: &Arc<ProcessGroup>) -> StarryResult<()> {
        if self.publish_foreground(pg)? {
            self.notify_foreground();
        }
        Ok(())
    }

    /// Publishes the foreground group without invoking external wake callbacks.
    pub(in crate::pseudofs::dev::tty) fn publish_foreground(
        &self,
        pg: &Arc<ProcessGroup>,
    ) -> StarryResult<bool> {
        let mut state = self.state.lock_irqsave();
        let weak = Arc::downgrade(pg);
        if Weak::ptr_eq(&weak, &state.foreground) {
            return Ok(false);
        }

        let Some(session) = state.session.upgrade() else {
            return Err(StarryError::OperationNotPermitted);
        };
        if !Arc::ptr_eq(&pg.session(), &session) {
            return Err(StarryError::OperationNotPermitted);
        }

        state.foreground = weak;
        drop(state);
        Ok(true)
    }

    /// Wakes readers after the complete terminal acquisition has been published.
    pub(in crate::pseudofs::dev::tty) fn notify_foreground(&self) {
        // Callers have released both the job-control and session binding locks.
        self.poll_fg.notify(IoEvents::IN);
    }

    pub fn set_session(&self, session: &Arc<Session>) -> StarryResult<()> {
        let mut state = self.state.lock_irqsave();
        if let Some(existing) = state.session.upgrade() {
            if Arc::ptr_eq(&existing, session) {
                return Ok(());
            }
            return Err(StarryError::ResourceBusy);
        }
        state.session = Arc::downgrade(session);
        Ok(())
    }

    pub fn clear_session(&self, session: &Arc<Session>) {
        let mut state = self.state.lock_irqsave();
        if state
            .session
            .upgrade()
            .is_some_and(|existing| Arc::ptr_eq(&existing, session))
        {
            state.session = Weak::new();
        }

        let foreground_cleared = state
            .foreground
            .upgrade()
            .is_some_and(|pg| Arc::ptr_eq(&pg.session(), session));
        if foreground_cleared {
            state.foreground = Weak::new();
        }
        drop(state);

        if foreground_cleared {
            // Foreground process-group state is published before waking waiters.
            self.poll_fg.notify(IoEvents::IN);
        }
    }
}

impl Readiness for JobControl {
    fn poll_ready(&self, q: &mut axpoll::Query<'_>) -> IoEvents {
        q.watch_shared(&self.poll_fg, IoEvents::IN);
        let mut events = IoEvents::empty();
        events.set(IoEvents::IN, self.current_in_foreground());
        events
    }
}
