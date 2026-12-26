//! User-mode execution, memory access, signal frames, and syscall dispatch.

#[cfg(all(feature = "linux", any(not(axtest), test)))]
pub(crate) mod linux;
mod memory;
#[cfg(feature = "smp")]
pub use ax_runtime::start_secondary as start_runtime_secondary;
pub use ax_runtime::{
    RootPolicy,
    address_space::{InstalledAddressSpace, InstalledAddressSpaceMode},
    start as start_runtime,
    task::{
        sync::RawSpinLock,
        thread::{PreparedThread, StagedThread, TaskError, ThreadBuilder, ThreadHandle, ThreadId},
    },
    thread::{
        AddressSpaceCpuState, AddressSpaceSwitchProof, SchedulerAddressSpaceActivation,
        SchedulerAddressSpaceOwner, TaskAddressSpace, UserAddressSpaceOwner, UserContextOptions,
        UserExecutionContext, UserRegisterImage, builder as thread_builder, prepare_user_thread,
    },
};
pub use memory::{
    VmError, VmIo, VmMutPtr, VmPtr, VmResult, vm_load, vm_load_any, vm_load_until_nul,
    vm_read_slice, vm_write_slice,
};

#[cfg(feature = "native-abi")]
pub use crate::signal::arch::{
    NativeSignalFrame, SignalFpRestore, SignalFpState, signal_trampoline_address,
};
pub use crate::signal::{
    RestoredSignalFrame, SeccompSignal, SignalAction, SignalActionFlags, SignalDisposition,
    SignalError, SignalFrameBackend, SignalHandlerFrame, SignalInfo, SignalOSAction, SignalResult,
    SignalSet, SignalStack, Signo,
    api::{GroupExit, ProcessSignalManager, SignalActions, ThreadSignalManager},
};

/// Whether an interrupted syscall result may be restarted by `SA_RESTART`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyscallRestart {
    /// Apply the syscall-number policy when the result is `EINTR`.
    Allowed,
    /// Re-enter an interrupted operation, including when no handler remains.
    RestartableInterruption,
    /// Preserve `EINTR` even when the delivered signal requests a restart.
    Suppressed,
}

impl SyscallRestart {
    /// Returns whether an interrupted syscall may use the normal restart policy.
    pub const fn is_allowed(self) -> bool {
        !matches!(self, Self::Suppressed)
    }

    /// Returns whether the operation can restart without a user signal handler.
    pub const fn can_restart_without_handler(self) -> bool {
        matches!(self, Self::RestartableInterruption)
    }
}

/// Permission required for a user-memory operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UserMemoryAccess {
    /// Read user bytes.
    Read,
    /// Write user bytes.
    Write,
    /// Execute user instructions.
    Execute,
}

/// The current user syscall's register view and memory capability.
///
/// Register access uses word-sized ABI values. User pointers remain integer
/// addresses and can only be dereferenced through checked copy operations.
pub trait UserSyscallContext {
    /// Returns the system call number presented by user space.
    fn syscall_number(&self) -> usize;

    /// Returns one syscall argument, when the ABI defines that argument index.
    fn syscall_argument(&self, index: usize) -> Option<usize>;

    /// Returns the saved user instruction pointer.
    fn instruction_pointer(&self) -> usize;

    /// Returns the saved user stack pointer.
    fn stack_pointer(&self) -> usize;

    /// Sets the raw ABI word returned to user space by the syscall.
    fn set_syscall_result(&mut self, value: usize);

    /// Checks current permissions for the full user address range.
    ///
    /// This is a snapshot. The mapping can change before a later copy, which
    /// must validate the range again.
    fn user_memory_permits(&self, address: usize, len: usize, access: UserMemoryAccess) -> bool;

    /// Copies a complete user range into a kernel-owned buffer or returns an error.
    fn read_user_memory(&self, address: usize, destination: &mut [u8]) -> VmResult;

    /// Copies a kernel buffer into a user range or returns an error.
    ///
    /// A concurrent mapping change may cause a partial write before the error.
    fn write_user_memory(&mut self, address: usize, source: &[u8]) -> VmResult;
}

/// Dispatches a syscall for the current Starry user thread.
///
/// The hook runs after seccomp and syscall-entry tracing. It returns `None`
/// to delegate to the normal Linux syscall table, leaving the registers
/// unchanged in that case. A hook that handles an operation writes its result
/// to the saved registers and supplies the corresponding restart decision.
/// Process lifecycle, tracing, and signal delivery remain owned by Starry.
pub type SyscallHandler = fn(&mut dyn UserSyscallContext) -> Option<SyscallRestart>;
