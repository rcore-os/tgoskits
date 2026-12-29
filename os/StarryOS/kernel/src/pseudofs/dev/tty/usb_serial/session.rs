//! Session lifecycle transitions and fault teardown for USB serial TTYs.

#[cfg(all(test, not(axtest)))]
use alloc::boxed::Box;
use alloc::sync::Arc;
use core::sync::atomic::Ordering;

use axfs_ng_vfs::VfsError;
use axpoll::IoEvents;

use super::{UsbSerialBackendState, UsbSerialSessionOps};
use crate::{StarryError, StarryResult};

pub(super) struct UsbSerialSession {
    pub(super) generation: u64,
    pub(super) ops: Arc<dyn UsbSerialSessionOps>,
}

/// Lifecycle state of the attached USB hardware session, protected by
/// `UsbSerialBackendState::session`.
///
/// Holding `Closing` across lock-external session drop prevents `ensure_session`
/// from installing the next generation before the previous generation's RX
/// queue, RX worker ownership, and fault state have finished committing.
pub(super) enum SessionSlot {
    Detached,
    Active(Arc<UsbSerialSession>),
    Closing {
        generation: u64,
        session: Option<Arc<UsbSerialSession>>,
        fault: TxFault,
    },
}

pub(super) struct SessionState {
    pub(super) slot: SessionSlot,
    /// Generation owning the single active RX worker thread, if any.
    pub(super) rx_worker_gen: Option<u64>,
}

impl SessionState {
    pub(super) fn new() -> Self {
        Self {
            slot: SessionSlot::Detached,
            rx_worker_gen: None,
        }
    }
}

#[cfg(all(test, not(axtest)))]
pub(super) type SessionHook = Box<dyn Fn(u64) + Send + Sync>;

#[derive(Clone, Copy)]
pub(super) enum TxFault {
    Io,
    WriteZero,
    Vfs(VfsError),
}

impl TxFault {
    pub(super) fn from_starry(err: &StarryError) -> Self {
        match err {
            StarryError::Io | StarryError::Vfs(VfsError::Io) => Self::Io,
            StarryError::WriteZero => Self::WriteZero,
            other => Self::Vfs(VfsError::from(StarryError::from(other.linux_errno()))),
        }
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn from_vfs(err: VfsError) -> Self {
        match err {
            VfsError::Io => Self::Io,
            other => Self::Vfs(other),
        }
    }

    pub(super) fn into_starry(self) -> StarryError {
        match self {
            Self::Io => StarryError::Io,
            Self::WriteZero => StarryError::WriteZero,
            Self::Vfs(err) => StarryError::from(err),
        }
    }
}

impl UsbSerialBackendState {
    pub(super) fn ensure_started(self: &Arc<Self>) -> StarryResult<()> {
        let session = self.ensure_session()?;
        let rx_to_spawn = {
            let mut state = self.session.lock();
            match &state.slot {
                SessionSlot::Active(cur) if Arc::ptr_eq(cur, &session) => {
                    self.started.store(true, Ordering::Release);
                    if state.rx_worker_gen.is_none() {
                        state.rx_worker_gen = Some(session.generation);
                        Some(Arc::clone(&session))
                    } else {
                        None
                    }
                }
                SessionSlot::Closing { .. } => return Err(StarryError::ResourceBusy),
                _ => return Err(StarryError::Io),
            }
        };
        if let Some(rx_session) = rx_to_spawn {
            self.spawn_rx_worker(rx_session);
        }
        Ok(())
    }

    // Attach lazily so the tty can exist before the adapter is plugged in. A
    // closing session rejects new opens with ResourceBusy until teardown
    // finishes committing RX queue, RX worker ownership, and fault state.
    pub(super) fn ensure_session(&self) -> StarryResult<Arc<UsbSerialSession>> {
        let mut state = self.session.lock();
        match &state.slot {
            SessionSlot::Active(session) => return Ok(Arc::clone(session)),
            SessionSlot::Closing { .. } => return Err(StarryError::ResourceBusy),
            SessionSlot::Detached => {}
        }

        let baudrate = self.baudrate.load(Ordering::Acquire);
        let ops = self.provider.attach(self.index, baudrate)?;
        let generation = self.next_session_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let new_session = Arc::new(UsbSerialSession { generation, ops });
        state.slot = SessionSlot::Active(Arc::clone(&new_session));
        {
            let mut rx = self.rx_queue.lock_irqsave();
            rx.queue.clear();
            rx.session_gen = generation;
        }
        {
            let mut st = self.tx_queue.lock_irqsave();
            st.session_gen = generation;
            st.accepting = true;
            st.faulted = false;
            st.fault_err = None;
            st.in_flight = false;
            st.queue.clear();
        }
        drop(state);
        // SAFETY: session and queue locks are released; new session is ready.
        unsafe { self.output_source.wake(IoEvents::OUT) };
        Ok(new_session)
    }

    pub(super) fn is_session_active(&self, candidate: &Arc<UsbSerialSession>) -> bool {
        matches!(
            &self.session.lock().slot,
            SessionSlot::Active(cur) if Arc::ptr_eq(cur, candidate)
        )
    }

    pub(super) fn set_baudrate(self: &Arc<Self>, baudrate: u32) -> StarryResult<()> {
        if baudrate == 0 {
            return Ok(());
        }
        let old = self.baudrate.swap(baudrate, Ordering::AcqRel);
        if old == baudrate {
            return Ok(());
        }
        let session = self.ensure_session()?;
        if let Err(err) = session.ops.set_baud(baudrate) {
            let fault = TxFault::from_starry(&err);
            self.fail_session_tx(&session, fault);
            self.baudrate.store(old, Ordering::Release);
            return Err(fault.into_starry());
        }
        Ok(())
    }

    /// Unified session fault/teardown entry for TX and control paths.
    ///
    /// Performs generation identity verification, `started = false`,
    /// `SessionSlot::Closing(gen)` publication, and that generation's TX queue
    /// fault/close atomically under the `session -> tx_queue` lock order.
    /// Stale failures from superseded generations exit immediately without
    /// modifying global state or waking observers of a newer generation.
    pub(super) fn fail_session_tx(&self, failed_session: &Arc<UsbSerialSession>, fault: TxFault) {
        #[cfg(all(test, not(axtest)))]
        self.invoke_before_fail_tx_hook(failed_session.generation);
        self.begin_session_teardown(failed_session, fault, true);
    }

    fn begin_session_teardown(
        &self,
        target: &Arc<UsbSerialSession>,
        fault: TxFault,
        clear_in_flight: bool,
    ) {
        let target_gen = target.generation;
        enum TeardownAction {
            Stale,
            DeferredToRx,
            FinishNow(Option<Arc<UsbSerialSession>>),
        }

        let action = {
            let mut state = self.session.lock();
            match &state.slot {
                SessionSlot::Active(cur) if Arc::ptr_eq(cur, target) => {
                    self.started.store(false, Ordering::Release);
                    self.fault_tx_queue_for_gen(target_gen, fault, clear_in_flight);
                    if state.rx_worker_gen == Some(target_gen) {
                        // Do not cancel an in-flight synchronous bulk IN from
                        // here; keep `Closing(target_gen)` until that
                        // generation's RX worker observes completion or error
                        // and finishes teardown.
                        state.slot = SessionSlot::Closing {
                            generation: target_gen,
                            session: Some(Arc::clone(target)),
                            fault,
                        };
                        TeardownAction::DeferredToRx
                    } else {
                        self.rx_queue.lock_irqsave().queue.clear();
                        let old = match core::mem::replace(
                            &mut state.slot,
                            SessionSlot::Closing {
                                generation: target_gen,
                                session: None,
                                fault,
                            },
                        ) {
                            SessionSlot::Active(s) => Some(s),
                            _ => None,
                        };
                        TeardownAction::FinishNow(old)
                    }
                }
                _ => {
                    if clear_in_flight {
                        self.clear_in_flight_if_generation(target_gen);
                    }
                    TeardownAction::Stale
                }
            }
        };

        match action {
            TeardownAction::Stale => {}
            TeardownAction::DeferredToRx => {
                // SAFETY: `session` and `tx_queue` locks have been released and
                // fault/closing state is published before broadcasting.
                unsafe {
                    self.input_source
                        .wake_all(IoEvents::IN | IoEvents::ERR | IoEvents::HUP);
                    self.output_source
                        .wake_all(IoEvents::OUT | IoEvents::ERR | IoEvents::HUP);
                }
            }
            TeardownAction::FinishNow(dropped_session) => {
                // Drop hardware session reference outside all locks while
                // `Closing(target_gen)` holds off concurrent re-attach.
                drop(dropped_session);
                self.finalize_closing_slot(target_gen, false);
            }
        }
    }

    /// Completes teardown for a specific `target` session generation.
    ///
    /// Keeps `SessionSlot::Closing(target_gen)` locked in place while dropping
    /// the old hardware session reference outside locks, then verifies the
    /// generation again before clearing `rx_worker_gen` and transitioning to
    /// `Detached`. This guarantees `ensure_session` cannot install the next
    /// generation until old RX queue, worker ownership, and fault state are
    /// completely committed. Never touches `output_lock`.
    pub(super) fn finish_session_teardown(
        &self,
        target: Arc<UsbSerialSession>,
        fault_err: TxFault,
        from_rx_worker: bool,
    ) {
        let target_gen = target.generation;
        let (matched, claimed_drop) = {
            let mut state = self.session.lock();
            let matches_gen = match &state.slot {
                SessionSlot::Active(cur) => Arc::ptr_eq(cur, &target),
                SessionSlot::Closing { generation, .. } => *generation == target_gen,
                SessionSlot::Detached => false,
            };
            if !matches_gen {
                if from_rx_worker && state.rx_worker_gen == Some(target_gen) {
                    state.rx_worker_gen = None;
                }
                (false, None)
            } else {
                self.started.store(false, Ordering::Release);
                self.rx_queue.lock_irqsave().queue.clear();
                self.fault_tx_queue_for_gen(target_gen, fault_err, false);
                let prev = core::mem::replace(
                    &mut state.slot,
                    SessionSlot::Closing {
                        generation: target_gen,
                        session: None,
                        fault: fault_err,
                    },
                );
                let taken = match prev {
                    SessionSlot::Active(s) => Some(s),
                    SessionSlot::Closing {
                        session,
                        fault: prev_fault,
                        ..
                    } => {
                        if let SessionSlot::Closing { fault, .. } = &mut state.slot {
                            *fault = prev_fault;
                        }
                        session
                    }
                    SessionSlot::Detached => None,
                };
                (true, taken)
            }
        };

        // Drop both the slot's reference and the caller's owned handle outside
        // locks so any hardware release runs lock-free while `Closing(gen)`
        // still blocks concurrent re-attach.
        drop(claimed_drop);
        drop(target);

        if !matched {
            return;
        }

        #[cfg(all(test, not(axtest)))]
        self.invoke_after_take_closing_hook(target_gen);

        self.finalize_closing_slot(target_gen, from_rx_worker);
    }

    fn finalize_closing_slot(&self, target_gen: u64, clear_rx_worker: bool) -> bool {
        let finalized = {
            let mut state = self.session.lock();
            if clear_rx_worker && state.rx_worker_gen == Some(target_gen) {
                state.rx_worker_gen = None;
            }
            if matches!(
                state.slot,
                SessionSlot::Closing { generation, .. } if generation == target_gen
            ) {
                self.rx_queue.lock_irqsave().queue.clear();
                state.slot = SessionSlot::Detached;
                true
            } else {
                false
            }
        };
        if finalized {
            // SAFETY: `session`, `rx_queue`, and `tx_queue` locks are released
            // and `Detached` + fault state has been committed.
            unsafe {
                self.input_source
                    .wake_all(IoEvents::IN | IoEvents::ERR | IoEvents::HUP);
                self.output_source
                    .wake_all(IoEvents::OUT | IoEvents::ERR | IoEvents::HUP);
            }
        }
        finalized
    }

    #[cfg(all(test, not(axtest)))]
    pub(in super::super) fn trigger_rx_disconnect_for_test(&self, err: VfsError) {
        let current = match &self.session.lock().slot {
            SessionSlot::Active(s) => Some(Arc::clone(s)),
            SessionSlot::Closing { session, .. } => session.clone(),
            SessionSlot::Detached => None,
        };
        if let Some(session) = current {
            self.finish_session_teardown(session, TxFault::from_vfs(err), false);
        }
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn rx_worker_gen_for_test(&self) -> Option<u64> {
        self.session.lock().rx_worker_gen
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn input_source_for_test(&self) -> Arc<axpoll_set::PollSet> {
        Arc::clone(&self.input_source)
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn set_before_fail_tx_hook(&self, hook: Option<SessionHook>) {
        *self.on_before_fail_tx.lock().unwrap() = hook;
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn set_after_take_closing_hook(&self, hook: Option<SessionHook>) {
        *self.on_after_take_closing.lock().unwrap() = hook;
    }

    #[cfg(all(test, not(axtest)))]
    fn invoke_before_fail_tx_hook(&self, generation: u64) {
        let hook = self.on_before_fail_tx.lock().unwrap().take();
        if let Some(f) = hook {
            f(generation);
        }
    }

    #[cfg(all(test, not(axtest)))]
    fn invoke_after_take_closing_hook(&self, generation: u64) {
        let hook = self.on_after_take_closing.lock().unwrap().take();
        if let Some(f) = hook {
            f(generation);
        }
    }

    #[cfg(all(test, not(axtest)))]
    pub(super) fn inject_late_old_session_failure_for_test(
        &self,
        old_session_gen: u64,
        ops: Arc<dyn UsbSerialSessionOps>,
        err: StarryError,
    ) {
        let stale = Arc::new(UsbSerialSession {
            generation: old_session_gen,
            ops,
        });
        self.fail_session_tx(&stale, TxFault::from_starry(&err));
    }
}
