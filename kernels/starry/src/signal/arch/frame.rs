//! Native Linux user signal frames.

use core::{
    alloc::Layout,
    mem::{offset_of, size_of},
};

use ax_cpu::user::UserContext;

use super::{SignalFpRestore, SignalFpState, UContext};
use crate::{
    signal::{
        RestoredSignalFrame, SignalError, SignalFrameBackend, SignalHandlerFrame, SignalInfo,
        SignalResult,
    },
    user_abi::{VmError, VmIo, VmMutPtr, VmPtr},
};

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct SignalFrame {
    ucontext: UContext,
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
    assert!(offset_of!(SignalFrame, ucontext) == 0);
    assert!(offset_of!(SignalFrame, siginfo) == size_of::<UContext>());
    assert!(offset_of!(SignalFrame, uctx) == size_of::<UContext>() + size_of::<SignalInfo>());
    assert!(
        offset_of!(SignalFrame, used_sigaltstack)
            == size_of::<UContext>() + size_of::<SignalInfo>() + size_of::<UserContext>()
    );
    assert!(size_of::<SignalFrame>() == offset_of!(SignalFrame, used_sigaltstack) + 16);
};

/// Signal frame provider for the built-in Linux architectures.
pub struct NativeSignalFrame;

impl SignalFrameBackend for NativeSignalFrame {
    type CapturedFp = SignalFpState;
    type Registers = UserContext;
    type RestoredFp = SignalFpRestore;

    fn stack_pointer(&self, registers: &UserContext) -> usize {
        registers.sp()
    }

    fn install<I: VmIo>(
        &self,
        vm: &mut I,
        uctx: &mut UserContext,
        frame: SignalHandlerFrame,
        fpstate: SignalFpState,
    ) -> SignalResult<()> {
        let layout = Layout::new::<SignalFrame>();
        let sp = frame.stack_pointer;
        #[cfg(target_arch = "x86_64")]
        let (aligned_sp, fpstate_address, fpstate) = {
            // Linux preserves the interrupted x86-64 red zone before placing
            // the 64-byte-aligned variable-sized FPU frame and rt_sigframe.
            let Some(fpstate_address) = sp
                .checked_sub(128)
                .and_then(|sp| sp.checked_sub(fpstate.frame_size()))
                .map(|sp| sp & !(64 - 1))
            else {
                return Err(VmError::BadAddress.into());
            };
            let Some(frame_address) = fpstate_address.checked_sub(layout.size()) else {
                return Err(VmError::BadAddress.into());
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
                return Err(VmError::BadAddress.into());
            };
            frame_address & !(layout.align() - 1)
        };

        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        let mut ucontext = UContext::new(uctx, frame.restore_blocked);
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let ucontext = UContext::new(uctx, frame.restore_blocked);
        #[cfg(target_arch = "x86_64")]
        {
            ucontext.set_fpstate(fpstate_address, fpstate.has_xstate());
            fpstate.write(vm, fpstate_address)?;
        }
        #[cfg(target_arch = "aarch64")]
        ucontext.set_fpstate(&fpstate);
        (aligned_sp as *mut SignalFrame).vm_write(
            vm,
            SignalFrame {
                ucontext,
                siginfo: frame.info,
                uctx: *uctx,
                used_sigaltstack: u8::from(frame.uses_alternate_stack),
                _padding: [0; 15],
            },
        )?;

        #[cfg(target_arch = "x86_64")]
        let handler_sp = {
            let handler_sp = aligned_sp
                .checked_sub(size_of::<usize>())
                .ok_or(VmError::BadAddress)?;
            (handler_sp as *mut usize).vm_write(vm, frame.restorer)?;
            handler_sp
        };
        #[cfg(not(target_arch = "x86_64"))]
        let handler_sp = aligned_sp;

        uctx.set_ip(frame.handler);
        uctx.set_sp(handler_sp);
        uctx.set_arg0(frame.info.signo() as _);
        uctx.set_arg1(aligned_sp + offset_of!(SignalFrame, siginfo));
        uctx.set_arg2(aligned_sp + offset_of!(SignalFrame, ucontext));

        #[cfg(not(target_arch = "x86_64"))]
        uctx.set_ra(frame.restorer);
        Ok(())
    }

    fn restore<I: VmIo>(
        &self,
        vm: &mut I,
        uctx: &mut UserContext,
    ) -> SignalResult<RestoredSignalFrame<Self::RestoredFp>> {
        let frame_ptr = uctx.sp() as *const SignalFrame;
        // copy the saved frame back from uspace
        let frame: SignalFrame = unsafe { frame_ptr.vm_read_uninit(vm)?.assume_init() };

        #[cfg(target_arch = "x86_64")]
        let restored_fpstate =
            crate::signal::arch::SignalFpState::restore(vm, frame.ucontext.fpstate())?;
        #[cfg(target_arch = "aarch64")]
        let restored_fpstate = frame.ucontext.fpstate()?;

        // RISC-V mcontext restores every user-visible register. Preserve the
        // live kernel-owned sstatus instead of copying it from the user stack.
        #[cfg(target_arch = "riscv64")]
        let mut restored = *uctx;
        #[cfg(not(target_arch = "riscv64"))]
        let mut restored = frame.uctx;
        #[cfg(target_arch = "loongarch64")]
        if !restored.has_interruptible_user_return_mode() {
            return Err(SignalError::InvalidFrame {
                saved_sp: restored.sp(),
            });
        }
        #[cfg(target_arch = "aarch64")]
        frame.ucontext.mcontext.restore(&mut restored)?;
        #[cfg(not(target_arch = "aarch64"))]
        frame.ucontext.mcontext.restore(&mut restored);
        if !restored.has_interruptible_user_return_mode() {
            return Err(SignalError::InvalidFrame {
                saved_sp: restored.sp(),
            });
        }
        *uctx = restored;

        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let restored_fpstate = ();
        Ok(RestoredSignalFrame {
            blocked: frame.ucontext.sigmask,
            used_alternate_stack: frame.used_sigaltstack != 0,
            floating_point: restored_fpstate,
        })
    }
}
