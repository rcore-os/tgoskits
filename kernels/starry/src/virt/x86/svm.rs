//! AMD SVM execution on the calling CPU. No user copy, allocation or sleeping
//! operation is permitted between `EFER.SVME` enablement and restore.

use alloc::sync::Arc;
use core::{
    arch::x86_64::__cpuid,
    sync::atomic::{AtomicU32, Ordering},
};

use ax_cpu::{
    PhysAddr,
    virtualization::{
        Backend, Exit as HardwareExit, GuestXstate, PerCpu, Readable, SvmControlMemory,
        SvmExitCode, SvmExitInfo, SvmIntercept, Vcpu, VcpuControlMemory, VirtualizationError,
        VmcbCrIntercept, VmcbExceptionIntercept, VmcbImage, VmcbNestedControl, VmcbSegment,
        Writeable, XstateLayout,
    },
};
use ax_memory_addr::PAGE_SIZE_4K as PAGE;
use axvm_execution::{
    Backend as ExecutionBackend, CpuSet, HostOps, IoReadExit, IoWriteExit, NestedPageFaultExit,
    RetirementFailure, RetirementStep,
};
use axvm_types::{AccessWidth, GuestPhysAddr, MappingFlags, Port};
use kvm_uapi::{KvmDtable as Table, KvmRegs as Regs, KvmSegment as Segment, KvmSregs as Sregs};

use super::{
    EntryFailure, Exit, State, X86Exit,
    pages::Pages,
    state::{self, from_vmcb_segment, vmcb_attr},
};
use crate::{Errno, StarryError, StarryResult, sync::PreemptIrqSaveGuard};

const CPUID_EXT_MAX: u32 = 0x8000_0000;
const CPUID_SVM_REV: u32 = 0x8000_000a;
const SVM_FEAT_NP: u32 = 1 << 0;
const SVM_FEAT_NRIPS: u32 = 1 << 3;
const SVM_REQUIRED_FEATURES: u32 = SVM_FEAT_NP | SVM_FEAT_NRIPS;
const MSR_VM_CR: u32 = 0xc001_0114;
const VM_CR_SVMDIS: u64 = 1 << 4;

const CR0_PE: u64 = 1 << 0;
const CR0_ET: u64 = 1 << 4;
const CR0_NW: u64 = 1 << 29;
const CR0_CD: u64 = 1 << 30;
const CR0_PG: u64 = 1 << 31;
const CR0_DEFINED_MASK: u64 = 0xe005_003f;

const CR4_32BIT_MASK: u64 = 0x7ff;
const EFER_SVME: u64 = 1 << 12;

const RFLAGS_RESERVED_ONE: u64 = 1 << 1;
const RFLAGS_VM: u64 = 1 << 17;
const RESET_DR6: u64 = 0xffff_0ff0;
const RESET_DR7: u64 = 0x0000_0400;

const SVM_INT_CTL_V_IRQ: u32 = 1 << 8;
const SVM_INT_CTL_V_INTR_PRIO_MASK: u32 = 0xf << 16;
const SVM_INT_CTL_V_IGN_TPR: u32 = 1 << 20;
const SVM_INT_CTL_V_INTR_MASKING: u32 = 1 << 24;
const SVM_INT_STATE_SHADOW: u32 = 1 << 0;

const EVENTINJ_VALID: u32 = 1 << 31;
const EVENTINJ_ERROR_VALID: u32 = 1 << 11;
const EVENTINJ_TYPE_MASK: u32 = 0x7 << 8;
const EVENTINJ_TYPE_INTR: u32 = 0 << 8;
const EVENTINJ_TYPE_EXCP: u32 = 3 << 8;
const EVENTINJ_TYPE_SOFT: u32 = 4 << 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SvmCaps {
    max_guest_asid: u32,
}

/// Decodes raw AMD SVM capability leaves (`CPUID.8000_0000H`, `CPUID.8000_000AH`,
/// and `MSR_VM_CR`).
///
/// Requires unlocked SVM (`VM_CR.SVMDIS == 0`), at least one non-zero guest
/// ASID (ASID 0 is host-reserved per AMD64 APM Vol. 2 §15.16), hardware Nested
/// Paging (`NP`), and Next-RIP Save (`NRIPS`, AMD64 APM Vol. 2 §15.10.2) so
/// intercepted instructions advance `RIP` without guessing instruction lengths.
const fn decode_svm_caps(
    ext_max_eax: u32,
    rev_ebx: u32,
    rev_edx: u32,
    vm_cr: u64,
) -> Option<SvmCaps> {
    if ext_max_eax < CPUID_SVM_REV
        || rev_ebx < 2
        || rev_edx & SVM_REQUIRED_FEATURES != SVM_REQUIRED_FEATURES
        || vm_cr & VM_CR_SVMDIS != 0
    {
        return None;
    }
    Some(SvmCaps {
        max_guest_asid: rev_ebx - 1,
    })
}

/// Queries unlocked AMD SVM, Nested Paging, and `NRIPS` capabilities on the calling CPU.
fn local_svm_caps() -> Option<SvmCaps> {
    let _pin = PreemptIrqSaveGuard::new();
    if Backend::detect() != Some(Backend::Svm) {
        return None;
    }
    let ext_max_eax = __cpuid(CPUID_EXT_MAX).eax;
    if ext_max_eax < CPUID_SVM_REV {
        return None;
    }
    let leaf = __cpuid(CPUID_SVM_REV);
    // SAFETY: CPL0 with preemption and local IRQs disabled after confirming
    // `CPUID.8000_0001H:ECX.SVM` is implemented on this processor.
    let vm_cr = unsafe { x86::msr::rdmsr(MSR_VM_CR) };
    decode_svm_caps(ext_max_eax, leaf.ebx, leaf.edx, vm_cr)
}

pub(crate) fn available() -> bool {
    local_svm_caps().is_some()
}

struct AsidAllocator {
    next: AtomicU32,
}

impl AsidAllocator {
    const fn new() -> Self {
        Self {
            next: AtomicU32::new(0),
        }
    }

    fn allocate(&self, max_guest_asid: u32) -> u32 {
        let span = max_guest_asid.max(1);
        // Relaxed is sufficient: only unique counter progression is needed,
        // and `ax-cpu` issues `VmcbTlbControl::FlushAll` on every `VMRUN`.
        let seq = self.next.fetch_add(1, Ordering::Relaxed);
        (seq % span) + 1
    }
}

static GLOBAL_ASIDS: AsidAllocator = AsidAllocator::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SvmException {
    vector: u8,
    error_code: Option<u32>,
}

impl SvmException {
    const fn general_protection() -> Self {
        Self {
            vector: 13,
            error_code: Some(0),
        }
    }
}

// Publish a CPU only after the SVM capability check on that CPU. PerCpu
// enables EFER.SVME + VM_HSAVE_PA inside the common binding and restores
// the saved host MSRs before unpinning.
impl HostOps for Cpu {
    fn with_pin<R>(&mut self, operation: impl FnOnce(&mut Self, usize) -> R) -> R {
        let _guard = PreemptIrqSaveGuard::new();
        let id = ax_percpu::this_cpu_id();
        if !self.cpus.enabled(id) && available() {
            self.cpus.mark_enabled(id);
        }
        operation(self, id)
    }
}

/// Only the stopped state crosses a scheduling or ownership boundary.
pub(crate) struct Cpu {
    cpu: Vcpu<Pages>,
    local: PerCpu<Pages>,
    cpus: Arc<CpuSet>,
    guest_asid: u32,
    pending_exception: Option<SvmException>,
    pub(super) state: State,
}

// SAFETY: the vCPU mutex serializes access. The HSAVE lease in `local` is
// inactive between `with_bound` calls. IRQs and preemption stay disabled
// across `enable -> load -> run -> invalidate -> unload -> disable`, so an
// active `PerCpu` never migrates. All control pages reside in the permanent
// direct WB mapping, and `ax-cpu` clears its temporary xstate pointer on exit.
unsafe impl Send for Cpu {}

fn device_error(e: VirtualizationError) -> StarryError {
    warn!("KVM SVM control: {e:?}");
    Errno::EIO.into()
}

impl ExecutionBackend for Cpu {
    type Error = VirtualizationError;

    fn enable(&mut self) -> Result<(), Self::Error> {
        // SAFETY: `with_bound` pins this CPU at CPL0 with local IRQs masked.
        unsafe { self.local.enable() }
    }

    fn load(&mut self) -> Result<(), Self::Error> {
        // SAFETY: this owner holds the enabled CPU and inactive VMCB pages.
        unsafe { self.cpu.bind() }
    }

    fn invalidate(&mut self) -> Result<(), Self::Error> {
        // AMD SVM stops hardware use of the guest ASID/`nCR3` upon `#VMEXIT`,
        // and `ax-cpu` sets `VmcbTlbControl::FlushAll` with `clean_bits = 0`
        // on every `VMRUN` entry before executing any guest instruction.
        Ok(())
    }

    fn unload(&mut self) -> Result<(), Self::Error> {
        // SAFETY: guest execution has stopped on this pinned CPU.
        unsafe { self.cpu.unbind() }
    }

    fn disable(&mut self) -> Result<(), Self::Error> {
        // SAFETY: `load` failed without binding, or `unload` has retired the
        // VMCB binding on the original enabling CPU with IRQs still masked.
        unsafe { self.local.disable() }
    }

    fn retry_cpu(&self, _step: RetirementStep, _error: &VirtualizationError) -> Option<usize> {
        None
    }

    fn retirement_failed(&mut self, failure: RetirementFailure<Self::Error>) -> ! {
        panic!(
            "active SVM binding retained on ASID {}: {failure:?}",
            self.guest_asid
        )
    }
}

impl Cpu {
    pub(super) fn new(cpus: Arc<CpuSet>) -> StarryResult<Self> {
        let caps = local_svm_caps().ok_or(Errno::ENODEV)?;
        let layout = {
            let _pin = PreemptIrqSaveGuard::new();
            // SAFETY: CPL0 execution on an SVM-capable processor with
            // preemption disabled; `bind()` revalidates layout on entry.
            unsafe { XstateLayout::current() }
        };
        let count = layout.byte_len().max(PAGE).div_ceil(PAGE);
        let xstate = GuestXstate::new(layout, Pages::new(count)?, Pages::new(count)?)
            .map_err(device_error)?;
        let controls = SvmControlMemory {
            guest: Pages::new(1)?,
            host: Pages::new(1)?,
            io_permissions: Pages::new(3)?,
            msr_permissions: Pages::new(2)?,
        };
        let mut cpu = {
            let _pin = PreemptIrqSaveGuard::new();
            // SAFETY: all control and xstate pages are freshly allocated,
            // zeroed, disjoint, and inactive on the detected SVM processor.
            unsafe { Vcpu::new(VcpuControlMemory::Svm(controls), xstate) }.map_err(device_error)?
        };
        let local = PerCpu::new(Pages::new(1)?).map_err(device_error)?;
        let guest_asid = GLOBAL_ASIDS.allocate(caps.max_guest_asid);
        let sregs = state::reset();
        configure_initial_vmcb(&mut cpu, guest_asid, &sregs)?;

        Ok(Self {
            cpu,
            local,
            cpus,
            guest_asid,
            pending_exception: None,
            state: State {
                model: super::model::Model::reset(),
                delivered: false,
                interrupt_shadow: false,
                pending_gp: false,
                regs: Regs {
                    rip: 0xfff0,
                    rflags: RFLAGS_RESERVED_ONE,
                    ..Regs::default()
                },
                sregs,
            },
        })
    }

    pub(super) fn set_sregs(&mut self, sregs: Sregs) -> StarryResult {
        validate_sregs(&sregs)?;
        // `CR0.ET` is hardwired to 1 on every SVM-capable processor; store the
        // value the guest will observe so `KVM_GET_SREGS` matches it.
        let sregs = Sregs {
            cr0: sregs.cr0 | CR0_ET,
            ..sregs
        };
        let svm = self.cpu.svm_controls_mut().ok_or(StarryError::BadState)?;
        write_sregs_to_vmcb(&sregs, self.state.regs.rflags, svm.image_mut());
        self.state.sregs = sregs;
        Ok(())
    }

    pub(super) fn enter(
        &mut self,
        root: PhysAddr,
        pending: Option<u8>,
        window: bool,
    ) -> StarryResult<Exit> {
        self.state.delivered = false;
        let caps = local_svm_caps().ok_or(Errno::ENODEV)?;
        if self.guest_asid == 0 || self.guest_asid > caps.max_guest_asid {
            self.guest_asid = GLOBAL_ASIDS.allocate(caps.max_guest_asid);
        }

        self.sync_gprs_to_cpu()?;
        let (queued_event, attempted_irq) = self.prepare_vmcb_for_entry(root, pending, window)?;

        // SAFETY: `Runner::run_on` pins and binds the local processor under
        // D's MM interval, retaining `root` until retirement completes.
        // `ax-cpu` brackets `VMRUN` with `CLGI`/`STGI` and restores host
        // `VMLOAD` and extended state before returning to Rust.
        let exit = match unsafe { self.cpu.run() } {
            Ok(HardwareExit::Svm(exit)) => exit,
            Ok(_) => {
                self.rollback_unentered_events(queued_event);
                self.sync_stopped_blocking();
                return Err(Errno::EIO.into());
            }
            Err(e) => {
                warn!("KVM SVM run: {e:?}");
                self.rollback_unentered_events(queued_event);
                self.sync_stopped_blocking();
                return Err(Errno::EIO.into());
            }
        };

        if let Some(reason) = entry_failure_reason(&exit) {
            self.rollback_unentered_events(queued_event);
            self.sync_stopped_blocking();
            return Ok(Exit::FailEntry(EntryFailure {
                reason,
                cpu: ax_percpu::this_cpu_id() as u32,
            }));
        }

        self.state.model.started = true;
        self.read_state_after_exit(exit.guest_rip)?;
        self.finish_event_delivery(attempted_irq)?;

        let result = self.classify_exit(exit, pending);
        self.sync_stopped_blocking();
        result
    }

    fn sync_gprs_to_cpu(&mut self) -> StarryResult {
        let r = &self.state.regs;
        {
            let g = self.cpu.registers_mut();
            g.rax = r.rax;
            g.rbx = r.rbx;
            g.rcx = r.rcx;
            g.rdx = r.rdx;
            g.rbp = r.rbp;
            g.rsi = r.rsi;
            g.rdi = r.rdi;
            g.r8 = r.r8;
            g.r9 = r.r9;
            g.r10 = r.r10;
            g.r11 = r.r11;
            g.r12 = r.r12;
            g.r13 = r.r13;
            g.r14 = r.r14;
            g.r15 = r.r15;
        }
        let svm = self.cpu.svm_controls_mut().ok_or(StarryError::BadState)?;
        let st = &mut svm.image_mut().state;
        st.rax.set(r.rax);
        st.rsp.set(r.rsp);
        st.rip.set(r.rip);
        st.rflags.set(r.rflags | RFLAGS_RESERVED_ONE);
        Ok(())
    }

    fn prepare_vmcb_for_entry(
        &mut self,
        root: PhysAddr,
        pending: Option<u8>,
        window: bool,
    ) -> StarryResult<(Option<SvmException>, Option<u8>)> {
        self.sync_stopped_blocking();
        let excp = self.pending_exception.take();
        let protected = self.state.sregs.cr0 & CR0_PE != 0;

        let svm = self.cpu.svm_controls_mut().ok_or(StarryError::BadState)?;
        let img = svm.image_mut();

        img.control.nested_cr3.set(root.as_usize() as u64);
        img.control
            .nested_ctl
            .set(VmcbNestedControl::NP_ENABLE.bits());
        img.control.guest_asid.set(self.guest_asid);
        img.control.tsc_offset.set(self.state.model.tsc_offset);
        // AMD64 APM Vol. 2 §15.10.2 leaves `next_rip` unmodified on `#VMEXIT`s
        // that do not record a sequential target; zeroing it before `VMRUN`
        // guarantees non-zero `exit.guest_next_rip` came from this exit.
        img.control.next_rip.set(0);
        img.control.insn_len.set(0);

        img.state.g_pat.set(self.state.model.pat);
        img.state.sysenter_cs.set(self.state.model.sysenter[0]);
        img.state.sysenter_esp.set(self.state.model.sysenter[1]);
        img.state.sysenter_eip.set(self.state.model.sysenter[2]);
        img.state.efer.set(EFER_SVME);
        img.state.cpl.set(effective_cpl(
            self.state.sregs.cr0,
            self.state.regs.rflags,
            self.state.sregs.ss.dpl,
        ));

        // I/O can complete while the VMCB is unbound. Reconcile any cleared
        // instruction shadow before deciding whether to inject an IRQ.
        if !self.state.interrupt_shadow {
            let bits = img.control.int_state.get();
            if bits & SVM_INT_STATE_SHADOW != 0 {
                img.control.int_state.set(bits & !SVM_INT_STATE_SHADOW);
            }
        }
        let shadow = self.state.interrupt_shadow
            || (img.control.int_state.get() & SVM_INT_STATE_SHADOW != 0);
        let inject_irq = if self.state.interrupts_enabled() && !shadow && excp.is_none() {
            pending
        } else {
            None
        };

        let (event_inj, event_err) = encode_event_inj(excp, inject_irq, protected);
        img.control.event_inj.set(event_inj);
        img.control.event_inj_err.set(event_err);

        let cr8 = (self.state.sregs.cr8 as u32) & 0xf;
        let waiting_irq = pending.is_some() && inject_irq.is_none();
        if event_inj == 0 && (waiting_irq || window) {
            // Virtual-IRQ injection with `V_IGN_TPR` and priority `0xf` forces
            // `#VMEXIT(VINTR)` once `RFLAGS.IF == 1` and any interrupt shadow
            // clears, without delivering a dummy vector.
            img.control.int_control.set(
                SVM_INT_CTL_V_INTR_MASKING
                    | SVM_INT_CTL_V_IRQ
                    | SVM_INT_CTL_V_INTR_PRIO_MASK
                    | SVM_INT_CTL_V_IGN_TPR
                    | cr8,
            );
            img.control.set_intercept(SvmIntercept::Vintr, true);
        } else {
            img.control
                .int_control
                .set(SVM_INT_CTL_V_INTR_MASKING | cr8);
            img.control.set_intercept(SvmIntercept::Vintr, false);
        }

        Ok((excp, inject_irq))
    }

    fn rollback_unentered_events(&mut self, queued_excp: Option<SvmException>) {
        let cr8 = (self.state.sregs.cr8 as u32) & 0xf;
        if let Some(svm) = self.cpu.svm_controls_mut() {
            let img = svm.image_mut();
            img.control.event_inj.set(0);
            img.control.event_inj_err.set(0);
            img.control.next_rip.set(0);
            img.control.insn_len.set(0);
            img.control
                .int_control
                .set(SVM_INT_CTL_V_INTR_MASKING | cr8);
            img.control.set_intercept(SvmIntercept::Vintr, false);
        }
        if queued_excp.is_some() {
            self.pending_exception = queued_excp;
        }
    }

    fn read_state_after_exit(&mut self, exit_rip: u64) -> StarryResult {
        {
            let g = self.cpu.registers();
            let r = &mut self.state.regs;
            r.rax = g.rax;
            r.rbx = g.rbx;
            r.rcx = g.rcx;
            r.rdx = g.rdx;
            r.rbp = g.rbp;
            r.rsi = g.rsi;
            r.rdi = g.rdi;
            r.r8 = g.r8;
            r.r9 = g.r9;
            r.r10 = g.r10;
            r.r11 = g.r11;
            r.r12 = g.r12;
            r.r13 = g.r13;
            r.r14 = g.r14;
            r.r15 = g.r15;
        }
        let svm = self.cpu.svm_controls().ok_or(StarryError::BadState)?;
        let img = svm.image();
        self.state.regs.rip = exit_rip;
        self.state.regs.rsp = img.state.rsp.get();
        self.state.regs.rflags = img.state.rflags.get() | RFLAGS_RESERVED_ONE;
        self.state.interrupt_shadow = img.control.int_state.get() & SVM_INT_STATE_SHADOW != 0;
        read_sregs_from_vmcb(img, &mut self.state.sregs);
        Ok(())
    }

    fn finish_event_delivery(&mut self, attempted_irq: Option<u8>) -> StarryResult {
        let cr8 = (self.state.sregs.cr8 as u32) & 0xf;
        let svm = self.cpu.svm_controls_mut().ok_or(StarryError::BadState)?;
        let img = svm.image_mut();
        let exit_int = img.control.exit_int_info.get();
        let exit_err = img.control.exit_int_info_err.get();
        img.control.exit_int_info.set(0);
        img.control.exit_int_info_err.set(0);
        img.control.event_inj.set(0);
        img.control.event_inj_err.set(0);
        img.control
            .int_control
            .set(SVM_INT_CTL_V_INTR_MASKING | cr8);
        img.control.set_intercept(SvmIntercept::Vintr, false);

        let (excp, delivered) = recover_interrupted_delivery(exit_int, exit_err, attempted_irq);
        if excp.is_some() {
            self.pending_exception = excp;
        }
        self.state.delivered = delivered;
        Ok(())
    }

    fn sync_stopped_blocking(&mut self) {
        self.state.pending_gp = self.pending_exception.is_some();
    }

    fn classify_exit(&mut self, exit: SvmExitInfo, pending: Option<u8>) -> StarryResult<Exit> {
        let raw_exit = self
            .cpu
            .svm_controls()
            .ok_or(StarryError::BadState)?
            .image()
            .control
            .exit_code
            .get();
        let (classified, advanced_rip) = classify_exit_state(
            &mut self.state,
            &mut self.pending_exception,
            exit,
            raw_exit,
            pending,
        )?;
        if let Some(next_rip) = advanced_rip {
            let svm = self.cpu.svm_controls_mut().ok_or(StarryError::BadState)?;
            let img = svm.image_mut();
            img.state.rip.set(next_rip);
            img.control
                .int_state
                .set(img.control.int_state.get() & !SVM_INT_STATE_SHADOW);
        }
        Ok(classified)
    }
}

const fn is_16bit_code(state: &State) -> bool {
    (state.sregs.cr0 & CR0_PE == 0)
        || (state.regs.rflags & RFLAGS_VM != 0)
        || state.sregs.cs.db == 0
}

/// Validates that `next_rip` is a non-zero sequential instruction boundary
/// (`1..=15` architectural bytes ahead of `guest_rip`, accounting for 16-bit
/// `IP` wraparound only in 16-bit code and 32-bit `EIP` wraparound in 32-bit
/// protected mode).
const fn valid_sequential_rip(guest_rip: u64, next_rip: u64, ip_16bit: bool) -> bool {
    if next_rip == 0 {
        return false;
    }
    let delta64 = next_rip.wrapping_sub(guest_rip);
    if delta64 >= 1 && delta64 <= 15 {
        return true;
    }
    if ip_16bit {
        guest_rip <= u16::MAX as u64 && next_rip <= u16::MAX as u64 && {
            let delta16 = (next_rip as u16).wrapping_sub(guest_rip as u16);
            delta16 >= 1 && delta16 <= 15
        }
    } else {
        guest_rip <= u32::MAX as u64 && next_rip <= u32::MAX as u64 && {
            let delta32 = (next_rip as u32).wrapping_sub(guest_rip as u32);
            delta32 >= 1 && delta32 <= 15
        }
    }
}

fn trusted_next_rip(exit: &SvmExitInfo, ip_16bit: bool) -> StarryResult<u64> {
    if !valid_sequential_rip(exit.guest_rip, exit.guest_next_rip, ip_16bit) {
        return Err(Errno::EIO.into());
    }
    Ok(exit.guest_next_rip)
}

/// Classifies a stopped `#VMEXIT` and applies emulated instruction effects only
/// after validating all prerequisites (including a trustworthy `next_rip`).
///
/// Kept independent of [`Vcpu`] so non-SVM CI targets exercise the exact
/// production exit state machine and failure-atomicity guarantees.
fn classify_exit_state(
    state: &mut State,
    pending_exception: &mut Option<SvmException>,
    exit: SvmExitInfo,
    raw_exit: u64,
    pending: Option<u8>,
) -> StarryResult<(Exit, Option<u64>)> {
    let ip_16bit = is_16bit_code(state);
    let code = match exit.exit_code {
        Ok(code) => code,
        Err(raw) => return Ok((Exit::Arch(X86Exit::Unknown(raw)), None)),
    };

    Ok(match code {
        SvmExitCode::Cpuid => {
            let next_rip = trusted_next_rip(&exit, ip_16bit)?;
            let r = &mut state.regs;
            let [a, b, c, d] = state.model.cpuid(r.rax as u32, r.rcx as u32);
            r.rax = a.into();
            r.rbx = b.into();
            r.rcx = c.into();
            r.rdx = d.into();
            state.complete_instruction(next_rip);
            (Exit::Nothing, Some(next_rip))
        }
        SvmExitCode::Msr => {
            let next_rip = trusted_next_rip(&exit, ip_16bit)?;
            let write = exit.exit_info_1 != 0;
            if state.model.emulate_msr(&mut state.regs, write) {
                state.complete_instruction(next_rip);
                (Exit::Nothing, Some(next_rip))
            } else {
                *pending_exception = Some(SvmException::general_protection());
                (Exit::Nothing, None)
            }
        }
        SvmExitCode::Hlt => {
            let next_rip = trusted_next_rip(&exit, ip_16bit)?;
            state.complete_instruction(next_rip);
            (Exit::Halt, Some(next_rip))
        }
        SvmExitCode::Invd | SvmExitCode::Wbinvd => {
            let next_rip = trusted_next_rip(&exit, ip_16bit)?;
            state.complete_instruction(next_rip);
            (Exit::Nothing, Some(next_rip))
        }
        SvmExitCode::Ioio => {
            let info1 = exit.exit_info_1;
            let is_in = info1 & 1 != 0;
            let is_string = info1 & (1 << 2) != 0;
            let is_repeat = info1 & (1 << 3) != 0;
            let size = ((info1 >> 4) & 0x7) as usize;
            if is_string || is_repeat || !matches!(size, 1 | 2 | 4) {
                return Err(Errno::EOPNOTSUPP.into());
            }
            let width = AccessWidth::try_from(size).map_err(|_| Errno::EOPNOTSUPP)?;
            let port = Port::new(((info1 >> 16) & 0xffff) as u16);
            // AMD64 APM Vol. 2 §15.10.3 saves the sequential `RIP` of an `IOIO`
            // intercept in `EXITINFO2` (and in `next_rip` when `NRIPS` is active).
            let next_rip = if exit.guest_next_rip != 0 {
                exit.guest_next_rip
            } else {
                exit.exit_info_2
            };
            if !valid_sequential_rip(exit.guest_rip, next_rip, ip_16bit) {
                return Err(Errno::EIO.into());
            }
            let io_exit = if is_in {
                Exit::PortIoRead {
                    exit: IoReadExit { port, width },
                    next_rip,
                }
            } else {
                Exit::PortIoWrite {
                    exit: IoWriteExit {
                        port,
                        width,
                        data: state.regs.rax,
                    },
                    next_rip,
                }
            };
            (io_exit, None)
        }
        SvmExitCode::Npf => {
            let info1 = exit.exit_info_1;
            if info1 & (1 << 3) != 0 {
                return Err(Errno::EIO.into());
            }
            let is_write = info1 & (1 << 1) != 0;
            let is_exec = info1 & (1 << 4) != 0;
            let mut access_flags = MappingFlags::empty();
            access_flags.set(MappingFlags::WRITE, is_write);
            access_flags.set(MappingFlags::EXECUTE, is_exec);
            access_flags.set(MappingFlags::READ, !is_write && !is_exec);
            (
                Exit::NestedPageFault(NestedPageFaultExit {
                    addr: GuestPhysAddr::from(exit.exit_info_2 as usize),
                    access_flags,
                }),
                None,
            )
        }
        SvmExitCode::Vintr if pending.is_none() => (Exit::Arch(X86Exit::Window), None),
        SvmExitCode::Vintr | SvmExitCode::Intr | SvmExitCode::Nmi | SvmExitCode::Smi => {
            (Exit::Interrupt, None)
        }
        SvmExitCode::Shutdown => (Exit::Shutdown, None),
        _ => (Exit::Arch(X86Exit::Unknown(raw_exit)), None),
    })
}

const fn entry_failure_reason(exit: &SvmExitInfo) -> Option<u64> {
    match exit.exit_code {
        Ok(SvmExitCode::Invalid) => Some(u64::MAX),
        Ok(SvmExitCode::Busy) => Some(u64::MAX - 1),
        _ => None,
    }
}

fn encode_event_inj(
    pending_exception: Option<SvmException>,
    injectable_irq: Option<u8>,
    protected_mode: bool,
) -> (u32, u32) {
    if let Some(excp) = pending_exception {
        let mut word = EVENTINJ_VALID | EVENTINJ_TYPE_EXCP | u32::from(excp.vector & 0x1f);
        let err = match excp.error_code.filter(|_| protected_mode) {
            Some(code) => {
                word |= EVENTINJ_ERROR_VALID;
                code
            }
            None => 0,
        };
        return (word, err);
    }
    if let Some(vector) = injectable_irq {
        return (EVENTINJ_VALID | EVENTINJ_TYPE_INTR | u32::from(vector), 0);
    }
    (0, 0)
}

fn recover_interrupted_delivery(
    exit_int_info: u32,
    exit_int_info_err: u32,
    attempted_irq: Option<u8>,
) -> (Option<SvmException>, bool) {
    if exit_int_info & EVENTINJ_VALID == 0 {
        return (None, attempted_irq.is_some());
    }
    let vector = (exit_int_info & 0xff) as u8;
    let has_err = exit_int_info & EVENTINJ_ERROR_VALID != 0;
    let int_type = exit_int_info & EVENTINJ_TYPE_MASK;
    // Retain the caller's queued external IRQ only when that exact external
    // interrupt failed to finish IDT vectoring; if entry delivery succeeded and
    // a subsequent guest `INT n` or exception faulted mid-vectoring, mark the
    // external IRQ delivered so `Machine::pending` does not replay it.
    let delivered =
        attempted_irq.is_some_and(|irq| !(int_type == EVENTINJ_TYPE_INTR && vector == irq));
    let excp = match int_type {
        // `#PF` (14) is regenerated by re-executing the faulting instruction
        // with an authoritative `CR2`; `#NMI` (2) is not an ordinary exception.
        // Software-trap exceptions `#BP` (3) and `#OF` (4) are unintercepted
        // and, like `TYPE_SOFT`, leave `VMCB.state.rip` at the trap instruction
        // when `#NPF` aborts vectoring, so re-entering re-executes them once.
        EVENTINJ_TYPE_EXCP if !matches!(vector, 2 | 3 | 4 | 14) => Some(SvmException {
            vector,
            error_code: has_err.then_some(exit_int_info_err),
        }),
        // `SWINT` is unintercepted and this backend never injects synthetic
        // software interrupts: when an IVT/IDT or stack `#NPF` aborts `INT n`,
        // AMD hardware restores `VMCB.state.rip` to `INT n` itself and clears
        // `next_rip`. Re-entering without `EVENTINJ_TYPE_SOFT` re-executes
        // `INT n` natively once, whereas re-injecting `TYPE_SOFT` without an
        // instruction-skipping decoder would push `INT n`'s own RIP and fire
        // the handler twice.
        EVENTINJ_TYPE_SOFT => None,
        _ => None,
    };
    (excp, delivered)
}

const fn is_canonical_48(addr: u64) -> bool {
    let shifted = (addr as i64) >> 47;
    shifted == 0 || shifted == -1
}

const fn effective_cpl(cr0: u64, rflags: u64, ss_dpl: u8) -> u8 {
    if cr0 & CR0_PE == 0 {
        0
    } else if rflags & RFLAGS_VM != 0 {
        3
    } else {
        ss_dpl & 3
    }
}

fn host_supported_cr4_mask() -> u64 {
    if __cpuid(0).eax < 1 {
        return CR4_32BIT_MASK;
    }
    let edx = __cpuid(1).edx;
    let mut mask = (1 << 2) | (1 << 8); // TSD, PCE
    if edx & (1 << 1) != 0 {
        mask |= (1 << 0) | (1 << 1); // VME, PVI
    }
    if edx & (1 << 2) != 0 {
        mask |= 1 << 3; // DE
    }
    if edx & (1 << 3) != 0 {
        mask |= 1 << 4; // PSE
    }
    if edx & (1 << 6) != 0 {
        mask |= 1 << 5; // PAE
    }
    if edx & (1 << 7) != 0 {
        mask |= 1 << 6; // MCE
    }
    if edx & (1 << 13) != 0 {
        mask |= 1 << 7; // PGE
    }
    if edx & (1 << 24) != 0 {
        mask |= 1 << 9; // OSFXSR
    }
    if edx & (1 << 25) != 0 {
        mask |= 1 << 10; // OSXMMEXCPT
    }
    mask & CR4_32BIT_MASK
}

/// Validates control, segment, and 48-bit canonical-address invariants required
/// by the 32-bit guest model, host `VMLOAD`, and AMD64 APM Vol. 2 §15.5.
fn validate_sregs(sregs: &Sregs) -> StarryResult {
    validate_sregs_with_cr4(sregs, host_supported_cr4_mask())
}

fn validate_sregs_with_cr4(sregs: &Sregs, cr4_mask: u64) -> StarryResult {
    if sregs.interrupt_bitmap != [0; 4]
        || sregs.cr0 & !CR0_DEFINED_MASK != 0
        || (sregs.cr0 & CR0_NW != 0 && sregs.cr0 & CR0_CD == 0)
        || (sregs.cr0 & CR0_PG != 0 && sregs.cr0 & CR0_PE == 0)
        || sregs.cr2 >> 32 != 0
        || sregs.cr3 >> 32 != 0
        || sregs.cr4 & !cr4_mask != 0
        || sregs.cr8 > 15
        || sregs.efer != 0
        || sregs.cs.l != 0
    {
        return Err(StarryError::InvalidInput);
    }

    // `entry/svm.S` executes `VMLOAD` in host 4-level mode (`CR4.LA57 == 0`)
    // before `VMRUN`, so all `VMLOAD`-loaded and descriptor-table bases must be
    // 48-bit canonical even for 16-bit and 32-bit guests.
    for base in [
        sregs.fs.base,
        sregs.gs.base,
        sregs.tr.base,
        sregs.ldt.base,
        sregs.gdt.base,
        sregs.idt.base,
    ] {
        if !is_canonical_48(base) {
            return Err(StarryError::InvalidInput);
        }
    }
    Ok(())
}

fn write_segment(seg: Segment, dst: &mut VmcbSegment) {
    dst.selector.set(seg.selector);
    dst.base.set(seg.base);
    dst.limit.set(seg.limit);
    dst.attr.set(vmcb_attr(seg));
}

/// Reads a VMCB segment with KVM semantics.
///
/// The SVM specification does not require the processor to observe `attr.G`,
/// and some AMD processors and nested hypervisors drop it. Like Linux v6.12
/// `svm_get_segment`, synthesize G from the effective limit so a flat 4 GiB
/// segment is never reported with byte granularity.
fn read_segment(src: &VmcbSegment) -> Segment {
    let mut segment = from_vmcb_segment(
        src.selector.get(),
        src.base.get(),
        src.limit.get(),
        src.attr.get(),
    );
    segment.g = u8::from(segment.limit > 0x000f_ffff);
    segment
}

/// Reads `SS` with KVM semantics: `VMRUN` and `#VMEXIT` carry the privilege
/// level in `VMCB.state.cpl` rather than `SS.attr.DPL`, so `SS.DPL` reports it
/// (Linux v6.12 `svm_get_segment`/`svm_set_segment` symmetry) and the
/// next entry's [`effective_cpl`] never reuses a stale attribute. AMD may leave
/// `DB` set on an unusable `SS`; clear it as Linux v6.12 `svm_get_segment` does.
fn read_stack_segment(vmcb: &VmcbImage) -> Segment {
    let mut ss = read_segment(&vmcb.state.ss);
    ss.dpl = vmcb.state.cpl.get() & 3;
    if ss.unusable != 0 {
        ss.db = 0;
    }
    ss
}

fn write_sregs_to_vmcb(sregs: &Sregs, rflags: u64, vmcb: &mut VmcbImage) {
    let st = &mut vmcb.state;
    write_segment(sregs.cs, &mut st.cs);
    write_segment(sregs.ds, &mut st.ds);
    write_segment(sregs.es, &mut st.es);
    write_segment(sregs.fs, &mut st.fs);
    write_segment(sregs.gs, &mut st.gs);
    write_segment(sregs.ss, &mut st.ss);
    write_segment(sregs.tr, &mut st.tr);
    write_segment(sregs.ldt, &mut st.ldtr);

    st.gdtr.base.set(sregs.gdt.base);
    st.gdtr.limit.set(u32::from(sregs.gdt.limit));
    st.idtr.base.set(sregs.idt.base);
    st.idtr.limit.set(u32::from(sregs.idt.limit));

    // VMCB.cr0 is the sole owner of the guest CR0, including CD/NW: AMD VMCB
    // has no CR0 read shadow, so clearing bits here would make the guest and
    // `KVM_GET_SREGS` observe different values.
    st.cr0.set(sregs.cr0 | CR0_ET);
    st.cr2.set(sregs.cr2);
    st.cr3.set(sregs.cr3);
    st.cr4.set(sregs.cr4);
    st.efer.set(EFER_SVME);
    st.cpl.set(effective_cpl(sregs.cr0, rflags, sregs.ss.dpl));

    let int_ctl = (vmcb.control.int_control.get() & !0xf) | ((sregs.cr8 as u32) & 0xf);
    vmcb.control.int_control.set(int_ctl);
}

fn read_sregs_from_vmcb(vmcb: &VmcbImage, sregs: &mut Sregs) {
    let st = &vmcb.state;
    sregs.cs = read_segment(&st.cs);
    sregs.ds = read_segment(&st.ds);
    sregs.es = read_segment(&st.es);
    sregs.fs = read_segment(&st.fs);
    sregs.gs = read_segment(&st.gs);
    sregs.ss = read_stack_segment(vmcb);
    sregs.tr = read_segment(&st.tr);
    sregs.ldt = read_segment(&st.ldtr);
    sregs.gdt = Table {
        base: st.gdtr.base.get(),
        limit: st.gdtr.limit.get() as u16,
        padding: [0; 3],
    };
    sregs.idt = Table {
        base: st.idtr.base.get(),
        limit: st.idtr.limit.get() as u16,
        padding: [0; 3],
    };
    sregs.cr0 = st.cr0.get();
    sregs.cr2 = st.cr2.get();
    sregs.cr3 = st.cr3.get();
    sregs.cr4 = st.cr4.get();
    sregs.cr8 = u64::from(vmcb.control.int_control.get() & 0xf);
    sregs.efer = st.efer.get() & !EFER_SVME;
}

fn configure_initial_vmcb(cpu: &mut Vcpu<Pages>, guest_asid: u32, sregs: &Sregs) -> StarryResult {
    let svm = cpu.svm_controls_mut().ok_or(StarryError::BadState)?;
    // Intercept all ports and MSRs so no guest MSR write or hardware port
    // access bypasses the virtual CPU model.
    svm.intercept_all_msrs(true);
    let iopm_pa = svm.io_address().as_usize() as u64;
    let msrpm_pa = svm.msr_address().as_usize() as u64;

    let img = svm.image_mut();
    img.clear_control();
    // Match VMX's `CR4_GUEST_HOST_MASK = u64::MAX`: 32-bit `CR4` is configured
    // via validated `KVM_SET_SREGS`, preventing CPL0 guests from enabling
    // host-only extensions (such as `OSXSAVE` or `PKE`) that would expose host
    // `XCR0` or break `KVM_GET_SREGS` -> `KVM_SET_SREGS` round-trips.
    // CR0 accesses stay unintercepted: VMCB.cr0 holds the complete guest value
    // (CD/NW included), so guest reads, guest writes, and `KVM_GET_SREGS`
    // observe one value and 32-bit guests toggle `CR0.PE`/`CR0.PG` natively.
    img.control
        .intercept_cr
        .set(VmcbCrIntercept::WRITE_CR4.bits());
    // `VMRUN` switches only `DR6`/`DR7`; intercept all `DR0..15` accesses so
    // the guest can never read or overwrite host physical `DR0..3`.
    img.control.intercept_dr.set(u32::MAX);
    img.control.iopm_base_pa.set(iopm_pa);
    img.control.msrpm_base_pa.set(msrpm_pa);
    img.control.guest_asid.set(guest_asid);
    img.control
        .nested_ctl
        .set(VmcbNestedControl::NP_ENABLE.bits());
    img.control.int_control.set(SVM_INT_CTL_V_INTR_MASKING);
    img.control
        .intercept_exceptions
        .set(VmcbExceptionIntercept::MC.bits());

    for intercept in [
        SvmIntercept::Intr,
        SvmIntercept::Nmi,
        SvmIntercept::Smi,
        SvmIntercept::Init,
        SvmIntercept::Rdpmc,
        SvmIntercept::Cpuid,
        SvmIntercept::Rsm,
        SvmIntercept::Invd,
        SvmIntercept::Hlt,
        SvmIntercept::Invlpga,
        SvmIntercept::IoioProt,
        SvmIntercept::MsrProt,
        SvmIntercept::FerrFreeze,
        SvmIntercept::Shutdown,
        SvmIntercept::Vmrun,
        SvmIntercept::Vmmcall,
        SvmIntercept::Vmload,
        SvmIntercept::Vmsave,
        SvmIntercept::Stgi,
        SvmIntercept::Clgi,
        SvmIntercept::Skinit,
        SvmIntercept::Wbinvd,
        SvmIntercept::Monitor,
        SvmIntercept::Mwait,
        SvmIntercept::MwaitConditional,
        SvmIntercept::Xsetbv,
        SvmIntercept::Rdpru,
        SvmIntercept::Invlpgb,
        SvmIntercept::Tlbsync,
        SvmIntercept::Mcommit,
        SvmIntercept::Invpcid,
    ] {
        img.control.set_intercept(intercept, true);
    }

    write_sregs_to_vmcb(sregs, RFLAGS_RESERVED_ONE, img);
    img.state.dr6.set(RESET_DR6);
    img.state.dr7.set(RESET_DR7);
    img.state.rflags.set(RFLAGS_RESERVED_ONE);
    img.state.rip.set(0xfff0);
    img.state.rsp.set(0);
    img.state.rax.set(0);
    img.state.g_pat.set(0x0007_0406_0007_0406);
    Ok(())
}

#[cfg(all(test, axtest))]
mod tests {
    use alloc::boxed::Box;

    use ax_memory_addr::VirtAddr;
    use ax_mm::paging::MappingFlags as UserFlags;
    use ax_plat::mem::phys_to_virt;
    use kvm_uapi::KvmCpuidEntry2;

    use super::*;
    use crate::{
        MmHandle,
        mm::{AddrSpace, MappingOperation},
        sync::Mutex,
        virt::{
            UserRegion,
            x86::{Machine, Vcpu as X86Vcpu},
        },
    };

    #[axtest::axtest]
    fn svm_validation_asid_and_event_recovery_contracts() {
        let asids = AsidAllocator::new();
        assert_eq!(
            [
                asids.allocate(3),
                asids.allocate(3),
                asids.allocate(3),
                asids.allocate(3),
                asids.allocate(3),
            ],
            [1, 2, 3, 1, 2]
        );

        let reset = state::reset();
        validate_sregs_with_cr4(&reset, CR4_32BIT_MASK).unwrap();

        // Reserved CR0 bits, CR0.NW=1 with CR0.CD=0, CR0.PG=1 with CR0.PE=0,
        // non-zero EFER (including SVME/LME), CR4 bits outside 0x7ff (such as
        // LA57/PKE/CET), 64-bit CS.L, 64-bit CR3, and 57-bit non-48-bit-canonical
        // bases that would fault host `VMLOAD` must all be rejected.
        for bad in [
            Sregs {
                cr0: reset.cr0 | (1 << 6),
                ..reset
            },
            Sregs {
                cr0: (reset.cr0 & !CR0_CD) | CR0_NW,
                ..reset
            },
            Sregs {
                cr0: CR0_PG,
                ..reset
            },
            Sregs {
                efer: EFER_SVME,
                ..reset
            },
            Sregs {
                efer: 1 << 8,
                ..reset
            },
            Sregs {
                cr4: 1 << 12, // LA57
                ..reset
            },
            Sregs {
                cr4: 1 << 22, // PKE
                ..reset
            },
            Sregs {
                cs: Segment { l: 1, ..reset.cs },
                ..reset
            },
            Sregs {
                cr0: CR0_PG | CR0_PE,
                cr3: 1u64 << 32,
                cr4: 1 << 5,
                ..reset
            },
            Sregs {
                fs: Segment {
                    base: 0x00ff_0000_0000_0000,
                    ..reset.fs
                },
                ..reset
            },
        ] {
            assert!(validate_sregs_with_cr4(&bad, CR4_32BIT_MASK).is_err());
        }

        let paged32 = Sregs {
            cr0: CR0_PG | CR0_PE,
            cr3: 0x2000,
            cr4: 1 << 5,
            ..reset
        };
        validate_sregs_with_cr4(&paged32, CR4_32BIT_MASK).unwrap();
        assert_eq!(effective_cpl(0, RFLAGS_VM, 0), 0);
        assert_eq!(effective_cpl(CR0_PE, RFLAGS_VM, 0), 3);
        assert_eq!(effective_cpl(CR0_PE, 0, 3), 3);

        // Synchronous exceptions take priority over external interrupts, error
        // codes are suppressed in real mode, unfinished external IRQ delivery
        // stays pending only when that exact vector was interrupted, `INT n`
        // (`TYPE_SOFT`) leaves `RIP` on `INT n` for single native retry without
        // replaying an already-delivered caller IRQ, and `#PF` regenerates.
        let gp = SvmException::general_protection();
        assert_eq!(
            encode_event_inj(Some(gp), Some(0x30), true),
            (
                EVENTINJ_VALID | EVENTINJ_ERROR_VALID | EVENTINJ_TYPE_EXCP | 13,
                0
            )
        );
        assert_eq!(
            encode_event_inj(Some(gp), Some(0x30), false),
            (EVENTINJ_VALID | EVENTINJ_TYPE_EXCP | 13, 0)
        );
        assert_eq!(
            recover_interrupted_delivery(EVENTINJ_VALID | 0x30, 0, Some(0x30)),
            (None, false)
        );
        assert_eq!(
            recover_interrupted_delivery(EVENTINJ_VALID | EVENTINJ_TYPE_SOFT | 0x21, 0, Some(0x30)),
            (None, true)
        );
        assert_eq!(
            recover_interrupted_delivery(
                EVENTINJ_VALID | EVENTINJ_ERROR_VALID | EVENTINJ_TYPE_EXCP | 13,
                0x18,
                Some(0x30)
            ),
            (
                Some(SvmException {
                    vector: 13,
                    error_code: Some(0x18),
                }),
                true
            )
        );
        assert_eq!(
            recover_interrupted_delivery(
                EVENTINJ_VALID | EVENTINJ_ERROR_VALID | EVENTINJ_TYPE_EXCP | 14,
                0x2,
                None
            ),
            (None, false)
        );

        verify_svm_admission_and_exit_atomicity();
        verify_vmcb_sregs_readback();

        if available() {
            verify_live_svm_machine_roundtrip();
        } else {
            assert!(matches!(
                Cpu::new(Arc::new(CpuSet::new())),
                Err(e) if e.linux_errno() == Errno::ENODEV
            ));
        }
    }

    fn verify_live_svm_machine_roundtrip() {
        let user = VirtAddr::from_usize(0x7310_0000);
        let mut mm = AddrSpace::new_empty(user, 2 * PAGE).unwrap();
        for (addr, label) in [(user, "[svm-live-ram]"), (user + PAGE, "[svm-live-stack]")] {
            mm.map(
                addr,
                PAGE,
                UserFlags::USER | UserFlags::READ | UserFlags::WRITE,
                true,
                MappingOperation::new_alloc(addr, PAGE, label),
            )
            .unwrap();
        }

        // 16-bit real-mode sequence at GPA 0x0200 (leaving IVT 0x0000..0x0100
        // intact for `INT 0x21` at `0x0084` -> `0x0000:0x0300`):
        //   mov byte [0x0100], 0x5a -> mov al, [0x1100] (read-only alias)
        //   -> out 0xe9, al -> sti; in al, 0xe9 (traps under 1-insn STI shadow)
        //   -> xor eax, eax; 66 0f a2 (3-byte prefixed cpuid)
        //   -> int 0x21 (with SP=0x2100 on initially unmapped GPA 0x2000..0x3000)
        //   -> hlt; plus a CPL0 `mov cr4, eax` probe at 0x0320 to prove
        //   `WRITE_CR4` traps before enabling `CR4.OSXSAVE` or poisoning `sregs`.
        const ENTRY_IP: u64 = 0x0200;
        const HANDLER_IP: u16 = 0x0300;
        const CR4_PROBE_IP: u64 = 0x0320;
        // Real-mode CR0 probe at 0x0340: each HLT lets the host compare the
        // value the guest read with `KVM_GET_SREGS` across reset CD/NW, a guest
        // write clearing CD/NW, re-entry, a guest PE switch, and a userspace
        // write restoring CD/NW.
        const CR0_PROBE_IP: u64 = 0x0340;
        const CR0_PROBE: &[u8] = &[
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0xf4, // hlt
            0x66, 0x25, 0xff, 0xff, 0xff, 0x9f, // and eax, 0x9fffffff
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0x0f, 0x20, 0xc3, // mov ebx, cr0
            0xf4, // hlt
            0x0f, 0x20, 0xc1, // mov ecx, cr0
            0x66, 0x83, 0xc9, 0x01, // or ecx, 1 (CR0.PE)
            0x0f, 0x22, 0xc1, // mov cr0, ecx
            0x0f, 0x20, 0xc2, // mov edx, cr0
            0xf4, // hlt
            0x0f, 0x20, 0xc6, // mov esi, cr0
            0xf4, // hlt
        ];
        const CODE: &[u8] = &[
            0xc6, 0x06, 0x00, 0x01, 0x5a, // mov byte ptr [0x0100], 0x5a
            0xa0, 0x00, 0x11, // mov al, [0x1100]
            0xe6, 0xe9, // out 0xe9, al
            0xfb, // sti
            0xe4, 0xe9, // in al, 0xe9
            0x66, 0x31, 0xc0, // xor eax, eax
            0x66, 0x0f, 0xa2, // prefixed cpuid (3 bytes via NRIPS)
            0xcd, 0x21, // int 0x21 (stack fault -> TYPE_SOFT recovery)
            0xf4, // hlt
        ];
        const HANDLER: &[u8] = &[
            0x50, // push ax
            0xb0, 0x77, // mov al, 0x77
            0xe6, 0xe9, // out 0xe9, al
            0x58, // pop ax
            0xcf, // iret
        ];
        const CR4_PROBE: &[u8] = &[
            0x66, 0xb8, 0x00, 0x00, 0x04, 0x00, // mov eax, 1 << 18 (CR4.OSXSAVE)
            0x0f, 0x22, 0xe0, // mov cr4, eax
            0xf4, // hlt (must not be reached)
        ];
        let host_pa = mm.secondary_page(user, true).unwrap().physical();
        // SAFETY: `host_pa` backs a private zeroed page in `mm` before guest creation.
        unsafe {
            let base = phys_to_virt(host_pa).as_mut_ptr();
            let ivt_21 = HANDLER_IP.to_le_bytes();
            core::ptr::copy_nonoverlapping(ivt_21.as_ptr(), base.add(0x21 * 4), 2);
            core::ptr::copy_nonoverlapping(CODE.as_ptr(), base.add(ENTRY_IP as usize), CODE.len());
            core::ptr::copy_nonoverlapping(
                HANDLER.as_ptr(),
                base.add(usize::from(HANDLER_IP)),
                HANDLER.len(),
            );
            core::ptr::copy_nonoverlapping(
                CR4_PROBE.as_ptr(),
                base.add(CR4_PROBE_IP as usize),
                CR4_PROBE.len(),
            );
            core::ptr::copy_nonoverlapping(
                CR0_PROBE.as_ptr(),
                base.add(CR0_PROBE_IP as usize),
                CR0_PROBE.len(),
            );
        }

        let handle = MmHandle::from_arc(Arc::new(Mutex::new(mm))).unwrap();
        let pin = handle.pin().unwrap();
        let machine = Machine::new(&pin, Arc::new(CpuSet::new())).unwrap();
        let base_regions = [
            UserRegion {
                guest: GuestPhysAddr::from(0),
                user,
                len: PAGE,
                writable: true,
            },
            UserRegion {
                guest: GuestPhysAddr::from(PAGE),
                user,
                len: PAGE,
                writable: false,
            },
        ];
        machine.update(&pin, &base_regions).unwrap();

        let mut vcpu = machine.create_vcpu().unwrap();
        let X86Vcpu::Svm(ref mut svm_cpu) = vcpu else {
            panic!("expected SVM vCPU on SVM host");
        };
        {
            let ctrl = &svm_cpu.cpu.svm_controls().unwrap().image().control;
            assert_eq!(ctrl.intercept_cr.get(), VmcbCrIntercept::WRITE_CR4.bits());
            assert_eq!(ctrl.intercept_dr.get(), u32::MAX);
            assert!(!ctrl.intercepts(SvmIntercept::Invlpg));
            assert!(ctrl.intercepts(SvmIntercept::Invlpga));
            assert!(ctrl.intercepts(SvmIntercept::Invlpgb));
            assert!(ctrl.intercepts(SvmIntercept::Tlbsync));
        }

        // Verify pre-entry `cpu.run()` error rolls back queued exceptions and
        // clears `VMCB.control.event_inj` while keeping IRQ injection blocked.
        svm_cpu.pending_exception = Some(SvmException::general_protection());
        assert!(matches!(
            svm_cpu.enter(PhysAddr::from_usize(0), None, false),
            Err(e) if e.linux_errno() == Errno::EIO
        ));
        assert_eq!(
            svm_cpu.pending_exception,
            Some(SvmException::general_protection())
        );
        assert_eq!(
            svm_cpu
                .cpu
                .svm_controls()
                .unwrap()
                .image()
                .control
                .event_inj
                .get(),
            0
        );
        assert!(svm_cpu.state.pending_gp);
        svm_cpu.pending_exception = None;
        svm_cpu.sync_stopped_blocking();

        // Verify `SET_SREGS` followed by a `RFLAGS.VM` update resyncs VMCB CPL.
        let mut pm_sregs = svm_cpu.state.sregs;
        pm_sregs.cr0 |= CR0_PE;
        pm_sregs.ss.dpl = 0;
        svm_cpu.set_sregs(pm_sregs).unwrap();
        assert_eq!(
            svm_cpu.cpu.svm_controls().unwrap().image().state.cpl.get(),
            0
        );
        svm_cpu.state.regs.rflags |= RFLAGS_VM;
        svm_cpu
            .prepare_vmcb_for_entry(PhysAddr::from_usize(0), None, false)
            .unwrap();
        assert_eq!(
            svm_cpu.cpu.svm_controls().unwrap().image().state.cpl.get(),
            3
        );
        svm_cpu.state.regs.rflags = RFLAGS_RESERVED_ONE;

        let mut sregs = state::reset();
        sregs.cs.selector = 0;
        sregs.cs.base = 0;
        vcpu.set_sregs(sregs).unwrap();
        assert!(
            vcpu.set_sregs(Sregs {
                cr0: CR0_PG,
                ..sregs
            })
            .is_err()
        );
        assert_eq!(vcpu.state().sregs.cs.base, 0);

        vcpu.state().model.cpuid.push(KvmCpuidEntry2 {
            function: 0,
            eax: 7,
            ..KvmCpuidEntry2::default()
        });
        vcpu.state().regs = Regs {
            rip: ENTRY_IP,
            rsp: 0x2100,
            rflags: 2,
            ..Regs::default()
        };

        let mut session = machine.begin(&pin).unwrap();
        let next_exit = |session: &mut super::super::Session<'_>, vcpu: &mut X86Vcpu| {
            for _ in 0..64 {
                match session.step(vcpu, false).unwrap() {
                    Exit::Interrupt | Exit::Nothing => continue,
                    other => return other,
                }
            }
            panic!("SVM guest made no progress across 64 exits");
        };

        match next_exit(&mut session, &mut vcpu) {
            Exit::PortIoWrite { exit, next_rip } => {
                assert_eq!(exit.port.number(), 0xe9);
                assert_eq!(exit.data & 0xff, 0x5a);
                vcpu.state().complete_instruction(next_rip);
            }
            other => panic!("expected PortIoWrite, got {other:?}"),
        }
        match next_exit(&mut session, &mut vcpu) {
            Exit::PortIoRead { exit, next_rip } => {
                assert_eq!(exit.port.number(), 0xe9);
                assert_eq!(exit.width, AccessWidth::Byte);
                // `IN` trapped before retiring under `STI`'s 1-instruction
                // shadow; a raw register write keeps the shadow active, while
                // `State::complete_instruction` lifts it before reentry.
                assert!(vcpu.state().interrupts_enabled());
                assert!(!machine.ready(vcpu.state()));
                vcpu.state().regs.rax = (vcpu.state().regs.rax & !0xff) | 0xa5;
                vcpu.state().regs.rip = next_rip;
                assert!(!machine.ready(vcpu.state()));
                vcpu.state().complete_instruction(next_rip);
                assert!(machine.ready(vcpu.state()));
            }
            other => panic!("expected PortIoRead, got {other:?}"),
        }
        // `66 0F A2` retired cleanly (3 bytes), then `INT 0x21` hit `#NPF`
        // pushing the interrupt frame to unmapped `GPA 0x20fa..0x2100` with
        // `RIP` preserved at `INT 0x21` (`ENTRY_IP + CODE.len() - 3`) so
        // mapping the stack page re-executes `INT 0x21` natively once.
        match next_exit(&mut session, &mut vcpu) {
            Exit::NestedPageFault(fault) => {
                assert_eq!(fault.addr.as_usize() & !(PAGE - 1), 2 * PAGE);
                assert!(fault.access_flags.contains(MappingFlags::WRITE));
                assert_eq!(vcpu.state().regs.rip, ENTRY_IP + (CODE.len() as u64 - 3));
            }
            other => panic!("expected stack NestedPageFault during INT 0x21, got {other:?}"),
        }
        drop(session);
        machine
            .update(
                &pin,
                &[
                    base_regions[0],
                    base_regions[1],
                    UserRegion {
                        guest: GuestPhysAddr::from(2 * PAGE),
                        user: user + PAGE,
                        len: PAGE,
                        writable: true,
                    },
                ],
            )
            .unwrap();
        let mut session = machine.begin(&pin).unwrap();
        match next_exit(&mut session, &mut vcpu) {
            Exit::PortIoWrite { exit, next_rip } => {
                assert_eq!(exit.port.number(), 0xe9);
                assert_eq!(exit.data & 0xff, 0x77);
                vcpu.state().complete_instruction(next_rip);
            }
            other => panic!("expected PortIoWrite from recovered INT 0x21 handler, got {other:?}"),
        }
        match next_exit(&mut session, &mut vcpu) {
            Exit::Halt => {
                assert_eq!(vcpu.state().regs.rax, 7);
                assert_eq!(vcpu.state().regs.rip, ENTRY_IP + CODE.len() as u64);
                assert!(machine.ready(vcpu.state()));
            }
            other => panic!("expected Halt, got {other:?}"),
        }

        // Guest CPL0 `mov cr4, eax` attempting to enable `CR4.OSXSAVE` must
        // trap before modifying `CR4`, preserving `GET_SREGS -> SET_SREGS`.
        vcpu.state().regs.rip = CR4_PROBE_IP;
        match next_exit(&mut session, &mut vcpu) {
            Exit::Arch(X86Exit::Unknown(code)) => {
                assert_eq!(code, 0x14);
                assert_eq!(vcpu.state().regs.rip, CR4_PROBE_IP + 6);
                assert_eq!(vcpu.state().sregs.cr4, 0);
                let roundtrip_sregs = vcpu.state().sregs;
                vcpu.set_sregs(roundtrip_sregs).unwrap();
            }
            other => panic!("expected Unknown(CR4_WRITE) exit, got {other:?}"),
        }

        // Guest-visible CR0 and `KVM_GET_SREGS` must agree at every stop.
        vcpu.state().regs.rip = CR0_PROBE_IP;
        let expect_halt = |session: &mut super::super::Session<'_>,
                           vcpu: &mut X86Vcpu,
                           read: fn(&Regs) -> u64,
                           cr0: u64| {
            match next_exit(session, vcpu) {
                Exit::Halt => {
                    assert_eq!(read(&vcpu.state().regs) & 0xffff_ffff, cr0);
                    assert_eq!(vcpu.state().sregs.cr0, cr0);
                    assert_eq!(vcpu.state().sregs.ss.dpl, 0);
                }
                other => panic!("expected Halt in CR0 probe, got {other:?}"),
            }
        };
        expect_halt(&mut session, &mut vcpu, |r| r.rax, 0x6000_0010);
        expect_halt(&mut session, &mut vcpu, |r| r.rbx, 0x10);
        expect_halt(&mut session, &mut vcpu, |r| r.rdx, 0x11);
        assert_eq!(vcpu.state().regs.rcx & 0xffff_ffff, 0x11);
        let mut cached = vcpu.state().sregs;
        cached.cr0 |= CR0_CD | CR0_NW;
        vcpu.set_sregs(cached).unwrap();
        expect_halt(&mut session, &mut vcpu, |r| r.rsi, 0x6000_0011);

        drop(session);
        drop(vcpu);
        drop(machine);
        drop(pin);
        handle.release_user_ref().unwrap().reclaim().unwrap();
        assert_eq!(handle.state(), crate::MmState::Freed);
    }

    fn verify_vmcb_sregs_readback() {
        // SAFETY: `VmcbImage` contains only integer register cells, for which
        // the all-zero bit pattern is a valid value; the heap image is never
        // handed to hardware.
        let mut vmcb: Box<VmcbImage> = unsafe { Box::new_zeroed().assume_init() };
        let reset = state::reset();

        // VMCB.cr0 keeps the architectural CD/NW bits that userspace set, and
        // `KVM_GET_SREGS` reports the hardware value after the guest changes
        // CR0 (clearing CD/NW, or setting PE) between entries.
        write_sregs_to_vmcb(&reset, RFLAGS_RESERVED_ONE, &mut vmcb);
        assert_eq!(vmcb.state.cr0.get(), 0x6000_0010);
        let mut sregs = reset;
        read_sregs_from_vmcb(&vmcb, &mut sregs);
        assert_eq!(sregs.cr0, 0x6000_0010);
        for guest_cr0 in [0x10, 0x11, 0x6000_0011] {
            vmcb.state.cr0.set(guest_cr0);
            read_sregs_from_vmcb(&vmcb, &mut sregs);
            assert_eq!(sregs.cr0, guest_cr0);
        }
        write_sregs_to_vmcb(
            &Sregs {
                cr0: CR0_PE,
                ..reset
            },
            RFLAGS_RESERVED_ONE,
            &mut vmcb,
        );
        assert_eq!(vmcb.state.cr0.get(), CR0_PE | CR0_ET);

        // A flat 4 GiB code segment whose hardware attribute dropped G
        // (`0x049b`), and a 64 KiB data segment with a stray G (`0x0893`).
        vmcb.state.cs.limit.set(0xffff_ffff);
        vmcb.state.cs.attr.set(0x049b);
        vmcb.state.ds.limit.set(0xffff);
        vmcb.state.ds.attr.set(0x0893);
        // A present DPL0 SS while the VMCB records CPL3.
        vmcb.state.ss.limit.set(0xffff_ffff);
        vmcb.state.ss.attr.set(0x0c93);
        vmcb.state.cpl.set(3);
        read_sregs_from_vmcb(&vmcb, &mut sregs);
        assert_eq!(
            (sregs.cs.g, sregs.cs.db, sregs.cs.segment_type),
            (1, 1, 0xb)
        );
        assert_eq!((sregs.ds.g, sregs.ds.segment_type), (0, 3));
        assert_eq!((sregs.ss.dpl, sregs.ss.db, sregs.ss.unusable), (3, 1, 0));
        assert_eq!(effective_cpl(CR0_PE, RFLAGS_RESERVED_ONE, sregs.ss.dpl), 3);

        // An unusable SS (P=0) whose hardware attribute still carries DB.
        vmcb.state.ss.attr.set(0x0413);
        vmcb.state.cpl.set(0);
        read_sregs_from_vmcb(&vmcb, &mut sregs);
        assert_eq!((sregs.ss.unusable, sregs.ss.db, sregs.ss.dpl), (1, 0, 0));

        // An unusable LDTR (no LDT loaded) keeps its system type through
        // `KVM_SET_SREGS` -> VMCB -> `KVM_GET_SREGS`; only P is cleared.
        let no_ldt = Sregs {
            ldt: Segment {
                present: 0,
                unusable: 1,
                ..reset.ldt
            },
            ..reset
        };
        write_sregs_to_vmcb(&no_ldt, RFLAGS_RESERVED_ONE, &mut vmcb);
        assert_eq!(vmcb.state.ldtr.attr.get(), 0x0002);
        read_sregs_from_vmcb(&vmcb, &mut sregs);
        assert_eq!(
            (
                sregs.ldt.segment_type,
                sregs.ldt.s,
                sregs.ldt.present,
                sregs.ldt.unusable
            ),
            (2, 0, 0, 1)
        );
    }

    fn verify_svm_admission_and_exit_atomicity() {
        // Admission requires unlocked SVM, `EBX >= 2`, `NP`, and `NRIPS`.
        assert_eq!(
            decode_svm_caps(CPUID_SVM_REV, 8, SVM_REQUIRED_FEATURES, 0),
            Some(SvmCaps { max_guest_asid: 7 })
        );
        assert_eq!(
            decode_svm_caps(CPUID_SVM_REV, 8, SVM_FEAT_NP, 0),
            None,
            "hosts without NRIPS (e.g. QEMU TCG -cpu max) must be rejected at admission"
        );
        assert_eq!(decode_svm_caps(CPUID_SVM_REV, 8, SVM_FEAT_NRIPS, 0), None);
        assert_eq!(
            decode_svm_caps(CPUID_SVM_REV - 1, 8, SVM_REQUIRED_FEATURES, 0),
            None
        );
        assert_eq!(
            decode_svm_caps(CPUID_SVM_REV, 1, SVM_REQUIRED_FEATURES, 0),
            None
        );
        assert_eq!(
            decode_svm_caps(CPUID_SVM_REV, 8, SVM_REQUIRED_FEATURES, VM_CR_SVMDIS),
            None
        );

        let mut model = super::super::model::Model::reset();
        model.cpuid.push(KvmCpuidEntry2 {
            function: 0,
            eax: 0x11,
            ebx: 0x22,
            ecx: 0x33,
            edx: 0x44,
            ..KvmCpuidEntry2::default()
        });
        let initial_pat = model.pat;
        let valid_new_pat = 0x0007_0406_0604_0700u64;
        let mut state = State {
            model,
            delivered: false,
            interrupt_shadow: true,
            pending_gp: false,
            regs: Regs {
                rip: 0x1000,
                rax: 0,
                rbx: 0xaaaa,
                rcx: 0,
                rdx: 0xbbbb,
                rflags: RFLAGS_RESERVED_ONE | 0x200,
                ..Regs::default()
            },
            sregs: state::reset(),
        };
        let mut pending_excp = None;

        let exit_from_raw =
            |raw: u64, exit_info_1: u64, exit_info_2: u64, guest_rip: u64, guest_next_rip: u64| {
                SvmExitInfo {
                    exit_code: SvmExitCode::try_from(raw),
                    exit_info_1,
                    exit_info_2,
                    guest_rip,
                    guest_next_rip,
                }
            };

        assert_eq!(
            entry_failure_reason(&exit_from_raw(u64::MAX, 0, 0, 0x1000, 0)),
            Some(u64::MAX)
        );
        assert_eq!(
            entry_failure_reason(&exit_from_raw(u64::MAX - 1, 0, 0, 0x1000, 0)),
            Some(u64::MAX - 1)
        );

        // Missing or bogus `guest_next_rip` on CPUID (0x72), MSR (0x7c, read &
        // write), HLT (0x78), INVD (0x76), and WBINVD (0x89) must fail with
        // `EIO` and zero partial writeback to `regs`, `model`,
        // `interrupt_shadow`, or `pending_exception`.
        for bad_next_rip in [0u64, 0x1000, 0x1010, 0x0fff] {
            for (raw, info1, rcx, rax, rdx) in [
                (0x72u64, 0, 0, 0, 0),
                (
                    0x7c,
                    1,
                    0x277,
                    valid_new_pat & 0xffff_ffff,
                    valid_new_pat >> 32,
                ),
                (0x7c, 0, 0x277, 0x9999, 0x8888),
                (0x7c, 0, 0xdead, 0x9999, 0x8888),
                (0x78, 0, 0, 0, 0),
                (0x76, 0, 0, 0, 0),
                (0x89, 0, 0, 0, 0),
            ] {
                state.regs.rcx = rcx;
                state.regs.rax = rax;
                state.regs.rdx = rdx;
                let before_regs = state.regs;
                let err = classify_exit_state(
                    &mut state,
                    &mut pending_excp,
                    exit_from_raw(raw, info1, 0, 0x1000, bad_next_rip),
                    raw,
                    None,
                )
                .unwrap_err();
                assert_eq!(err.linux_errno(), Errno::EIO);
                assert_eq!(state.regs.rip, before_regs.rip);
                assert_eq!(state.regs.rax, before_regs.rax);
                assert_eq!(state.regs.rbx, before_regs.rbx);
                assert_eq!(state.regs.rcx, before_regs.rcx);
                assert_eq!(state.regs.rdx, before_regs.rdx);
                assert_eq!(state.model.pat, initial_pat);
                assert!(state.interrupt_shadow);
                assert_eq!(pending_excp, None);
            }
        }

        // Known-but-unemulated exits (`CR4_WRITE = 0x14`) and unrecognized
        // hardware exit codes (`0x4ff`) pass their original raw `u64` straight
        // through `X86Exit::Unknown` without advancing `RIP` or clearing
        // `interrupt_shadow`.
        assert_eq!(SvmExitCode::try_from(0x14), Ok(SvmExitCode::CrWrite(4)));
        assert_eq!(SvmExitCode::try_from(0x4ff), Err(0x4ff));
        for raw in [0x14u64, 0x4ff] {
            let (exit, advanced) = classify_exit_state(
                &mut state,
                &mut pending_excp,
                exit_from_raw(raw, 0, 0, 0x1000, 0x1003),
                raw,
                None,
            )
            .unwrap();
            assert!(matches!(exit, Exit::Arch(X86Exit::Unknown(code)) if code == raw));
            assert_eq!(advanced, None);
            assert_eq!(state.regs.rip, 0x1000);
            assert!(state.interrupt_shadow);
            assert_eq!(pending_excp, None);
        }

        // Prefixed 3-byte `66 0f a2` CPUID advances `RIP` to `0x1003`, writes
        // leaf-0 registers, and lifts `interrupt_shadow`.
        state.regs.rax = 0;
        state.regs.rcx = 0;
        let (exit, advanced) = classify_exit_state(
            &mut state,
            &mut pending_excp,
            exit_from_raw(0x72, 0, 0, 0x1000, 0x1003),
            0x72,
            None,
        )
        .unwrap();
        assert!(matches!(exit, Exit::Nothing));
        assert_eq!(advanced, Some(0x1003));
        assert_eq!(state.regs.rip, 0x1003);
        assert_eq!(
            (
                state.regs.rax,
                state.regs.rbx,
                state.regs.rcx,
                state.regs.rdx
            ),
            (0x11, 0x22, 0x33, 0x44)
        );
        assert!(!state.interrupt_shadow);

        // Unadvertised MSR with valid `guest_next_rip` queues `#GP(0)` at
        // `guest_rip` without advancing `RIP` or clearing `interrupt_shadow`.
        state.interrupt_shadow = true;
        state.regs.rcx = 0xdead;
        let (exit, advanced) = classify_exit_state(
            &mut state,
            &mut pending_excp,
            exit_from_raw(0x7c, 0, 0, 0x1003, 0x1005),
            0x7c,
            None,
        )
        .unwrap();
        assert!(matches!(exit, Exit::Nothing));
        assert_eq!(advanced, None);
        assert_eq!(state.regs.rip, 0x1003);
        assert!(state.interrupt_shadow);
        assert_eq!(pending_excp, Some(SvmException::general_protection()));
        pending_excp = None;

        // `IOIO` preserves `EXITINFO2` when `guest_next_rip` is zero, and
        // rejects missing `RIP` when both fields are zero.
        let io_info1 = (0xe9u64 << 16) | (1 << 4); // 1-byte OUT to port 0xe9
        state.regs.rax = 0x5a;
        let (io_exit, advanced) = classify_exit_state(
            &mut state,
            &mut pending_excp,
            exit_from_raw(0x7b, io_info1, 0x1005, 0x1003, 0),
            0x7b,
            None,
        )
        .unwrap();
        assert_eq!(advanced, None);
        assert!(matches!(
            io_exit,
            Exit::PortIoWrite {
                next_rip: 0x1005,
                ..
            }
        ));
        assert!(matches!(
            classify_exit_state(
                &mut state,
                &mut pending_excp,
                exit_from_raw(0x7b, io_info1, 0, 0x1003, 0),
                0x7b,
                None,
            ),
            Err(e) if e.linux_errno() == Errno::EIO
        ));
        assert!(matches!(
            classify_exit_state(
                &mut state,
                &mut pending_excp,
                exit_from_raw(0x7b, io_info1, 0x1005, 0x1003, 0x1020),
                0x7b,
                None,
            ),
            Err(e) if e.linux_errno() == Errno::EIO
        ));

        // 16-bit IP wraparound (`0xffff -> 0x0002`) is valid only in 16-bit code,
        // and rejected without partial writeback in 32-bit protected mode (`CS.db = 1`).
        assert!(valid_sequential_rip(0xffff, 0x0002, true));
        assert!(!valid_sequential_rip(0xffff, 0x0002, false));
        assert!(valid_sequential_rip(0xffff_ffff, 0x0000_0002, false));
        state.sregs.cr0 |= CR0_PE;
        state.sregs.cs.db = 1;
        state.regs.rip = 0xffff;
        state.regs.rax = 0;
        state.regs.rbx = 0x7777;
        state.interrupt_shadow = true;
        assert!(matches!(
            classify_exit_state(
                &mut state,
                &mut pending_excp,
                exit_from_raw(0x72, 0, 0, 0xffff, 0x0002),
                0x72,
                None,
            ),
            Err(e) if e.linux_errno() == Errno::EIO
        ));
        assert_eq!(state.regs.rip, 0xffff);
        assert_eq!(state.regs.rbx, 0x7777);
        assert!(state.interrupt_shadow);
    }
}
