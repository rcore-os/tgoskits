use core::mem::{align_of, offset_of, size_of};

use ax_cpu::{registers::FpState, user::UserContext};

use crate::{SignalError, SignalResult, SignalSet, SignalStack};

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

    // The Linux arm64 `_aarch64_ctx` / `fpsimd_context` records are encoded
    // in place at the start of `__reserved`, matching the kernel UABI so
    // SA_SIGINFO handlers and context inspection see the standard layout.
    fn encode_fpsimd(&mut self, state: &FpState) {
        let buf = &mut self.__reserved.0[..FPSIMD_RECORD_AREA];
        buf.fill(0);
        buf[0..4].copy_from_slice(&FPSIMD_MAGIC.to_ne_bytes());
        buf[4..8].copy_from_slice(&FPSIMD_SIZE.to_ne_bytes());
        buf[8..12].copy_from_slice(&state.fpsr.to_ne_bytes());
        buf[12..16].copy_from_slice(&state.fpcr.to_ne_bytes());
        for (index, reg) in state.regs.iter().enumerate() {
            let start = FPSIMD_VREGS_OFFSET + index * size_of::<u128>();
            buf[start..start + size_of::<u128>()].copy_from_slice(&reg.to_ne_bytes());
        }
        // Terminating empty record (magic = 0, size = 0) follows the payload
        // at the already 16-byte-aligned offset `FPSIMD_SIZE`.
        buf[FPSIMD_SIZE as usize..FPSIMD_SIZE as usize + 8]
            .copy_from_slice(&[0u32.to_ne_bytes(), 0u32.to_ne_bytes()].concat());
    }

    fn parse_fpsimd(&self) -> SignalResult<FpState> {
        let buf = &self.__reserved.0;
        let mut offset = 0usize;
        let mut found: Option<FpState> = None;
        loop {
            let header_end = offset
                .checked_add(FPSIMD_CTX_BYTES)
                .filter(|&end| end <= buf.len())
                .ok_or(SignalError::BadFrame)?;
            if !offset.is_multiple_of(16) {
                return Err(SignalError::BadFrame);
            }
            let magic = u32::from_ne_bytes(
                buf[offset..offset + core::mem::size_of::<u32>()]
                    .try_into()
                    .expect("checked header bounds"),
            );
            let size = u32::from_ne_bytes(
                buf[offset + core::mem::size_of::<u32>()..header_end]
                    .try_into()
                    .expect("checked header bounds"),
            );
            if magic == 0 && size == 0 {
                // Terminating record: a FPSIMD-capable frame must have carried
                // exactly one FPSIMD record before it.
                return found.ok_or(SignalError::BadFrame);
            }
            if magic != FPSIMD_MAGIC || size != FPSIMD_SIZE || found.is_some() {
                // Only the FPSIMD record is supported here; anything else
                // (SVE/SME/extra context, bad size, duplicates) is rejected
                // rather than misread as valid state.
                return Err(SignalError::BadFrame);
            }
            let record_end = offset
                .checked_add(size as usize)
                .filter(|&end| end <= buf.len())
                .ok_or(SignalError::BadFrame)?;
            let mut state = FpState::default();
            state.fpsr = u32::from_ne_bytes(
                buf[offset + FPSIMD_FPSR_OFFSET..offset + FPSIMD_FPCR_OFFSET]
                    .try_into()
                    .expect("checked record bounds"),
            );
            state.fpcr = u32::from_ne_bytes(
                buf[offset + FPSIMD_FPCR_OFFSET..offset + FPSIMD_VREGS_OFFSET]
                    .try_into()
                    .expect("checked record bounds"),
            );
            for (index, reg) in state.regs.iter_mut().enumerate() {
                let start = offset + FPSIMD_VREGS_OFFSET + index * size_of::<u128>();
                *reg = u128::from_ne_bytes(
                    buf[start..start + size_of::<u128>()]
                        .try_into()
                        .expect("checked record bounds"),
                );
            }
            found = Some(state);
            offset = record_end.next_multiple_of(16);
        }
    }
}

/// Linux arm64 `_aarch64_ctx` header preceding each extended record.
#[repr(C)]
#[derive(Clone, Copy)]
struct Aarch64Ctx {
    magic: u32,
    size: u32,
}

/// Linux arm64 `struct fpsimd_context` as laid out in `sigcontext.__reserved`.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct FpsimdContext {
    head: Aarch64Ctx,
    fpsr: u32,
    fpcr: u32,
    vregs: [u128; 32],
}

/// Linux arm64 `FPSIMD_MAGIC`.
const FPSIMD_MAGIC: u32 = 0x4650_8001;
/// Size of an `_aarch64_ctx` header.
const FPSIMD_CTX_BYTES: usize = size_of::<Aarch64Ctx>();
/// Offset of `fpsr` inside the FPSIMD record.
const FPSIMD_FPSR_OFFSET: usize = offset_of!(FpsimdContext, fpsr);
/// Offset of `fpcr` inside the FPSIMD record.
const FPSIMD_FPCR_OFFSET: usize = offset_of!(FpsimdContext, fpcr);
/// Offset of `vregs` inside the FPSIMD record.
const FPSIMD_VREGS_OFFSET: usize = offset_of!(FpsimdContext, vregs);
/// Linux arm64 `sizeof(struct fpsimd_context)`.
const FPSIMD_SIZE: u32 = size_of::<FpsimdContext>() as u32;
/// Bytes of `__reserved` used by the FPSIMD record plus its terminator,
/// keeping the next record offset 16-byte aligned.
const FPSIMD_RECORD_AREA: usize = size_of::<FpsimdContext>().next_multiple_of(16) + 16;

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

    /// Encodes the captured FP/SIMD state as the Linux FPSIMD record in place.
    pub fn encode_fpsimd(&mut self, state: &FpState) {
        self.mcontext.encode_fpsimd(state);
    }

    /// Parses and validates the FPSIMD record written at signal delivery.
    pub fn parse_fpsimd(&self) -> SignalResult<FpState> {
        self.mcontext.parse_fpsimd()
    }
}

/// Owned FP/SIMD snapshot captured at signal delivery.
///
/// The snapshot is encoded as the standard Linux arm64 FPSIMD record when the
/// signal frame is built; `sigreturn` parses it back from the frame.
pub struct SignalFpState {
    state: FpState,
}

impl SignalFpState {
    /// Wraps an FP/SIMD snapshot captured at the delivery boundary.
    pub fn new(state: FpState) -> Self {
        Self { state }
    }

    /// Writes the Linux FPSIMD record into the frame's `mcontext.__reserved`.
    pub fn encode_into(&self, ucontext: &mut UContext) {
        ucontext.encode_fpsimd(&self.state);
    }
}

impl Default for SignalFpState {
    /// Constructs an initial snapshot without reading the current CPU.
    /// Live task delivery uses `new` with the boundary-captured state.
    fn default() -> Self {
        Self {
            state: FpState::default(),
        }
    }
}

/// Owned FP/SIMD state decoded from a validated signal frame.
pub type SignalFpRestore = FpState;

const _: () = {
    assert!(size_of::<Aarch64Ctx>() == FPSIMD_CTX_BYTES);
    assert!(size_of::<FpsimdContext>() == 528);
    assert!(align_of::<FpsimdContext>() == 16);
    assert!(offset_of!(FpsimdContext, head) == 0);
    assert!(FPSIMD_FPSR_OFFSET == 8);
    assert!(FPSIMD_FPCR_OFFSET == 12);
    assert!(FPSIMD_VREGS_OFFSET == 16);
    assert!(FPSIMD_SIZE == 528);
    assert!(core::mem::offset_of!(MContext, __reserved) == 288);
    assert!(size_of::<MContext>() == 4384);
    assert!(core::mem::offset_of!(UContext, mcontext) == 176);
    assert!(size_of::<UContext>() == 4560);
};
