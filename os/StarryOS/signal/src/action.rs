use core::ffi::c_ulong;

use bitflags::bitflags;
use linux_raw_sys::{
    general::{
        __kernel_sighandler_t, __sigrestore_t, SA_NODEFER, SA_ONSTACK, SA_RESETHAND, SA_RESTART,
        SA_SIGINFO, kernel_sigaction,
    },
    signal_macros::sig_ign,
};

use crate::{SignalSet, Signo};

/// Default kernel disposition for a signal delivered without a user handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultSignalAction {
    /// Terminate the process.
    Terminate,
    /// Ignore the signal.
    Ignore,
    /// Terminate the process and generate a core dump.
    CoreDump,
    /// Stop the process.
    Stop,
    /// Continue the process if stopped.
    Continue,
}

/// Result of delivering a pending signal.
///
/// Indicates how the OS should continue handling the signal after one pending
/// signal has been delivered. Some variants request further kernel action,
/// while [`SignalOSAction::NoFurtherAction`] means delivery is already complete
/// and execution can return to user space.
///
/// See [`ThreadSignalManager::check_signals`] for details.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalOSAction {
    /// Terminate the process.
    Terminate,
    /// Generate a core dump and terminate the process.
    CoreDump,
    /// Stop the process.
    Stop,
    /// Continue the process if stopped.
    Continue,
    /// The user signal handler frame is installed. No further kernel action is
    /// needed before returning to user space.
    NoFurtherAction,
}

bitflags! {
    /// Linux `sigaction` flag bits controlling handler behavior.
    #[derive(Default, Debug, Clone, Copy)]
    pub struct SignalActionFlags: c_ulong {
        /// Pass a `siginfo_t`-style extended description to the signal handler.
        const SIGINFO = SA_SIGINFO as _;
        /// Keep the delivered signal unblocked while its handler executes.
        const NODEFER = SA_NODEFER as _;
        /// Reset the handler to the default disposition when it is entered.
        const RESETHAND = SA_RESETHAND as _;
        /// Restart interruptible system calls after the handler returns.
        const RESTART = SA_RESTART as _;
        /// Run the signal handler on the thread's alternate signal stack.
        const ONSTACK = SA_ONSTACK as _;
        /// Indicates that an architecture restorer address is present.
        const RESTORER = 0x4000000;
    }
}

// FIXME: replace with `kernel_sigaction` after finishing above "TODO"s for `SignalSet`
/// Kernel-facing `sigaction` layout translated to and from Linux ABI records.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
#[allow(non_camel_case_types)]
pub struct k_sigaction {
    handler: __kernel_sighandler_t,
    flags: c_ulong,
    restorer: __sigrestore_t,
    /// Signals blocked while the configured handler executes (`sa_mask`).
    pub mask: SignalSet,
}

/// Policy applied when a signal is delivered to a thread.
#[derive(Debug, Default, Clone)]
pub enum SignalDisposition {
    #[default]
    /// Use the default signal action.
    Default,
    /// Ignore the signal.
    Ignore,
    /// Custom signal handler.
    Handler(unsafe extern "C" fn(i32)),
}

/// Signal action. Corresponds to `struct sigaction` in libc.
#[derive(Debug, Clone, Default)]
pub struct SignalAction {
    /// Flag bits that modify handler invocation and restart behavior.
    pub flags: SignalActionFlags,
    /// Signals blocked while the configured handler executes.
    pub mask: SignalSet,
    /// Default, ignored, or user-supplied handler disposition.
    pub disposition: SignalDisposition,
    /// Architecture restorer trampoline address, when required by the ABI.
    pub restorer: __sigrestore_t,
}

impl SignalAction {
    /// Returns whether `signo` should not interrupt execution for user delivery.
    ///
    /// Explicitly ignored signals and signals whose default action is `Ignore`
    /// or `Continue` qualify; custom handlers always return `false`.
    pub fn is_ignore(&self, signo: Signo) -> bool {
        match self.disposition {
            SignalDisposition::Ignore => true,
            SignalDisposition::Default => {
                // SIGCONT resumes the process at send time, including when
                // blocked or ignored. Its default disposition must not also
                // interrupt a running thread's syscall for user delivery.
                matches!(
                    signo.default_action(),
                    DefaultSignalAction::Ignore | DefaultSignalAction::Continue
                )
            }
            SignalDisposition::Handler(_) => false,
        }
    }

    /// Returns whether interrupted system calls should be restarted via
    /// `SA_RESTART`.
    pub fn is_restartable(&self) -> bool {
        self.flags.contains(SignalActionFlags::RESTART)
    }
}

impl From<SignalAction> for kernel_sigaction {
    fn from(value: SignalAction) -> Self {
        // FIXME: Zeroable
        let mut result: kernel_sigaction = unsafe { core::mem::zeroed() };

        result.sa_flags = value.flags.bits() as _;
        result.sa_mask = value.mask.into();
        match &value.disposition {
            SignalDisposition::Default => {
                result.sa_handler_kernel = None;
            }
            SignalDisposition::Ignore => {
                result.sa_handler_kernel = sig_ign();
            }
            SignalDisposition::Handler(handler) => {
                result.sa_handler_kernel = Some(*handler);
            }
        }
        #[cfg(sa_restorer)]
        {
            result.sa_restorer = value.restorer;
        }

        result
    }
}

impl From<kernel_sigaction> for SignalAction {
    fn from(value: kernel_sigaction) -> Self {
        let flags = SignalActionFlags::from_bits_truncate(value.sa_flags);
        let disposition = {
            match value.sa_handler_kernel {
                None => {
                    // SIG_DFL
                    SignalDisposition::Default
                }
                Some(h) if h as usize == 1 => {
                    // SIG_IGN
                    SignalDisposition::Ignore
                }
                Some(h) => {
                    // Custom signal handler
                    SignalDisposition::Handler(h)
                }
            }
        };

        #[cfg(sa_restorer)]
        let restorer = if flags.contains(SignalActionFlags::RESTORER) {
            value.sa_restorer
        } else {
            None
        };
        #[cfg(not(sa_restorer))]
        let restorer = None;

        SignalAction {
            flags,
            mask: value.sa_mask.into(),
            disposition,
            restorer,
        }
    }
}
