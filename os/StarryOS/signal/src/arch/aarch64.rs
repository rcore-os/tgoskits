use alloc::{vec, vec::Vec};
use core::mem::MaybeUninit;

use ax_cpu::{registers::FpState, user::UserContext};
use starry_vm::{VmError, VmIo};

use crate::{SignalResult, SignalSet, SignalStack};

core::arch::global_asm!(
    "
.section .text
.balign 4096
.global signal_trampoline
signal_trampoline:
    mov x8, #139
    svc #0

.fill 4096 - (. - signal_trampoline), 1, 0
"
);

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct MContextPadding([u8; 4096]);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MContext {
    fault_address: u64,
    regs: [u64; 31],
    sp: u64,
    pc: u64,
    pstate: u64,
    __reserved_align: [u8; 8],
    __reserved: MContextPadding,
}

// SAFETY: every byte is covered by integer arrays, including the explicit
// alignment gap before the 16-byte-aligned reserved area.
unsafe impl bytemuck::NoUninit for MContext {}

impl MContext {
    pub fn new(uctx: &UserContext) -> Self {
        Self {
            fault_address: 0,
            regs: uctx.x,
            sp: uctx.sp,
            pc: uctx.elr,
            pstate: uctx.spsr,
            __reserved_align: [0; 8],
            __reserved: MContextPadding([0; 4096]),
        }
    }

    pub fn restore(&self, uctx: &mut UserContext) {
        uctx.x = self.regs;
        uctx.sp = self.sp;
        uctx.elr = self.pc;
        uctx.spsr = self.pstate;
    }

    // The first word of `__reserved` records where the fpsimd payload was
    // written at delivery so sigreturn can find it again. Linux inlines an
    // `_aarch64_ctx` fpsimd record there instead; no Alpine/musl runtime
    // inspects this area, and our delivery/sigreturn pair is self-consistent.
    fn fpstate_ptr(&self) -> usize {
        let mut word = [0u8; 8];
        word.copy_from_slice(&self.__reserved.0[..8]);
        u64::from_ne_bytes(word) as usize
    }

    fn set_fpstate_ptr(&mut self, address: usize) {
        self.__reserved.0[..8].copy_from_slice(&(address as u64).to_ne_bytes());
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct UContext {
    pub flags: usize,
    pub link: usize,
    pub stack: SignalStack,
    pub sigmask: SignalSet,
    __unused: [u8; 1024 / 8 - size_of::<SignalSet>()],
    __mcontext_align: [u8; 8],
    pub mcontext: MContext,
}

// SAFETY: every field implements `NoUninit`; the explicit alignment field
// consumes the gap before `MContext`.
unsafe impl bytemuck::NoUninit for UContext {}

impl UContext {
    pub fn new(uctx: &UserContext, sigmask: SignalSet) -> Self {
        Self {
            flags: 0,
            link: 0,
            stack: SignalStack::default(),
            sigmask,
            __unused: [0; 1024 / 8 - size_of::<SignalSet>()],
            __mcontext_align: [0; 8],
            mcontext: MContext::new(uctx),
        }
    }

    /// Records the userspace address of the FP/SIMD payload for sigreturn.
    pub fn set_fpstate(&mut self, address: usize, _has_xstate: bool) {
        self.mcontext.set_fpstate_ptr(address);
    }

    /// Returns the userspace FP/SIMD payload address recorded at delivery.
    ///
    /// A zero address (fresh frame) requests the initial FP state on restore.
    pub fn fpstate(&self) -> usize {
        self.mcontext.fpstate_ptr()
    }
}

/// Payload size of the aarch64 fpsimd record: q0-q31 plus fpcr/fpsr.
const FPSTATE_BYTES: usize = 512 + 4 + 4;

/// Task-owned AArch64 FP/SIMD snapshot encoded into the signal frame.
pub struct SignalFpState {
    state: FpState,
}

impl SignalFpState {
    /// Wraps an FP/SIMD snapshot captured at the delivery boundary.
    pub fn new(state: FpState) -> Self {
        Self { state }
    }

    /// Returns the payload size reserved in the signal frame.
    pub fn frame_size(&self) -> usize {
        FPSTATE_BYTES
    }

    /// arm64 has no extended-state header equivalent to x86 XSAVE.
    pub fn has_xstate(&self) -> bool {
        false
    }

    /// Writes the raw fpsimd payload (q0-q31, fpcr, fpsr) to userspace.
    pub fn write<I: VmIo>(&self, vm: &mut I, address: usize) -> SignalResult<()> {
        if !address.is_multiple_of(16) {
            return Err(VmError::BadAddress.into());
        }
        let mut frame = [0u8; FPSTATE_BYTES];
        // SAFETY: `regs` is a plain integer array; only its 512 payload bytes
        // are copied, never the struct's trailing padding.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self.state.regs.as_ptr().cast::<u8>(),
                frame.as_mut_ptr(),
                512,
            );
        }
        frame[512..516].copy_from_slice(&self.state.fpcr.to_ne_bytes());
        frame[516..520].copy_from_slice(&self.state.fpsr.to_ne_bytes());
        vm.write(address, &frame)?;
        Ok(())
    }

    /// Decodes an aarch64 fpsimd payload from userspace.
    ///
    /// `None` represents a null-fpstate request to reset the task to the
    /// architecture initial FP state.
    pub fn restore<I: VmIo>(vm: &mut I, address: usize) -> SignalResult<Option<FpState>> {
        if address == 0 {
            return Ok(None);
        }
        if !address.is_multiple_of(16) {
            return Err(VmError::BadAddress.into());
        }
        let bytes = read_user_bytes(vm, address, FPSTATE_BYTES)?;
        let mut state = FpState::default();
        // SAFETY: `regs` is a plain integer array; exactly its 512 payload
        // bytes are overwritten, never the struct's trailing padding.
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                state.regs.as_mut_ptr().cast::<u8>(),
                512,
            );
        }
        state.fpcr = u32::from_ne_bytes(
            bytes[512..516]
                .try_into()
                .expect("fpsimd payload has a fixed fpcr width"),
        );
        state.fpsr = u32::from_ne_bytes(
            bytes[516..520]
                .try_into()
                .expect("fpsimd payload has a fixed fpsr width"),
        );
        Ok(Some(state))
    }
}

impl Default for SignalFpState {
    /// Constructs an initial payload without reading the current CPU.
    /// Live task delivery uses `new` with the boundary-captured state.
    fn default() -> Self {
        Self {
            state: FpState::default(),
        }
    }
}

/// Decoded aarch64 signal FP/SIMD state; `None` requests the initial state.
pub type SignalFpRestore = Option<FpState>;

fn read_user_bytes<I: VmIo>(vm: &mut I, address: usize, size: usize) -> SignalResult<Vec<u8>> {
    address.checked_add(size).ok_or(VmError::BadAddress)?;
    let mut bytes = vec![0; size];
    // SAFETY: the `u8` buffer is already initialized. Exposing it as
    // `MaybeUninit<u8>` only permits `VmIo::read` to overwrite those bytes.
    let destination = unsafe {
        core::slice::from_raw_parts_mut(bytes.as_mut_ptr().cast::<MaybeUninit<u8>>(), bytes.len())
    };
    vm.read(address, destination)?;
    Ok(bytes)
}

const _: () = {
    assert!(core::mem::offset_of!(MContext, __reserved) == 288);
    assert!(size_of::<MContext>() == 4384);
    assert!(core::mem::offset_of!(UContext, mcontext) == 176);
    assert!(size_of::<UContext>() == 4560);
};
