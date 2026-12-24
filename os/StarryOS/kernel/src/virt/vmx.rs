//! VMX execution on the calling CPU. No user copy, allocation or sleeping
//! operation is permitted between VMXON and VMXOFF.

use alloc::sync::Arc;

use ax_cpu::{
    PhysAddr,
    virtualization::{
        Backend, EptPointer, Exit, GuestXstate, PerCpu, Vcpu, VcpuControlMemory,
        VirtualizationError, VmcsControl32, VmcsControl64, VmcsControlNW, VmcsGuest16 as S,
        VmcsGuest32 as D, VmcsGuest64 as Q, VmcsGuestNW as N, VmcsReadOnly32, VmcsReadOnly64,
        VmcsReadOnlyNW, VmxControl, VmxControlMemory, VmxControls, VmxExitReason, VmxInterruptInfo,
        VmxIoExitInfo, XstateLayout,
    },
};
use axvm_execution::{
    Backend as ExecutionBackend, Bindings, RetirementFailure, RetirementStep, VcpuRunResult,
};

use super::{
    memory::{PAGE, Pages},
    state::{Regs, Sregs},
};
use crate::{Errno, StarryError, StarryResult, mm::SecondaryInterval, sync::PreemptIrqSaveGuard};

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

pub(super) enum Stop {
    Halt,
    Cpuid,
    Io(VmxIoExitInfo),
    Fault { address: usize, write: bool },
    Interrupt,
    Resume,
    Window,
    Shutdown,
    Unsupported(u32),
}

/// Only the stopped state crosses a scheduling or ownership boundary.
pub(crate) struct IntelCpu {
    cpu: Vcpu<Pages>,
    local: PerCpu<Pages>,
    bindings: Arc<Bindings>,
    pending_invalidation: Option<EptPointer>,
    configured: bool,
    pending_gp: bool,
    pub delivered: bool,
    pub ready: bool,
    pub model: super::model::Model,
    pub regs: Regs,
    pub sregs: Sregs,
}

// SAFETY: the vCPU mutex serializes access. The VMXON lease is inactive
// between with_bound calls. IRQs and preemption stay disabled until both
// VMCLEAR and VMXOFF, so the active PerCpu can never migrate. All
// hardware pages have stable, owned direct mappings; ax-cpu refreshes its
// host context on bind and clears the temporary xstate pointer after exit.
unsafe impl Send for IntelCpu {}

fn device_error(e: VirtualizationError) -> StarryError {
    warn!("KVM control: {e:?}");
    Errno::EIO.into()
}

impl ExecutionBackend for IntelCpu {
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
        Some(ax_hal::percpu::this_cpu_id())
    }

    fn retirement_failed(&mut self, failure: RetirementFailure<Self::Error>) -> ! {
        panic!(
            "active VMX binding retained: {failure:?}, EPT={:?}",
            self.pending_invalidation
        )
    }
}

impl IntelCpu {
    pub fn new() -> StarryResult<Self> {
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
            bindings: Arc::new(Bindings::new()),
            pending_invalidation: None,
            model: super::model::Model::reset(),
            configured: false,
            pending_gp: false,
            delivered: false,
            ready: false,
            regs: Regs {
                rip: 0xfff0,
                rflags: 2,
                ..Regs::default()
            },
            sregs: Sregs::default(),
        })
    }

    pub fn set_sregs(&mut self, sregs: Sregs) -> StarryResult {
        if sregs.cr4 & !0x7ff != 0
            || sregs.cr8 != 0
            || sregs.cr2 != 0
            || sregs.interrupts != [0; 4]
            || sregs.efer != 0
            || (sregs.cr0 & (1 << 31) != 0 && sregs.cr0 & 1 == 0)
        {
            return Err(StarryError::InvalidInput);
        }
        self.sregs = sregs;
        self.configured = false;
        Ok(())
    }

    pub(super) fn enter(
        &mut self,
        interval: &SecondaryInterval<'_>,
        root: PhysAddr,
        pending: Option<u8>,
        window: bool,
    ) -> StarryResult<Stop> {
        self.delivered = false;
        self.with_bound(|cpu| {
            // SAFETY: this CPU owns the enabled VMX interval. MM prevents
            // changes to this root until invalidation and unloading finish.
            let ept = unsafe { EptPointer::for_current_cpu(root, false) }.map_err(device_error)?;
            // The binding must retire this exact root even on a cancelled
            // entry, a backend error or a decoding failure.
            cpu.pending_invalidation = Some(ept);
            let result = interval.run(|| cpu.run_bound(ept, pending, window));
            match result? {
                VcpuRunResult::VmExit(stop) => Ok(stop),
                VcpuRunResult::Retry | VcpuRunResult::ExitRequested => Ok(Stop::Interrupt),
            }
        })
    }

    // The VMCS retains segment and descriptor state across VMCLEAR. Read
    // it only on demand instead of issuing 38 VMREADs on each host tick.
    pub fn sregs(&mut self) -> StarryResult<Sregs> {
        if self.configured {
            self.with_bound(Self::read_sregs)?;
        }
        Ok(self.sregs)
    }

    fn read_sregs(&mut self) -> StarryResult {
        let c = self.cpu.vmx_controls_mut().ok_or(StarryError::BadState)?;
        sync_segments(c, &mut self.sregs, false)?;
        self.sregs.gdt.base = c.read(N::GDTR_BASE).map_err(device_error)? as u64;
        self.sregs.gdt.limit = c.read(D::GDTR_LIMIT).map_err(device_error)? as u16;
        self.sregs.idt.base = c.read(N::IDTR_BASE).map_err(device_error)? as u64;
        self.sregs.idt.limit = c.read(D::IDTR_LIMIT).map_err(device_error)? as u16;
        self.sregs.cr3 = c.read(N::CR3).map_err(device_error)? as u64;
        self.sregs.cr0 = (self.sregs.cr0 & !1) | (c.read(N::CR0).map_err(device_error)? as u64 & 1);
        Ok(())
    }

    fn with_bound<T>(&mut self, f: impl FnOnce(&mut Self) -> StarryResult<T>) -> StarryResult<T> {
        let bindings = Arc::clone(&self.bindings);
        let _pin = PreemptIrqSaveGuard::new();
        let id = bindings
            .try_begin(ax_hal::percpu::this_cpu_id())
            .ok_or(Errno::EBUSY)?;
        axvm_execution::with_bound(id, self, f).map_err(device_error)?
    }

    fn run_bound(
        &mut self,
        ept: EptPointer,
        pending: Option<u8>,
        window: bool,
    ) -> StarryResult<Stop> {
        let c = self.cpu.vmx_controls_mut().ok_or(StarryError::BadState)?;
        if !self.configured {
            configure(c, &mut self.sregs)?;
            self.configured = true;
        }
        c.write(VmcsControl64::EPTP, ept.bits())
            .map_err(device_error)?;
        c.write(N::RSP, self.regs.rsp as usize)
            .map_err(device_error)?;
        c.write(N::RIP, self.regs.rip as usize)
            .map_err(device_error)?;
        c.write(N::RFLAGS, self.regs.rflags as usize | 2)
            .map_err(device_error)?;
        c.write(VmcsControl64::TSC_OFFSET, self.model.tsc_offset)
            .map_err(device_error)?;
        c.write(Q::IA32_PAT, self.model.pat).map_err(device_error)?;
        c.write(D::IA32_SYSENTER_CS, self.model.sysenter[0] as u32)
            .map_err(device_error)?;
        c.write(N::IA32_SYSENTER_ESP, self.model.sysenter[1] as usize)
            .map_err(device_error)?;
        c.write(N::IA32_SYSENTER_EIP, self.model.sysenter[2] as usize)
            .map_err(device_error)?;
        const VALID: u32 = 1 << 31;
        const WINDOW: u32 = 1 << 2;
        let ready = self.regs.rflags & 0x200 != 0
            && c.read(D::INTERRUPTIBILITY_STATE).map_err(device_error)? & 3 == 0;
        // A fault belongs to the instruction at RIP and takes priority over a
        // queued IRQ. Do not consume the IRQ while delivering the exception.
        let inject = pending.filter(|_| ready && !self.pending_gp);
        let field = VmcsControl32::PRIMARY_PROCBASED_EXEC_CONTROLS;
        let mut control = c.read(field).map_err(device_error)? & !WINDOW;
        if !self.pending_gp && inject.is_none() && (pending.is_some() || window) {
            control |= WINDOW;
        }
        c.write(field, control).map_err(device_error)?;
        if self.pending_gp {
            // Unrestricted guests in real mode take #GP via the IVT with
            // no error code. CR0.PE may have changed since SET_SREGS.
            let protected = c.read(N::CR0).map_err(device_error)? & 1 != 0;
            c.inject_interrupt(VmxInterruptInfo::from(13, protected.then_some(0)), 0)
                .map_err(device_error)?;
        } else {
            c.write(
                VmcsControl32::VMENTRY_INTERRUPTION_INFO_FIELD,
                inject.map_or(0, |v| VALID | u32::from(v)),
            )
            .map_err(device_error)?;
        }
        let r = &self.regs;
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
        // SAFETY: the bound machine owns its xstate and controls. EPT covers
        // only MM-authorized RAM. Port, MSR, debug and external interrupt exits
        // are armed; host xstate is restored by ax-cpu before Rust resumes.
        let exit = unsafe { self.cpu.run() }.map_err(|e| {
            warn!("KVM run: {e:?}");
            Errno::EIO
        })?;
        let Exit::Vmx(exit) = exit else {
            return Err(Errno::EIO.into());
        };
        if exit.entry_failure {
            warn!("KVM bad entry: {:?}", exit.exit_reason);
            return Err(Errno::EIO.into());
        }
        let g = self.cpu.registers();
        let r = &mut self.regs;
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
        self.model.started = true;
        r.rip = exit.guest_rip as u64;
        r.rsp = c.read(N::RSP).map_err(device_error)? as u64;
        r.rflags = c.read(N::RFLAGS).map_err(device_error)? as u64;
        // EPT faults while fetching the IDT or writing the stack leave
        // delivery unfinished. Keep the vector pending until it completes.
        let interrupted = (inject.is_some() || self.pending_gp)
            && c.read(VmcsReadOnly32::IDT_VECTORING_INFO)
                .map_err(device_error)?
                & VALID
                != 0;
        self.delivered = inject.is_some() && !interrupted;
        self.pending_gp &= interrupted;
        self.ready = r.rflags & 0x200 != 0
            && c.read(D::INTERRUPTIBILITY_STATE).map_err(device_error)? & 3 == 0;
        let next = r.rip.wrapping_add(u64::from(exit.exit_instruction_length));
        Ok(match exit.exit_reason {
            Ok(VmxExitReason::Cpuid) => {
                r.rip = next;
                Stop::Cpuid
            }
            Ok(reason @ (VmxExitReason::MsrRead | VmxExitReason::MsrWrite)) => {
                if self.model.emulate_msr(r, reason == VmxExitReason::MsrWrite) {
                    r.rip = next;
                } else {
                    self.pending_gp = true;
                }
                Stop::Resume
            }
            Ok(VmxExitReason::Hlt) => {
                r.rip = next;
                Stop::Halt
            }
            Ok(VmxExitReason::IoInstruction) => {
                let io = c.io_exit_info().map_err(device_error)?;
                if io.is_string || io.is_repeat || !matches!(io.access_size, 1 | 2 | 4) {
                    return Err(Errno::EOPNOTSUPP.into());
                }
                r.rip = next;
                Stop::Io(io)
            }
            Ok(VmxExitReason::EptViolation) => Stop::Fault {
                address: c
                    .read(VmcsReadOnly64::GUEST_PHYSICAL_ADDR)
                    .map_err(device_error)? as usize,
                write: c
                    .read(VmcsReadOnlyNW::EXIT_QUALIFICATION)
                    .map_err(device_error)?
                    & 2
                    != 0,
            },
            Ok(VmxExitReason::InterruptWindow) if pending.is_none() => Stop::Window,
            Ok(VmxExitReason::InterruptWindow) | Ok(VmxExitReason::ExternalInterrupt) => {
                Stop::Interrupt
            }
            Ok(VmxExitReason::TripleFault) => Stop::Shutdown,
            Ok(other) => Stop::Unsupported(other as u32),
            Err(other) => Stop::Unsupported(other),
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
    for (control, bits) in [
        // External-interrupt exiting (bit 0) applies even with guest IF=0.
        // We rely on host timer IRQs and drop the pin after every VM exit.
        (VmxControl::PinBased, 1 | 1 << 3),
        (
            VmxControl::Primary,
            1 << 31 | msr_control | 1 << 24 | 1 << 23 | 1 << 11 | 1 << 7 | 1 << 3,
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
    c.write(VmcsControl32::EXCEPTION_BITMAP, u32::MAX)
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
        (N::CR3, s.cr3),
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
                c.write(D::$rights, $seg.rights()).map_err(device_error)?;
            } else {
                let seg = &mut $seg;
                seg.selector = c.read(S::$selector).map_err(device_error)?;
                seg.base = c.read(N::$base).map_err(device_error)? as u64;
                seg.limit = c.read(D::$limit).map_err(device_error)?;
                let rights = c.read(D::$rights).map_err(device_error)?;
                seg.kind = (rights & 15) as u8;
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
