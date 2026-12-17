use alloc::sync::Arc;
use core::{
    alloc::Layout,
    mem::{offset_of, size_of},
    sync::atomic::{AtomicBool, Ordering},
    task::Waker,
};

use ax_cpu::user::UserContext;
use ax_runtime::task::sync::RawSpinLock;
use starry_vm::{VmIo, VmMutPtr, VmPtr};

use super::ProcessSignalManager;
use crate::{
    DefaultSignalAction, PendingSignals, SignalAction, SignalActionFlags, SignalDisposition,
    SignalInfo, SignalOSAction, SignalResult, SignalSet, SignalStack, Signo, arch::UContext,
};

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct SignalFrame {
    /// Linux RISC-V `rt_sigframe` keeps `siginfo` before `ucontext`.
    #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
    siginfo: SignalInfo,
    ucontext: UContext,
    #[cfg(not(any(target_arch = "riscv32", target_arch = "riscv64")))]
    siginfo: SignalInfo,
    uctx: UserContext,
    used_sigaltstack: u8,
    _padding: [u8; 15],
}

// SAFETY: every nested context type implements `NoUninit`, the alternate-stack
// flag uses a byte rather than `bool`, and the explicit tail array consumes the
// frame's 16-byte alignment padding.
unsafe impl bytemuck::NoUninit for SignalFrame {}

const _: () = {
    #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
    {
        assert!(offset_of!(SignalFrame, siginfo) == 0);
        assert!(offset_of!(SignalFrame, ucontext) == size_of::<SignalInfo>());
    }
    #[cfg(not(any(target_arch = "riscv32", target_arch = "riscv64")))]
    {
        assert!(offset_of!(SignalFrame, ucontext) == 0);
        assert!(offset_of!(SignalFrame, siginfo) == size_of::<UContext>());
    }
    assert!(offset_of!(SignalFrame, uctx) == size_of::<UContext>() + size_of::<SignalInfo>());
    assert!(
        offset_of!(SignalFrame, used_sigaltstack)
            == size_of::<UContext>() + size_of::<SignalInfo>() + size_of::<UserContext>()
    );
    assert!(size_of::<SignalFrame>() == offset_of!(SignalFrame, used_sigaltstack) + 16);
};

enum PreparedSignal {
    Ignore,
    Action(SignalOSAction),
    Handler(PreparedSignalHandler),
}

#[derive(Default)]
struct SigwaitState {
    set: Option<SignalSet>,
    waker: Option<Waker>,
}

struct PreparedSignalHandler {
    signo: Signo,
    siginfo: SignalInfo,
    restore_blocked: SignalSet,
    handler: usize,
    restorer: usize,
    add_blocked: SignalSet,
    use_sigaltstack: bool,
}

/// Thread-level signal manager.
pub struct ThreadSignalManager {
    /// PF_EXITING-equivalent claim, shared by OS teardown and signal selection.
    exit_started: AtomicBool,
    /// The process-level signal manager
    proc: Arc<ProcessSignalManager>,

    /// The pending signals
    pending: RawSpinLock<PendingSignals>,
    /// The set of signals currently blocked from delivery.
    blocked: RawSpinLock<SignalSet>,
    /// The stack used by signal handlers
    stack: RawSpinLock<SignalStack>,
    /// Number of active signal handlers currently executing on the alternate stack.
    stack_active_depth: RawSpinLock<usize>,

    possibly_has_signal: AtomicBool,

    /// The synchronous signal-wait state published by `rt_sigtimedwait`.
    ///
    /// The wait set and future waker share one lock so signal delivery observes
    /// a coherent registration. The syscall still rechecks pending signals
    /// after installing the waker, matching Linux's state-publication then
    /// dequeue-again protocol without coupling this component to a scheduler.
    sigwait: RawSpinLock<SigwaitState>,
}

impl Drop for ThreadSignalManager {
    fn drop(&mut self) {
        // The process remains owned through this destructor. Compare pointer
        // identity only; no raw pointer is dereferenced. Arc retains its implicit
        // weak reference until Drop returns, including failed registration.
        self.proc.unregister_child(core::ptr::from_ref(self));
    }
}

impl ThreadSignalManager {
    /// Creates a thread signal manager with an initially empty blocked set.
    ///
    /// Returns an error if the manager allocation fails or the thread cannot
    /// be registered with `proc`.
    pub fn new(tid: u32, proc: Arc<ProcessSignalManager>) -> SignalResult<Arc<Self>> {
        Self::new_with_blocked(tid, proc, SignalSet::default())
    }

    /// Creates a thread signal manager with the supplied initial blocked set.
    ///
    /// The set is stored as supplied; callers should exclude `SIGKILL` and
    /// `SIGSTOP`, which cannot be blocked. Returns an error if allocation or
    /// process registration fails.
    pub fn new_with_blocked(
        tid: u32,
        proc: Arc<ProcessSignalManager>,
        blocked: SignalSet,
    ) -> SignalResult<Arc<Self>> {
        #[cfg(axtest)]
        ax_runtime::task::thread::ThreadAllocationProbe::allocation_point()
            .map_err(|_| crate::SignalError::NoMemory)?;
        let this = Arc::try_new(Self {
            exit_started: AtomicBool::new(false),
            proc: proc.clone(),

            pending: RawSpinLock::new(PendingSignals::default()),
            blocked: RawSpinLock::new(blocked),
            stack: RawSpinLock::new(SignalStack::default()),
            stack_active_depth: RawSpinLock::new(0),

            possibly_has_signal: AtomicBool::new(false),
            sigwait: RawSpinLock::new(SigwaitState::default()),
        })
        .map_err(|_| crate::SignalError::NoMemory)?;
        proc.register_child(tid, Arc::downgrade(&this))?;
        Ok(this)
    }

    /// Claims OS thread teardown exactly once and excludes normal signal selection.
    pub fn begin_exit(&self) -> bool {
        let actions = self.proc.actions();
        let _actions = actions.lock_irqsave();
        self.exit_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Returns whether OS teardown has claimed this receiver.
    pub fn is_exiting(&self) -> bool {
        self.exit_started.load(Ordering::Acquire)
    }

    pub(super) fn wants_signal(&self, signo: Signo) -> bool {
        !self.is_exiting() && !self.signal_blocked(signo)
    }

    /// Dequeues a signal from the thread's pending signals.
    #[must_use]
    pub fn dequeue_signal(&self, mask: &SignalSet) -> Option<SignalInfo> {
        self.pending
            .lock_irqsave()
            .dequeue_signal(mask)
            .or_else(|| self.proc.dequeue_signal(mask))
    }

    /// Selects the next signal to deliver, giving a synchronous fault priority
    /// over any other pending signal.
    ///
    /// Mirrors Linux `get_signal` (kernel/signal.c), which calls
    /// `dequeue_synchronous_signal` before the normal `dequeue_signal`: an
    /// instruction-generated fault (`SIGSEGV`/`SIGBUS`/`SIGILL`/`SIGTRAP`/
    /// `SIGFPE`/`SIGSYS` with `si_code > SI_USER`) is delivered ahead of a
    /// concurrently-pending, possibly lower-numbered, asynchronous signal
    /// (e.g. `SIGUSR1`). This is intentionally scoped to the delivery path only;
    /// `dequeue_signal` (used by `rt_sigtimedwait`/`sigwaitinfo`) keeps plain
    /// lowest-numbered ordering, matching Linux where `dequeue_synchronous_signal`
    /// is never called from the sigwait dequeue.
    fn dequeue_deliverable(&self, mask: &SignalSet) -> Option<SignalInfo> {
        if let Some(sig) = self.pending.lock_irqsave().dequeue_synchronous_signal(mask) {
            return Some(sig);
        }
        if let Some(sig) = self.proc.dequeue_synchronous_signal(mask) {
            return Some(sig);
        }
        if let Some(sig) = self.pending.lock_irqsave().dequeue_signal(mask) {
            return Some(sig);
        }
        // The thread-level queue is now drained; mirror the fast-path bookkeeping
        // before falling back to the shared process-level queue.
        self.possibly_has_signal.store(false, Ordering::Release);
        self.proc.dequeue_signal(mask)
    }

    /// Returns the process-level signal manager shared by this thread.
    pub fn process(&self) -> &Arc<ProcessSignalManager> {
        &self.proc
    }

    /// Publishes the signal set consumed by one synchronous signal wait.
    pub fn begin_sigwait(&self, set: SignalSet) {
        let old_waker = {
            let mut state = self.sigwait.lock();
            debug_assert!(
                state.set.is_none(),
                "one thread cannot own nested synchronous signal waits"
            );
            state.set = Some(set);
            state.waker.take()
        };
        // A RawWaker drop is an external callback. Keep it outside the
        // non-sleeping component lock.
        drop(old_waker);
    }

    /// Registers the executor waker for the active synchronous signal wait.
    pub fn register_sigwait_waker(&self, waker: &Waker) {
        // RawWaker::clone may invoke an executor callback, so perform it before
        // entering the non-sleeping component lock.
        let mut replacement = Some(waker.clone());
        let previous = {
            let mut state = self.sigwait.lock();
            if state.set.is_some()
                && state
                    .waker
                    .as_ref()
                    .is_none_or(|current| !current.will_wake(waker))
            {
                replacement
                    .take()
                    .and_then(|replacement| state.waker.replace(replacement))
            } else {
                None
            }
        };
        drop(previous);
        drop(replacement);
    }

    /// Clears the wait set and executor waker after a synchronous wait.
    pub fn finish_sigwait(&self) {
        let previous = {
            let mut state = self.sigwait.lock();
            core::mem::take(&mut *state)
        };
        drop(previous);
    }

    /// Returns whether this thread synchronously waits for `signo`.
    pub fn is_sigwait_for(&self, signo: Signo) -> bool {
        self.sigwait.lock().set.is_some_and(|set| set.has(signo))
    }

    /// Publishes readiness through the registered future waker.
    ///
    /// A direct scheduler wake is insufficient here: if the owner thread is
    /// still running, that wake may be consumed before its local executor
    /// commits to sleep. The future waker carries the executor's sticky
    /// notification bit across that window.
    pub fn wake_sigwait(&self, signo: Signo) {
        let waker = {
            let mut state = self.sigwait.lock();
            if !state.set.is_some_and(|set| set.has(signo)) {
                return;
            }
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn prepare_signal(
        &self,
        restore_blocked: SignalSet,
        sig: &SignalInfo,
    ) -> (bool, PreparedSignal) {
        let signo = sig.signo();
        debug!("Handle signal: {signo:?}");
        let action = {
            let actions_arc = self.proc.actions();
            let mut actions = actions_arc.lock_irqsave();
            let action = actions[signo].clone();
            if self.proc.ignores_init_default(&action)
                || self.proc.rejects_kernel_only_signal(signo)
            {
                return (action.is_restartable(), PreparedSignal::Ignore);
            }
            if action.flags.contains(SignalActionFlags::RESETHAND) {
                actions[signo] = SignalAction::default();
            }
            action
        };
        let restartable = action.is_restartable();

        match action.disposition {
            SignalDisposition::Default => (
                restartable,
                match signo.default_action() {
                    DefaultSignalAction::Terminate => {
                        PreparedSignal::Action(SignalOSAction::Terminate)
                    }
                    DefaultSignalAction::CoreDump => {
                        PreparedSignal::Action(SignalOSAction::CoreDump)
                    }
                    DefaultSignalAction::Stop => PreparedSignal::Action(SignalOSAction::Stop),
                    DefaultSignalAction::Ignore => PreparedSignal::Ignore,
                    DefaultSignalAction::Continue => {
                        PreparedSignal::Action(SignalOSAction::Continue)
                    }
                },
            ),
            SignalDisposition::Ignore => (restartable, PreparedSignal::Ignore),
            SignalDisposition::Handler(handler) => {
                let restorer = action
                    .restorer
                    .map_or(self.proc.default_restorer, |f| f as _);
                let mut add_blocked = action.mask;
                if !action.flags.contains(SignalActionFlags::NODEFER) {
                    add_blocked.add(signo);
                }

                (
                    restartable,
                    PreparedSignal::Handler(PreparedSignalHandler {
                        signo,
                        siginfo: *sig,
                        restore_blocked,
                        handler: handler as usize,
                        restorer,
                        add_blocked,
                        use_sigaltstack: action.flags.contains(SignalActionFlags::ONSTACK),
                    }),
                )
            }
        }
    }

    fn install_signal_handler<I: VmIo>(
        &self,
        vm: &mut I,
        uctx: &mut UserContext,
        prepared: PreparedSignalHandler,
        fpstate: crate::arch::SignalFpState,
    ) -> SignalOSAction {
        let layout = Layout::new::<SignalFrame>();
        let mut uses_sigaltstack = false;
        let sp = if prepared.use_sigaltstack {
            let stack = self.stack.lock_irqsave();
            if stack.disabled() {
                uctx.sp()
            } else if self.stack_active() {
                uses_sigaltstack = true;
                uctx.sp()
            } else {
                uses_sigaltstack = true;
                stack.sp + stack.size
            }
        } else {
            uctx.sp()
        };

        #[cfg(target_arch = "x86_64")]
        let (aligned_sp, fpstate_address, fpstate) = {
            // Linux preserves the interrupted x86-64 red zone before placing
            // the 64-byte-aligned variable-sized FPU frame and rt_sigframe.
            let Some(fpstate_address) = sp
                .checked_sub(128)
                .and_then(|sp| sp.checked_sub(fpstate.frame_size()))
                .map(|sp| sp & !(64 - 1))
            else {
                return SignalOSAction::CoreDump;
            };
            let Some(frame_address) = fpstate_address.checked_sub(layout.size()) else {
                return SignalOSAction::CoreDump;
            };
            (
                frame_address & !(layout.align() - 1),
                fpstate_address,
                fpstate,
            )
        };
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let _ = fpstate;
        #[cfg(not(target_arch = "x86_64"))]
        let aligned_sp = {
            let Some(frame_address) = sp.checked_sub(layout.size()) else {
                return SignalOSAction::CoreDump;
            };
            frame_address & !(layout.align() - 1)
        };

        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        let mut ucontext = UContext::new(uctx, prepared.restore_blocked);
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let ucontext = UContext::new(uctx, prepared.restore_blocked);
        #[cfg(target_arch = "x86_64")]
        {
            ucontext.set_fpstate(fpstate_address, fpstate.has_xstate());
            if fpstate.write(vm, fpstate_address).is_err() {
                return SignalOSAction::CoreDump;
            }
        }
        #[cfg(target_arch = "aarch64")]
        ucontext.set_fpstate(&fpstate);
        let frame_ptr = aligned_sp as *mut SignalFrame;
        if frame_ptr
            .vm_write(
                vm,
                SignalFrame {
                    ucontext,
                    siginfo: prepared.siginfo,
                    uctx: *uctx,
                    used_sigaltstack: u8::from(uses_sigaltstack),
                    _padding: [0; 15],
                },
            )
            .is_err()
        {
            return SignalOSAction::CoreDump;
        }

        uctx.set_ip(prepared.handler);
        uctx.set_sp(aligned_sp);
        uctx.set_arg0(prepared.signo as _);
        uctx.set_arg1(aligned_sp + offset_of!(SignalFrame, siginfo));
        uctx.set_arg2(aligned_sp + offset_of!(SignalFrame, ucontext));

        #[cfg(target_arch = "x86_64")]
        {
            let new_sp = uctx.sp() - 8;
            if (new_sp as *mut usize)
                .vm_write(vm, prepared.restorer)
                .is_err()
            {
                return SignalOSAction::CoreDump;
            }
            uctx.set_sp(new_sp);
        }
        #[cfg(not(target_arch = "x86_64"))]
        uctx.set_ra(prepared.restorer);

        *self.blocked.lock_irqsave() |= prepared.add_blocked;
        if uses_sigaltstack {
            self.enter_stack();
        }
        SignalOSAction::NoFurtherAction
    }

    #[cold]
    fn check_signals_slow_with<I: VmIo, F, C>(
        &self,
        vm: &mut I,
        uctx: &mut UserContext,
        restore_blocked: Option<SignalSet>,
        before_deliver: &mut F,
        capture_fpstate: &mut C,
    ) -> Option<(SignalInfo, SignalOSAction)>
    where
        F: FnMut(&mut UserContext, &SignalInfo, bool),
        C: FnMut() -> crate::arch::SignalFpState,
    {
        let blocked = self.blocked.lock_irqsave();
        let mask = !*blocked;
        let restore_blocked = restore_blocked.unwrap_or_else(|| *blocked);
        drop(blocked);

        loop {
            let sig = self.dequeue_deliverable(&mask)?;
            let (restartable, prepared) = self.prepare_signal(restore_blocked, &sig);
            match prepared {
                PreparedSignal::Ignore => continue,
                PreparedSignal::Action(os_action) => {
                    before_deliver(uctx, &sig, restartable);
                    break Some((sig, os_action));
                }
                PreparedSignal::Handler(prepared) => {
                    before_deliver(uctx, &sig, restartable);
                    let os_action =
                        self.install_signal_handler(vm, uctx, prepared, capture_fpstate());
                    break Some((sig, os_action));
                }
            }
        }
    }

    /// Checks pending signals and delivers one if possible.
    ///
    /// Calls `before_deliver` immediately before the selected signal is
    /// delivered. The callback receives the user context, the delivered signal,
    /// and whether its disposition is restartable.
    pub fn check_signals_with<I: VmIo, F, C>(
        &self,
        vm: &mut I,
        uctx: &mut UserContext,
        restore_blocked: Option<SignalSet>,
        mut before_deliver: F,
        mut capture_fpstate: C,
    ) -> Option<(SignalInfo, SignalOSAction)>
    where
        F: FnMut(&mut UserContext, &SignalInfo, bool),
        C: FnMut() -> crate::arch::SignalFpState,
    {
        if self.is_exiting() {
            return None;
        }
        // Linux get_signal handles SIGNAL_GROUP_EXIT before dequeuing signals
        // or consulting a disposition that userspace could change afterwards.
        if self.proc.group_exit.status().is_some() {
            return Some((
                SignalInfo::new_kernel(Signo::SIGKILL),
                SignalOSAction::Terminate,
            ));
        }
        // Fast path
        if !self.possibly_has_signal.load(Ordering::Acquire)
            && !self.proc.possibly_has_signal.load(Ordering::Acquire)
        {
            return None;
        }
        self.check_signals_slow_with(
            vm,
            uctx,
            restore_blocked,
            &mut before_deliver,
            &mut capture_fpstate,
        )
    }

    /// Tests the signal work flags consumed at return to userspace.
    pub fn has_pending_signal_work(&self) -> bool {
        self.possibly_has_signal.load(Ordering::Acquire)
            || self.proc.possibly_has_signal.load(Ordering::Acquire)
    }

    /// Checks pending signals and delivers one if possible.
    ///
    /// The caller supplies the architecture state captured at the current-task
    /// runtime boundary. Returns the delivered signal and its delivery result,
    /// if any.
    pub fn check_signals<I: VmIo, C>(
        &self,
        vm: &mut I,
        uctx: &mut UserContext,
        restore_blocked: Option<SignalSet>,
        capture_fpstate: C,
    ) -> Option<(SignalInfo, SignalOSAction)>
    where
        C: FnMut() -> crate::arch::SignalFpState,
    {
        self.check_signals_with(vm, uctx, restore_blocked, |_, _, _| {}, capture_fpstate)
    }

    /// Restores the signal frame. Called by `sigreturn`.
    pub fn restore<I: VmIo>(
        &self,
        vm: &mut I,
        uctx: &mut UserContext,
    ) -> SignalResult<crate::arch::SignalFpRestore> {
        let frame_ptr = uctx.sp() as *const SignalFrame;
        // copy the saved frame back from uspace
        let frame: SignalFrame = unsafe { frame_ptr.vm_read_uninit(vm)?.assume_init() };

        #[cfg(target_arch = "x86_64")]
        let restored_fpstate = crate::arch::SignalFpState::restore(vm, frame.ucontext.fpstate())?;
        #[cfg(target_arch = "aarch64")]
        let restored_fpstate = frame.ucontext.fpstate()?;

        // RISC-V mcontext restores every user-visible register. Preserve the
        // live kernel-owned sstatus instead of copying it from the user stack.
        #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
        frame.ucontext.mcontext.restore(uctx);
        #[cfg(not(any(target_arch = "riscv32", target_arch = "riscv64")))]
        {
            // Validate the candidate before publishing any frame state.
            let mut restored = frame.uctx;
            #[cfg(target_arch = "aarch64")]
            frame.ucontext.mcontext.restore(&mut restored)?;
            #[cfg(not(target_arch = "aarch64"))]
            frame.ucontext.mcontext.restore(&mut restored);
            *uctx = restored;
        }

        *self.blocked.lock_irqsave() = frame.ucontext.sigmask;
        if frame.used_sigaltstack != 0 {
            self.leave_stack();
        }
        self.possibly_has_signal.store(true, Ordering::Release);
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        return Ok(restored_fpstate);
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        Ok(())
    }

    /// Publishes a synchronous signal to this thread without scheduling it.
    ///
    /// The OS calls this for its retained current thread and notifies the
    /// return-to-user path after this method releases the signal locks. The
    /// normal delivery path owns any subsequent fatal group decision.
    /// `is_traced` distinguishes Linux's protected-init rule from job stopping.
    pub fn force_signal(&self, sig: SignalInfo, is_traced: bool) {
        self.force_signal_inner(sig, is_traced, false);
    }

    /// Forces a signal with `SIG_DFL` semantics, even if a handler is installed.
    /// The disposition change and signal publication share the same locks.
    pub fn force_signal_with_default_action(&self, sig: SignalInfo, is_traced: bool) {
        self.force_signal_inner(sig, is_traced, true);
    }

    fn force_signal_inner(&self, sig: SignalInfo, is_traced: bool, use_default_action: bool) {
        let signo = sig.signo();
        let mut prepared = Some(crate::pending::PreparedSignalInfo::new(sig));
        let actions_owner = self.proc.actions();
        {
            let mut actions = actions_owner.lock_irqsave();
            let mut blocked = self.blocked.lock_irqsave();
            let action = &mut actions[signo];
            if use_default_action
                || blocked.has(signo)
                || matches!(action.disposition, SignalDisposition::Ignore)
            {
                action.disposition = SignalDisposition::Default;
                blocked.remove(signo);
            }
            if !is_traced && matches!(action.disposition, SignalDisposition::Default) {
                self.proc.allow_init_fault_exit();
            }
            prepared = self.pending.lock_irqsave().put_prepared(
                prepared
                    .take()
                    .expect("forced signal owns its prepared information"),
            );
            // A coalesced standard signal is still pending. In particular,
            // unblocking it must publish return-to-user work again.
            self.possibly_has_signal.store(true, Ordering::Release);
        }
        drop(prepared);
    }

    /// Sends a signal to the thread.
    ///
    /// Returns `true` if the task was woken up by the signal (i.e. the signal
    /// was not blocked and not ignored).
    ///
    /// See [`ProcessSignalManager::send_signal`] for the process-level version.
    #[must_use]
    pub fn send_signal(&self, sig: SignalInfo, defer_fatal: bool) -> bool {
        let signo = sig.signo();
        let result = self.try_send_signal(sig, defer_fatal);
        if result.is_some() {
            self.wake_sigwait(signo);
        }
        result.unwrap_or(false)
    }

    /// Publishes a signal unless thread teardown has already claimed the receiver.
    /// Returns `None` when teardown won the publication race. On `Some`, the
    /// caller must publish any associated state before waking signal waiters.
    #[must_use]
    pub fn try_send_signal(&self, sig: SignalInfo, defer_fatal: bool) -> Option<bool> {
        let signo = sig.signo();
        let mut prepared = Some(crate::pending::PreparedSignalInfo::new(sig));
        let (deliverable, _targets) = self.proc.publish_with_targets(|actions, targets| {
            if self.is_exiting() {
                return None;
            }
            if self.proc.rejects_kernel_only_signal(signo) {
                return Some(false);
            }
            let blocked = self.signal_blocked(signo);
            let deliverable = self.wants_signal(signo);
            let in_sigwait = self.is_sigwait_for(signo);
            if !blocked
                && !in_sigwait
                && (actions[signo].is_ignore(signo)
                    || self.proc.ignores_init_default(&actions[signo]))
            {
                return Some(false);
            }
            prepared = self.pending.lock_irqsave().put_prepared(
                prepared
                    .take()
                    .expect("signal publication consumes its prepared info once"),
            );
            if prepared.is_none() {
                self.possibly_has_signal.store(true, Ordering::Release);
            }
            if deliverable {
                self.proc
                    .complete_fatal_signal(signo, defer_fatal, &actions[signo], targets);
            }
            Some(deliverable)
        });
        deliverable
    }

    /// Commits the first group exit status and every peer's SIGKILL bit under
    /// the disposition lock, like Linux do_group_exit/zap_other_threads.
    /// The OS must hold its clone publication gate and notify peers only after
    /// this method returns and that gate is released. The caller does not
    /// receive an additional pending signal. Returns the winning wait status
    /// for the caller's subsequent per-thread exit, preserving any earlier exit.
    #[must_use]
    pub fn begin_group_exit(&self, status: i32) -> i32 {
        let (status, targets) = self.proc.publish_with_targets(|_, targets| {
            if self.proc.group_exit.begin(status) {
                for (_, target) in targets {
                    if !core::ptr::eq(self, Arc::as_ref(target)) {
                        target.publish_group_kill();
                    }
                }
            }
            self.proc
                .group_exit
                .status()
                .expect("group exit was committed")
        });
        drop(targets);
        status
    }

    /// Allocation-free SIGKILL publication used by Linux group exit. The group
    /// decision owns the original exit code; no per-thread sigqueue is needed.
    pub(super) fn publish_group_kill(&self) {
        self.pending.lock_irqsave().set.add(Signo::SIGKILL);
        self.possibly_has_signal.store(true, Ordering::Release);
    }

    /// Gets the blocked signals.
    pub fn blocked(&self) -> SignalSet {
        *self.blocked.lock_irqsave()
    }

    /// Sets the blocked signals. Return the old value.
    pub fn set_blocked(&self, mut set: SignalSet) -> SignalSet {
        // Lock by `actions`
        let actions_arc = self.proc.actions();
        let _actions = actions_arc.lock_irqsave();

        set.remove(Signo::SIGKILL);
        set.remove(Signo::SIGSTOP);
        self.possibly_has_signal.store(true, Ordering::Release);
        let mut guard = self.blocked.lock_irqsave();
        let old = *guard;
        *guard = set;
        old
    }

    /// Checks if a signal is blocked.
    pub fn signal_blocked(&self, signo: Signo) -> bool {
        self.blocked.lock_irqsave().has(signo)
    }

    /// Gets the signal stack.
    pub fn stack(&self) -> SignalStack {
        let stack = *self.stack.lock_irqsave();
        if self.stack_active() {
            stack.on_stack()
        } else {
            stack
        }
    }

    /// Sets the signal stack.
    pub fn set_stack(&self, stack: SignalStack) {
        *self.stack.lock_irqsave() = stack.without_runtime_flags();
    }

    /// Returns whether one or more signal handlers are currently executing on
    /// the alternate signal stack.
    pub fn stack_active(&self) -> bool {
        *self.stack_active_depth.lock_irqsave() > 0
    }

    fn enter_stack(&self) {
        *self.stack_active_depth.lock_irqsave() += 1;
    }

    fn leave_stack(&self) {
        let mut depth = self.stack_active_depth.lock_irqsave();
        *depth = depth.saturating_sub(1);
    }

    /// Gets signals pending for this thread or shared by its process.
    pub fn pending(&self) -> SignalSet {
        self.pending.lock_irqsave().set | self.proc.pending()
    }

    /// Gets the thread's private pending signals, excluding the process queue.
    pub fn private_pending(&self) -> SignalSet {
        self.pending.lock_irqsave().set
    }

    /// Resets the alternate signal stack to the default (disabled, addr=0)
    /// across `execve`. The pre-exec stack address pointed into user
    /// memory that no longer exists once the new aspace replaces the old.
    pub fn reset_stack(&self) {
        *self.stack.lock_irqsave() = SignalStack::default();
    }
}

#[cfg(test)]
mod tests {
    use alloc::{sync::Arc, task::Wake};
    use core::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::api::SignalActions;

    struct CountWake(AtomicUsize);

    impl Wake for CountWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn forced_signal_unblocks_and_keeps_the_first_pending_record() {
        let actions = Arc::new(RawSpinLock::new(SignalActions::default()));
        let process = Arc::new(ProcessSignalManager::new(
            actions.clone(),
            0,
            Arc::default(),
        ));
        let thread = ThreadSignalManager::new(1, process).unwrap();
        let mut mask = SignalSet::default();
        mask.add(Signo::SIGSYS);
        thread.set_blocked(mask);
        let mut action_mask = SignalSet::default();
        action_mask.add(Signo::SIGUSR1);
        {
            let mut guard = actions.lock_irqsave();
            guard[Signo::SIGSYS].disposition = SignalDisposition::Ignore;
            guard[Signo::SIGSYS].mask = action_mask;
            guard[Signo::SIGSYS].flags = SignalActionFlags::ONSTACK;
        }
        let first = SignalInfo::new_seccomp(crate::SeccompSignal {
            instruction_pointer: 0x1234,
            number: 1,
            audit_arch: 0,
            data: 7,
        });
        let _deliverable = thread.send_signal(first, false);
        assert!(thread.dequeue_deliverable(&!mask).is_none());
        assert!(!thread.has_pending_signal_work());
        let second = SignalInfo::new_seccomp(crate::SeccompSignal {
            instruction_pointer: 0x5678,
            number: 2,
            audit_arch: 0,
            data: 9,
        });
        let ((), locked_heap_operations) =
            crate::allocation_audit::with_action_lock(&actions, || {
                thread.force_signal(second, false)
            });
        assert_eq!(locked_heap_operations, 0);
        assert!(!thread.blocked().has(Signo::SIGSYS));
        assert!(thread.has_pending_signal_work());
        {
            let guard = actions.lock_irqsave();
            assert!(matches!(
                guard[Signo::SIGSYS].disposition,
                SignalDisposition::Default
            ));
            assert_eq!(
                bytemuck::bytes_of(&guard[Signo::SIGSYS].mask),
                bytemuck::bytes_of(&action_mask)
            );
            assert_eq!(
                guard[Signo::SIGSYS].flags.bits(),
                SignalActionFlags::ONSTACK.bits()
            );
        }
        let pending = thread.dequeue_signal(&!SignalSet::default()).unwrap();
        assert_eq!(pending.errno(), 7);
        assert!(!thread.pending().has(Signo::SIGSYS));
    }

    #[test]
    fn sigwait_waker_only_fires_for_the_published_set() {
        let actions = Arc::new(RawSpinLock::new(SignalActions::default()));
        let process = Arc::new(ProcessSignalManager::new(actions, 0, Arc::default()));
        let thread = ThreadSignalManager::new(1, process).unwrap();
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = Waker::from(counter.clone());
        let mut set = SignalSet::default();
        set.add(Signo::SIGCHLD);

        thread.begin_sigwait(set);
        thread.register_sigwait_waker(&waker);
        thread.wake_sigwait(Signo::SIGURG);
        assert_eq!(counter.0.load(Ordering::Relaxed), 0);

        let _deliverable = thread.send_signal(SignalInfo::new_kernel(Signo::SIGCHLD), false);
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);

        thread.finish_sigwait();
        thread.wake_sigwait(Signo::SIGCHLD);
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
    }
}
