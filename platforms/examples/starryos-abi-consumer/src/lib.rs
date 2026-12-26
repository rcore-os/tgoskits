#![no_std]

use starryos::user_abi::{
    SignalFrameBackend, SignalInfo, SignalOSAction, TaskError, ThreadSignalManager,
    UserExecutionContext, UserRegisterImage, VmIo,
};

mod syscall_example;
pub use starryos::platform;
#[cfg(feature = "starryos-app")]
pub use syscall_example::start;
pub use syscall_example::{ExampleContext, HANDLER, READ_ONE_BYTE, dispatch_example};

/// Enters the externally supplied user register image on a prepared task.
pub fn run_user_image<R: UserRegisterImage>(image: R) -> Result<R::Exit, TaskError> {
    let mut context = UserExecutionContext::bind(image)?;
    context.enter()
}

/// Delivers a pending signal through the externally supplied frame backend.
pub fn deliver_signal<B: SignalFrameBackend, I: VmIo>(
    signals: &ThreadSignalManager,
    backend: &B,
    memory: &mut I,
    registers: &mut B::Registers,
    capture_floating_point: impl FnMut() -> B::CapturedFp,
) -> Option<(SignalInfo, SignalOSAction)> {
    signals.check_signals_with_backend(
        backend,
        memory,
        registers,
        None,
        |_, _, _| {},
        capture_floating_point,
    )
}
