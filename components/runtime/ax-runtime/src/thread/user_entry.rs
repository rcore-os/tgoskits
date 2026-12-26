//! Safe, task-bound user execution boundary.

use core::{
    marker::PhantomData,
    ops::{Deref, DerefMut},
};

use ax_task::{runtime::RuntimeStatus, thread::TaskError};

use super::{
    context::{RuntimeUserBinding, bind_current_user_context},
    runtime_status_error, with_current_cpu_pin,
};

/// Architecture-owned register image that can resume user execution.
///
/// # Safety
/// A successful return to user mode must install the image at user privilege,
/// use the scheduler-owned address space, and preserve safe interrupt delivery.
/// A trap must regain the same kernel continuation with the runtime's invariants
/// intact. The implementation must reject any image that cannot do so safely.
pub unsafe trait UserRegisterImage {
    /// Trap result supplied by the selected architecture or user ABI.
    type Exit;

    /// Checks that the image can enter user mode without blocking interrupts.
    fn can_enter_user(&self) -> bool;

    /// Resumes the saved register image and returns upon the next user trap.
    ///
    /// # Safety
    /// The caller must own the current scheduler context and its active user
    /// address space. Local interrupts must remain disabled between validation
    /// and the user return instruction.
    unsafe fn enter_user(&mut self) -> Self::Exit;
}

/// A user register image bound to the scheduler execution context that owns it.
///
/// The wrapper is deliberately neither `Send` nor `Sync`: a saved register
/// image may move only through the scheduler's architecture context, while the
/// live execution capability stays in the current task.
///
/// ```compile_fail
/// fn require_send<T: Send>(_: T) {}
/// fn check<R: Send>(context: ax_runtime::thread::UserExecutionContext<R>) {
///     require_send(context);
/// }
/// ```
pub struct UserExecutionContext<R> {
    registers: R,
    binding: RuntimeUserBinding,
    _not_send_or_sync: PhantomData<*mut ()>,
}

impl<R: UserRegisterImage> UserExecutionContext<R> {
    /// Binds a saved user register image to the current scheduler context.
    ///
    /// # Errors
    ///
    /// Returns [`TaskError::UnsafeContext`] before switch-tail completion or
    /// while an IRQ/preemption scope is active, and a runtime error when the
    /// current task does not own a published user address space.
    pub fn bind(registers: R) -> Result<Self, TaskError> {
        if crate::guard::validate_schedule_context(
            ax_task::runtime::switch::RuntimeScheduleOrigin::Preempt,
        ) != RuntimeStatus::Success
        {
            return Err(TaskError::UnsafeContext);
        }

        let irq = crate::task::sync::IrqSaveGuard::new();
        let selected_address_space = ax_task::runtime::resource::current_address_space_handle()?;
        let binding = unsafe {
            // SAFETY: `irq` prevents migration and owns the current CPU for
            // both the runtime-context and active-mm observations.
            with_current_cpu_pin(|pin| {
                let binding = bind_current_user_context(pin)?;
                super::address_space::validate_current_user_address_space(
                    pin,
                    selected_address_space,
                )?;
                Ok::<_, RuntimeStatus>(binding)
            })
        }
        .map_err(runtime_status_error)?;
        drop(irq);

        Ok(Self {
            registers,
            binding,
            _not_send_or_sync: PhantomData,
        })
    }

    /// Drains scheduler work, validates the current task/mm/root transaction,
    /// and enters userspace without an intervening safe-code window.
    ///
    /// This method returns after a syscall, exception, page fault, or hardware
    /// interrupt restores the kernel continuation.
    pub fn enter(&mut self) -> Result<R::Exit, TaskError> {
        if !self.registers.can_enter_user() {
            return Err(TaskError::UnsafeContext);
        }
        crate::guard::prepare_user_return()?;
        self.binding.prepare_user_fp_return();
        Ok(PreparedUserEntry {
            registers: &mut self.registers,
            _not_send_or_sync: PhantomData,
        }
        .enter())
    }

    /// Refreshes the bound address-space generation after an `execve`-style
    /// syscall replaced the current task's logical `mm`.
    #[doc(hidden)]
    pub fn refresh_address_space(&mut self) -> Result<(), TaskError> {
        let _irq = crate::task::sync::IrqSaveGuard::new();
        let selected_address_space = ax_task::runtime::resource::current_address_space_handle()?;
        unsafe {
            // SAFETY: `irq` prevents migration while the scheduler-selected
            // address space and active hardware root are sampled together.
            with_current_cpu_pin(|pin| {
                super::address_space::validate_current_user_address_space(
                    pin,
                    selected_address_space,
                )
            })
        }
        .map_err(runtime_status_error)
    }
}

impl<R> Deref for UserExecutionContext<R> {
    type Target = R;

    fn deref(&self) -> &Self::Target {
        &self.registers
    }
}

impl<R> DerefMut for UserExecutionContext<R> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.registers
    }
}

/// One non-replayable borrow spanning final validation and raw user entry.
#[must_use = "prepared user entry must be consumed immediately"]
struct PreparedUserEntry<'entry, R> {
    registers: &'entry mut R,
    _not_send_or_sync: PhantomData<*mut ()>,
}

impl<R: UserRegisterImage> PreparedUserEntry<'_, R> {
    fn enter(self) -> R::Exit {
        // SAFETY: construction is private and immediately follows the complete
        // runtime validation while local IRQs remain disabled. Consuming self
        // prevents replay or code insertion through a public guard API.
        unsafe { self.registers.enter_user() }
    }
}

#[cfg(feature = "native-uspace")]
// SAFETY: the official register image validates the saved user-return mode;
// its architecture trap entry restores the scheduler's kernel continuation.
unsafe impl UserRegisterImage for axplat_arch::user::UserContext {
    type Exit = axplat_arch::user::ReturnReason;

    fn can_enter_user(&self) -> bool {
        self.has_interruptible_user_return_mode()
    }

    unsafe fn enter_user(&mut self) -> Self::Exit {
        // SAFETY: the UserRegisterImage contract provides the verified active
        // address space, a pinned scheduler owner, and masked local IRQs.
        unsafe { self.run_unchecked() }
    }
}
