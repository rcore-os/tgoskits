//! VMX execution on the calling CPU. No user copy, allocation or sleeping
//! operation is permitted between VMXON and VMXOFF.

use alloc::sync::Arc;

use ax_cpu::{
    PhysAddr,
    virtualization::{
        Backend, CrAccessInfo, EptPointer, Exit as HardwareExit, GuestXstate, PerCpu, Vcpu,
        VcpuControlMemory, VirtualizationError, VmcsControl32, VmcsControl64, VmcsControlNW,
        VmcsGuest16 as S, VmcsGuest32 as D, VmcsGuest64 as Q, VmcsGuestNW as N, VmcsReadOnly32,
        VmcsReadOnly64, VmcsReadOnlyNW, VmxControl, VmxControlMemory, VmxControls, VmxExitInfo,
        VmxExitReason, VmxInterruptInfo, XstateLayout,
    },
};
use ax_memory_addr::PAGE_SIZE_4K as PAGE;
use axvm_execution::{
    Backend as ExecutionBackend, CpuSet, HostOps, IoReadExit, IoWriteExit, NestedPageFaultExit,
    RetirementFailure, RetirementStep,
};
use axvm_types::{AccessWidth, GuestPhysAddr, MappingFlags, Port};
use kvm_uapi::KvmSregs as Sregs;

use super::{EntryFailure, Exit, State, X86Exit, pages::Pages, state};
use crate::{Errno, StarryError, StarryResult, sync::PreemptIrqSaveGuard};

const INTERRUPTION_VALID: u32 = 1 << 31;
const INTERRUPT_SHADOW: u32 = (1 << 0) | (1 << 1); // Blocking by STI and MOV SS.

pub(crate) fn available() -> bool {
    let _pin = PreemptIrqSaveGuard::new();
    if Backend::detect() != Some(Backend::Vmx) {
        return false;
    }
    // SAFETY: CPL0 and CPUID.VMX, with preemption disabled. Read only
    // MSRs enumerated by the preceding test; never change firmware policy.
    unsafe {
        x86::msr::rdmsr(0x3a) & 5 == 5
            && VmxControl::Primary
                .capabilities()
                .is_ok_and(|c| c.allows(1 << 31))
            && VmxControl::Secondary
                .capabilities()
                .is_ok_and(|c| c.allows(1 << 1 | 1 << 7))
            && EptPointer::for_current_cpu(PhysAddr::from_usize(0), false).is_ok()
    }
}

// Publish a CPU only after the VMX capability check on that CPU. PerCpu
// enables VMX inside the common binding and disables it before unpinning.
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
    pending_invalidation: Option<EptPointer>,
    pub(super) state: State,
}

// SAFETY: the vCPU mutex serializes access. The VMXON lease is inactive
// between with_bound calls. IRQs and preemption stay disabled until both
// VMCLEAR and VMXOFF, so the active PerCpu can never migrate. All
// hardware pages have stable, owned direct mappings; ax-cpu refreshes its
// host context on bind and clears the temporary xstate pointer after exit.
unsafe impl Send for Cpu {}

fn device_error(e: VirtualizationError) -> StarryError {
    warn!("KVM control: {e:?}");
    Errno::EIO.into()
}

impl From<VirtualizationError> for StarryError {
    fn from(error: VirtualizationError) -> Self {
        device_error(error)
    }
}

impl ExecutionBackend for Cpu {
    type Error = VirtualizationError;

    fn enable(&mut self) -> Result<(), Self::Error> {
        // SAFETY: with_bound pins this CPU at CPL0 with IRQs masked.
        unsafe { self.local.enable() }
    }

    fn load(&mut self) -> Result<(), Self::Error> {
        // SAFETY: this owner holds the enabled CPU and inactive control pages.
        unsafe { self.cpu.bind() }
    }

    fn invalidate(&mut self) -> Result<(), Self::Error> {
        if let Some(root) = self.pending_invalidation {
            // SAFETY: the MM interval still retains this root. VMX remains
            // enabled and pinned here, including on the sole permitted retry.
            unsafe { root.invalidate()? };
            self.pending_invalidation = None;
        }
        Ok(())
    }

    fn unload(&mut self) -> Result<(), Self::Error> {
        // SAFETY: the guest stopped on this CPU and INVEPT has completed.
        unsafe { self.cpu.unbind() }
    }

    fn disable(&mut self) -> Result<(), Self::Error> {
        // SAFETY: load failed without binding, or VMCLEAR succeeded. Only
        // the original CPU owner can now restore the saved host controls.
        unsafe { self.local.disable() }
    }

    fn retry_cpu(&self, step: RetirementStep, error: &VirtualizationError) -> Option<usize> {
        // ax-cpu retains VMCS/VMXON leases on instruction rejection. INVEPT
        // is repeatable with the exact same live EPTP. Never retry bad state.
        if *error != VirtualizationError::InstructionFailed
            || (step == RetirementStep::Invalidate) != self.pending_invalidation.is_some()
        {
            return None;
        }
        Some(ax_percpu::this_cpu_id())
    }

    fn retirement_failed(&mut self, failure: RetirementFailure<Self::Error>) -> ! {
        panic!(
            "active VMX binding retained: {failure:?}, EPT={:?}",
            self.pending_invalidation
        )
    }
}

impl Cpu {
    pub(super) fn new(cpus: Arc<CpuSet>) -> StarryResult<Self> {
        if !available() {
            return Err(Errno::ENODEV.into());
        }
        // SAFETY: the Starry kernel runs at CPL0 on a VMX-capable processor.
        // bind() revalidates the xstate layout before each hardware entry.
        let layout = unsafe { XstateLayout::current() };
        let count = layout.byte_len().div_ceil(PAGE);
        let xstate = GuestXstate::new(layout, Pages::new(count)?, Pages::new(count)?)
            .map_err(device_error)?;
        let controls = VmxControlMemory {
            vmcs: Pages::new(1)?,
            io_bitmap_a: Pages::new(1)?,
            io_bitmap_b: Pages::new(1)?,
            msr_bitmap: Pages::new(1)?,
        };
        // SAFETY: all pages are freshly allocated and inactive, on the
        // detected VMX backend. Construction does not bind to the CPU.
        let cpu =
            unsafe { Vcpu::new(VcpuControlMemory::Vmx(controls), xstate) }.map_err(device_error)?;
        Ok(Self {
            cpu,
            local: PerCpu::new(Pages::new(1)?).map_err(device_error)?,
            cpus,
            pending_invalidation: None,
            state: State::reset(),
        })
    }

    pub fn set_sregs(&mut self, sregs: Sregs) -> StarryResult {
        if !state::valid(&sregs) {
            return Err(StarryError::InvalidInput);
        }
        self.state.sregs = sregs;
        self.state.reload_sregs = true;
        Ok(())
    }

    pub(super) fn enter(
        &mut self,
        root: PhysAddr,
        pending: Option<u8>,
        window: bool,
    ) -> StarryResult<Exit> {
        // SAFETY: Runner pins and binds the local processor under D's MM
        // interval. The grant owner retains this root through invalidation.
        let ept = unsafe { EptPointer::for_current_cpu(root, false) }.map_err(device_error)?;
        self.pending_invalidation = Some(ept);
        let inject = self.prepare_entry(ept, pending, window)?;
        // SAFETY: the bound machine owns its xstate and controls. EPT covers
        // only MM-authorized RAM. Port, MSR, debug and external interrupt exits
        // are armed. The syscall bank and GS base come only from validated
        // imports or stopped hardware state. ax-cpu restores the host MSRs,
        // CR2 and xstate before Rust resumes.
        let exit = unsafe { self.cpu.run() }.map_err(|e| {
            warn!("KVM run: {e:?}");
            Errno::EIO
        })?;
        let HardwareExit::Vmx(exit) = exit else {
            return Err(Errno::EIO.into());
        };
        if exit.entry_failure {
            let reason = self
                .cpu
                .vmx_controls_mut()
                .ok_or(StarryError::BadState)?
                .read(VmcsReadOnly32::EXIT_REASON)
                .map_err(device_error)?;
            return Ok(Exit::FailEntry(EntryFailure {
                reason: reason as u64,
                cpu: ax_percpu::this_cpu_id() as u32,
            }));
        }

        // An unsupported exit still stopped a running guest. Snapshot it
        // while the VMCS is bound, before any fallible exit interpretation.
        self.read_stopped_state(&exit, inject.is_some())?;
        self.decode_exit(exit, pending)
    }

    fn prepare_entry(
        &mut self,
        ept: EptPointer,
        pending: Option<u8>,
        window: bool,
    ) -> StarryResult<Option<u8>> {
        let c = self.cpu.vmx_controls_mut().ok_or(StarryError::BadState)?;
        if self.state.reload_sregs {
            configure(c, &mut self.state.sregs)?;
            self.state.reload_sregs = false;
        }
        c.write(VmcsControl64::EPTP, ept.bits())
            .map_err(device_error)?;
        c.write(N::CR3, self.state.sregs.cr3 as usize)
            .map_err(device_error)?;
        c.write(N::RSP, self.state.regs.rsp as usize)
            .map_err(device_error)?;
        c.write(N::RIP, self.state.regs.rip as usize)
            .map_err(device_error)?;
        c.write(N::RFLAGS, self.state.regs.rflags as usize | 2)
            .map_err(device_error)?;
        c.write(VmcsControl64::TSC_OFFSET, self.state.model.tsc_offset)
            .map_err(device_error)?;
        c.write(Q::IA32_PAT, self.state.model.pat)
            .map_err(device_error)?;
        c.write(D::IA32_SYSENTER_CS, self.state.model.sysenter[0] as u32)
            .map_err(device_error)?;
        c.write(N::IA32_SYSENTER_ESP, self.state.model.sysenter[1] as usize)
            .map_err(device_error)?;
        c.write(N::IA32_SYSENTER_EIP, self.state.model.sysenter[2] as usize)
            .map_err(device_error)?;
        const WINDOW: u32 = 1 << 2;
        // I/O can complete while the VMCS is unbound. Reconcile only the
        // instruction shadow before deciding whether to inject an IRQ.
        if !self.state.interrupt_shadow {
            let bits = c.read(D::INTERRUPTIBILITY_STATE).map_err(device_error)?;
            if bits & INTERRUPT_SHADOW != 0 {
                c.write(D::INTERRUPTIBILITY_STATE, bits & !INTERRUPT_SHADOW)
                    .map_err(device_error)?;
            }
        }
        // A fault belongs to the instruction at RIP and takes priority over a
        // queued IRQ. Do not consume the IRQ while delivering the exception.
        let inject = pending.filter(|_| self.state.can_inject_irq());
        let field = VmcsControl32::PRIMARY_PROCBASED_EXEC_CONTROLS;
        let mut control = c.read(field).map_err(device_error)? & !WINDOW;
        if !self.state.pending_gp && inject.is_none() && (pending.is_some() || window) {
            control |= WINDOW;
        }
        c.write(field, control).map_err(device_error)?;
        if self.state.pending_gp {
            // Unrestricted guests in real mode take #GP via the IVT with
            // no error code. CR0.PE may have changed since SET_SREGS.
            let protected = c.read(N::CR0).map_err(device_error)? & 1 != 0;
            c.inject_interrupt(VmxInterruptInfo::from(13, protected.then_some(0)), 0)
                .map_err(device_error)?;
        } else {
            c.write(
                VmcsControl32::VMENTRY_INTERRUPTION_INFO_FIELD,
                inject.map_or(0, |v| INTERRUPTION_VALID | u32::from(v)),
            )
            .map_err(device_error)?;
        }
        self.cpu.set_page_fault_address(self.state.sregs.cr2);
        self.cpu.set_syscall_registers(self.state.model.syscall);
        let r = &self.state.regs;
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
        Ok(inject)
    }

    fn read_stopped_state(&mut self, exit: &VmxExitInfo, injected: bool) -> StarryResult {
        self.state.sregs.cr2 = self.cpu.page_fault_address();
        self.state.model.syscall = self.cpu.syscall_registers();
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
        let c = self.cpu.vmx_controls_mut().ok_or(StarryError::BadState)?;
        self.state.model.started = true;
        r.rip = exit.guest_rip as u64;
        // EPT faults while fetching the IDT or writing the stack leave
        // delivery unfinished. Keep the vector pending until it completes.
        let interrupted = (injected || self.state.pending_gp)
            && c.read(VmcsReadOnly32::IDT_VECTORING_INFO)
                .map_err(device_error)?
                & INTERRUPTION_VALID
                != 0;
        self.state.delivered = injected && !interrupted;
        self.state.pending_gp &= interrupted;
        r.rsp = c.read(N::RSP).map_err(device_error)? as u64;
        r.rflags = c.read(N::RFLAGS).map_err(device_error)? as u64;
        self.state.interrupt_shadow =
            c.read(D::INTERRUPTIBILITY_STATE).map_err(device_error)? & INTERRUPT_SHADOW != 0;
        sync_segments(c, &mut self.state.sregs, false)?;
        self.state.sregs.gdt.base = c.read(N::GDTR_BASE).map_err(device_error)? as u64;
        self.state.sregs.gdt.limit = c.read(D::GDTR_LIMIT).map_err(device_error)? as u16;
        self.state.sregs.idt.base = c.read(N::IDTR_BASE).map_err(device_error)? as u64;
        self.state.sregs.idt.limit = c.read(D::IDTR_LIMIT).map_err(device_error)? as u16;
        self.state.sregs.cr3 = c.read(N::CR3).map_err(device_error)? as u64;
        self.state.sregs.cr0 =
            (self.state.sregs.cr0 & !1) | (c.read(N::CR0).map_err(device_error)? as u64 & 1);
        Ok(())
    }

    fn decode_exit(&mut self, exit: VmxExitInfo, pending: Option<u8>) -> StarryResult<Exit> {
        let c = self.cpu.vmx_controls_mut().ok_or(StarryError::BadState)?;
        let r = &mut self.state.regs;
        let next = r.rip.wrapping_add(u64::from(exit.exit_instruction_length));
        Ok(match exit.exit_reason {
            Ok(VmxExitReason::Cpuid) => {
                let [a, b, c, d] = self.state.model.cpuid(r.rax as u32, r.rcx as u32);
                r.rax = a.into();
                r.rbx = b.into();
                r.rcx = c.into();
                r.rdx = d.into();
                self.state.complete_instruction(next);
                Exit::Nothing
            }
            Ok(reason @ (VmxExitReason::MsrRead | VmxExitReason::MsrWrite)) => {
                if self.state.emulate_msr(reason == VmxExitReason::MsrWrite) {
                    self.state.complete_instruction(next);
                } else {
                    self.state.pending_gp = true;
                }
                Exit::Nothing
            }
            Ok(VmxExitReason::CrAccess) => {
                let qualification = c.read(VmcsReadOnlyNW::EXIT_QUALIFICATION)?;
                let previous_cr8 = self.state.sregs.cr8;
                if !self
                    .state
                    .control_access(CrAccessInfo::decode(qualification))
                {
                    self.state.pending_gp = true;
                    return Ok(Exit::Nothing);
                }
                self.state.complete_instruction(next);
                // A lower task priority may unblock an interrupt in the
                // userspace LAPIC. Let it reassess delivery before re-entry.
                if self.state.sregs.cr8 < previous_cr8 {
                    Exit::Arch(X86Exit::TprLowered)
                } else {
                    Exit::Nothing
                }
            }
            Ok(VmxExitReason::Hlt) => {
                self.state.complete_instruction(next);
                Exit::Halt
            }
            Ok(VmxExitReason::IoInstruction) => {
                let io = c.io_exit_info().map_err(device_error)?;
                if io.is_string || io.is_repeat || !matches!(io.access_size, 1 | 2 | 4) {
                    return Err(Errno::EOPNOTSUPP.into());
                }
                let width = AccessWidth::try_from(io.access_size as usize)
                    .map_err(|_| Errno::EOPNOTSUPP)?;
                let port = Port::new(io.port);
                if io.is_in {
                    Exit::PortIoRead {
                        exit: IoReadExit { port, width },
                        next_rip: next,
                    }
                } else {
                    Exit::PortIoWrite {
                        exit: IoWriteExit {
                            port,
                            width,
                            data: r.rax,
                        },
                        next_rip: next,
                    }
                }
            }
            Ok(VmxExitReason::EptViolation) => {
                let addr = c
                    .read(VmcsReadOnly64::GUEST_PHYSICAL_ADDR)
                    .map_err(device_error)? as usize;
                let bits = c
                    .read(VmcsReadOnlyNW::EXIT_QUALIFICATION)
                    .map_err(device_error)?;
                // Do not decode faults on a page-table walk as data MMIO.
                // Bits 7 and 8 identify a translated guest linear address.
                if self.state.sregs.cs.l != 0 && bits & 0x180 != 0x180 {
                    return Err(Errno::EFAULT.into());
                }
                let mut access_flags = MappingFlags::empty();
                access_flags.set(MappingFlags::READ, bits & 1 != 0);
                access_flags.set(MappingFlags::WRITE, bits & 2 != 0);
                access_flags.set(MappingFlags::EXECUTE, bits & 4 != 0);
                Exit::NestedPageFault(NestedPageFaultExit {
                    addr: GuestPhysAddr::from(addr),
                    access_flags,
                })
            }
            Ok(VmxExitReason::InterruptWindow) if pending.is_none() => Exit::Arch(X86Exit::Window),
            Ok(VmxExitReason::InterruptWindow) | Ok(VmxExitReason::ExternalInterrupt) => {
                Exit::Interrupt
            }
            Ok(VmxExitReason::TripleFault) => Exit::Shutdown,
            Ok(other) => Exit::Arch(X86Exit::Unknown(other as u64)),
            Err(other) => Exit::Arch(X86Exit::Unknown(u64::from(other))),
        })
    }
}

fn configure(c: &mut VmxControls<Pages>, s: &mut Sregs) -> StarryResult {
    // No I/O or MSR passthrough. Force exits for external interrupts, NMI,
    // HLT, RDPMC, DR accesses, port I/O and WBINVD. Use unrestricted guest
    // together with EPT. Save and restore PAT and EFER on every transition.
    // Some nested hosts expose WBINVD only through their own cache
    // emulation. Request the additional trap when the CPU implements it.
    // SAFETY: a VMX-enabled CPU remains pinned throughout configuration.
    let primary = unsafe { VmxControl::Primary.capabilities() }.map_err(device_error)?;
    // SAFETY: the same bound CPU supports secondary execution controls.
    let secondary = unsafe { VmxControl::Secondary.capabilities() }.map_err(device_error)?;
    let cache_exit = if secondary.allows(1 << 6) { 1 << 6 } else { 0 };
    // ax-cpu initializes the entire MSR bitmap to ones. If bit 28 is
    // unavailable, Intel VMX unconditionally exits on RDMSR and WRMSR.
    const USE_MSR_BITMAPS: u32 = 1 << 28;
    let msr_control = if primary.allows(USE_MSR_BITMAPS) {
        c.write(
            VmcsControl64::MSR_BITMAPS_ADDR,
            c.msr_address().as_usize() as u64,
        )
        .map_err(device_error)?;
        USE_MSR_BITMAPS
    } else {
        0
    };
    // Capture writes to the page-table root and keep the guest task
    // priority separate from the host's interrupt mask.
    const CR3_EXITS: u32 = (1 << 15) | (1 << 16);
    const CR8_EXITS: u32 = (1 << 19) | (1 << 20);
    for (control, bits) in [
        // External-interrupt exiting (bit 0) applies even with guest IF=0.
        // We rely on host timer IRQs and drop the pin after every VM exit.
        (VmxControl::PinBased, 1 | 1 << 3),
        (
            VmxControl::Primary,
            1 << 31
                | msr_control
                | 1 << 24
                | 1 << 23
                | CR8_EXITS
                | CR3_EXITS
                | 1 << 11
                | 1 << 7
                | 1 << 3,
        ),
        (VmxControl::Secondary, 1 << 1 | cache_exit | 1 << 7),
        (VmxControl::Exit, 1 << 9 | 15 << 18),
        (VmxControl::Entry, 3 << 14),
    ] {
        c.initialize_control(control, bits, 0).map_err(|e| {
            warn!("KVM: cannot initialize {control:?}: {e:?}");
            Errno::EOPNOTSUPP
        })?;
    }
    // Deliver synchronous faults through the guest IVT/IDT. Keep machine
    // checks intercepted, independent of the NMI and external IRQ controls.
    const MACHINE_CHECK: u32 = 1 << 18;
    c.write(VmcsControl32::EXCEPTION_BITMAP, MACHINE_CHECK)
        .map_err(device_error)?;
    sync_segments(c, s, true)?;
    // SAFETY: the caller holds a live VMX binding on this CPU. Both fixed
    // bit MSRs are architectural VMX capabilities.
    let (fixed0, fixed4) = unsafe { (x86::msr::rdmsr(0x486), x86::msr::rdmsr(0x488)) };
    // Retain the guest-visible reset CD/NW bits in CR0_READ_SHADOW.
    // RAM has a single WB mapping. Never disable the physical cache for
    // this guest or allow it to change host cache policy.
    let cr0 = (s.cr0 & !0x60000000) | (fixed0 & !0x80000001);
    let cr4 = s.cr4 | fixed4;
    for (field, value) in [
        (N::CR0, cr0),
        (N::CR4, cr4),
        (N::DR7, 0x400),
        (N::GDTR_BASE, s.gdt.base),
        (N::IDTR_BASE, s.idt.base),
        (VmcsControlNW::CR4_GUEST_HOST_MASK, u64::MAX),
        (VmcsControlNW::CR4_READ_SHADOW, s.cr4),
        (VmcsControlNW::CR0_GUEST_HOST_MASK, !1u64),
        (VmcsControlNW::CR0_READ_SHADOW, s.cr0),
    ] {
        c.write(field, value as usize).map_err(device_error)?;
    }
    c.write(D::GDTR_LIMIT, u32::from(s.gdt.limit))
        .map_err(device_error)?;
    c.write(D::IDTR_LIMIT, u32::from(s.idt.limit))
        .map_err(device_error)?;
    c.write(Q::LINK_PTR, u64::MAX).map_err(device_error)?;
    c.write(Q::IA32_PAT, 0x0007040600070406)
        .map_err(device_error)?;
    c.write(Q::IA32_EFER, s.efer).map_err(device_error)?;
    c.synchronize_long_mode(cr0).map_err(|_| Errno::EINVAL)?;
    Ok(())
}

// Keep the VMCS field mapping identical for import and readback.
fn sync_segments(c: &mut VmxControls<Pages>, s: &mut Sregs, load: bool) -> StarryResult {
    macro_rules! segment {
        ($seg:expr, $selector:ident, $base:ident, $limit:ident, $rights:ident) => {{
            if load {
                c.write(S::$selector, $seg.selector).map_err(device_error)?;
                c.write(N::$base, $seg.base as usize)
                    .map_err(device_error)?;
                c.write(D::$limit, $seg.limit).map_err(device_error)?;
                c.write(D::$rights, state::rights($seg))
                    .map_err(device_error)?;
            } else {
                let seg = &mut $seg;
                seg.selector = c.read(S::$selector).map_err(device_error)?;
                seg.base = c.read(N::$base).map_err(device_error)? as u64;
                seg.limit = c.read(D::$limit).map_err(device_error)?;
                let rights = c.read(D::$rights).map_err(device_error)?;
                seg.segment_type = (rights & 15) as u8;
                seg.s = ((rights >> 4) & 1) as u8;
                seg.dpl = ((rights >> 5) & 3) as u8;
                seg.present = ((rights >> 7) & 1) as u8;
                seg.avl = ((rights >> 12) & 1) as u8;
                seg.l = ((rights >> 13) & 1) as u8;
                seg.db = ((rights >> 14) & 1) as u8;
                seg.g = ((rights >> 15) & 1) as u8;
                seg.unusable = ((rights >> 16) & 1) as u8;
            }
        }};
    }
    segment!(s.cs, CS_SELECTOR, CS_BASE, CS_LIMIT, CS_ACCESS_RIGHTS);
    segment!(s.ss, SS_SELECTOR, SS_BASE, SS_LIMIT, SS_ACCESS_RIGHTS);
    segment!(s.ds, DS_SELECTOR, DS_BASE, DS_LIMIT, DS_ACCESS_RIGHTS);
    segment!(s.es, ES_SELECTOR, ES_BASE, ES_LIMIT, ES_ACCESS_RIGHTS);
    segment!(s.fs, FS_SELECTOR, FS_BASE, FS_LIMIT, FS_ACCESS_RIGHTS);
    segment!(s.gs, GS_SELECTOR, GS_BASE, GS_LIMIT, GS_ACCESS_RIGHTS);
    segment!(s.tr, TR_SELECTOR, TR_BASE, TR_LIMIT, TR_ACCESS_RIGHTS);
    segment!(
        s.ldt,
        LDTR_SELECTOR,
        LDTR_BASE,
        LDTR_LIMIT,
        LDTR_ACCESS_RIGHTS
    );
    Ok(())
}
