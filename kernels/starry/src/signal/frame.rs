//! Signal delivery boundary for architecture-defined user register images.

use crate::{
    signal::{SignalInfo, SignalResult, SignalSet},
    user_abi::VmIo,
};

/// Values needed to construct an architecture's signal frame.
pub struct SignalHandlerFrame {
    /// User instruction address of the signal handler.
    pub handler: usize,
    /// User instruction address of the signal-return trampoline.
    pub restorer: usize,
    /// Stack pointer at which the frame may be allocated downwards.
    pub stack_pointer: usize,
    /// Signal and cause supplied to the handler.
    pub info: SignalInfo,
    /// Thread signal mask to restore during signal return.
    pub restore_blocked: SignalSet,
    /// Whether this delivery enters or remains on the alternate signal stack.
    pub uses_alternate_stack: bool,
}

/// Scheduler-owned state recovered from a validated frame.
pub struct RestoredSignalFrame<FpState> {
    /// Thread signal mask selected by the return frame.
    pub blocked: SignalSet,
    /// Whether this signal return leaves one alternate stack frame.
    pub used_alternate_stack: bool,
    /// Floating-point state to restore through the owner runtime.
    pub floating_point: FpState,
}

/// Encodes and restores signal frames for an architecture-defined register image.
pub trait SignalFrameBackend {
    /// User register image accepted by the backend.
    type Registers;
    /// Floating-point state captured by the runtime before delivery.
    type CapturedFp;
    /// Validated floating-point state returned to the runtime.
    type RestoredFp;

    /// Reads the interrupted user stack pointer.
    fn stack_pointer(&self, registers: &Self::Registers) -> usize;

    /// Installs the frame and prepares the transition to the user signal handler.
    ///
    /// On error, the interrupted register image must remain unchanged.
    fn install<I: VmIo>(
        &self,
        memory: &mut I,
        registers: &mut Self::Registers,
        frame: SignalHandlerFrame,
        floating_point: Self::CapturedFp,
    ) -> SignalResult<()>;

    /// Restores a validated user register image and returns the frame's state.
    ///
    /// The backend must preserve kernel-owned bits and reject invalid user
    /// return modes before replacing the interrupted register image.
    fn restore<I: VmIo>(
        &self,
        memory: &mut I,
        registers: &mut Self::Registers,
    ) -> SignalResult<RestoredSignalFrame<Self::RestoredFp>>;
}
