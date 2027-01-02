use alloc::{sync::Arc, vec, vec::Vec};
use core::mem::{MaybeUninit, size_of};
#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
use core::slice;

#[cfg(target_arch = "x86_64")]
use ax_memory_addr::PAGE_SIZE_4K;
use ax_memory_addr::{MemoryAddr, VirtAddr};
use ax_mm::paging::MappingFlags;

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
use crate::task::{
    PtraceSinglestepBreakpoint, PtraceSinglestepMappingId, PtraceSinglestepState, PtraceXolPage,
    PtraceXolStep,
};
use crate::task::PtraceStopFpData;
use crate::{
    Errno, StarryError, StarryResult,
    mm::{AddrSpace, IoVec, VmMutPtr, VmPtr, vm_read_slice, vm_write_slice},
    signal::{SignalInfo, Signo},
    task::{
        PidIdentity, PidNumber, PidSnapshot, ProcessData, PtraceAccessMode, Tgid, TgidNumber,
        TidNumber, UserTaskRef, get_process_data_by_number, get_user_task_by_number,
        ptrace_may_access, send_signal_to_process_data,
    },
};

const PTRACE_TRACEME: u32 = 0;
const PTRACE_PEEKTEXT: u32 = 1;
const PTRACE_PEEKDATA: u32 = 2;
const PTRACE_POKETEXT: u32 = 4;
const PTRACE_POKEDATA: u32 = 5;
const PTRACE_CONT: u32 = 7;
const PTRACE_KILL: u32 = 8;
const PTRACE_SINGLESTEP: u32 = 9;
const PTRACE_PEEKUSER: u32 = 3;
const PTRACE_POKEUSER: u32 = 6;
const PTRACE_GETREGS: u32 = 12;
const PTRACE_SETREGS: u32 = 13;
const PTRACE_GETFPREGS: u32 = 14;
const PTRACE_SETFPREGS: u32 = 15;
const PTRACE_GETFPXREGS: u32 = 18;
const PTRACE_SETFPXREGS: u32 = 19;
const PTRACE_ATTACH: u32 = 16;
const PTRACE_DETACH: u32 = 17;
const PTRACE_SYSCALL: u32 = 24;
const PTRACE_SETOPTIONS: u32 = 0x4200;
const PTRACE_GETEVENTMSG: u32 = 0x4201;
const PTRACE_GETSIGINFO: u32 = 0x4202;
const PTRACE_SETSIGINFO: u32 = 0x4203;
const PTRACE_GETREGSET: u32 = 0x4204;
const PTRACE_SETREGSET: u32 = 0x4205;
const PTRACE_SEIZE: u32 = 0x4206;
const PTRACE_INTERRUPT: u32 = 0x4207;

const NT_PRSTATUS: usize = 1;
#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64"
))]
const NT_FPREGSET: usize = 2;
#[cfg(target_arch = "x86_64")]
const NT_FPREGSET: usize = 2;
#[cfg(target_arch = "x86_64")]
const NT_X86_XSTATE: usize = 0x202;

const PTRACE_O_TRACESYSGOOD: usize = 1;
pub(crate) const PTRACE_O_TRACEFORK: usize = 1 << 1;
pub(crate) const PTRACE_O_TRACEVFORK: usize = 1 << 2;
pub(crate) const PTRACE_O_TRACECLONE: usize = 1 << 3;
const PTRACE_O_TRACEEXEC: usize = 1 << 4;
const PTRACE_O_TRACEVFORKDONE: usize = 1 << 5;
const PTRACE_O_TRACEEXIT: usize = 1 << 6;

pub const PTRACE_EVENT_FORK: u32 = 1;
pub const PTRACE_EVENT_VFORK: u32 = 2;
pub const PTRACE_EVENT_CLONE: u32 = 3;
const PTRACE_EVENT_EXEC: u32 = 4;
pub const PTRACE_EVENT_VFORK_DONE: u32 = 5;
const PTRACE_EVENT_EXIT: u32 = 6;
pub(crate) const PTRACE_EVENT_STOP: u32 = 128;

const PTRACE_OPTION_MASK: usize = PTRACE_O_TRACESYSGOOD
    | PTRACE_O_TRACEFORK
    | PTRACE_O_TRACEVFORK
    | PTRACE_O_TRACECLONE
    | PTRACE_O_TRACEEXEC
    | PTRACE_O_TRACEVFORKDONE
    | PTRACE_O_TRACEEXIT;

#[cfg(target_arch = "riscv64")]
const EBREAK_INSN: u16 = 0x9002;
#[cfg(target_arch = "riscv64")]
const EBREAK32_INSN: u32 = 0x0010_0073;
#[cfg(target_arch = "loongarch64")]
const LOONGARCH_BREAK_INSN: u32 = 0x002a0000;

#[cfg(target_arch = "riscv64")]
pub(crate) const SINGLESTEP_BREAKPOINT_INSN: usize = EBREAK_INSN as usize;
#[cfg(target_arch = "riscv64")]
pub(crate) const SINGLESTEP_BREAKPOINT_LEN: usize = size_of::<u16>();

#[cfg(target_arch = "loongarch64")]
pub(crate) const SINGLESTEP_BREAKPOINT_INSN: usize = LOONGARCH_BREAK_INSN as usize;
#[cfg(target_arch = "loongarch64")]
pub(crate) const SINGLESTEP_BREAKPOINT_LEN: usize = size_of::<u32>();

#[cfg(target_arch = "riscv64")]
type ArchUserRegs = RiscvUserRegs;
#[cfg(target_arch = "aarch64")]
type ArchUserRegs = Aarch64UserRegs;
#[cfg(target_arch = "loongarch64")]
type ArchUserRegs = LoongarchUserRegs;
#[cfg(target_arch = "x86_64")]
type ArchUserRegs = X8664UserRegs;
#[cfg(target_arch = "riscv64")]
type ArchFpRegs = RiscvFpRegs;
#[cfg(target_arch = "aarch64")]
type ArchFpRegs = Aarch64FpRegs;
#[cfg(target_arch = "loongarch64")]
type ArchFpRegs = LoongarchFpRegs;
#[cfg(target_arch = "x86_64")]
type ArchFpRegs = X8664FpRegs;

#[cfg(target_arch = "riscv64")]
#[repr(C)]
#[derive(Clone, Copy)]
struct RiscvUserRegs {
    pc: usize,
    ra: usize,
    sp: usize,
    gp: usize,
    tp: usize,
    t0: usize,
    t1: usize,
    t2: usize,
    s0: usize,
    s1: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
    a7: usize,
    s2: usize,
    s3: usize,
    s4: usize,
    s5: usize,
    s6: usize,
    s7: usize,
    s8: usize,
    s9: usize,
    s10: usize,
    s11: usize,
    t3: usize,
    t4: usize,
    t5: usize,
    t6: usize,
}

#[cfg(target_arch = "riscv64")]
#[repr(C)]
#[derive(Clone, Copy)]
struct RiscvFpRegs {
    f: [u64; 32],
    fcsr: usize,
}

#[cfg(target_arch = "aarch64")]
#[repr(C)]
#[derive(Clone, Copy)]
struct Aarch64FpRegs {
    vregs: [u128; 32],
    fpsr: u32,
    fpcr: u32,
    __reserved: [u32; 2],
}

#[cfg(target_arch = "aarch64")]
#[repr(C)]
#[derive(Clone, Copy)]
struct Aarch64UserRegs {
    regs: [u64; 31],
    sp: u64,
    pc: u64,
    pstate: u64,
}

#[cfg(target_arch = "loongarch64")]
#[repr(C)]
#[derive(Clone, Copy)]
struct LoongarchUserRegs {
    regs: [u64; 32],
    orig_a0: u64,
    csr_era: u64,
    csr_badv: u64,
    reserved: [u64; 10],
}

#[cfg(target_arch = "loongarch64")]
#[repr(C)]
#[derive(Clone, Copy)]
struct LoongarchFpRegs {
    fpr: [u64; 32],
    fcc: u64,
    fcsr: u32,
}

/// Linux `user_regs_struct` for x86_64 (`arch/x86/include/uapi/asm/user.h`).
#[cfg(target_arch = "x86_64")]
#[repr(C)]
#[derive(Clone, Copy)]
struct X8664UserRegs {
    r15: u64,
    r14: u64,
    r13: u64,
    r12: u64,
    rbp: u64,
    rbx: u64,
    r11: u64,
    r10: u64,
    r9: u64,
    r8: u64,
    rax: u64,
    rcx: u64,
    rdx: u64,
    rsi: u64,
    rdi: u64,
    orig_rax: u64,
    rip: u64,
    cs: u64,
    eflags: u64,
    rsp: u64,
    ss: u64,
    fs_base: u64,
    gs_base: u64,
    ds: u64,
    es: u64,
    fs: u64,
    gs: u64,
}

#[cfg(target_arch = "x86_64")]
#[repr(transparent)]
#[derive(Clone, Copy)]
struct X8664FpRegs(ax_cpu::registers::FxsaveArea);

#[derive(Clone, Copy)]
struct PtraceTarget(PidNumber);

impl TryFrom<usize> for PtraceTarget {
    type Error = StarryError;

    fn try_from(pid: usize) -> Result<Self, Self::Error> {
        let pid = u32::try_from(pid).map_err(|_| StarryError::from(Errno::ESRCH))?;
        Ok(Self(
            PidNumber::try_from(pid).map_err(|_| StarryError::from(Errno::ESRCH))?,
        ))
    }
}

impl PtraceTarget {
    const fn number(self) -> PidNumber {
        self.0
    }
}

#[derive(Clone, Copy)]
struct ProcessVmTarget(TidNumber);

impl TryFrom<usize> for ProcessVmTarget {
    type Error = StarryError;

    fn try_from(pid: usize) -> Result<Self, Self::Error> {
        let pid = u32::try_from(pid).map_err(|_| StarryError::from(Errno::ESRCH))?;
        Ok(Self(
            TidNumber::try_from(pid).map_err(|_| StarryError::from(Errno::ESRCH))?,
        ))
    }
}

pub fn sys_ptrace(
    current: &UserTaskRef,
    request: isize,
    pid: usize,
    addr: usize,
    data: usize,
) -> StarryResult<isize> {
    info!("sys_ptrace <= request: {request}, pid: {pid}, addr: {addr:#x}, data: {data:#x}");

    let request = u32::try_from(request).map_err(|_| StarryError::from(Errno::EIO))?;
    if !cfg!(all(
        feature = "ptrace-registers",
        any(
            target_arch = "aarch64",
            target_arch = "loongarch64",
            target_arch = "riscv64",
            target_arch = "x86_64"
        )
    )) && matches!(
        request,
        PTRACE_SINGLESTEP
            | PTRACE_PEEKUSER
            | PTRACE_POKEUSER
            | PTRACE_GETREGS
            | PTRACE_SETREGS
            | PTRACE_GETFPREGS
            | PTRACE_SETFPREGS
            | PTRACE_GETFPXREGS
            | PTRACE_SETFPXREGS
            | PTRACE_GETREGSET
            | PTRACE_SETREGSET
    ) {
        return Err(StarryError::OperationNotSupported);
    }
    let target = || PtraceTarget::try_from(pid);
    match request {
        PTRACE_TRACEME => ptrace_traceme(current),
        PTRACE_PEEKTEXT | PTRACE_PEEKDATA => ptrace_peekdata(current, target()?, addr, data),
        PTRACE_POKETEXT | PTRACE_POKEDATA => ptrace_pokedata(current, target()?, addr, data),
        PTRACE_CONT => ptrace_cont(current, target()?, data),
        PTRACE_KILL => ptrace_kill(current, target()?),
        PTRACE_SINGLESTEP => ptrace_singlestep(current, target()?, data),
        PTRACE_GETREGS => ptrace_getregs(current, target()?, data),
        PTRACE_SETREGS => ptrace_setregs(current, target()?, data),
        PTRACE_GETFPREGS => ptrace_getfpregs(current, target()?, data),
        PTRACE_SETFPREGS => ptrace_setfpregs(current, target()?, data),
        PTRACE_GETFPXREGS => ptrace_getfpregs(current, target()?, data),
        PTRACE_SETFPXREGS => ptrace_setfpregs(current, target()?, data),
        PTRACE_PEEKUSER => ptrace_peekuser(current, target()?, addr, data),
        PTRACE_POKEUSER => ptrace_pokeuser(current, target()?, addr, data),
        PTRACE_ATTACH => ptrace_attach(current, target()?),
        PTRACE_DETACH => ptrace_detach(current, target()?, data),
        PTRACE_SYSCALL => ptrace_syscall(current, target()?, data),
        PTRACE_SETOPTIONS => ptrace_setoptions(current, target()?, data),
        PTRACE_GETEVENTMSG => ptrace_geteventmsg(current, target()?, data),
        PTRACE_GETSIGINFO => ptrace_getsiginfo(current, target()?, data),
        PTRACE_SETSIGINFO => ptrace_setsiginfo(current, target()?, data),
        PTRACE_GETREGSET => ptrace_getregset(current, target()?, addr, data),
        PTRACE_SETREGSET => ptrace_setregset(current, target()?, addr, data),
        PTRACE_SEIZE => ptrace_seize(current, target()?, addr, data),
        PTRACE_INTERRUPT => ptrace_interrupt(current, target()?),
        _ => Err(StarryError::Unsupported),
    }
}

fn ptrace_traceme(current: &crate::task::UserTaskRef) -> crate::StarryResult<isize> {
    let curr = current;
    let thread = curr.as_thread();
    let proc_data = &thread.proc_data;
    let self_identity = thread.pid_identity();
    if proc_data.proc.parent().is_none() || proc_data.is_thread_ptraced(&self_identity) {
        return Err(StarryError::from(Errno::EPERM));
    }
    if !proc_data.set_ptrace_traceme_for(&self_identity) {
        return Err(StarryError::from(Errno::EPERM));
    }
    Ok(0)
}

fn ptrace_resume_signo(data: usize) -> StarryResult<u32> {
    if data == 0 {
        return Ok(0);
    }
    let signo = u8::try_from(data).map_err(|_| StarryError::from(Errno::EIO))?;
    Signo::from_repr(signo).ok_or_else(|| StarryError::from(Errno::EIO))?;
    Ok(signo as u32)
}

fn ptrace_cont(current: &UserTaskRef, pid: PtraceTarget, data: usize) -> StarryResult<isize> {
    let signo = ptrace_resume_signo(data)?;
    let tracer = current.as_thread().proc_data.identity();
    let (tracee, target_identity, _tid) = ptrace_tracee_by_pid_or_tid(current, pid)?;
    if !tracee.resume_ptrace_thread(
        &target_identity,
        &tracer,
        crate::task::PtraceResumeMode::Cont,
        signo,
    ) {
        return Err(StarryError::from(Errno::ESRCH));
    }
    crate::task::yield_now();
    Ok(0)
}

fn ptrace_kill(current: &UserTaskRef, pid: PtraceTarget) -> StarryResult<isize> {
    let tracer = current.as_thread().proc_data.identity();
    let (tracee, target_identity, _) = ptrace_tracee_by_pid_or_tid(current, pid)?;
    if !tracee.is_thread_ptraced_by(&target_identity, &tracer) {
        return Err(StarryError::from(Errno::ESRCH));
    }
    use crate::signal::SignalInfo;

    // Publish SIGKILL before releasing the ptrace stop. Otherwise the tracee
    // can execute user code in the gap between the stop wake and fatal signal.
    let _ = send_signal_to_process_data(&tracee, Some(SignalInfo::new_kernel(Signo::SIGKILL)));
    tracee.detach_all_ptraced_threads_of(&tracer);
    Ok(0)
}

fn ptrace_singlestep(current: &UserTaskRef, pid: PtraceTarget, data: usize) -> StarryResult<isize> {
    let signo = ptrace_resume_signo(data)?;
    let tracer = current.as_thread().proc_data.identity();
    let (tracee, target_identity, _tid) = ptrace_tracee_by_pid_or_tid(current, pid)?;
    if !tracee.resume_ptrace_thread(
        &target_identity,
        &tracer,
        crate::task::PtraceResumeMode::Singlestep,
        signo,
    ) {
        return Err(StarryError::from(Errno::ESRCH));
    }
    Ok(0)
}

fn ptrace_attach(current: &UserTaskRef, pid: PtraceTarget) -> StarryResult<isize> {
    let (tracee, target_task) = ptrace_authorize_and_install_tracer(
        current,
        pid,
        crate::task::PtraceAttachMode::Attach,
        None,
    )?;
    use crate::signal::SignalInfo;
    // Deliver SIGSTOP to the exact authorized target thread so attaching one
    // member of a thread group does not stop untraced siblings.
    let _ = crate::task::send_signal_to_task(
        &target_task,
        Some(tracee.identity()),
        Some(SignalInfo::new_kernel(Signo::SIGSTOP)),
    );
    Ok(0)
}

fn ptrace_detach(current: &UserTaskRef, pid: PtraceTarget, data: usize) -> StarryResult<isize> {
    let signo = ptrace_resume_signo(data)?;
    let tracer = current.as_thread().proc_data.identity();
    let (tracee, target_identity, _tid) = ptrace_tracee_by_pid_or_tid(current, pid)?;
    if !tracee.detach_ptrace_thread(&target_identity, &tracer, signo) {
        return Err(StarryError::from(Errno::ESRCH));
    }
    Ok(0)
}

fn ptrace_syscall(current: &UserTaskRef, pid: PtraceTarget, data: usize) -> StarryResult<isize> {
    let signo = ptrace_resume_signo(data)?;
    let tracer = current.as_thread().proc_data.identity();
    let (tracee, target_identity, _tid) = ptrace_tracee_by_pid_or_tid(current, pid)?;
    if !tracee.resume_ptrace_thread(
        &target_identity,
        &tracer,
        crate::task::PtraceResumeMode::Syscall,
        signo,
    ) {
        return Err(StarryError::from(Errno::ESRCH));
    }
    Ok(0)
}

fn ptrace_setoptions(
    current: &UserTaskRef,
    pid: PtraceTarget,
    options: usize,
) -> StarryResult<isize> {
    let tracer = current.as_thread().proc_data.identity();
    let (tracee, target_identity, _tid) = ptrace_tracee_by_pid_or_tid(current, pid)?;
    match tracee.set_ptrace_options_for_stopped_thread(&target_identity, &tracer, || {
        ptrace_validate_options(options)?;
        Ok(options)
    }) {
        Ok(()) => Ok(0),
        Err(
            crate::task::PtraceStopUpdateError::NotActive
            | crate::task::PtraceStopUpdateError::StaleStop,
        ) => Err(StarryError::from(Errno::ESRCH)),
        Err(crate::task::PtraceStopUpdateError::Invalid(err)) => Err(err),
    }
}

fn ptrace_geteventmsg(
    current: &UserTaskRef,
    pid: PtraceTarget,
    data: usize,
) -> StarryResult<isize> {
    let tracer = current.as_thread().proc_data.identity();
    let (tracee, target_identity, _tid) = ptrace_tracee_by_pid_or_tid(current, pid)?;
    let view = crate::task::PidView::new(current.as_thread().active_pid_namespace());
    let msg = tracee
        .ptrace_event_msg_for_tracer(&target_identity, &tracer, &view)
        .ok_or_else(|| StarryError::from(Errno::ESRCH))?;
    (data as *mut usize).vm_write(current, msg)?;
    Ok(0)
}

fn ptrace_getsiginfo(current: &UserTaskRef, pid: PtraceTarget, data: usize) -> StarryResult<isize> {
    let tracer = current.as_thread().proc_data.identity();
    let (tracee, target_identity, _tid) = ptrace_tracee_by_pid_or_tid(current, pid)?;
    let siginfo = tracee
        .ptrace_stop_siginfo_for_tracer(&target_identity, &tracer)
        .ok_or_else(|| StarryError::from(Errno::ESRCH))?;

    #[cfg(any(
        target_arch = "riscv64",
        target_arch = "aarch64",
        target_arch = "loongarch64",
        target_arch = "x86_64"
    ))]
    {
        (data as *mut SignalInfo).vm_write(current, siginfo)?;
        Ok(0)
    }

    #[cfg(not(any(
        target_arch = "riscv64",
        target_arch = "aarch64",
        target_arch = "loongarch64",
        target_arch = "x86_64"
    )))]
    {
        let _ = (data, siginfo);
        Err(StarryError::Unsupported)
    }
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_setsiginfo(current: &UserTaskRef, pid: PtraceTarget, data: usize) -> StarryResult<isize> {
    if data == 0 {
        return Err(StarryError::InvalidInput);
    }
    let tracer = current.as_thread().proc_data.identity();
    let (tracee, target_identity, token) = ptrace_stopped_tracee_with_token(current, pid)?;
    let siginfo = ptrace_read_user_siginfo(current, data)?;
    let signo = ptrace_siginfo_signo(&siginfo)?;
    match tracee.set_ptrace_stop_siginfo_for_tracer(
        &target_identity,
        &tracer,
        Some(token),
        signo,
        siginfo,
    ) {
        Ok(_) => Ok(0),
        Err(
            crate::task::PtraceStopUpdateError::NotActive
            | crate::task::PtraceStopUpdateError::StaleStop
            | crate::task::PtraceStopUpdateError::Invalid(()),
        ) => Err(crate::StarryError::from(crate::Errno::ESRCH)),
    }
}

#[cfg(not(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
)))]
fn ptrace_setsiginfo(
    _current: &UserTaskRef,
    pid: PtraceTarget,
    data: usize,
) -> StarryResult<isize> {
    let _ = (pid, data);
    Err(StarryError::Unsupported)
}

fn ptrace_getregset(
    current: &UserTaskRef,
    pid: PtraceTarget,
    addr: usize,
    data: usize,
) -> StarryResult<isize> {
    match addr {
        NT_PRSTATUS => ptrace_getregset_prstatus(current, pid, data),
        #[cfg(any(
            target_arch = "riscv64",
            target_arch = "aarch64",
            target_arch = "loongarch64",
            target_arch = "x86_64"
        ))]
        NT_FPREGSET => ptrace_getregset_fpregset(current, pid, data),
        #[cfg(target_arch = "x86_64")]
        NT_X86_XSTATE => ptrace_getregset_x86_xstate(current, pid, data),
        _ => Err(crate::StarryError::Unsupported),
    }
}

fn ptrace_setregset(
    current: &UserTaskRef,
    pid: PtraceTarget,
    addr: usize,
    data: usize,
) -> StarryResult<isize> {
    match addr {
        NT_PRSTATUS => ptrace_setregset_prstatus(current, pid, data),
        #[cfg(any(
            target_arch = "riscv64",
            target_arch = "aarch64",
            target_arch = "loongarch64",
            target_arch = "x86_64"
        ))]
        NT_FPREGSET => ptrace_setregset_fpregset(current, pid, data),
        #[cfg(target_arch = "x86_64")]
        NT_X86_XSTATE => ptrace_setregset_x86_xstate(current, pid, data),
        _ => Err(crate::StarryError::Unsupported),
    }
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_getregs(current: &UserTaskRef, pid: PtraceTarget, data: usize) -> StarryResult<isize> {
    if data == 0 {
        return Err(StarryError::InvalidInput);
    }
    let regs = ptrace_read_stopped_user_regs(current, pid)?;
    let bytes = unsafe {
        slice::from_raw_parts(
            (&regs as *const ArchUserRegs).cast::<u8>(),
            size_of::<ArchUserRegs>(),
        )
    };
    vm_write_slice(current, data as *mut u8, bytes)?;
    Ok(0)
}

#[cfg(not(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
)))]
fn ptrace_getregs(_current: &UserTaskRef, pid: PtraceTarget, data: usize) -> StarryResult<isize> {
    let _ = (pid, data);
    Err(StarryError::Unsupported)
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_setregs(current: &UserTaskRef, pid: PtraceTarget, data: usize) -> StarryResult<isize> {
    if data == 0 {
        return Err(StarryError::InvalidInput);
    }
    let regs = ptrace_read_user_regs(current, data)?;
    ptrace_write_stopped_user_regs(current, pid, regs)
}

#[cfg(not(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
)))]
fn ptrace_setregs(_current: &UserTaskRef, pid: PtraceTarget, data: usize) -> StarryResult<isize> {
    let _ = (pid, data);
    Err(StarryError::Unsupported)
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_getfpregs(current: &UserTaskRef, pid: PtraceTarget, data: usize) -> StarryResult<isize> {
    if data == 0 {
        return Err(StarryError::InvalidInput);
    }
    let regs = ptrace_read_stopped_fp_regs(current, pid)?;
    let bytes = unsafe {
        slice::from_raw_parts(
            (&regs as *const ArchFpRegs).cast::<u8>(),
            size_of::<ArchFpRegs>(),
        )
    };
    vm_write_slice(current, data as *mut u8, bytes)?;
    Ok(0)
}

#[cfg(not(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
)))]
fn ptrace_getfpregs(_current: &UserTaskRef, pid: PtraceTarget, data: usize) -> StarryResult<isize> {
    let _ = (pid, data);
    Err(StarryError::Unsupported)
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_setfpregs(current: &UserTaskRef, pid: PtraceTarget, data: usize) -> StarryResult<isize> {
    if data == 0 {
        return Err(StarryError::InvalidInput);
    }
    let regs = ptrace_read_user_fpregs(current, data)?;
    ptrace_write_stopped_fp_regs(current, pid, regs)
}

#[cfg(not(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
)))]
fn ptrace_setfpregs(_current: &UserTaskRef, pid: PtraceTarget, data: usize) -> StarryResult<isize> {
    let _ = (pid, data);
    Err(StarryError::Unsupported)
}

fn ptrace_seize(
    current: &UserTaskRef,
    pid: PtraceTarget,
    addr: usize,
    options: usize,
) -> StarryResult<isize> {
    if addr != 0 {
        return Err(StarryError::from(Errno::EIO));
    }
    ptrace_validate_options(options)?;

    let _tracee = ptrace_authorize_and_install_tracer(
        current,
        pid,
        crate::task::PtraceAttachMode::Seize,
        Some(options),
    )?;
    Ok(0)
}

fn ptrace_validate_options(options: usize) -> StarryResult {
    if options & !PTRACE_OPTION_MASK != 0 {
        return Err(StarryError::InvalidInput);
    }
    Ok(())
}

/// Resolves `pid` through the caller's generation-aware `PidView` and retains
/// the exact target `UserTaskRef` (only the group leader when the request
/// actually names the TGID), avoiding any leader-substituted credential check
/// or numeric PID reuse race.
fn ptrace_target_task(current: &UserTaskRef, pid: PtraceTarget) -> StarryResult<UserTaskRef> {
    let view = crate::task::PidView::new(current.as_thread().active_pid_namespace());
    let identity = view
        .resolve_identity(pid.number())
        .map_err(|_| StarryError::from(Errno::ESRCH))?;
    identity
        .live_task()
        .ok_or_else(|| StarryError::from(Errno::ESRCH))
}

/// Authorizes `PTRACE_ATTACH`/`PTRACE_SEIZE` against the exact target task and
/// publishes the per-thread trace relationship bound to its [`PidIdentity`]
/// under `tracee.exec_lock()`, serializing liveness, credential/dumpable
/// checks, and attach publication against concurrent foreign `execve`.
fn ptrace_authorize_and_install_tracer(
    current: &UserTaskRef,
    pid: PtraceTarget,
    mode: crate::task::PtraceAttachMode,
    options: Option<usize>,
) -> StarryResult<(Arc<ProcessData>, UserTaskRef)> {
    let caller = current.as_thread();
    let tracer_identity = caller.proc_data.identity();
    let target_task = ptrace_target_task(current, pid)?;
    let target_identity = target_task.as_thread().pid_identity();
    let tracee = target_task.as_thread().proc_data.clone();
    if Arc::ptr_eq(&tracee.identity(), &tracer_identity) {
        return Err(StarryError::from(Errno::EPERM));
    }

    let _exec_guard = tracee
        .exec_lock()
        .lock_interruptible(|| {
            caller.has_exit_request() || caller.signal().pending().has(Signo::SIGKILL)
        })
        .map_err(|_| StarryError::Interrupted)?;

    if target_task.as_thread().pending_exit() || target_identity.live_task().is_none() {
        return Err(StarryError::from(Errno::ESRCH));
    }
    if tracee.is_thread_ptraced(&target_identity) {
        return Err(StarryError::from(Errno::EPERM));
    }
    if !ptrace_may_access(current, &target_task, PtraceAccessMode::AttachReal) {
        return Err(StarryError::from(Errno::EPERM));
    }
    if !tracee.attach_ptrace_thread(
        &target_identity,
        &tracer_identity,
        mode,
        options.unwrap_or(0),
    ) {
        return Err(StarryError::from(Errno::EPERM));
    }
    drop(_exec_guard);
    Ok((tracee, target_task))
}

fn ptrace_interrupt(current: &UserTaskRef, pid: PtraceTarget) -> StarryResult<isize> {
    let (tracee, target_identity, tracee_tid) = ptrace_tracee_by_pid_or_tid(current, pid)?;
    let tracer = current.as_thread().proc_data.identity();
    let should_wake = tracee
        .queue_ptrace_interrupt_for(&target_identity, &tracer)
        .map_err(StarryError::from)?;
    if !should_wake {
        return Ok(0);
    }
    // PTRACE_INTERRUPT creates a ptrace event stop, not a user-visible
    // SIGTRAP. Interrupt the target outside all ptrace locks so its user-return
    // path consumes the pending event without leaving a second signal-delivery
    // stop queued. A tracee parked as the job-stop waiter cannot return to
    // userspace, so wake that wait loop to publish its event stop.
    if tracee.is_job_stop_waiter(tracee_tid) {
        tracee.wake_job_stop_waiter();
    } else {
        target_identity
            .live_task()
            .ok_or_else(|| StarryError::from(Errno::ESRCH))?
            .interrupt();
    }
    Ok(0)
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_getregset_prstatus(
    current: &UserTaskRef,
    pid: PtraceTarget,
    data: usize,
) -> StarryResult<isize> {
    if data == 0 {
        return Err(StarryError::InvalidInput);
    }
    let regs = ptrace_read_stopped_user_regs(current, pid)?;
    let reg_bytes = unsafe {
        slice::from_raw_parts(
            (&regs as *const ArchUserRegs).cast::<u8>(),
            size_of::<ArchUserRegs>(),
        )
    };

    let mut iov = (data as *const IoVec).vm_read(current)?;
    if iov.iov_len < 0 {
        return Err(StarryError::InvalidInput);
    }

    let copy_len = (iov.iov_len as usize).min(reg_bytes.len());
    vm_write_slice(current, iov.iov_base, &reg_bytes[..copy_len])?;
    iov.iov_len = copy_len as isize;
    (data as *mut IoVec).vm_write(current, iov)?;
    Ok(0)
}

#[cfg(not(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
)))]
fn ptrace_getregset_prstatus(
    _current: &UserTaskRef,
    pid: PtraceTarget,
    data: usize,
) -> StarryResult<isize> {
    let _ = (pid, data);
    Err(StarryError::Unsupported)
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_setregset_prstatus(
    current: &UserTaskRef,
    pid: PtraceTarget,
    data: usize,
) -> StarryResult<isize> {
    if data == 0 {
        return Err(StarryError::InvalidInput);
    }

    let reg_size = size_of::<ArchUserRegs>() as isize;

    let iov = (data as *const IoVec).vm_read(current)?;
    if iov.iov_len < reg_size {
        return Err(StarryError::InvalidInput);
    }

    let regs = ptrace_read_user_regs(current, iov.iov_base as usize)?;
    ptrace_write_stopped_user_regs(current, pid, regs)
}

#[cfg(not(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
)))]
fn ptrace_setregset_prstatus(
    _current: &UserTaskRef,
    pid: PtraceTarget,
    data: usize,
) -> StarryResult<isize> {
    let _ = (pid, data);
    Err(StarryError::Unsupported)
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn arch_user_regs_from_parts(
    uctx: &ax_cpu::user::UserContext,
    kind: crate::task::PtraceStopKind,
) -> ArchUserRegs {
    let regs = ArchUserRegs::from(uctx);
    #[cfg(target_arch = "x86_64")]
    let regs = {
        let mut regs = regs;
        if let crate::task::PtraceStopKind::Syscall { phase, number, .. } = kind {
            regs.orig_rax = number as u64;
            if phase == crate::task::PtraceSyscallPhase::Entry {
                // Linux exposes the incoming syscall number through `orig_rax` while
                // presenting `-ENOSYS` in `rax` at a syscall-entry stop.
                regs.rax = -(Errno::ENOSYS.into_raw() as i64) as u64;
            }
        }
        regs
    };
    #[cfg(target_arch = "loongarch64")]
    let regs = {
        let mut regs = regs;
        if let crate::task::PtraceStopKind::Syscall { original_arg0, .. } = kind {
            regs.orig_a0 = original_arg0 as u64;
        }
        regs
    };
    #[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
    let _ = kind;
    regs
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn apply_arch_user_regs_to_stop(
    regs: &ArchUserRegs,
    uctx: &mut ax_cpu::user::UserContext,
    kind: &mut crate::task::PtraceStopKind,
) -> StarryResult<()> {
    regs.write_to(uctx)?;
    #[cfg(target_arch = "x86_64")]
    if let crate::task::PtraceStopKind::Syscall {
        phase,
        number,
        original_arg0,
    } = kind
    {
        let updated_sysno = regs.orig_rax as usize;
        if *phase == crate::task::PtraceSyscallPhase::Entry {
            // `rax` is the synthetic syscall-entry return value. The tracer
            // changes the syscall to execute through Linux's `orig_rax` field.
            uctx.set_sysno(updated_sysno);
        }
        *number = updated_sysno;
        // On x86_64, `rdi` (arg0) is distinct from `rax` (retval).
        *original_arg0 = uctx.arg0();
    }
    #[cfg(not(target_arch = "x86_64"))]
    if let crate::task::PtraceStopKind::Syscall {
        phase: crate::task::PtraceSyscallPhase::Entry,
        number,
        original_arg0,
    } = kind
    {
        *number = uctx.sysno();
        *original_arg0 = uctx.arg0();
    }
    Ok(())
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_read_stopped_user_regs_with_tracee(
    current: &UserTaskRef,
    pid: PtraceTarget,
) -> StarryResult<(Arc<ProcessData>, ArchUserRegs)> {
    let tracer = current.as_thread().proc_data.identity();
    let (tracee, target_identity, _tid) = ptrace_tracee_by_pid_or_tid(current, pid)?;
    let (_token, snap) = tracee
        .ptrace_stop_regs_snapshot_for_tracer(&target_identity, &tracer, None)
        .ok_or_else(|| StarryError::from(Errno::ESRCH))?;
    Ok((tracee, arch_user_regs_from_parts(&snap.uctx, snap.kind)))
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_read_stopped_user_regs(
    current: &UserTaskRef,
    pid: PtraceTarget,
) -> StarryResult<ArchUserRegs> {
    ptrace_read_stopped_user_regs_with_tracee(current, pid).map(|(_tracee, regs)| regs)
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_read_user_regs(
    current: &crate::task::UserTaskRef,
    data: usize,
) -> crate::StarryResult<ArchUserRegs> {
    let mut regs = MaybeUninit::<ArchUserRegs>::uninit();
    let bytes = unsafe {
        slice::from_raw_parts_mut(
            regs.as_mut_ptr().cast::<MaybeUninit<u8>>(),
            size_of::<ArchUserRegs>(),
        )
    };
    vm_read_slice(current, data as *const u8, bytes)?;
    Ok(unsafe { regs.assume_init() })
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_write_stopped_user_regs(
    current: &UserTaskRef,
    pid: PtraceTarget,
    regs: ArchUserRegs,
) -> StarryResult<isize> {
    let tracer = current.as_thread().proc_data.identity();
    let (tracee, target_identity, _tid) = ptrace_tracee_by_pid_or_tid(current, pid)?;
    match tracee.update_ptrace_stop_user_regs_for_tracer(
        &target_identity,
        &tracer,
        None,
        |uctx, kind| apply_arch_user_regs_to_stop(&regs, uctx, kind),
    ) {
        Ok(_) => Ok(0),
        Err(
            crate::task::PtraceStopUpdateError::NotActive
            | crate::task::PtraceStopUpdateError::StaleStop,
        ) => Err(StarryError::from(Errno::ESRCH)),
        Err(crate::task::PtraceStopUpdateError::Invalid(err)) => Err(err),
    }
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_getregset_fpregset(
    current: &UserTaskRef,
    pid: PtraceTarget,
    data: usize,
) -> StarryResult<isize> {
    if data == 0 {
        return Err(StarryError::InvalidInput);
    }
    let regs = ptrace_read_stopped_fp_regs(current, pid)?;
    let mut iov = (data as *const IoVec).vm_read(current)?;
    if iov.iov_len < 0 {
        return Err(StarryError::InvalidInput);
    }
    #[cfg(target_arch = "x86_64")]
    if !(iov.iov_len as usize).is_multiple_of(size_of::<u64>()) {
        return Err(StarryError::InvalidInput);
    }
    let bytes = unsafe {
        slice::from_raw_parts(
            (&regs as *const ArchFpRegs).cast::<u8>(),
            size_of::<ArchFpRegs>(),
        )
    };
    let copy_len = (iov.iov_len as usize).min(bytes.len());
    vm_write_slice(current, iov.iov_base, &bytes[..copy_len])?;
    iov.iov_len = copy_len as isize;
    (data as *mut IoVec).vm_write(current, iov)?;
    Ok(0)
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_setregset_fpregset(
    current: &UserTaskRef,
    pid: PtraceTarget,
    data: usize,
) -> StarryResult<isize> {
    if data == 0 {
        return Err(StarryError::InvalidInput);
    }
    let iov = (data as *const IoVec).vm_read(current)?;
    #[cfg(target_arch = "x86_64")]
    {
        let requested = usize::try_from(iov.iov_len).map_err(|_| StarryError::InvalidInput)?;
        if !requested.is_multiple_of(size_of::<u64>())
            || requested.min(size_of::<ArchFpRegs>()) != size_of::<ArchFpRegs>()
        {
            return Err(StarryError::InvalidInput);
        }
    }
    if iov.iov_len < size_of::<ArchFpRegs>() as isize {
        return Err(StarryError::InvalidInput);
    }
    let regs = ptrace_read_user_fpregs(current, iov.iov_base as usize)?;
    ptrace_write_stopped_fp_regs(current, pid, regs)?;
    #[cfg(target_arch = "x86_64")]
    {
        let mut iov = iov;
        iov.iov_len = size_of::<ArchFpRegs>() as isize;
        (data as *mut IoVec).vm_write(current, iov)?;
    }
    Ok(0)
}

#[cfg(target_arch = "x86_64")]
fn ptrace_getregset_x86_xstate(
    current: &UserTaskRef,
    pid: PtraceTarget,
    data: usize,
) -> StarryResult<isize> {
    if data == 0 {
        return Err(StarryError::InvalidInput);
    }
    let mut iov = (data as *const IoVec).vm_read(current)?;
    let requested = usize::try_from(iov.iov_len).map_err(|_| StarryError::InvalidInput)?;
    if !requested.is_multiple_of(size_of::<u64>()) {
        return Err(StarryError::InvalidInput);
    }

    let tracer = current.as_thread().proc_data.identity();
    let (tracee, target_identity, _tid) = ptrace_tracee_by_pid_or_tid(current, pid)?;
    let (_token, fp_data) = tracee
        .ptrace_stop_fp_data_for_tracer(&target_identity, &tracer, None)
        .ok_or_else(|| StarryError::from(Errno::ESRCH))?;
    let bytes = fp_data.0.user_bytes().ok_or(StarryError::NoSuchDevice)?;
    let copy_len = requested.min(bytes.len());
    vm_write_slice(current, iov.iov_base, &bytes[..copy_len])?;
    iov.iov_len = copy_len as isize;
    (data as *mut IoVec).vm_write(current, iov)?;
    Ok(0)
}

#[cfg(target_arch = "x86_64")]
fn ptrace_setregset_x86_xstate(
    current: &UserTaskRef,
    pid: PtraceTarget,
    data: usize,
) -> StarryResult<isize> {
    if data == 0 {
        return Err(StarryError::InvalidInput);
    }
    let mut iov = (data as *const IoVec).vm_read(current)?;
    let requested = usize::try_from(iov.iov_len).map_err(|_| StarryError::InvalidInput)?;
    if !requested.is_multiple_of(size_of::<u64>()) {
        return Err(StarryError::InvalidInput);
    }
    let user_size = ax_cpu::registers::UserXstate::user_size().ok_or(StarryError::NoSuchDevice)?;
    let copy_len = requested.min(user_size);
    if copy_len != user_size {
        return Err(StarryError::BadAddress);
    }

    let mut raw = vec![MaybeUninit::<u8>::uninit(); user_size];
    vm_read_slice(current, iov.iov_base as *const u8, &mut raw)?;
    // SAFETY: `vm_read_slice` initialized every byte in `raw` or returned an
    // error before this conversion.
    let bytes = unsafe { slice::from_raw_parts(raw.as_ptr().cast::<u8>(), raw.len()) };

    let tracer = current.as_thread().proc_data.identity();
    let (tracee, target_identity, _tid) = ptrace_tracee_by_pid_or_tid(current, pid)?;
    match tracee.update_ptrace_stop_fp_data_for_tracer(
        &target_identity,
        &tracer,
        None,
        |fp_data| {
            if !fp_data.0.replace_user_bytes(bytes) {
                return Err(StarryError::InvalidInput);
            }
            Ok(())
        },
    ) {
        Ok(_) => {}
        Err(
            crate::task::PtraceStopUpdateError::NotActive
            | crate::task::PtraceStopUpdateError::StaleStop,
        ) => return Err(StarryError::from(Errno::ESRCH)),
        Err(crate::task::PtraceStopUpdateError::Invalid(err)) => return Err(err),
    }

    iov.iov_len = user_size as isize;
    (data as *mut IoVec).vm_write(current, iov)?;
    Ok(0)
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_read_stopped_fp_regs(
    current: &UserTaskRef,
    pid: PtraceTarget,
) -> StarryResult<ArchFpRegs> {
    let tracer = current.as_thread().proc_data.identity();
    let (tracee, target_identity, _tid) = ptrace_tracee_by_pid_or_tid(current, pid)?;
    let (_token, fp_data) = tracee
        .ptrace_stop_fp_data_for_tracer(&target_identity, &tracer, None)
        .ok_or_else(|| StarryError::from(Errno::ESRCH))?;
    Ok(ArchFpRegs::from(fp_data))
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_read_user_fpregs(
    current: &crate::task::UserTaskRef,
    data: usize,
) -> crate::StarryResult<ArchFpRegs> {
    let mut regs = MaybeUninit::<ArchFpRegs>::uninit();
    let bytes = unsafe {
        slice::from_raw_parts_mut(
            regs.as_mut_ptr().cast::<MaybeUninit<u8>>(),
            size_of::<ArchFpRegs>(),
        )
    };
    vm_read_slice(current, data as *const u8, bytes)?;
    Ok(unsafe { regs.assume_init() })
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_read_user_siginfo(
    current: &crate::task::UserTaskRef,
    data: usize,
) -> crate::StarryResult<SignalInfo> {
    let mut siginfo = MaybeUninit::<SignalInfo>::uninit();
    let bytes = unsafe {
        slice::from_raw_parts_mut(
            siginfo.as_mut_ptr().cast::<MaybeUninit<u8>>(),
            size_of::<SignalInfo>(),
        )
    };
    vm_read_slice(current, data as *const u8, bytes)?;
    Ok(unsafe { siginfo.assume_init() })
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_siginfo_signo(siginfo: &SignalInfo) -> crate::StarryResult<Signo> {
    Signo::from_repr(siginfo.raw_signo() as u8).ok_or(crate::StarryError::InvalidInput)
}

#[cfg(any(
    target_arch = "riscv64",
    target_arch = "aarch64",
    target_arch = "loongarch64",
    target_arch = "x86_64"
))]
fn ptrace_write_stopped_fp_regs(
    current: &UserTaskRef,
    pid: PtraceTarget,
    regs: ArchFpRegs,
) -> StarryResult<isize> {
    let tracer = current.as_thread().proc_data.identity();
    let (tracee, target_identity, _tid) = ptrace_tracee_by_pid_or_tid(current, pid)?;
    match tracee.update_ptrace_stop_fp_data_for_tracer(
        &target_identity,
        &tracer,
        None,
        |fp_data| {
            #[cfg(target_arch = "loongarch64")]
            {
                fp_data.regs = regs.fpr;
                fp_data.fcc = loongarch_unpack_fcc(regs.fcc);
                fp_data.fcsr = regs.fcsr;
                Ok(())
            }
            #[cfg(target_arch = "x86_64")]
            {
                if !fp_data.0.replace_fxsave_area(regs.0) {
                    return Err(StarryError::InvalidInput);
                }
                Ok(())
            }
            #[cfg(not(any(target_arch = "loongarch64", target_arch = "x86_64")))]
            {
                *fp_data = PtraceStopFpData::from(regs);
                Ok(())
            }
        },
    ) {
        Ok(_) => Ok(0),
        Err(
            crate::task::PtraceStopUpdateError::NotActive
            | crate::task::PtraceStopUpdateError::StaleStop,
        ) => Err(StarryError::from(Errno::ESRCH)),
        Err(crate::task::PtraceStopUpdateError::Invalid(err)) => Err(err),
    }
}

fn ptrace_peekdata(
    current: &UserTaskRef,
    pid: PtraceTarget,
    addr: usize,
    data: usize,
) -> StarryResult<isize> {
    if data == 0 {
        return Err(StarryError::InvalidInput);
    }
    let tracee = ptrace_stopped_tracee(current, pid)?;
    (data as *mut usize).vm_write(current, ptrace_read_word(&tracee, addr)?)?;
    Ok(0)
}

fn ptrace_pokedata(
    current: &UserTaskRef,
    pid: PtraceTarget,
    addr: usize,
    data: usize,
) -> StarryResult<isize> {
    let tracee = ptrace_stopped_tracee(current, pid)?;
    ptrace_write_word(&tracee, addr, data)?;
    Ok(0)
}

fn ptrace_read_word(tracee: &ProcessData, addr: usize) -> StarryResult<usize> {
    let aspace = tracee.pin_aspace()?;
    let mut aspace = aspace.lock();
    ptrace_populate_remote_range(&mut aspace, addr, size_of::<usize>(), MappingFlags::READ)?;
    let mut bytes = [0u8; size_of::<usize>()];
    aspace.read(VirtAddr::from_usize(addr), &mut bytes)?;
    Ok(usize::from_ne_bytes(bytes))
}

fn ptrace_write_word(tracee: &ProcessData, addr: usize, data: usize) -> StarryResult {
    let aspace = tracee.pin_aspace()?;
    let mut aspace = aspace.lock();
    ptrace_populate_remote_range(&mut aspace, addr, size_of::<usize>(), MappingFlags::WRITE)?;
    aspace.write(VirtAddr::from_usize(addr), &data.to_ne_bytes())?;
    aspace.sync_modified_text(VirtAddr::from_usize(addr), size_of::<usize>())?;
    Ok(())
}

fn ptrace_populate_remote_range(
    aspace: &mut AddrSpace,
    addr: usize,
    len: usize,
    access_flags: MappingFlags,
) -> StarryResult {
    let start = VirtAddr::from_usize(addr);
    let end = VirtAddr::from_usize(addr.checked_add(len).ok_or(StarryError::BadAddress)?);
    let page_start = start.align_down_4k();
    let page_end = end.align_up_4k();
    aspace.populate_area(page_start, page_end - page_start, access_flags)
}

pub fn sys_process_vm_readv(
    current: &crate::task::UserTaskRef,
    pid: usize,
    local_iov: *const IoVec,
    liovcnt: usize,
    remote_iov: *const IoVec,
    riovcnt: usize,
    flags: usize,
) -> StarryResult<isize> {
    if flags != 0 {
        return Err(StarryError::InvalidInput);
    }

    process_vm_copy(
        current,
        ProcessVmTarget::try_from(pid)?,
        local_iov,
        liovcnt,
        remote_iov,
        riovcnt,
        false,
    )
}

pub fn sys_process_vm_writev(
    current: &crate::task::UserTaskRef,
    pid: usize,
    local_iov: *const IoVec,
    liovcnt: usize,
    remote_iov: *const IoVec,
    riovcnt: usize,
    flags: usize,
) -> StarryResult<isize> {
    if flags != 0 {
        return Err(StarryError::InvalidInput);
    }

    process_vm_copy(
        current,
        ProcessVmTarget::try_from(pid)?,
        local_iov,
        liovcnt,
        remote_iov,
        riovcnt,
        true,
    )
}

fn process_vm_copy(
    current: &UserTaskRef,
    pid: ProcessVmTarget,
    local_iov: *const IoVec,
    liovcnt: usize,
    remote_iov: *const IoVec,
    riovcnt: usize,
    write_remote: bool,
) -> crate::StarryResult<isize> {
    let tracee = process_vm_tracee(current, pid)?;
    let local = read_iovecs(current, local_iov, liovcnt)?;
    let remote = read_iovecs(current, remote_iov, riovcnt)?;

    let mut local_idx = 0;
    let mut remote_idx = 0;
    let mut local_off = 0;
    let mut remote_off = 0;
    let mut copied = 0usize;

    while local_idx < local.len() && remote_idx < remote.len() {
        skip_empty_iovecs(&local, &mut local_idx, &mut local_off);
        skip_empty_iovecs(&remote, &mut remote_idx, &mut remote_off);
        if local_idx >= local.len() || remote_idx >= remote.len() {
            break;
        }

        let local_len = local[local_idx].iov_len as usize - local_off;
        let remote_len = remote[remote_idx].iov_len as usize - remote_off;
        let chunk_len = local_len.min(remote_len);
        if chunk_len == 0 {
            break;
        }

        let local_addr = local[local_idx].iov_base.wrapping_add(local_off);
        let remote_addr = (remote[remote_idx].iov_base as usize)
            .checked_add(remote_off)
            .ok_or(StarryError::BadAddress)?;
        let result: StarryResult<()> = if write_remote {
            let mut data = vec![0; chunk_len];
            let bytes = unsafe {
                core::slice::from_raw_parts_mut(
                    data.as_mut_ptr().cast::<MaybeUninit<u8>>(),
                    data.len(),
                )
            };
            vm_read_slice(current, local_addr, bytes)?;
            remote_write(&tracee, remote_addr, &data)
        } else {
            let data = remote_read(&tracee, remote_addr, chunk_len)?;
            vm_write_slice(current, local_addr, &data)?;
            Ok(())
        };

        if let Err(err) = result {
            return if copied == 0 {
                Err(err)
            } else {
                Ok(copied as isize)
            };
        }

        copied = copied
            .checked_add(chunk_len)
            .ok_or(StarryError::InvalidInput)?;
        local_off += chunk_len;
        remote_off += chunk_len;
    }

    Ok(copied as isize)
}

fn process_vm_tracee(
    current: &UserTaskRef,
    target: ProcessVmTarget,
) -> StarryResult<Arc<ProcessData>> {
    let task = get_user_task_by_number(target.0).map_err(|_| StarryError::from(Errno::ESRCH))?;
    let tracee = task.as_thread().proc_data.clone();
    if Arc::ptr_eq(&tracee, &current.as_thread().proc_data) {
        return Ok(tracee);
    }
    ptrace_stopped_tracee(current, PtraceTarget(target.0.pid_number()))
}

fn ptrace_tracee_by_pid_or_tid(
    current: &UserTaskRef,
    pid: PtraceTarget,
) -> StarryResult<(Arc<ProcessData>, Arc<PidIdentity>, TidNumber)> {
    let view = crate::task::PidView::new(current.as_thread().active_pid_namespace());
    let identity = view
        .resolve_identity(pid.number())
        .map_err(|_| StarryError::from(Errno::ESRCH))?;
    let root_tid = TidNumber::from(identity.root_number());
    let proc_data = if identity.has_role::<Tgid>() {
        identity.live_data()
    } else {
        identity
            .live_task()
            .map(|task| task.as_thread().proc_data.clone())
    }
    .ok_or_else(|| StarryError::from(Errno::ESRCH))?;
    Ok((proc_data, identity, root_tid))
}

fn read_iovecs(
    current: &crate::task::UserTaskRef,
    iov: *const IoVec,
    iovcnt: usize,
) -> crate::StarryResult<Vec<IoVec>> {
    if iovcnt > 1024 {
        return Err(StarryError::InvalidInput);
    }

    let mut iovecs = Vec::with_capacity(iovcnt);
    let mut total = 0usize;
    for idx in 0..iovcnt {
        let iov = iov.wrapping_add(idx).vm_read(current)?;
        if iov.iov_len < 0 {
            return Err(StarryError::InvalidInput);
        }
        total = total
            .checked_add(iov.iov_len as usize)
            .filter(|len| *len <= isize::MAX as usize)
            .ok_or(StarryError::InvalidInput)?;
        iovecs.push(iov);
    }
    Ok(iovecs)
}

fn skip_empty_iovecs(iovecs: &[IoVec], idx: &mut usize, offset: &mut usize) {
    while *idx < iovecs.len() && *offset >= iovecs[*idx].iov_len as usize {
        *idx += 1;
        *offset = 0;
    }
}

fn remote_read(tracee: &ProcessData, addr: usize, len: usize) -> StarryResult<Vec<u8>> {
    let aspace = tracee.pin_aspace()?;
    let mut aspace = aspace.lock();
    ptrace_populate_remote_range(&mut aspace, addr, len, MappingFlags::READ)?;
    let mut data = vec![0; len];
    aspace.read(VirtAddr::from_usize(addr), &mut data)?;
    Ok(data)
}

fn remote_write(tracee: &ProcessData, addr: usize, data: &[u8]) -> StarryResult {
    let aspace = tracee.pin_aspace()?;
    let mut aspace = aspace.lock();
    ptrace_populate_remote_range(&mut aspace, addr, data.len(), MappingFlags::WRITE)?;
    aspace.write(VirtAddr::from_usize(addr), data)?;
    aspace.sync_modified_text(VirtAddr::from_usize(addr), data.len())?;
    Ok(())
}

fn ptrace_stopped_tracee(
    current: &UserTaskRef,
    pid: PtraceTarget,
) -> StarryResult<Arc<ProcessData>> {
    ptrace_stopped_tracee_with_token(current, pid).map(|(tracee, _id, _tok)| tracee)
}

fn ptrace_stopped_tracee_with_token(
    current: &UserTaskRef,
    pid: PtraceTarget,
) -> StarryResult<(Arc<ProcessData>, Arc<PidIdentity>, crate::task::PtraceVerifiedStopToken)> {
    let tracer = current.as_thread().proc_data.identity();
    let (tracee, target_identity, _tid) = ptrace_tracee_by_pid_or_tid(current, pid)?;
    let token = tracee
        .verify_stopped_ptrace_thread(&target_identity, &tracer)
        .ok_or_else(|| StarryError::from(Errno::ESRCH))?;
    Ok((tracee, target_identity, token))
}

#[cfg(target_arch = "x86_64")]
pub fn ptrace_setup_singlestep(
    _tracee: &ProcessData,
    _tid: TidNumber,
    uctx: &mut ax_cpu::user::UserContext,
) {
    // Set Trap Flag (TF, bit 8) in RFLAGS.
    // The CPU will generate a #DB debug exception after executing one
    // instruction. The CPU clears TF in the active RFLAGS register but
    // preserves TF=1 in the RFLAGS saved on the exception stack frame
    // (Intel SDM Vol 3A §17.3.2). The Debug handler in user.rs must
    // clear TF in the saved frame to avoid tainting GDB's single-step
    // sequence (e.g. ret_to_nx probe → wrong i386 arch detection).
    uctx.rflags |= 1 << 8;
}

#[cfg(target_arch = "aarch64")]
pub fn ptrace_setup_singlestep(
    _tracee: &ProcessData,
    _tid: TidNumber,
    uctx: &mut ax_cpu::user::UserContext,
) {
    // Arm per-thread EL0 hardware single-step (`PSTATE.SS` + `MDSCR_EL1.SS`
    // scoped to `UserContext::run_unchecked`), matching Linux arm64
    // `user_enable_single_step` so concurrent threads never patch shared text.
    uctx.set_single_step();
}

#[cfg(target_arch = "riscv64")]
fn ptrace_read_singlestep_insn_unlocked(aspace: &mut AddrSpace, addr: usize) -> StarryResult<usize> {
    ptrace_read_u16_unlocked(aspace, addr).map(usize::from)
}

#[cfg(target_arch = "loongarch64")]
fn ptrace_read_singlestep_insn_unlocked(aspace: &mut AddrSpace, addr: usize) -> StarryResult<usize> {
    ptrace_read_u32_unlocked(aspace, addr).map(|insn| insn as usize)
}

#[cfg(target_arch = "riscv64")]
fn ptrace_write_singlestep_insn_unlocked(
    aspace: &mut AddrSpace,
    addr: usize,
    insn: usize,
) -> StarryResult {
    ptrace_write_u16_unlocked(aspace, addr, insn as u16)
}

#[cfg(target_arch = "loongarch64")]
fn ptrace_write_singlestep_insn_unlocked(
    aspace: &mut AddrSpace,
    addr: usize,
    insn: usize,
) -> StarryResult {
    ptrace_write_u32_unlocked(aspace, addr, insn as u32)
}

#[cfg(target_arch = "riscv64")]
fn ptrace_singlestep_next_pc_unlocked(
    aspace: &mut AddrSpace,
    uctx: &ax_cpu::user::UserContext,
) -> Option<usize> {
    let pc = uctx.ip();
    let first_half = ptrace_read_u16_unlocked(aspace, pc).ok()?;
    let insn_len = riscv_insn_len(first_half);
    let current_insn = if insn_len == 2 {
        first_half as u32
    } else {
        ptrace_read_u32_unlocked(aspace, pc).ok()?
    };
    let next_insn_addr = riscv_next_pc(current_insn, insn_len, pc, uctx);
    (next_insn_addr != pc).then_some(next_insn_addr)
}

#[cfg(target_arch = "loongarch64")]
fn ptrace_singlestep_next_pc_unlocked(
    aspace: &mut AddrSpace,
    uctx: &ax_cpu::user::UserContext,
) -> Option<usize> {
    let pc = uctx.ip();
    let current_insn = ptrace_read_u32_unlocked(aspace, pc).ok()?;
    Some(loongarch_next_pc(current_insn, pc, uctx))
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SinglestepReleaseOutcome {
    NotMatched,
    Released,
    RestoreFailed,
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
fn ptrace_singlestep_mapping_id_unlocked(
    aspace: &AddrSpace,
    addr: usize,
) -> Option<PtraceSinglestepMappingId> {
    let start = VirtAddr::from_usize(addr);
    let end_inclusive = VirtAddr::from_usize(addr.checked_add(SINGLESTEP_BREAKPOINT_LEN - 1)?);
    let vma = aspace.find_area_snapshot(start)?;
    if !vma.contains(end_inclusive) {
        return None;
    }
    let intra_vma_offset = start.as_usize().checked_sub(vma.range.start.as_usize())?;
    let source_offset = vma.source_offset.get().checked_add(intra_vma_offset)?;
    Some(PtraceSinglestepMappingId {
        space_id: aspace.address_space_id(),
        mapping_id: vma.group.id,
        source_offset,
    })
}

/// Unified software single-step release path for re-setup, hit completion, and
/// cancellation.
///
/// Caller MUST hold `aspace` so mapping validation, holder inspection,
/// instruction restoration, icache synchronization, and `ss_saved_insn` commit
/// all serialize under the same `aspace -> ss_saved_insn` lock order as
/// `ptrace_setup_singlestep`.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
fn release_singlestep_breakpoint_with(
    tracee: &ProcessData,
    aspace: &mut AddrSpace,
    tid: TidNumber,
    expected_ip: Option<usize>,
    mut write_insn: impl FnMut(&mut AddrSpace, usize, usize) -> StarryResult,
    mut sync_text: impl FnMut(&AddrSpace, usize) -> StarryResult,
) -> SinglestepReleaseOutcome {
    let Some(record) =
        tracee.with_ptrace_ss_saved_insns(|saved_insns| saved_insns.get(&tid).copied())
    else {
        return SinglestepReleaseOutcome::NotMatched;
    };
    if expected_ip.is_some_and(|ip| ip != record.addr) {
        return SinglestepReleaseOutcome::NotMatched;
    }

    // Validate the MM mapping identity under the address-space lock so unmap,
    // MAP_FIXED replacement, mremap, or address-space switch cannot alias a
    // stale record onto a new mapping at the same virtual address.
    if ptrace_singlestep_mapping_id_unlocked(aspace, record.addr) != Some(record.mapping) {
        tracee.with_ptrace_ss_saved_insns(|saved_insns| {
            if saved_insns.get(&tid).copied() == Some(record) {
                saved_insns.remove(&tid);
            }
        });
        return if expected_ip.is_some() {
            SinglestepReleaseOutcome::NotMatched
        } else {
            SinglestepReleaseOutcome::Released
        };
    }

    match record.state {
        PtraceSinglestepState::SyncPending => {
            if sync_text(aspace, record.addr).is_err() {
                return SinglestepReleaseOutcome::RestoreFailed;
            }
            tracee.with_ptrace_ss_saved_insns(|saved_insns| {
                if saved_insns.get(&tid).copied() == Some(record) {
                    saved_insns.remove(&tid);
                }
            });
            SinglestepReleaseOutcome::Released
        }
        PtraceSinglestepState::Armed => {
            let Ok(current_insn) = ptrace_read_singlestep_insn_unlocked(aspace, record.addr) else {
                return SinglestepReleaseOutcome::RestoreFailed;
            };
            if current_insn != SINGLESTEP_BREAKPOINT_INSN {
                // Code within the same mapping was overwritten after the
                // breakpoint was planted; drop our stale occupancy without
                // clobbering the modified instruction.
                tracee.with_ptrace_ss_saved_insns(|saved_insns| {
                    if saved_insns.get(&tid).copied() == Some(record) {
                        saved_insns.remove(&tid);
                    }
                });
                return if expected_ip.is_some() {
                    SinglestepReleaseOutcome::NotMatched
                } else {
                    SinglestepReleaseOutcome::Released
                };
            }

            let shared = tracee.with_ptrace_ss_saved_insns(|saved_insns| {
                let shared = saved_insns.iter().any(|(&other_tid, other)| {
                    other_tid != tid
                        && other.addr == record.addr
                        && other.mapping == record.mapping
                        && other.state == PtraceSinglestepState::Armed
                });
                if shared {
                    if saved_insns.get(&tid).copied() == Some(record) {
                        saved_insns.remove(&tid);
                    }
                    return true;
                }
                false
            });
            if shared {
                return SinglestepReleaseOutcome::Released;
            }

            if write_insn(aspace, record.addr, record.orig_insn).is_err() {
                return SinglestepReleaseOutcome::RestoreFailed;
            }
            if sync_text(aspace, record.addr).is_err() {
                // The original instruction is already written back; record
                // `SyncPending` so later retries only retry icache sync and
                // never overwrite subsequent code modifications.
                tracee.with_ptrace_ss_saved_insns(|saved_insns| {
                    if let Some(entry) = saved_insns.get_mut(&tid)
                        && *entry == record
                    {
                        entry.state = PtraceSinglestepState::SyncPending;
                    }
                });
                return SinglestepReleaseOutcome::RestoreFailed;
            }

            tracee.with_ptrace_ss_saved_insns(|saved_insns| {
                if saved_insns.get(&tid).copied() == Some(record) {
                    saved_insns.remove(&tid);
                }
            });
            SinglestepReleaseOutcome::Released
        }
    }
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
fn release_singlestep_breakpoint_locked(
    tracee: &ProcessData,
    aspace: &mut AddrSpace,
    tid: TidNumber,
    expected_ip: Option<usize>,
) -> SinglestepReleaseOutcome {
    release_singlestep_breakpoint_with(
        tracee,
        aspace,
        tid,
        expected_ip,
        ptrace_write_singlestep_insn_unlocked,
        |aspace, addr| {
            aspace.sync_modified_text(VirtAddr::from_usize(addr), SINGLESTEP_BREAKPOINT_LEN)
        },
    )
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
pub fn ptrace_setup_singlestep(
    tracee: &ProcessData,
    tid: TidNumber,
    uctx: &mut ax_cpu::user::UserContext,
) {
    let Ok(aspace) = tracee.pin_aspace() else {
        tracee.with_ptrace_ss_saved_insns(|saved_insns| {
            saved_insns.remove(&tid);
        });
        return;
    };
    let mut aspace = aspace.lock();

    if release_singlestep_breakpoint_locked(tracee, &mut aspace, tid, None)
        == SinglestepReleaseOutcome::RestoreFailed
    {
        return;
    }

    let Some(next_insn_addr) = ptrace_singlestep_next_pc_unlocked(&mut aspace, uctx) else {
        return;
    };
    let Some(mapping) = ptrace_singlestep_mapping_id_unlocked(&aspace, next_insn_addr) else {
        return;
    };
    let Ok(orig_insn) = ptrace_read_singlestep_insn_unlocked(&mut aspace, next_insn_addr) else {
        return;
    };

    if orig_insn == SINGLESTEP_BREAKPOINT_INSN {
        // Reuse an existing breakpoint only when another stepping thread holds
        // an Armed record for the exact same `(mapping, addr)`; ignore stale
        // mappings and `SyncPending` entries, and leave native breakpoints
        // untouched.
        let reused = tracee.with_ptrace_ss_saved_insns(|saved_insns| {
            let existing_orig = saved_insns.iter().find_map(|(&other_tid, other)| {
                (other_tid != tid
                    && other.addr == next_insn_addr
                    && other.mapping == mapping
                    && other.state == PtraceSinglestepState::Armed)
                    .then_some(other.orig_insn)
            });
            if let Some(saved_orig) = existing_orig {
                saved_insns.insert(
                    tid,
                    PtraceSinglestepBreakpoint {
                        addr: next_insn_addr,
                        orig_insn: saved_orig,
                        mapping,
                        state: PtraceSinglestepState::Armed,
                    },
                );
                return true;
            }
            false
        });
        if reused {
            let _ = aspace.sync_modified_text(
                VirtAddr::from_usize(next_insn_addr),
                SINGLESTEP_BREAKPOINT_LEN,
            );
        }
        return;
    }

    if ptrace_write_singlestep_insn_unlocked(
        &mut aspace,
        next_insn_addr,
        SINGLESTEP_BREAKPOINT_INSN,
    )
    .is_err()
    {
        return;
    }
    tracee.with_ptrace_ss_saved_insns(|saved_insns| {
        // The non-breakpoint instruction we just read proves any prior Armed
        // occupancy at `(mapping, addr)` was already overwritten; drop those
        // obsolete records so every Armed holder at this slot agrees on
        // `orig_insn`.
        saved_insns.retain(|_, record| {
            !(record.addr == next_insn_addr
                && record.mapping == mapping
                && record.state == PtraceSinglestepState::Armed)
        });
        saved_insns.insert(
            tid,
            PtraceSinglestepBreakpoint {
                addr: next_insn_addr,
                orig_insn,
                mapping,
                state: PtraceSinglestepState::Armed,
            },
        );
    });
    let _ = aspace.sync_modified_text(
        VirtAddr::from_usize(next_insn_addr),
        SINGLESTEP_BREAKPOINT_LEN,
    );
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
pub(crate) fn ptrace_complete_singlestep_breakpoint_if_at_ip_with(
    tracee: &ProcessData,
    target: &Arc<PidIdentity>,
    uctx: &ax_cpu::user::UserContext,
    write_insn: impl FnMut(&mut AddrSpace, usize, usize) -> StarryResult,
    sync_text: impl FnMut(&AddrSpace, usize) -> StarryResult,
) -> bool {
    if !tracee.has_any_ptrace_ss_saved_insn() {
        return false;
    }
    let tid = TidNumber::from(target.root_number());
    let ip = uctx.ip();
    let Ok(aspace) = tracee.pin_aspace() else {
        tracee.with_ptrace_ss_saved_insns(|saved_insns| {
            saved_insns.remove(&tid);
        });
        return false;
    };

    let outcome = {
        let mut aspace = aspace.lock();
        release_singlestep_breakpoint_with(
            tracee,
            &mut aspace,
            tid,
            Some(ip),
            write_insn,
            sync_text,
        )
    };

    match outcome {
        SinglestepReleaseOutcome::NotMatched => false,
        SinglestepReleaseOutcome::Released => {
            tracee.clear_ptrace_singlestep_for(target);
            true
        }
        SinglestepReleaseOutcome::RestoreFailed => true,
    }
}

/// Completes a software single-step when `target` holds a saved breakpoint at
/// the current user PC.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
pub fn ptrace_complete_singlestep_breakpoint_if_at_ip(
    tracee: &ProcessData,
    target: &Arc<PidIdentity>,
    uctx: &mut ax_cpu::user::UserContext,
) -> bool {
    ptrace_complete_singlestep_breakpoint_if_at_ip_with(
        tracee,
        target,
        uctx,
        ptrace_write_singlestep_insn_unlocked,
        |aspace, addr| {
            aspace.sync_modified_text(VirtAddr::from_usize(addr), SINGLESTEP_BREAKPOINT_LEN)
        },
    )
}

/// Cancels any pending software single-step breakpoint occupied by `tid`.
///
/// Must be called without holding `traced_threads` or `stops`.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
pub(crate) fn ptrace_cancel_singlestep_breakpoint(tracee: &ProcessData, tid: TidNumber) {
    if !tracee.has_any_ptrace_ss_saved_insn() {
        return;
    }
    let Ok(aspace) = tracee.pin_aspace() else {
        tracee.with_ptrace_ss_saved_insns(|saved_insns| {
            saved_insns.remove(&tid);
        });
        return;
    };
    let mut aspace = aspace.lock();
    let _ = release_singlestep_breakpoint_locked(tracee, &mut aspace, tid, None);
}

/// Cancels pending software single-step breakpoints occupied by `tids` under
/// one `aspace` lock acquisition.
///
/// Must be called without holding `traced_threads` or `stops`.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
pub(crate) fn ptrace_cancel_singlestep_breakpoints(tracee: &ProcessData, tids: &[TidNumber]) {
    if tids.is_empty() || !tracee.has_any_ptrace_ss_saved_insn() {
        return;
    }
    let Ok(aspace) = tracee.pin_aspace() else {
        tracee.with_ptrace_ss_saved_insns(|saved_insns| {
            for &tid in tids {
                saved_insns.remove(&tid);
            }
        });
        return;
    };
    let mut aspace = aspace.lock();
    for &tid in tids {
        let _ = release_singlestep_breakpoint_locked(tracee, &mut aspace, tid, None);
    }
}

/// Cancels all pending software single-step breakpoints on `tracee`.
///
/// Must be called without holding `traced_threads` or `stops`.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
pub(crate) fn ptrace_cancel_all_singlestep_breakpoints(tracee: &ProcessData) {
    if !tracee.has_any_ptrace_ss_saved_insn() {
        return;
    }
    let Ok(aspace) = tracee.pin_aspace() else {
        tracee.with_ptrace_ss_saved_insns(|saved_insns| {
            saved_insns.clear();
        });
        return;
    };
    let mut aspace = aspace.lock();
    let tids: Vec<TidNumber> =
        tracee.with_ptrace_ss_saved_insns(|saved_insns| saved_insns.keys().copied().collect());
    for tid in tids {
        let _ = release_singlestep_breakpoint_locked(tracee, &mut aspace, tid, None);
    }
}

/// Outcome of inspecting `uctx.ip()` for another thread's active temporary
/// software single-step breakpoint before entering user space.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PtraceReturnPrep {
    /// Current PC does not hold a foreign temporary breakpoint (or a foreign
    /// PC-relative instruction was emulated while continuing without stop).
    NoForeignBreakpoint,
    /// Current PC held a foreign temporary breakpoint and an out-of-line slot
    /// (`[orig_insn, break_insn]`) is armed in `uctx.ip()`.
    XolArmed,
    /// Current PC held a foreign temporary breakpoint over a PC-relative or
    /// control-flow instruction while `want_singlestep` was true; the
    /// instruction was emulated in `uctx`, single-step was cleared, and the
    /// caller should publish the single-step `SIGTRAP` stop immediately.
    EmulatedStepStop,
}

/// Action required in `user.rs` immediately after `uctx.enter()` returns from
/// an out-of-line single-step slot.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PtraceXolReturnAction {
    /// No active XOL step completed (or XOL was aborted on fault/IRQ and `ip`
    /// has already been restored to `orig_pc`); handle the return normally.
    Normal,
    /// Out-of-line instruction executed once for a `PTRACE_CONT`/untraced
    /// thread; `ip` is now `return_pc` and no `SIGTRAP` should be delivered.
    Continue,
    /// Out-of-line instruction executed once for a `PTRACE_SINGLESTEP` thread;
    /// `ip` is now `return_pc`, single-step has been cleared, and the caller
    /// should deliver one `SIGTRAP` stop.
    SingleStepStop,
    /// Out-of-line `ecall`/`syscall` executed for a `PTRACE_SINGLESTEP` thread;
    /// `ip` is now `return_pc`, run normal syscall handling and then deliver
    /// the single-step `SIGTRAP` stop on syscall completion.
    SyscallWithStepStop,
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
fn find_foreign_armed_breakpoint_unlocked(
    tracee: &ProcessData,
    aspace: &mut AddrSpace,
    tid: TidNumber,
    addr: usize,
) -> Option<(PtraceSinglestepMappingId, usize)> {
    let mapping = ptrace_singlestep_mapping_id_unlocked(aspace, addr)?;
    let current_insn = ptrace_read_singlestep_insn_unlocked(aspace, addr).ok()?;
    if current_insn != SINGLESTEP_BREAKPOINT_INSN {
        return None;
    }
    let orig_slot = tracee.with_ptrace_ss_saved_insns(|saved_insns| {
        saved_insns.iter().find_map(|(&other_tid, other)| {
            (other_tid != tid
                && other.addr == addr
                && other.mapping == mapping
                && other.state == PtraceSinglestepState::Armed)
                .then_some(other.orig_insn)
        })
    })?;
    Some((mapping, orig_slot))
}

#[cfg(target_arch = "riscv64")]
fn decode_foreign_orig_insn_unlocked(
    tracee: &ProcessData,
    aspace: &mut AddrSpace,
    addr: usize,
    orig_slot: usize,
) -> Option<(u32, usize)> {
    let lo = orig_slot as u16;
    if lo == EBREAK_INSN {
        return None;
    }
    let len = riscv_insn_len(lo);
    if len == 2 {
        return Some((u32::from(lo), 2));
    }
    let hi_addr = addr.checked_add(2)?;
    let raw_hi = ptrace_read_u16_unlocked(aspace, hi_addr).ok()?;
    let hi = if raw_hi == EBREAK_INSN {
        if let Some(hi_mapping) = ptrace_singlestep_mapping_id_unlocked(aspace, hi_addr) {
            tracee
                .with_ptrace_ss_saved_insns(|saved_insns| {
                    saved_insns.values().find_map(|rec| {
                        (rec.addr == hi_addr
                            && rec.mapping == hi_mapping
                            && rec.state == PtraceSinglestepState::Armed)
                            .then_some(rec.orig_insn as u16)
                    })
                })
                .unwrap_or(raw_hi)
        } else {
            raw_hi
        }
    } else {
        raw_hi
    };
    let full = u32::from(lo) | (u32::from(hi) << 16);
    if full == EBREAK32_INSN {
        return None;
    }
    Some((full, 4))
}

#[cfg(target_arch = "loongarch64")]
fn decode_foreign_orig_insn_unlocked(
    _tracee: &ProcessData,
    _aspace: &mut AddrSpace,
    _addr: usize,
    orig_slot: usize,
) -> Option<(u32, usize)> {
    let insn = orig_slot as u32;
    // Any native `break` instruction (opcode bits 31..15 == 0x0054) must trap
    // natively rather than being emulated or skipped as a foreign step.
    if (insn >> 15) == 0x0054 {
        return None;
    }
    Some((insn, 4))
}

/// Returns whether `uctx.ip()` currently points at another thread's active
/// temporary single-step breakpoint (and not a native program breakpoint).
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
pub(crate) fn ptrace_is_foreign_singlestep_breakpoint_at_ip(
    tracee: &ProcessData,
    tid: TidNumber,
    uctx: &ax_cpu::user::UserContext,
) -> bool {
    if !tracee.has_any_ptrace_ss_saved_insn() {
        return false;
    }
    let Ok(aspace) = tracee.pin_aspace() else {
        return false;
    };
    let mut aspace = aspace.lock();
    let pc = uctx.ip();
    let Some((_, orig_slot)) = find_foreign_armed_breakpoint_unlocked(tracee, &mut aspace, tid, pc)
    else {
        return false;
    };
    decode_foreign_orig_insn_unlocked(tracee, &mut aspace, pc, orig_slot).is_some()
}

/// Ensures the process has a valid lazy `[ptrace-xol]` user-RX page mapped in
/// `aspace` and reserves one 16-byte XOL slot for `tid`.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
fn alloc_ptrace_xol_slot_unlocked(
    tracee: &ProcessData,
    aspace: &mut AddrSpace,
    tid: TidNumber,
) -> Option<(ax_memory_addr::VirtAddr, usize, crate::mm::AddressSpaceId)> {
    let space_id = aspace.address_space_id();
    let existing = tracee.with_ptrace_singlestep_table(|table| {
        let _ = table.release_xol_step(tid);
        table.xol_page
    });
    let page_valid = existing.is_some_and(|page| {
        page.space_id == space_id
            && aspace
                .find_area_snapshot(page.base)
                .is_some_and(|vma| vma.group.id == page.mapping_id)
    });

    if !page_valid {
        let base = crate::kprobe::map_user_exec_xol_page(aspace, "[ptrace-xol]").ok()?;
        let mapping_id = aspace.find_area_snapshot(base)?.group.id;
        tracee.with_ptrace_singlestep_table(|table| {
            table.xol_page = Some(PtraceXolPage {
                space_id,
                mapping_id,
                base,
                used_slots: [0; 4],
            });
            table.xol_steps.retain(|_, step| step.space_id == space_id);
        });
    }

    tracee.with_ptrace_singlestep_table(|table| {
        let page = table.xol_page.as_mut()?;
        let (slot_index, slot_va) = page.alloc_slot()?;
        Some((slot_va, slot_index, space_id))
    })
}

/// Prepares a return to user space when `uctx.ip()` may hold another thread's
/// active temporary software single-step breakpoint.
///
/// Reuses the existing `(AddressSpaceId, MappingId, source_offset)` mapping
/// identity and `ss_saved_insn` table under strict `aspace -> ss_saved_insn`
/// lock order. PC-relative and control-flow instructions are emulated directly
/// on `uctx`; all other instructions execute once out-of-line in a lazily
/// allocated `[ptrace-xol]` user-RX slot (`[orig_insn, break_insn]`).
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
pub(crate) fn ptrace_prepare_return_to_user(
    tracee: &ProcessData,
    target: &Arc<PidIdentity>,
    tid: TidNumber,
    uctx: &mut ax_cpu::user::UserContext,
    want_singlestep: bool,
) -> PtraceReturnPrep {
    if !tracee.has_any_ptrace_ss_saved_insn() {
        return PtraceReturnPrep::NoForeignBreakpoint;
    }
    let Ok(aspace) = tracee.pin_aspace() else {
        return PtraceReturnPrep::NoForeignBreakpoint;
    };

    let mut aspace = aspace.lock();
    // Bound consecutive PC-relative emulations in case a tight loop of branches
    // crosses multiple foreign breakpoints in one `PTRACE_CONT` return.
    for _ in 0..8 {
        let pc = uctx.ip();
        let Some((_, orig_slot)) =
            find_foreign_armed_breakpoint_unlocked(tracee, &mut aspace, tid, pc)
        else {
            return PtraceReturnPrep::NoForeignBreakpoint;
        };
        let Some((orig_insn, orig_len)) =
            decode_foreign_orig_insn_unlocked(tracee, &mut aspace, pc, orig_slot)
        else {
            return PtraceReturnPrep::NoForeignBreakpoint;
        };

        if try_emulate_pc_relative_or_branch(orig_insn, orig_len, pc, uctx) {
            if want_singlestep {
                drop(aspace);
                tracee.clear_ptrace_singlestep_for(target);
                return PtraceReturnPrep::EmulatedStepStop;
            }
            continue;
        }

        let Some((slot_va, slot_index, space_id)) =
            alloc_ptrace_xol_slot_unlocked(tracee, &mut aspace, tid)
        else {
            return PtraceReturnPrep::NoForeignBreakpoint;
        };

        let mut slot_bytes = [0u8; 8];
        let total_len = encode_xol_slot(orig_insn, orig_len, &mut slot_bytes);
        if aspace.write(slot_va, &slot_bytes[..total_len]).is_err()
            || aspace.sync_modified_text(slot_va, total_len).is_err()
        {
            tracee.with_ptrace_singlestep_table(|table| {
                if let Some(page) = table.xol_page.as_mut()
                    && page.space_id == space_id
                {
                    page.free_slot(slot_index);
                }
            });
            return PtraceReturnPrep::NoForeignBreakpoint;
        }

        let trap_va = VirtAddr::from_usize(slot_va.as_usize() + orig_len);
        let return_pc = pc.wrapping_add(orig_len);
        tracee.with_ptrace_singlestep_table(|table| {
            table.xol_steps.insert(
                tid,
                PtraceXolStep {
                    space_id,
                    slot_index,
                    slot_va,
                    trap_va,
                    orig_pc: pc,
                    return_pc,
                    stop_after_step: want_singlestep,
                },
            );
        });
        uctx.set_ip(slot_va.as_usize());
        return PtraceReturnPrep::XolArmed;
    }

    PtraceReturnPrep::NoForeignBreakpoint
}

/// Fixes up `uctx.ip()` and releases any active out-of-line step slot
/// immediately after `uctx.enter()` returns to kernel mode.
#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
pub(crate) fn ptrace_handle_xol_return(
    tracee: &ProcessData,
    target: &Arc<PidIdentity>,
    tid: TidNumber,
    uctx: &mut ax_cpu::user::UserContext,
    exception_kind: ax_cpu::user::ExceptionKind,
    is_syscall: bool,
) -> PtraceXolReturnAction {
    let Some(step) = tracee.take_ptrace_xol_step(tid) else {
        return PtraceXolReturnAction::Normal;
    };

    let ip = uctx.ip();
    if is_syscall && ip == step.trap_va.as_usize() {
        uctx.set_ip(step.return_pc);
        return if step.stop_after_step {
            PtraceXolReturnAction::SyscallWithStepStop
        } else {
            PtraceXolReturnAction::Normal
        };
    }

    if matches!(exception_kind, ax_cpu::user::ExceptionKind::Breakpoint)
        && ip == step.trap_va.as_usize()
    {
        uctx.set_ip(step.return_pc);
        return if step.stop_after_step {
            tracee.clear_ptrace_singlestep_for(target);
            PtraceXolReturnAction::SingleStepStop
        } else {
            PtraceXolReturnAction::Continue
        };
    }

    // Any IRQ, page fault, or synchronous fault during the XOL slot must see
    // the original user PC so the internal `[ptrace-xol]` VA never leaks.
    if ip == step.slot_va.as_usize() {
        uctx.set_ip(step.orig_pc);
    } else if ip == step.trap_va.as_usize() {
        uctx.set_ip(step.return_pc);
    }
    PtraceXolReturnAction::Normal
}

#[cfg(target_arch = "riscv64")]
fn encode_xol_slot(orig_insn: u32, orig_len: usize, out: &mut [u8; 8]) -> usize {
    if orig_len == 2 {
        out[0..2].copy_from_slice(&(orig_insn as u16).to_ne_bytes());
        out[2..4].copy_from_slice(&EBREAK_INSN.to_ne_bytes());
        4
    } else {
        out[0..4].copy_from_slice(&orig_insn.to_ne_bytes());
        out[4..6].copy_from_slice(&EBREAK_INSN.to_ne_bytes());
        6
    }
}

#[cfg(target_arch = "loongarch64")]
fn encode_xol_slot(orig_insn: u32, _orig_len: usize, out: &mut [u8; 8]) -> usize {
    out[0..4].copy_from_slice(&orig_insn.to_ne_bytes());
    out[4..8].copy_from_slice(&LOONGARCH_BREAK_INSN.to_ne_bytes());
    8
}

#[cfg(target_arch = "riscv64")]
fn try_emulate_pc_relative_or_branch(
    insn: u32,
    insn_len: usize,
    pc: usize,
    uctx: &mut ax_cpu::user::UserContext,
) -> bool {
    if insn_len == 2 {
        let c = insn as u16;
        let quadrant = c & 0x3;
        let funct3 = (c >> 13) & 0x7;
        match (quadrant, funct3) {
            // RV64C: C.J (0x5), C.BEQZ (0x6), C.BNEZ (0x7). (0x1 is C.ADDIW.)
            (0x1, 0x5..=0x7) => {
                let next_pc = riscv_compressed_next_pc(c, pc, uctx);
                uctx.set_ip(next_pc);
                return true;
            }
            // C.JR / C.JALR share quadrant=2, funct3=4, rs2=0, rs1!=0.
            (0x2, 0x4) => {
                let rs1 = ((c >> 7) & 0x1f) as usize;
                let rs2 = ((c >> 2) & 0x1f) as usize;
                if rs1 != 0 && rs2 == 0 {
                    let next_pc = riscv_reg(uctx, rs1) & !0x1;
                    if ((c >> 12) & 0x1) != 0 {
                        riscv_set_reg(uctx, 1, pc.wrapping_add(2));
                    }
                    uctx.set_ip(next_pc);
                    return true;
                }
            }
            _ => {}
        }
        return false;
    }

    match insn & 0x7f {
        // AUIPC rd, imm20
        0x17 => {
            let rd = ((insn >> 7) & 0x1f) as usize;
            let imm = ((insn & 0xffff_f000) as i32) as isize;
            riscv_set_reg(uctx, rd, riscv_add_pc(pc, imm));
            uctx.set_ip(pc.wrapping_add(4));
            true
        }
        // Conditional branches (BEQ/BNE/BLT/BGE/BLTU/BGEU)
        0x63 => {
            let next_pc = riscv_next_pc(insn, 4, pc, uctx);
            uctx.set_ip(next_pc);
            true
        }
        // JALR rd, rs1, imm12 (compute target before writing rd in case rd == rs1)
        0x67 => {
            let rd = ((insn >> 7) & 0x1f) as usize;
            let next_pc = riscv_next_pc(insn, 4, pc, uctx);
            riscv_set_reg(uctx, rd, pc.wrapping_add(4));
            uctx.set_ip(next_pc);
            true
        }
        // JAL rd, imm20
        0x6f => {
            let rd = ((insn >> 7) & 0x1f) as usize;
            let next_pc = riscv_next_pc(insn, 4, pc, uctx);
            riscv_set_reg(uctx, rd, pc.wrapping_add(4));
            uctx.set_ip(next_pc);
            true
        }
        _ => false,
    }
}

#[cfg(target_arch = "loongarch64")]
fn try_emulate_pc_relative_or_branch(
    insn: u32,
    _insn_len: usize,
    pc: usize,
    uctx: &mut ax_cpu::user::UserContext,
) -> bool {
    // PCADDI (0x0c), PCALAU12I (0x0d), PCADDU12I (0x0e), PCADDU18I (0x0f).
    match insn >> 25 {
        0x0c => {
            let rd = (insn & 0x1f) as usize;
            let offset = ptrace_sign_extend((insn >> 5) & 0x000f_ffff, 20) << 2;
            loongarch_set_reg(uctx, rd, ptrace_add_offset(pc, offset));
            uctx.set_ip(pc.wrapping_add(4));
            return true;
        }
        0x0d => {
            let rd = (insn & 0x1f) as usize;
            let offset = ptrace_sign_extend((insn >> 5) & 0x000f_ffff, 20) << 12;
            loongarch_set_reg(uctx, rd, ptrace_add_offset(pc & !0xfffusize, offset));
            uctx.set_ip(pc.wrapping_add(4));
            return true;
        }
        0x0e => {
            let rd = (insn & 0x1f) as usize;
            let offset = ptrace_sign_extend((insn >> 5) & 0x000f_ffff, 20) << 12;
            loongarch_set_reg(uctx, rd, ptrace_add_offset(pc, offset));
            uctx.set_ip(pc.wrapping_add(4));
            return true;
        }
        0x0f => {
            let rd = (insn & 0x1f) as usize;
            let offset = ptrace_sign_extend((insn >> 5) & 0x000f_ffff, 20) << 18;
            loongarch_set_reg(uctx, rd, ptrace_add_offset(pc, offset));
            uctx.set_ip(pc.wrapping_add(4));
            return true;
        }
        _ => {}
    }

    match insn >> 26 {
        // BEQZ / BNEZ / BEQ / BNE / BLT / BGE / BLTU / BGEU / B
        0x10 | 0x11 | 0x14 | 0x16..=0x1b => {
            let next_pc = loongarch_next_pc(insn, pc, uctx);
            uctx.set_ip(next_pc);
            true
        }
        // BCEQZ / BCNEZ (floating-point condition flag branch)
        0x12 => {
            let cj = ((insn >> 5) & 0x7) as usize;
            let is_nonzero = ((insn >> 8) & 0x1) != 0;
            let fcc_bit = crate::task::capture_current_fp_for_ptrace()
                .is_some_and(|fp| (fp.fcc[cj] & 1) != 0);
            let imm = ((insn & 0x1f) << 16) | ((insn >> 10) & 0xffff);
            let next_pc = if fcc_bit == is_nonzero {
                ptrace_add_offset(pc, ptrace_sign_extend(imm, 21) << 2)
            } else {
                pc.wrapping_add(4)
            };
            uctx.set_ip(next_pc);
            true
        }
        // JIRL rd, rj, offs16 (compute target before writing rd in case rd == rj)
        0x13 => {
            let rd = (insn & 0x1f) as usize;
            let next_pc = loongarch_next_pc(insn, pc, uctx);
            loongarch_set_reg(uctx, rd, pc.wrapping_add(4));
            uctx.set_ip(next_pc);
            true
        }
        // BL offs26 (writes link register r1)
        0x15 => {
            let next_pc = loongarch_next_pc(insn, pc, uctx);
            loongarch_set_reg(uctx, 1, pc.wrapping_add(4));
            uctx.set_ip(next_pc);
            true
        }
        _ => false,
    }
}

#[cfg(target_arch = "riscv64")]
fn riscv_insn_len(first_half: u16) -> usize {
    if first_half & 0x3 != 0x3 { 2 } else { 4 }
}

#[cfg(target_arch = "riscv64")]
fn riscv_next_pc(insn: u32, insn_len: usize, pc: usize, uctx: &ax_cpu::user::UserContext) -> usize {
    if insn_len == 2 {
        return riscv_compressed_next_pc(insn as u16, pc, uctx);
    }

    match insn & 0x7f {
        0x63 => {
            let rs1 = ((insn >> 15) & 0x1f) as usize;
            let rs2 = ((insn >> 20) & 0x1f) as usize;
            let lhs = riscv_reg(uctx, rs1);
            let rhs = riscv_reg(uctx, rs2);
            let take = match (insn >> 12) & 0x7 {
                0x0 => lhs == rhs,
                0x1 => lhs != rhs,
                0x4 => (lhs as isize) < (rhs as isize),
                0x5 => (lhs as isize) >= (rhs as isize),
                0x6 => lhs < rhs,
                0x7 => lhs >= rhs,
                _ => false,
            };
            if take {
                riscv_add_pc(
                    pc,
                    riscv_sign_extend(
                        (((insn >> 31) & 0x1) << 12)
                            | (((insn >> 7) & 0x1) << 11)
                            | (((insn >> 25) & 0x3f) << 5)
                            | (((insn >> 8) & 0xf) << 1),
                        13,
                    ),
                )
            } else {
                pc + 4
            }
        }
        0x67 => {
            let rs1 = ((insn >> 15) & 0x1f) as usize;
            let imm = riscv_sign_extend((insn >> 20) & 0xfff, 12);
            riscv_add_pc(riscv_reg(uctx, rs1), imm) & !0x1
        }
        0x6f => riscv_add_pc(
            pc,
            riscv_sign_extend(
                (((insn >> 31) & 0x1) << 20)
                    | (((insn >> 12) & 0xff) << 12)
                    | (((insn >> 20) & 0x1) << 11)
                    | (((insn >> 21) & 0x3ff) << 1),
                21,
            ),
        ),
        _ => pc + 4,
    }
}

#[cfg(target_arch = "riscv64")]
fn riscv_compressed_next_pc(insn: u16, pc: usize, uctx: &ax_cpu::user::UserContext) -> usize {
    let quadrant = insn & 0x3;
    let funct3 = (insn >> 13) & 0x7;

    if quadrant == 0x1 {
        match funct3 {
            // On RV64C, funct3 == 0x1 is C.ADDIW (not C.JAL); only 0x5 is C.J.
            0x5 => {
                return riscv_add_pc(pc, riscv_sign_extend(riscv_cj_imm(insn) as u32, 12));
            }
            0x6 | 0x7 => {
                let rs1 = 8 + (((insn >> 7) & 0x7) as usize);
                let take = if funct3 == 0x6 {
                    riscv_reg(uctx, rs1) == 0
                } else {
                    riscv_reg(uctx, rs1) != 0
                };
                return if take {
                    riscv_add_pc(pc, riscv_sign_extend(riscv_cb_imm(insn) as u32, 9))
                } else {
                    pc + 2
                };
            }
            _ => {}
        }
    }

    if quadrant == 0x2 && funct3 == 0x4 {
        let rs1 = ((insn >> 7) & 0x1f) as usize;
        let rs2 = ((insn >> 2) & 0x1f) as usize;
        if rs1 != 0 && rs2 == 0 {
            return riscv_reg(uctx, rs1);
        }
    }

    pc + 2
}

#[cfg(target_arch = "riscv64")]
fn riscv_cj_imm(insn: u16) -> u16 {
    (((insn >> 12) & 0x1) << 11)
        | (((insn >> 11) & 0x1) << 4)
        | (((insn >> 9) & 0x3) << 8)
        | (((insn >> 8) & 0x1) << 10)
        | (((insn >> 7) & 0x1) << 6)
        | (((insn >> 6) & 0x1) << 7)
        | (((insn >> 3) & 0x7) << 1)
        | (((insn >> 2) & 0x1) << 5)
}

#[cfg(target_arch = "riscv64")]
fn riscv_cb_imm(insn: u16) -> u16 {
    (((insn >> 12) & 0x1) << 8)
        | (((insn >> 10) & 0x3) << 3)
        | (((insn >> 5) & 0x3) << 6)
        | (((insn >> 3) & 0x3) << 1)
        | (((insn >> 2) & 0x1) << 5)
}

#[cfg(target_arch = "riscv64")]
fn riscv_sign_extend(value: u32, bits: u32) -> isize {
    let shift = usize::BITS - bits;
    ((value as usize) << shift) as isize >> shift
}

#[cfg(target_arch = "riscv64")]
fn riscv_add_pc(base: usize, offset: isize) -> usize {
    if offset >= 0 {
        base.wrapping_add(offset as usize)
    } else {
        base.wrapping_sub((-offset) as usize)
    }
}

#[cfg(target_arch = "riscv64")]
fn riscv_reg(uctx: &ax_cpu::user::UserContext, index: usize) -> usize {
    match index {
        0 => 0,
        1 => uctx.regs.ra,
        2 => uctx.regs.sp,
        3 => uctx.regs.gp,
        4 => uctx.regs.tp,
        5 => uctx.regs.t0,
        6 => uctx.regs.t1,
        7 => uctx.regs.t2,
        8 => uctx.regs.s0,
        9 => uctx.regs.s1,
        10 => uctx.regs.a0,
        11 => uctx.regs.a1,
        12 => uctx.regs.a2,
        13 => uctx.regs.a3,
        14 => uctx.regs.a4,
        15 => uctx.regs.a5,
        16 => uctx.regs.a6,
        17 => uctx.regs.a7,
        18 => uctx.regs.s2,
        19 => uctx.regs.s3,
        20 => uctx.regs.s4,
        21 => uctx.regs.s5,
        22 => uctx.regs.s6,
        23 => uctx.regs.s7,
        24 => uctx.regs.s8,
        25 => uctx.regs.s9,
        26 => uctx.regs.s10,
        27 => uctx.regs.s11,
        28 => uctx.regs.t3,
        29 => uctx.regs.t4,
        30 => uctx.regs.t5,
        31 => uctx.regs.t6,
        _ => 0,
    }
}

#[cfg(target_arch = "riscv64")]
fn riscv_set_reg(uctx: &mut ax_cpu::user::UserContext, index: usize, value: usize) {
    match index {
        0 => {}
        1 => uctx.regs.ra = value,
        2 => uctx.regs.sp = value,
        3 => uctx.regs.gp = value,
        4 => uctx.regs.tp = value,
        5 => uctx.regs.t0 = value,
        6 => uctx.regs.t1 = value,
        7 => uctx.regs.t2 = value,
        8 => uctx.regs.s0 = value,
        9 => uctx.regs.s1 = value,
        10 => uctx.regs.a0 = value,
        11 => uctx.regs.a1 = value,
        12 => uctx.regs.a2 = value,
        13 => uctx.regs.a3 = value,
        14 => uctx.regs.a4 = value,
        15 => uctx.regs.a5 = value,
        16 => uctx.regs.a6 = value,
        17 => uctx.regs.a7 = value,
        18 => uctx.regs.s2 = value,
        19 => uctx.regs.s3 = value,
        20 => uctx.regs.s4 = value,
        21 => uctx.regs.s5 = value,
        22 => uctx.regs.s6 = value,
        23 => uctx.regs.s7 = value,
        24 => uctx.regs.s8 = value,
        25 => uctx.regs.s9 = value,
        26 => uctx.regs.s10 = value,
        27 => uctx.regs.s11 = value,
        28 => uctx.regs.t3 = value,
        29 => uctx.regs.t4 = value,
        30 => uctx.regs.t5 = value,
        31 => uctx.regs.t6 = value,
        _ => {}
    }
}

#[cfg(target_arch = "loongarch64")]
fn ptrace_sign_extend(value: u32, bits: u32) -> isize {
    let shift = usize::BITS - bits;
    ((value as usize) << shift) as isize >> shift
}

#[cfg(target_arch = "loongarch64")]
fn ptrace_add_offset(base: usize, offset: isize) -> usize {
    if offset >= 0 {
        base.wrapping_add(offset as usize)
    } else {
        base.wrapping_sub((-offset) as usize)
    }
}

#[cfg(target_arch = "loongarch64")]
fn loongarch_next_pc(insn: u32, pc: usize, uctx: &ax_cpu::user::UserContext) -> usize {
    match insn >> 26 {
        0x10 | 0x11 => {
            let rj = ((insn >> 5) & 0x1f) as usize;
            let imm = ((insn & 0x1f) << 16) | ((insn >> 10) & 0xffff);
            let is_nonzero = insn >> 26 == 0x11;
            let take = (loongarch_reg(uctx, rj) != 0) == is_nonzero;
            if take {
                ptrace_add_offset(pc, ptrace_sign_extend(imm, 21) << 2)
            } else {
                pc.wrapping_add(4)
            }
        }
        0x13 => {
            let rj = ((insn >> 5) & 0x1f) as usize;
            let offset = ptrace_sign_extend((insn >> 10) & 0xffff, 16) << 2;
            ptrace_add_offset(loongarch_reg(uctx, rj), offset)
        }
        0x14 | 0x15 => {
            let imm = ((insn & 0x3ff) << 16) | ((insn >> 10) & 0xffff);
            ptrace_add_offset(pc, ptrace_sign_extend(imm, 26) << 2)
        }
        0x16..=0x1b => {
            let rj = ((insn >> 5) & 0x1f) as usize;
            let rd = (insn & 0x1f) as usize;
            let lhs = loongarch_reg(uctx, rj);
            let rhs = loongarch_reg(uctx, rd);
            let take = match insn >> 26 {
                0x16 => lhs == rhs,
                0x17 => lhs != rhs,
                0x18 => (lhs as isize) < (rhs as isize),
                0x19 => (lhs as isize) >= (rhs as isize),
                0x1a => lhs < rhs,
                0x1b => lhs >= rhs,
                _ => false,
            };
            let offset = ptrace_sign_extend((insn >> 10) & 0xffff, 16) << 2;
            if take {
                ptrace_add_offset(pc, offset)
            } else {
                pc.wrapping_add(4)
            }
        }
        _ => pc.wrapping_add(4),
    }
}

#[cfg(target_arch = "loongarch64")]
fn loongarch_reg(uctx: &ax_cpu::user::UserContext, index: usize) -> usize {
    match index {
        0 => 0,
        1 => uctx.regs.ra,
        2 => uctx.regs.tp,
        3 => uctx.regs.sp,
        4 => uctx.regs.a0,
        5 => uctx.regs.a1,
        6 => uctx.regs.a2,
        7 => uctx.regs.a3,
        8 => uctx.regs.a4,
        9 => uctx.regs.a5,
        10 => uctx.regs.a6,
        11 => uctx.regs.a7,
        12 => uctx.regs.t0,
        13 => uctx.regs.t1,
        14 => uctx.regs.t2,
        15 => uctx.regs.t3,
        16 => uctx.regs.t4,
        17 => uctx.regs.t5,
        18 => uctx.regs.t6,
        19 => uctx.regs.t7,
        20 => uctx.regs.t8,
        21 => uctx.regs.u0,
        22 => uctx.regs.fp,
        23 => uctx.regs.s0,
        24 => uctx.regs.s1,
        25 => uctx.regs.s2,
        26 => uctx.regs.s3,
        27 => uctx.regs.s4,
        28 => uctx.regs.s5,
        29 => uctx.regs.s6,
        30 => uctx.regs.s7,
        31 => uctx.regs.s8,
        _ => 0,
    }
}

#[cfg(target_arch = "loongarch64")]
fn loongarch_set_reg(uctx: &mut ax_cpu::user::UserContext, index: usize, value: usize) {
    match index {
        0 => {}
        1 => uctx.regs.ra = value,
        2 => uctx.regs.tp = value,
        3 => uctx.regs.sp = value,
        4 => uctx.regs.a0 = value,
        5 => uctx.regs.a1 = value,
        6 => uctx.regs.a2 = value,
        7 => uctx.regs.a3 = value,
        8 => uctx.regs.a4 = value,
        9 => uctx.regs.a5 = value,
        10 => uctx.regs.a6 = value,
        11 => uctx.regs.a7 = value,
        12 => uctx.regs.t0 = value,
        13 => uctx.regs.t1 = value,
        14 => uctx.regs.t2 = value,
        15 => uctx.regs.t3 = value,
        16 => uctx.regs.t4 = value,
        17 => uctx.regs.t5 = value,
        18 => uctx.regs.t6 = value,
        19 => uctx.regs.t7 = value,
        20 => uctx.regs.t8 = value,
        21 => uctx.regs.u0 = value,
        22 => uctx.regs.fp = value,
        23 => uctx.regs.s0 = value,
        24 => uctx.regs.s1 = value,
        25 => uctx.regs.s2 = value,
        26 => uctx.regs.s3 = value,
        27 => uctx.regs.s4 = value,
        28 => uctx.regs.s5 = value,
        29 => uctx.regs.s6 = value,
        30 => uctx.regs.s7 = value,
        31 => uctx.regs.s8 = value,
        _ => {}
    }
}

#[cfg(target_arch = "riscv64")]
fn ptrace_read_u16_unlocked(aspace: &mut AddrSpace, addr: usize) -> StarryResult<u16> {
    ptrace_populate_remote_range(aspace, addr, size_of::<u16>(), MappingFlags::READ)?;
    let mut bytes = [0u8; size_of::<u16>()];
    aspace.read(VirtAddr::from_usize(addr), &mut bytes)?;
    Ok(u16::from_ne_bytes(bytes))
}

#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]
fn ptrace_read_u32_unlocked(aspace: &mut AddrSpace, addr: usize) -> StarryResult<u32> {
    ptrace_populate_remote_range(aspace, addr, size_of::<u32>(), MappingFlags::READ)?;
    let mut bytes = [0u8; size_of::<u32>()];
    aspace.read(VirtAddr::from_usize(addr), &mut bytes)?;
    Ok(u32::from_ne_bytes(bytes))
}

#[cfg(target_arch = "riscv64")]
fn ptrace_write_u16_unlocked(aspace: &mut AddrSpace, addr: usize, data: u16) -> StarryResult {
    ptrace_populate_remote_range(aspace, addr, size_of::<u16>(), MappingFlags::WRITE)?;
    aspace.write(VirtAddr::from_usize(addr), &data.to_ne_bytes())?;
    Ok(())
}

#[cfg(target_arch = "loongarch64")]
fn ptrace_write_u32_unlocked(aspace: &mut AddrSpace, addr: usize, data: u32) -> StarryResult {
    ptrace_populate_remote_range(aspace, addr, size_of::<u32>(), MappingFlags::WRITE)?;
    aspace.write(VirtAddr::from_usize(addr), &data.to_ne_bytes())?;
    Ok(())
}

pub fn ptrace_inherit_clone(
    parent: &ProcessData,
    parent_identity: &Arc<PidIdentity>,
    child_proc: &ProcessData,
    child_identity: &Arc<PidIdentity>,
    event: u32,
    initial_uctx: &ax_cpu::user::UserContext,
) -> bool {
    let option_flag = match event {
        PTRACE_EVENT_FORK => PTRACE_O_TRACEFORK,
        PTRACE_EVENT_VFORK => PTRACE_O_TRACEVFORK,
        PTRACE_EVENT_CLONE => PTRACE_O_TRACECLONE,
        _ => return false,
    };
    let Some(inheritance) =
        parent.prepare_ptrace_clone_inheritance(parent_identity, option_flag, event)
    else {
        return false;
    };
    parent.commit_ptrace_clone_inheritance(&inheritance, child_proc, child_identity, initial_uctx)
}

pub fn ptrace_notify_exec(tracee_identity: &Arc<PidIdentity>, former_tid: PidSnapshot) -> bool {
    let Some(task) = tracee_identity.live_task() else {
        return false;
    };
    let tracee = &task.as_thread().proc_data;
    tracee.queue_ptrace_pid_event_if_option(
        tracee_identity,
        PTRACE_O_TRACEEXEC,
        PTRACE_EVENT_EXEC,
        former_tid,
    )
}

pub fn ptrace_notify_exit(tracee_identity: &Arc<PidIdentity>, exit_code: i32) -> bool {
    let Some(task) = tracee_identity.live_task() else {
        return false;
    };
    let tracee = &task.as_thread().proc_data;
    tracee.queue_ptrace_event_if_option(
        tracee_identity,
        PTRACE_O_TRACEEXIT,
        PTRACE_EVENT_EXIT,
        exit_code as usize,
    )
}

pub fn ptrace_notify_vfork_done(
    parent_tgid: TgidNumber,
    parent_identity: &Arc<PidIdentity>,
    child_identity: &PidIdentity,
) -> bool {
    let Ok(parent) = get_process_data_by_number(parent_tgid) else {
        return false;
    };
    parent.queue_ptrace_pid_event_if_option(
        parent_identity,
        PTRACE_O_TRACEVFORKDONE,
        PTRACE_EVENT_VFORK_DONE,
        child_identity.snapshot(),
    )
}

#[cfg(target_arch = "riscv64")]
impl From<&ax_cpu::user::UserContext> for RiscvUserRegs {
    fn from(uctx: &ax_cpu::user::UserContext) -> Self {
        let r = &uctx.regs;
        Self {
            pc: uctx.sepc,
            ra: r.ra,
            sp: r.sp,
            gp: r.gp,
            tp: r.tp,
            t0: r.t0,
            t1: r.t1,
            t2: r.t2,
            s0: r.s0,
            s1: r.s1,
            a0: r.a0,
            a1: r.a1,
            a2: r.a2,
            a3: r.a3,
            a4: r.a4,
            a5: r.a5,
            a6: r.a6,
            a7: r.a7,
            s2: r.s2,
            s3: r.s3,
            s4: r.s4,
            s5: r.s5,
            s6: r.s6,
            s7: r.s7,
            s8: r.s8,
            s9: r.s9,
            s10: r.s10,
            s11: r.s11,
            t3: r.t3,
            t4: r.t4,
            t5: r.t5,
            t6: r.t6,
        }
    }
}

#[cfg(target_arch = "riscv64")]
impl RiscvUserRegs {
    fn write_to(&self, uctx: &mut ax_cpu::user::UserContext) -> StarryResult<()> {
        uctx.sepc = self.pc;
        let r = &mut uctx.regs;
        r.ra = self.ra;
        r.sp = self.sp;
        r.gp = self.gp;
        r.tp = self.tp;
        r.t0 = self.t0;
        r.t1 = self.t1;
        r.t2 = self.t2;
        r.s0 = self.s0;
        r.s1 = self.s1;
        r.a0 = self.a0;
        r.a1 = self.a1;
        r.a2 = self.a2;
        r.a3 = self.a3;
        r.a4 = self.a4;
        r.a5 = self.a5;
        r.a6 = self.a6;
        r.a7 = self.a7;
        r.s2 = self.s2;
        r.s3 = self.s3;
        r.s4 = self.s4;
        r.s5 = self.s5;
        r.s6 = self.s6;
        r.s7 = self.s7;
        r.s8 = self.s8;
        r.s9 = self.s9;
        r.s10 = self.s10;
        r.s11 = self.s11;
        r.t3 = self.t3;
        r.t4 = self.t4;
        r.t5 = self.t5;
        r.t6 = self.t6;
        Ok(())
    }
}

#[cfg(target_arch = "riscv64")]
impl From<PtraceStopFpData> for RiscvFpRegs {
    fn from(data: PtraceStopFpData) -> Self {
        Self {
            f: data.regs,
            fcsr: data.fcsr,
        }
    }
}

#[cfg(target_arch = "riscv64")]
impl From<RiscvFpRegs> for PtraceStopFpData {
    fn from(regs: RiscvFpRegs) -> Self {
        Self {
            regs: regs.f,
            fcsr: regs.fcsr,
        }
    }
}

#[cfg(target_arch = "aarch64")]
impl From<&ax_cpu::user::UserContext> for Aarch64UserRegs {
    fn from(uctx: &ax_cpu::user::UserContext) -> Self {
        Self {
            regs: uctx.x,
            sp: uctx.sp,
            pc: uctx.elr,
            pstate: uctx.user_visible_spsr(),
        }
    }
}

#[cfg(target_arch = "aarch64")]
impl Aarch64UserRegs {
    fn write_to(&self, uctx: &mut ax_cpu::user::UserContext) -> StarryResult<()> {
        let mut updated = *uctx;
        updated.x = self.regs;
        updated.sp = self.sp;
        updated.elr = self.pc;
        updated.spsr = self.pstate;
        let _ = updated.clear_single_step_after_debug();
        if !updated.has_interruptible_user_return_mode() {
            return Err(StarryError::InvalidInput);
        }
        *uctx = updated;
        Ok(())
    }
}

#[cfg(target_arch = "aarch64")]
impl From<PtraceStopFpData> for Aarch64FpRegs {
    fn from(data: PtraceStopFpData) -> Self {
        Self {
            vregs: data.regs,
            fpsr: data.fpsr,
            fpcr: data.fpcr,
            __reserved: [0; 2],
        }
    }
}

#[cfg(target_arch = "aarch64")]
impl From<Aarch64FpRegs> for PtraceStopFpData {
    fn from(regs: Aarch64FpRegs) -> Self {
        Self {
            regs: regs.vregs,
            fpcr: regs.fpcr,
            fpsr: regs.fpsr,
        }
    }
}

#[cfg(target_arch = "loongarch64")]
impl From<&ax_cpu::user::UserContext> for LoongarchUserRegs {
    fn from(uctx: &ax_cpu::user::UserContext) -> Self {
        let r = &uctx.regs;
        Self {
            regs: [
                r.zero as u64,
                r.ra as u64,
                r.tp as u64,
                r.sp as u64,
                r.a0 as u64,
                r.a1 as u64,
                r.a2 as u64,
                r.a3 as u64,
                r.a4 as u64,
                r.a5 as u64,
                r.a6 as u64,
                r.a7 as u64,
                r.t0 as u64,
                r.t1 as u64,
                r.t2 as u64,
                r.t3 as u64,
                r.t4 as u64,
                r.t5 as u64,
                r.t6 as u64,
                r.t7 as u64,
                r.t8 as u64,
                r.u0 as u64,
                r.fp as u64,
                r.s0 as u64,
                r.s1 as u64,
                r.s2 as u64,
                r.s3 as u64,
                r.s4 as u64,
                r.s5 as u64,
                r.s6 as u64,
                r.s7 as u64,
                r.s8 as u64,
            ],
            orig_a0: r.a0 as u64,
            csr_era: uctx.era as u64,
            csr_badv: 0,
            reserved: [0; 10],
        }
    }
}

#[cfg(target_arch = "loongarch64")]
impl LoongarchUserRegs {
    fn write_to(&self, uctx: &mut ax_cpu::user::UserContext) -> StarryResult<()> {
        let r = &mut uctx.regs;
        r.zero = 0;
        r.ra = self.regs[1] as usize;
        r.tp = self.regs[2] as usize;
        r.sp = self.regs[3] as usize;
        r.a0 = self.regs[4] as usize;
        r.a1 = self.regs[5] as usize;
        r.a2 = self.regs[6] as usize;
        r.a3 = self.regs[7] as usize;
        r.a4 = self.regs[8] as usize;
        r.a5 = self.regs[9] as usize;
        r.a6 = self.regs[10] as usize;
        r.a7 = self.regs[11] as usize;
        r.t0 = self.regs[12] as usize;
        r.t1 = self.regs[13] as usize;
        r.t2 = self.regs[14] as usize;
        r.t3 = self.regs[15] as usize;
        r.t4 = self.regs[16] as usize;
        r.t5 = self.regs[17] as usize;
        r.t6 = self.regs[18] as usize;
        r.t7 = self.regs[19] as usize;
        r.t8 = self.regs[20] as usize;
        r.u0 = self.regs[21] as usize;
        r.fp = self.regs[22] as usize;
        r.s0 = self.regs[23] as usize;
        r.s1 = self.regs[24] as usize;
        r.s2 = self.regs[25] as usize;
        r.s3 = self.regs[26] as usize;
        r.s4 = self.regs[27] as usize;
        r.s5 = self.regs[28] as usize;
        r.s6 = self.regs[29] as usize;
        r.s7 = self.regs[30] as usize;
        r.s8 = self.regs[31] as usize;
        uctx.era = self.csr_era as usize;
        Ok(())
    }
}

#[cfg(target_arch = "loongarch64")]
impl From<PtraceStopFpData> for LoongarchFpRegs {
    fn from(data: PtraceStopFpData) -> Self {
        Self {
            fpr: data.regs,
            fcc: loongarch_pack_fcc(data.fcc),
            fcsr: data.fcsr,
        }
    }
}

#[cfg(target_arch = "loongarch64")]
impl From<LoongarchFpRegs> for PtraceStopFpData {
    fn from(regs: LoongarchFpRegs) -> Self {
        Self {
            regs: regs.fpr,
            fp_high: [0; 32],
            fp_lasx_hi0: [0; 32],
            fp_lasx_hi1: [0; 32],
            fcc: loongarch_unpack_fcc(regs.fcc),
            fcsr: regs.fcsr,
        }
    }
}

#[cfg(target_arch = "loongarch64")]
fn loongarch_pack_fcc(fcc: [u8; 8]) -> u64 {
    let mut packed = 0u64;
    for (idx, value) in fcc.into_iter().enumerate() {
        packed |= (value as u64) << (idx * 8);
    }
    packed
}

#[cfg(target_arch = "loongarch64")]
fn loongarch_unpack_fcc(packed: u64) -> [u8; 8] {
    let mut fcc = [0u8; 8];
    for (idx, value) in fcc.iter_mut().enumerate() {
        *value = ((packed >> (idx * 8)) & 0xff) as u8;
    }
    fcc
}

#[cfg(target_arch = "x86_64")]
impl From<PtraceStopFpData> for X8664FpRegs {
    fn from(data: PtraceStopFpData) -> Self {
        Self(*data.0.fxsave_area())
    }
}

// ---------------------------------------------------------------------------
// x86_64 user-area constants and PEEKUSER/POKEUSER helpers
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
const X86_64_USER_DEBUGREG_OFFSET: usize = 848;
#[cfg(target_arch = "x86_64")]
const X86_64_USER_DEBUGREG_COUNT: usize = 8;
#[cfg(target_arch = "x86_64")]
const X86_64_USER_DEBUGREG_END: usize =
    X86_64_USER_DEBUGREG_OFFSET + X86_64_USER_DEBUGREG_COUNT * size_of::<u64>();
#[cfg(target_arch = "x86_64")]
const X86_64_USER_AREA_SIZE: usize = X86_64_USER_DEBUGREG_END;
#[cfg(target_arch = "x86_64")]
const X86_64_USER_FPVALID_OFFSET: usize = size_of::<X8664UserRegs>();
#[cfg(target_arch = "x86_64")]
const X86_64_USER_I387_OFFSET: usize = 224;
#[cfg(target_arch = "x86_64")]
const X86_64_USER_TSIZE_OFFSET: usize = 736;
#[cfg(target_arch = "x86_64")]
const X86_64_USER_DSIZE_OFFSET: usize = 744;
#[cfg(target_arch = "x86_64")]
const X86_64_USER_SSIZE_OFFSET: usize = 752;
#[cfg(target_arch = "x86_64")]
const X86_64_USER_START_CODE_OFFSET: usize = 760;
#[cfg(target_arch = "x86_64")]
const X86_64_USER_START_STACK_OFFSET: usize = 768;
#[cfg(target_arch = "x86_64")]
const X86_64_USER_SIGNAL_OFFSET: usize = 776;
#[cfg(target_arch = "x86_64")]
const X86_64_USER_RESERVED_OFFSET: usize = 784;
#[cfg(target_arch = "x86_64")]
const X86_64_USER_AR0_OFFSET: usize = 792;
#[cfg(target_arch = "x86_64")]
const X86_64_USER_FPSTATE_OFFSET: usize = 800;
#[cfg(target_arch = "x86_64")]
const X86_64_USER_MAGIC_OFFSET: usize = 808;
#[cfg(target_arch = "x86_64")]
const X86_64_USER_COMM_OFFSET: usize = 816;
#[cfg(target_arch = "x86_64")]
const X86_64_USER_COMM_SIZE: usize = 32;

#[cfg(target_arch = "x86_64")]
fn ptrace_user_word_range_x86_64(offset: usize) -> StarryResult<core::ops::Range<usize>> {
    let word_size = size_of::<u64>();
    let end = offset
        .checked_add(word_size)
        .ok_or_else(|| StarryError::from(Errno::EIO))?;
    if !offset.is_multiple_of(word_size) || end > X86_64_USER_AREA_SIZE {
        return Err(StarryError::from(Errno::EIO));
    }
    Ok(offset..end)
}

#[cfg(target_arch = "x86_64")]
fn ptrace_peekuser(
    current: &UserTaskRef,
    pid: PtraceTarget,
    addr: usize,
    data: usize,
) -> StarryResult<isize> {
    if data == 0 {
        return Err(StarryError::InvalidInput);
    }
    let range = ptrace_user_word_range_x86_64(addr)?;
    let user = ptrace_read_stopped_user_area_x86_64(current, pid)?;
    let value = u64::from_ne_bytes(user[range].try_into().unwrap()) as usize;
    (data as *mut usize).vm_write(current, value)?;
    Ok(0)
}

#[cfg(target_arch = "x86_64")]
fn ptrace_pokeuser(
    current: &UserTaskRef,
    pid: PtraceTarget,
    addr: usize,
    data: usize,
) -> StarryResult<isize> {
    let range = ptrace_user_word_range_x86_64(addr)?;
    if range.start >= X86_64_USER_DEBUGREG_OFFSET && range.end <= X86_64_USER_DEBUGREG_END {
        let _ = (pid, data);
        return Err(StarryError::from(Errno::EIO));
    }
    if range.end > size_of::<X8664UserRegs>() {
        return Err(StarryError::from(Errno::EIO));
    }
    let tracer = current.as_thread().proc_data.identity();
    let (tracee, target_identity, _tid) = ptrace_tracee_by_pid_or_tid(current, pid)?;
    match tracee.update_ptrace_stop_user_regs_for_tracer(
        &target_identity,
        &tracer,
        None,
        |uctx, kind| {
        let mut regs = arch_user_regs_from_parts(uctx, *kind);
        let bytes = unsafe {
            slice::from_raw_parts_mut(
                (&mut regs as *mut ArchUserRegs).cast::<u8>(),
                size_of::<ArchUserRegs>(),
            )
        };
        bytes[range].copy_from_slice(&(data as u64).to_ne_bytes());
        apply_arch_user_regs_to_stop(&regs, uctx, kind)
    }) {
        Ok(_) => Ok(0),
        Err(
            crate::task::PtraceStopUpdateError::NotActive
            | crate::task::PtraceStopUpdateError::StaleStop,
        ) => Err(StarryError::from(Errno::ESRCH)),
        Err(crate::task::PtraceStopUpdateError::Invalid(err)) => Err(err),
    }
}

#[cfg(target_arch = "x86_64")]
fn ptrace_read_stopped_user_area_x86_64(
    current: &UserTaskRef,
    pid: PtraceTarget,
) -> StarryResult<[u8; X86_64_USER_AREA_SIZE]> {
    let (tracee, regs) = ptrace_read_stopped_user_regs_with_tracee(current, pid)?;
    let mut user = [0u8; X86_64_USER_AREA_SIZE];
    let regs_bytes = unsafe {
        slice::from_raw_parts(
            (&regs as *const ArchUserRegs).cast::<u8>(),
            size_of::<ArchUserRegs>(),
        )
    };
    user[..size_of::<ArchUserRegs>()].copy_from_slice(regs_bytes);

    user[X86_64_USER_FPVALID_OFFSET..X86_64_USER_FPVALID_OFFSET + size_of::<u32>()]
        .copy_from_slice(&1u32.to_ne_bytes());

    let mut start_code = usize::MAX;
    let mut end_code = 0usize;
    let mut data_size = 0usize;
    let mut stack_size = 0usize;
    let mut start_stack = regs.rsp as usize;
    let aspace = tracee.pin_aspace()?;
    let mm = aspace.lock();
    for area in mm.vma_inspection_records()? {
        let flags = area.flags();
        if flags.contains(MappingFlags::EXECUTE) {
            start_code = start_code.min(area.start().as_usize());
            end_code = end_code.max(area.end().as_usize());
        } else if flags.contains(MappingFlags::WRITE) {
            data_size = data_size.saturating_add(area.size());
        }
        if area.file_info().path == "[stack]" {
            stack_size = area.size();
            start_stack = area.end().as_usize();
        }
    }
    let text_size = if start_code == usize::MAX {
        0
    } else {
        end_code.saturating_sub(start_code)
    };

    let write_u64 = |buf: &mut [u8; X86_64_USER_AREA_SIZE], offset: usize, value: u64| {
        buf[offset..offset + size_of::<u64>()].copy_from_slice(&value.to_ne_bytes());
    };
    let write_i32 = |buf: &mut [u8; X86_64_USER_AREA_SIZE], offset: usize, value: i32| {
        buf[offset..offset + size_of::<i32>()].copy_from_slice(&value.to_ne_bytes());
    };

    write_u64(
        &mut user,
        X86_64_USER_TSIZE_OFFSET,
        (text_size / PAGE_SIZE_4K) as u64,
    );
    write_u64(
        &mut user,
        X86_64_USER_DSIZE_OFFSET,
        (data_size / PAGE_SIZE_4K) as u64,
    );
    write_u64(
        &mut user,
        X86_64_USER_SSIZE_OFFSET,
        (stack_size / PAGE_SIZE_4K) as u64,
    );
    write_u64(
        &mut user,
        X86_64_USER_START_CODE_OFFSET,
        if start_code == usize::MAX {
            0
        } else {
            start_code as u64
        },
    );
    write_u64(
        &mut user,
        X86_64_USER_START_STACK_OFFSET,
        start_stack as u64,
    );
    write_u64(&mut user, X86_64_USER_AR0_OFFSET, 0);
    write_u64(
        &mut user,
        X86_64_USER_FPSTATE_OFFSET,
        X86_64_USER_I387_OFFSET as u64,
    );
    write_u64(&mut user, X86_64_USER_MAGIC_OFFSET, 0);
    write_i32(&mut user, X86_64_USER_RESERVED_OFFSET, 0);
    write_u64(&mut user, X86_64_USER_SIGNAL_OFFSET, 0);

    if let Some(tid) = tracee.proc.threads().into_iter().next()
        && let Ok(task) = crate::task::get_task_by_number(tid)
    {
        let name = task.name();
        let copy_len = name.len().min(X86_64_USER_COMM_SIZE.saturating_sub(1));
        user[X86_64_USER_COMM_OFFSET..X86_64_USER_COMM_OFFSET + copy_len]
            .copy_from_slice(&name.as_bytes()[..copy_len]);
    }

    Ok(user)
}

#[cfg(not(target_arch = "x86_64"))]
fn ptrace_peekuser(
    _current: &UserTaskRef,
    _pid: PtraceTarget,
    _addr: usize,
    _data: usize,
) -> StarryResult<isize> {
    Err(StarryError::Unsupported)
}

#[cfg(not(target_arch = "x86_64"))]
fn ptrace_pokeuser(
    _current: &UserTaskRef,
    _pid: PtraceTarget,
    _addr: usize,
    _data: usize,
) -> StarryResult<isize> {
    Err(StarryError::Unsupported)
}

// ---------------------------------------------------------------------------
// x86_64 X8664UserRegs ↔ UserContext conversions
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
fn sanitize_ptrace_x86_64_eflags(new_eflags: u64, current_eflags: u64) -> u64 {
    const CF: u64 = 1 << 0;
    const PF: u64 = 1 << 2;
    const AF: u64 = 1 << 4;
    const ZF: u64 = 1 << 6;
    const SF: u64 = 1 << 7;
    const TF: u64 = 1 << 8;
    const DF: u64 = 1 << 10;
    const OF: u64 = 1 << 11;
    const RF: u64 = 1 << 16;
    const AC: u64 = 1 << 18;
    const ID: u64 = 1 << 21;
    const USER_WRITABLE_MASK: u64 = CF | PF | AF | ZF | SF | TF | DF | OF | RF | AC | ID;
    const RESERVED_BIT1: u64 = 1 << 1;

    (current_eflags & !USER_WRITABLE_MASK) | (new_eflags & USER_WRITABLE_MASK) | RESERVED_BIT1
}

#[cfg(target_arch = "x86_64")]
impl From<&ax_cpu::user::UserContext> for X8664UserRegs {
    fn from(uctx: &ax_cpu::user::UserContext) -> Self {
        Self {
            r15: uctx.regs.r15,
            r14: uctx.regs.r14,
            r13: uctx.regs.r13,
            r12: uctx.regs.r12,
            rbp: uctx.regs.rbp,
            rbx: uctx.regs.rbx,
            r11: uctx.regs.r11,
            r10: uctx.regs.r10,
            r9: uctx.regs.r9,
            r8: uctx.regs.r8,
            rax: uctx.regs.rax,
            rcx: uctx.regs.rcx,
            rdx: uctx.regs.rdx,
            rsi: uctx.regs.rsi,
            rdi: uctx.regs.rdi,
            orig_rax: uctx.regs.rax,
            rip: uctx.rip,
            cs: uctx.cs,
            eflags: uctx.rflags,
            rsp: uctx.rsp,
            ss: uctx.ss,
            fs_base: uctx.fs_base,
            gs_base: uctx.gs_base,
            ds: 0,
            es: 0,
            fs: 0,
            gs: 0,
        }
    }
}

#[cfg(target_arch = "x86_64")]
impl X8664UserRegs {
    fn write_to(&self, uctx: &mut ax_cpu::user::UserContext) -> StarryResult<()> {
        if self.cs != uctx.cs || self.ss != uctx.ss {
            return Err(StarryError::from(Errno::EINVAL));
        }

        uctx.regs.r15 = self.r15;
        uctx.regs.r14 = self.r14;
        uctx.regs.r13 = self.r13;
        uctx.regs.r12 = self.r12;
        uctx.regs.rbp = self.rbp;
        uctx.regs.rbx = self.rbx;
        uctx.regs.r11 = self.r11;
        uctx.regs.r10 = self.r10;
        uctx.regs.r9 = self.r9;
        uctx.regs.r8 = self.r8;
        uctx.regs.rax = self.rax;
        uctx.regs.rcx = self.rcx;
        uctx.regs.rdx = self.rdx;
        uctx.regs.rsi = self.rsi;
        uctx.regs.rdi = self.rdi;
        uctx.rip = self.rip;
        uctx.rflags = sanitize_ptrace_x86_64_eflags(self.eflags, uctx.rflags);
        uctx.rsp = self.rsp;
        uctx.fs_base = self.fs_base;
        uctx.gs_base = self.gs_base;
        Ok(())
    }
}
