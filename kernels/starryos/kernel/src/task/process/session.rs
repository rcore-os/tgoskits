use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{any::Any, fmt};

use super::{ProcessGroup, SessionGroups};
use crate::{
    StarryResult,
    sync::Mutex,
    task::{PidIdentity, PidRoleLease, Sid, SidNumber},
};

/// A [`Session`] is a collection of [`ProcessGroup`]s.
pub struct Session {
    sid: SidNumber,
    identity: Weak<PidIdentity>,
    _role: PidRoleLease<Sid>,
    pub(crate) process_groups: Mutex<SessionGroups>,
    terminal: Mutex<Option<Arc<dyn Any + Send + Sync>>>,
}

impl Session {
    /// Create a new [`Session`].
    pub(crate) fn new(identity: Arc<PidIdentity>) -> StarryResult<Arc<Self>> {
        let sid = SidNumber::from(identity.root_number());
        let role = identity.acquire_role::<Sid>()?;
        let session = Arc::new(Self {
            sid,
            identity: Arc::downgrade(&identity),
            _role: role,
            process_groups: Mutex::new(SessionGroups::with_capacity(1)),
            terminal: Mutex::new(None),
        });
        identity.bind_session(&session);
        Ok(session)
    }
}

impl Session {
    /// The root-namespace session ID.
    pub const fn sid(&self) -> SidNumber {
        self.sid
    }

    pub(crate) const fn sid_number(&self) -> SidNumber {
        self.sid
    }

    pub(crate) fn identity(&self) -> Arc<PidIdentity> {
        self.identity
            .upgrade()
            .expect("session outlived its PID identity")
    }

    /// The [`ProcessGroup`]s that belong to this [`Session`].
    #[cfg(all(test, axtest))]
    pub fn process_groups(&self) -> Vec<Arc<ProcessGroup>> {
        self.process_groups_snapshot()
    }

    /// Returns a stable snapshot of the process groups in this session.
    pub(crate) fn process_groups_snapshot(&self) -> Vec<Arc<ProcessGroup>> {
        loop {
            let group_count = self.process_groups.lock().len();
            let mut groups = Vec::with_capacity(group_count);
            let relations = self.process_groups.lock();
            if groups.capacity() < relations.len() {
                drop(relations);
                continue;
            }
            relations.snapshot(&mut groups);
            return groups;
        }
    }

    /// Clears a terminal binding from every live process in this session.
    pub(crate) fn clear_terminal_from_processes(&self, terminal: &Arc<dyn Any + Send + Sync>) {
        for group in self.process_groups_snapshot() {
            for process in group.processes() {
                if let Some(proc_data) = process.identity().live_data() {
                    proc_data.clear_controlling_terminal_if(terminal);
                }
            }
        }
    }

    /// Acquires a terminal or accepts the session's existing matching binding.
    ///
    /// Ownership comparison and installation share one serialization boundary.
    /// The initializer runs only for an unbound session and must publish its
    /// process/TTY state before returning. Neither callback may re-enter this
    /// session's terminal operations; notifications belong after this returns.
    pub fn try_acquire_terminal_with<E>(
        &self,
        matches_existing: impl FnOnce(&Arc<dyn Any + Send + Sync>) -> bool,
        terminal: impl FnOnce() -> Result<Arc<dyn Any + Send + Sync>, E>,
    ) -> Result<bool, E> {
        let mut guard = self.terminal.lock();
        if let Some(existing) = guard.as_ref() {
            return Ok(matches_existing(existing));
        }
        *guard = Some(terminal()?);
        Ok(true)
    }

    /// Unsets the terminal for this session if it is the given terminal.
    pub fn unset_terminal(&self, term: &Arc<dyn Any + Send + Sync>) -> bool {
        let mut guard = self.terminal.lock();
        if guard.as_ref().is_some_and(|it| Arc::ptr_eq(it, term)) {
            *guard = None;
            true
        } else {
            false
        }
    }
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Session({})", self.sid)
    }
}

#[cfg(all(test, axtest))]
mod tests {
    use super::*;

    #[axtest::axtest]
    fn duplicate_live_session_identity_is_rejected() {
        let namespace = crate::task::new_test_pid_namespace();
        let (identity, _tgid) = crate::task::new_test_process_identity(&namespace);
        let _session = Session::new(identity.clone()).unwrap();
        assert!(matches!(
            Session::new(identity),
            Err(crate::StarryError::AlreadyExists)
        ));
    }
}
