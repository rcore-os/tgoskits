use core::fmt::{Debug, Formatter, Result as FmtResult};
use std::collections::VecDeque;

use ax_cpu::{
    registers::Msr,
    virtualization::{
        Readable, SvmExitCode, SvmExitInfo, SvmIntercept, VmcbControlArea, VmcbCrIntercept,
        VmcbExceptionIntercept, VmcbNestedControl, VmcbTlbControl, Writeable, set_vmcb_segment,
    },
};
use bit_field::BitField;
use x86_64::registers::{
    control::{Cr0Flags, Cr4Flags, EferFlags},
    rflags::RFlags,
};
use x86_vlapic::EmulatedLocalApic;

use super::flags::*;
use crate::arch::x86_64::policy::{
    pending_event::{
        PendingEvent, PendingEventKind, PendingEventSource, is_valid_fixed_apic_vector,
        needs_interrupt_window, queue_pending_event, select_pending_event,
    },
    port_io::*,
    types::UNRESOLVED_NEXT_RIP,
    *,
};

const QEMU_EXIT_PORT: u16 = 0x604;
const X86_PIT_PORT_BASE: u16 = 0x40;
const X86_PIT_PORT_COUNT: u32 = 4;
const X86_PIT_SPEAKER_PORT: u16 = 0x61;
const X86_IOAPIC_BASE: usize = 0xfec0_0000;
const X86_IOAPIC_SIZE: usize = 0x1000;
const X86_LOCAL_APIC_EOI_OFFSET: usize = 0xb0;

const APIC_BASE_MSR: u32 = 0x1b;
const IA32_UMWAIT_CONTROL: u32 = 0xe1;
const AMD64_DE_CFG: u32 = 0xc001_1029;
const MTRR_CAP_MSR: u32 = 0xfe;
const MTRR_DEF_TYPE_MSR: u32 = 0x2ff;

const EFER_SVME: u64 = 1 << 12;
const EFER_LMA: u64 = 1 << 10;
const EFER_LME: u64 = 1 << 8;
const CR0_PG: u64 = 1 << 31;
const CR0_PE: u64 = 1 << 0;
// Keep the first SVM Linux guest model conservative. These optional CR4
// features are not required by the smoke path and can make nested SVM VMRUN
// validation fail on some hosted AMD/KVM runners when exposed directly from
// the host CPU model.
const CR4_UMIP: u64 = 1 << 11;
const CR4_LA57: u64 = 1 << 12;
const CR4_FSGSBASE: u64 = 1 << 16;
const CR4_PCIDE: u64 = 1 << 17;
const CR4_SMEP: u64 = 1 << 20;
const CR4_SMAP: u64 = 1 << 21;
const CR4_PKE: u64 = 1 << 22;
const CR4_CET: u64 = 1 << 23;
const CR4_PKS: u64 = 1 << 24;
const SVM_UNSUPPORTED_GUEST_CR4: u64 = CR4_UMIP
    | CR4_LA57
    | CR4_FSGSBASE
    | CR4_PCIDE
    | CR4_SMEP
    | CR4_SMAP
    | CR4_PKE
    | CR4_CET
    | CR4_PKS;
const X2APIC_MSR_BASE: u32 = 0x800;
// Match the current VMX/vLAPIC path, which handles x2APIC register offsets 0x00..=0x3f.
const X2APIC_MSR_END: u32 = 0x83f;
const X2APIC_EOI_MSR: u32 = X2APIC_MSR_BASE + 0xb;
const SVM_INT_CTL_V_IRQ: u32 = 1 << 8;
const SVM_INT_CTL_V_INTR_PRIO_SHIFT: u32 = 16;
const SVM_INT_CTL_V_INTR_PRIO_MASK: u32 = 0xf << SVM_INT_CTL_V_INTR_PRIO_SHIFT;
const SVM_INT_CTL_V_IGN_TPR: u32 = 1 << 20;
const SVM_INT_CTL_V_INTR_MASKING: u32 = 1 << 24;
const SVM_INT_CTL_V_IRQ_INJECTION_BITS: u32 =
    SVM_INT_CTL_V_IRQ | SVM_INT_CTL_V_INTR_PRIO_MASK | SVM_INT_CTL_V_IGN_TPR;
const SVM_INT_STATE_INTERRUPT_SHADOW: u32 = 1 << 0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SvmInjectionEvent {
    event: PendingEvent,
    reinjected: bool,
    pending_index: Option<usize>,
}

impl SvmInjectionEvent {
    fn needs_apic_accept(self) -> bool {
        self.event.requires_vlapic_accept() && !self.reinjected
    }
}

fn select_svm_injection(
    reinjection: Option<PendingEvent>,
    pending: Option<(usize, PendingEvent)>,
) -> Option<SvmInjectionEvent> {
    if let Some(event) = reinjection {
        Some(SvmInjectionEvent {
            event,
            reinjected: true,
            pending_index: None,
        })
    } else {
        pending.map(|(pending_index, event)| SvmInjectionEvent {
            event,
            reinjected: false,
            pending_index: Some(pending_index),
        })
    }
}

use ax_cpu::virtualization::ExecutionMode as VmCpuMode;

struct SvmIoExitInfo {
    is_in: bool,
    is_string: bool,
    is_repeat: bool,
    width: X86AccessWidth,
    address_size: Option<X86AddressSize>,
    segment: u8,
    port: X86Port,
}

/// AMD SVM vCPU implementation backed by a VMCB, I/O permission map and MSR
/// permission map.
pub struct SvmVcpu<H: X86HostOps, M: ControlMemory> {
    /// Complete CPU hardware state; software emulation stays in this owner.
    cpu: ax_cpu::virtualization::Vcpu<M>,
    /// The guest entry point.
    entry: Option<X86GuestPhysAddr>,
    /// The nested page table root address.
    npt_root: Option<X86HostPhysAddr>,
    /// Resolved device MMIO ranges decoded as emulated MMIO exits.
    intercepted_mmio: Vec<X86InterceptedMmioRange>,
    /// Pending events to be injected to the guest.
    pending_events: VecDeque<PendingEvent>,
    /// Event handed to EVENTINJ for the current VMRUN and awaiting completion.
    injecting_event: Option<SvmInjectionEvent>,
    /// Event whose delivery was interrupted by the previous VMRUN.
    reinjection_event: Option<PendingEvent>,
    /// Guest Global Interrupt Flag when hardware virtual GIF is not enabled.
    guest_gif: bool,
    /// Emulated Local APIC for x2APIC MSR accesses.
    vlapic: EmulatedLocalApic<H>,
}

impl<H: X86HostOps, M: ControlMemory> SvmVcpu<H, M> {
    fn create(
        vm_id: usize,
        vcpu_id: usize,
        memory: ax_cpu::virtualization::SvmControlMemory<M>,
        xstate: GuestXstate<M>,
        config: X86VcpuCreateConfig<H::Runtime>,
    ) -> X86VcpuResult<Self> {
        // SAFETY: AxVM constructs inactive leases on an initialized ring-0 CPU.
        let mut cpu =
            unsafe { ax_cpu::virtualization::Vcpu::new(VcpuControlMemory::Svm(memory), xstate)? };
        cpu.svm_controls_mut()
            .expect("SVM policy CPU")
            .intercept_all_msrs(false);
        let vcpu = Self {
            cpu,
            entry: None,
            npt_root: None,
            intercepted_mmio: Vec::new(),
            pending_events: VecDeque::with_capacity(8),
            injecting_event: None,
            reinjection_event: None,
            guest_gif: true,
            vlapic: EmulatedLocalApic::<H>::try_new(config.runtime, vm_id, vcpu_id)?,
        };
        info!(
            "[HV] created SvmVcpu(vmcb: {:#x})",
            vcpu.cpu
                .svm_controls()
                .expect("SVM policy CPU")
                .guest_address()
        );
        Ok(vcpu)
    }

    fn setup_vmcb(
        &mut self,
        entry: X86GuestPhysAddr,
        npt_root: X86HostPhysAddr,
        config: X86VcpuSetupConfig,
    ) -> X86VcpuResult {
        self.setup_io_bitmap(&config)?;
        self.intercepted_mmio = config.intercepted_mmio;
        self.setup_msr_bitmap()?;
        self.setup_vmcb_guest(entry)?;
        self.setup_vmcb_control(npt_root)
    }

    fn setup_vmcb_guest(&mut self, entry: X86GuestPhysAddr) -> X86VcpuResult {
        let entry_state = x86_real_mode_entry_state(entry);
        let cr0_val =
            Cr0Flags::NOT_WRITE_THROUGH | Cr0Flags::CACHE_DISABLE | Cr0Flags::EXTENSION_TYPE;
        let vmcb = self
            .cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .image_mut();
        let state = &mut vmcb.state;

        state.cr0.set(cr0_val.bits());
        state.cr3.set(0);
        // CR4 is initialized to zero here which is always a subset of
        // SVM_UNSUPPORTED_GUEST_CR4. If a non-zero CR4 baseline is ever
        // needed, apply the mask: value & !SVM_UNSUPPORTED_GUEST_CR4.
        // handle_cr_write(4) already masks unsupported bits on every
        // guest CR4 write.
        state.cr4.set(0);

        state.cs.selector.set(entry_state.cs_selector);
        state.cs.base.set(entry_state.cs_base as u64);
        state.cs.limit.set(0xffff);
        state.cs.attr.set(0x9b);

        set_vmcb_segment(&mut state.ds, 0, 0x93);
        set_vmcb_segment(&mut state.es, 0, 0x93);
        set_vmcb_segment(&mut state.fs, 0, 0x93);
        set_vmcb_segment(&mut state.gs, 0, 0x93);
        set_vmcb_segment(&mut state.ss, 0, 0x93);
        set_vmcb_segment(&mut state.ldtr, 0, 0x82);
        set_vmcb_segment(&mut state.tr, 0, 0x8b);

        state.gdtr.base.set(0);
        state.gdtr.limit.set(0xffff);
        state.idtr.base.set(0);
        state.idtr.limit.set(0xffff);

        state.dr7.set(0x400);
        state.dr6.set(0xffff0ff0);
        state.rflags.set(0x2);
        state.rip.set(entry_state.rip as u64);
        state.rsp.set(0);
        state.efer.set(EFER_SVME);
        state.g_pat.set(read_host_msr(Msr::Ia32Pat));

        Ok(())
    }

    fn setup_vmcb_control(&mut self, npt_root: X86HostPhysAddr) -> X86VcpuResult {
        let io_address = self
            .cpu
            .svm_controls()
            .expect("SVM policy CPU")
            .io_address();
        let msr_address = self
            .cpu
            .svm_controls()
            .expect("SVM policy CPU")
            .msr_address();
        let control = &mut self
            .cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .image_mut()
            .control;

        control
            .nested_ctl
            .set(control.nested_ctl.get() | VmcbNestedControl::NP_ENABLE.bits());
        control.guest_asid.set(1);
        control.nested_cr3.set(npt_root.as_usize() as u64);
        enable_virtual_interrupt_masking_control(control);
        control.clean_bits.set(0);
        control.tlb_control.set(VmcbTlbControl::FlushGuest as u8);
        control.intercept_cr.set(
            control.intercept_cr.get()
                | (VmcbCrIntercept::WRITE_CR0
                    | VmcbCrIntercept::WRITE_CR3
                    | VmcbCrIntercept::WRITE_CR4)
                    .bits(),
        );
        // Match the VMX path: let the guest handle normal exceptions itself,
        // while keeping #UD intercepted for unsupported instruction handling.
        control
            .intercept_exceptions
            .set(control.intercept_exceptions.get() | VmcbExceptionIntercept::UD.bits());

        for intercept in [
            SvmIntercept::Intr,
            SvmIntercept::Nmi,
            SvmIntercept::Rdtsc,
            SvmIntercept::Cpuid,
            SvmIntercept::Pause,
            SvmIntercept::Hlt,
            SvmIntercept::IoioProt,
            SvmIntercept::MsrProt,
            SvmIntercept::Shutdown,
            SvmIntercept::Vmrun,
            SvmIntercept::Vmmcall,
            SvmIntercept::Vmload,
            SvmIntercept::Vmsave,
            SvmIntercept::Stgi,
            SvmIntercept::Clgi,
            SvmIntercept::Skinit,
            SvmIntercept::Xsetbv,
        ] {
            control.set_intercept(intercept, true);
        }

        control.iopm_base_pa.set(io_address.as_usize() as u64);
        control.msrpm_base_pa.set(msr_address.as_usize() as u64);

        Ok(())
    }

    fn setup_msr_bitmap(&mut self) -> X86VcpuResult {
        // Keep APIC state in the emulated local APIC instead of exposing the host APIC MSR.
        self.cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .set_msr_read_intercept(APIC_BASE_MSR, true)?;
        self.cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .set_msr_write_intercept(APIC_BASE_MSR, true)?;
        // Keep EFER under software control so the guest never observes or
        // clears the host-required SVME bit stored in the VMCB.
        self.cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .set_msr_read_intercept(Msr::Ia32Efer as u32, true)?;
        self.cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .set_msr_write_intercept(Msr::Ia32Efer as u32, true)?;
        // Match VMX's Linux direct-boot path: UMWAIT and AMD64_DE_CFG are
        // handled in software so guest probes do not leak host-specific state.
        self.cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .set_msr_read_intercept(IA32_UMWAIT_CONTROL, true)?;
        self.cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .set_msr_write_intercept(IA32_UMWAIT_CONTROL, true)?;
        self.cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .set_msr_read_intercept(AMD64_DE_CFG, true)?;
        self.cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .set_msr_write_intercept(AMD64_DE_CFG, true)?;
        // Route x2APIC MSRs through the emulated local APIC instead of the host APIC.
        for msr in X2APIC_MSR_BASE..=X2APIC_MSR_END {
            self.cpu
                .svm_controls_mut()
                .expect("SVM policy CPU")
                .set_msr_read_intercept(msr, true)?;
            self.cpu
                .svm_controls_mut()
                .expect("SVM policy CPU")
                .set_msr_write_intercept(msr, true)?;
        }
        // MTRR memory types are not implemented. Reject every MTRR MSR access
        // so the guest cannot modify the host's MTRRs.
        let controls = self.cpu.svm_controls_mut().expect("SVM policy CPU");
        for msr in [MTRR_CAP_MSR, MTRR_DEF_TYPE_MSR] {
            controls.set_msr_read_intercept(msr, true)?;
            controls.set_msr_write_intercept(msr, true)?;
        }
        for msr in 0x200..=0x26f {
            controls.set_msr_read_intercept(msr, true)?;
            controls.set_msr_write_intercept(msr, true)?;
        }
        Ok(())
    }

    fn setup_io_bitmap(&mut self, config: &X86VcpuSetupConfig) -> X86VcpuResult {
        // This port is part of the x86 QEMU test contract: 0x604 reports test completion.
        self.cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .set_io_range(QEMU_EXIT_PORT as _, 2, true)?;
        self.cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .set_io_range(X86_PIT_PORT_BASE, X86_PIT_PORT_COUNT, true)?;
        self.cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .set_io_intercept(X86_PIT_SPEAKER_PORT, true);
        for range in config.intercepted_port_ranges() {
            self.cpu
                .svm_controls_mut()
                .expect("SVM policy CPU")
                .set_io_range(range.base, range.length as u32, true)?;
        }
        Ok(())
    }

    fn bind_to_current_processor(&mut self) -> X86VcpuResult {
        // SAFETY: the runtime owns an enabled, pinned CPU with IRQs excluded.
        unsafe { self.cpu.bind()? };
        Ok(())
    }

    fn unbind_from_current_processor(&mut self) -> X86VcpuResult {
        // SAFETY: the guest has stopped on its original pinned CPU.
        unsafe { self.cpu.unbind()? };
        Ok(())
    }

    pub fn get_cpu_mode(&self) -> VmCpuMode {
        self.cpu.execution_mode().expect("bound guest mode")
    }

    pub fn exit_info(&self) -> X86VcpuResult<SvmExitInfo> {
        Ok(self
            .cpu
            .svm_controls()
            .expect("SVM policy CPU")
            .image()
            .exit_info())
    }

    pub fn nested_page_fault_info(&self) -> X86VcpuResult<X86NestedPageFaultInfo> {
        let info = self.exit_info()?;
        // For SVM NPF exits, EXITINFO1 describes the fault access and
        // EXITINFO2 carries the faulting guest physical address.
        let is_write = info.exit_info_1.get_bit(1);
        let is_execute = info.exit_info_1.get_bit(4);
        let mut access_flags = X86AccessFlags::empty();
        if !is_write && !is_execute {
            access_flags |= X86AccessFlags::READ;
        }
        if is_write {
            access_flags |= X86AccessFlags::WRITE;
        }
        if is_execute {
            access_flags |= X86AccessFlags::EXECUTE;
        }
        Ok(X86NestedPageFaultInfo {
            access_flags,
            fault_guest_paddr: X86GuestPhysAddr::from(info.exit_info_2 as usize),
        })
    }

    pub fn regs(&self) -> &GeneralRegisters {
        self.cpu.registers()
    }

    pub fn regs_mut(&mut self) -> &mut GeneralRegisters {
        self.cpu.registers_mut()
    }

    pub fn stack_pointer(&self) -> usize {
        self.cpu
            .svm_controls()
            .expect("SVM policy CPU")
            .image()
            .state
            .rsp
            .get() as usize
    }

    pub fn set_stack_pointer(&mut self, rsp: usize) {
        self.cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .image_mut()
            .state
            .rsp
            .set(rsp as u64);
    }

    /// Advance the guest `RIP`; use SVM's decoded next-RIP when available.
    pub fn advance_rip(&mut self, instr_len: u8) -> X86VcpuResult {
        let vmcb = self
            .cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .image_mut();
        let rip = vmcb.state.rip.get();
        let next_rip = vmcb.control.next_rip.get();
        if next_rip > rip {
            vmcb.state.rip.set(next_rip);
        } else {
            vmcb.state.rip.set(rip + instr_len as u64);
        }
        Ok(())
    }

    /// Install an absolute guest `RIP`.
    ///
    /// Used when a device-serviced PIO/MMIO access retires on the next bound
    /// entry; the value was computed while the instruction was still current.
    pub fn set_rip(&mut self, rip: u64) -> X86VcpuResult {
        self.cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .image_mut()
            .state
            .rip
            .set(rip);
        Ok(())
    }

    /// Retirement `RIP` for a decoded access of `instruction_len` bytes.
    ///
    /// Mirrors [`Self::advance_rip`]'s preference for the hardware next-RIP
    /// when the backend published one, but resolves the value while the exit
    /// is still current so the owned record no longer depends on later VMCB
    /// state.
    fn next_rip_after(&self, instruction_len: u8) -> u64 {
        let vmcb = self.cpu.svm_controls().expect("SVM policy CPU").image();
        let rip = vmcb.state.rip.get();
        let hardware_next_rip = vmcb.control.next_rip.get();
        if hardware_next_rip > rip {
            hardware_next_rip
        } else {
            rip.wrapping_add(u64::from(instruction_len))
        }
    }

    /// Retires one decoded port-I/O or MMIO access.
    ///
    /// The in-core APIC fast paths already performed the access (and answer
    /// [`X86VmExit::Nothing`]); they advance `RIP` here because no device
    /// completion exists. Every device-serviced exit instead carries the
    /// retirement `RIP` so the task layer installs it only after the device
    /// service succeeded, which keeps the nested-fault retry at the same PC.
    fn retire_decoded_access(
        &mut self,
        exit: X86VmExit,
        instruction_len: u8,
    ) -> X86VcpuResult<X86VmExit> {
        match exit {
            X86VmExit::Nothing => {
                self.advance_rip(instruction_len)?;
                Ok(X86VmExit::Nothing)
            }
            X86VmExit::InterruptEnd { vector } => {
                // The local-APIC EOI write was fully emulated in-core, so it
                // retires immediately while still carrying the vector the task
                // layer needs for IOAPIC EOI propagation.
                self.advance_rip(instruction_len)?;
                Ok(X86VmExit::InterruptEnd { vector })
            }
            exit => {
                let next_rip = self.next_rip_after(instruction_len);
                Ok(exit.with_next_rip(next_rip))
            }
        }
    }

    pub fn set_cr(&mut self, cr_idx: usize, val: u64) -> X86VcpuResult {
        let vmcb = self
            .cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .image_mut();
        match cr_idx {
            0 => {
                vmcb.state.cr0.set(val);
                // CR0.PG can activate/deactivate long mode when EFER.LME is set.
                self.sync_long_mode_active();
                self.flush_guest_tlb();
            }
            3 => {
                vmcb.state.cr3.set(val);
                self.flush_guest_tlb();
            }
            4 => {
                vmcb.state.cr4.set(val & !SVM_UNSUPPORTED_GUEST_CR4);
                self.flush_guest_tlb();
            }
            _ => return x86_err!(InvalidInput, format_args!("Unsupported CR{}", cr_idx)),
        }
        Ok(())
    }

    fn handle_local_apic_eoi(&mut self) -> Option<u8> {
        self.vlapic.handle_eoi()
    }

    fn queue_event(&mut self, event: PendingEvent) {
        queue_pending_event(&mut self.pending_events, event);
    }

    fn queue_fixed_apic_interrupt(&mut self, vector: u8, level_triggered: bool) -> X86VcpuResult {
        if !is_valid_fixed_apic_vector(vector) {
            return x86_err!(InvalidInput, "fixed APIC vector must be in 16..=255");
        }
        self.queue_event(PendingEvent::external_interrupt(
            vector,
            level_triggered,
            PendingEventSource::FixedApic,
        ));
        Ok(())
    }

    fn flush_guest_tlb(&mut self) {
        self.cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .image_mut()
            .control
            .tlb_control
            .set(VmcbTlbControl::FlushGuest as u8);
    }

    fn inner_run(&mut self) -> X86VcpuResult<SvmExitInfo> {
        loop {
            self.inject_pending_events()?;
            // SAFETY: the runtime retains the enabled, pinned CPU and mappings.
            let exit_info = match unsafe { self.cpu.run()? } {
                ax_cpu::virtualization::Exit::Svm(exit) => exit,
                ax_cpu::virtualization::Exit::Vmx(_) => unreachable!("SVM policy CPU"),
            };

            // A rejected entry consumed neither the instruction nor the event.
            if X86EntryFailure::svm(exit_info.exit_code).is_some() {
                return Ok(exit_info);
            }
            self.complete_event_injection();
            self.clear_event_inj();

            // Consume exits that are fully handled inside the architecture
            // backend; only unresolved exits are forwarded to the VMM layer.
            if let Some(result) = self.builtin_vmexit_handler(&exit_info) {
                result?;
                continue;
            }

            return Ok(exit_info);
        }
    }

    fn builtin_vmexit_handler(&mut self, exit_info: &SvmExitInfo) -> Option<X86VcpuResult> {
        if let Some(guest_gif) = svm_guest_gif_after_exit(exit_info.exit_code) {
            return Some(self.handle_guest_gif_exit(guest_gif));
        }
        match exit_info.exit_code {
            Ok(SvmExitCode::Cpuid) => Some(self.handle_cpuid()),
            Ok(SvmExitCode::Xsetbv) => Some(self.handle_xsetbv()),
            Ok(SvmExitCode::CrWrite(cr @ (0 | 3 | 4))) => {
                Some(self.handle_cr_write(cr as usize, exit_info))
            }
            Ok(SvmExitCode::Msr) if Self::is_unsupported_mtrr_msr(self.regs().rcx as u32) => {
                Some(self.handle_unsupported_mtrr_msr())
            }
            Ok(SvmExitCode::Msr) if self.regs().rcx as u32 == APIC_BASE_MSR => {
                Some(self.handle_apic_base_msr_access(exit_info))
            }
            Ok(SvmExitCode::Msr) if self.regs().rcx as u32 == Msr::Ia32Efer as u32 => {
                Some(self.handle_efer_msr(exit_info))
            }
            Ok(SvmExitCode::Msr)
                if matches!(self.regs().rcx as u32, IA32_UMWAIT_CONTROL | AMD64_DE_CFG) =>
            {
                Some(self.handle_ignored_msr_access(exit_info))
            }
            Ok(SvmExitCode::Vintr) => {
                self.set_interrupt_window(false);
                Some(self.inject_pending_events())
            }
            _ => None,
        }
    }

    fn is_unsupported_mtrr_msr(msr: u32) -> bool {
        msr == MTRR_CAP_MSR || msr == MTRR_DEF_TYPE_MSR || (0x200..=0x26f).contains(&msr)
    }

    fn handle_unsupported_mtrr_msr(&mut self) -> X86VcpuResult {
        // Report #GP without retiring the MSR instruction, keeping the fault
        // guest-local and preventing a hardware MTRR access.
        self.queue_event(PendingEvent::exception(13, Some(0)));
        Ok(())
    }

    fn handle_guest_gif_exit(&mut self, guest_gif: bool) -> X86VcpuResult {
        const VM_EXIT_INSTR_LEN_GIF: u8 = 3;

        self.advance_rip(VM_EXIT_INSTR_LEN_GIF)?;
        self.guest_gif = guest_gif;
        if !guest_gif {
            // KVM clears VINTR when software GIF closes. STGI remains
            // intercepted, so reopening GIF reaches this owner before the
            // guest can execute past the newly opened interrupt window.
            self.set_interrupt_window(false);
        }
        Ok(())
    }

    fn handle_cr_write(&mut self, cr_idx: usize, exit_info: &SvmExitInfo) -> X86VcpuResult {
        // SVM CR-write exits encode the source GPR in EXITINFO1[3:0].
        let reg_idx = exit_info.exit_info_1.get_bits(0..4) as u8;
        let value = self.gpr_for_cr_access(reg_idx)?;
        self.set_cr(cr_idx, value)?;
        self.advance_rip(3)
    }

    fn gpr_for_cr_access(&self, reg_idx: u8) -> X86VcpuResult<u64> {
        // For SVM CR access exits, EXITINFO1[3:0] identifies the source GPR.
        if reg_idx == 4 {
            Ok(self
                .cpu
                .svm_controls()
                .expect("SVM policy CPU")
                .image()
                .state
                .rsp
                .get())
        } else if reg_idx < 16 {
            Ok(self.regs().get_reg_of_index(reg_idx))
        } else {
            x86_err!(
                InvalidData,
                format_args!("invalid SVM CR access GPR index {reg_idx}")
            )
        }
    }

    fn handle_efer_msr(&mut self, exit_info: &SvmExitInfo) -> X86VcpuResult {
        const VM_EXIT_INSTR_LEN_MSR: u8 = 2;
        let value = self.read_edx_eax();
        if exit_info.exit_info_1 == 0 {
            // EFER.SVME is required by SVM hardware but is not guest-visible.
            let efer = self.guest_visible_efer();
            self.regs_mut().rax = efer & 0xffff_ffff;
            self.regs_mut().rdx = efer >> 32;
        } else {
            self.set_guest_efer(value);
        }
        self.advance_rip(VM_EXIT_INSTR_LEN_MSR)
    }

    fn handle_apic_base_msr_access(&mut self, exit_info: &SvmExitInfo) -> X86VcpuResult {
        const VM_EXIT_INSTR_LEN_MSR: u8 = 2;

        if exit_info.exit_info_1 == 0 {
            self.write_edx_eax(self.vlapic.apic_base());
        } else {
            self.vlapic.set_apic_base(self.read_edx_eax())?;
        }
        self.advance_rip(VM_EXIT_INSTR_LEN_MSR)
    }

    fn handle_apic_msr_access(
        &mut self,
        exit_info: &SvmExitInfo,
        msr: u32,
    ) -> X86VcpuResult<X86VmExit> {
        const VM_EXIT_INSTR_LEN_MSR: u8 = 2;
        let write = exit_info.exit_info_1 != 0;

        if write {
            if msr == X2APIC_EOI_MSR {
                self.advance_rip(VM_EXIT_INSTR_LEN_MSR)?;
                return Ok(X86VmExit::InterruptEnd {
                    vector: self.handle_local_apic_eoi(),
                });
            } else {
                let value = self.read_edx_eax() as usize;
                self.vlapic
                    .handle_msr_write(
                        x86_vlapic::X86MsrAddr::new(msr as usize),
                        x86_vlapic::X86AccessWidth::Qword,
                        value,
                    )
                    .map_err(|_| X86VcpuError::BadState)?;
            }
        } else {
            let value = self
                .vlapic
                .handle_msr_read(
                    x86_vlapic::X86MsrAddr::new(msr as usize),
                    x86_vlapic::X86AccessWidth::Qword,
                )
                .map_err(|_| X86VcpuError::BadState)? as u64;
            self.write_edx_eax(value);
        }

        self.advance_rip(VM_EXIT_INSTR_LEN_MSR)?;
        Ok(X86VmExit::Nothing)
    }

    fn handle_ignored_msr_access(&mut self, exit_info: &SvmExitInfo) -> X86VcpuResult {
        const VM_EXIT_INSTR_LEN_MSR: u8 = 2;

        // Reads return zero, writes are silently discarded. Only call this
        // for known-ignorable MSRs (UMWAIT_CONTROL, AMD64_DE_CFG).
        if exit_info.exit_info_1 == 0 {
            self.write_edx_eax(0);
        }
        self.advance_rip(VM_EXIT_INSTR_LEN_MSR)
    }

    fn guest_visible_efer(&self) -> u64 {
        self.cpu
            .svm_controls()
            .expect("SVM policy CPU")
            .image()
            .state
            .efer
            .get()
            & !EFER_SVME
    }

    fn set_guest_efer(&mut self, value: u64) {
        // Preserve SVME in the VMCB even if the guest writes EFER without it.
        self.cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .image_mut()
            .state
            .efer
            .set(value | EFER_SVME);
        self.sync_long_mode_active();
    }

    fn sync_long_mode_active(&mut self) {
        let vmcb = self
            .cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .image_mut();
        let cr0 = vmcb.state.cr0.get();
        let mut efer = vmcb.state.efer.get() | EFER_SVME;
        if cr0 & CR0_PG != 0 && efer & EFER_LME != 0 {
            efer |= EFER_LMA;
        } else {
            efer &= !EFER_LMA;
        }
        vmcb.state.efer.set(efer);
    }

    fn handle_cpuid(&mut self) -> X86VcpuResult {
        use raw_cpuid::{CpuIdResult, cpuid};

        const VM_EXIT_INSTR_LEN_CPUID: u8 = 2;
        const LEAF_FEATURE_INFO: u32 = 0x1;
        const LEAF_STRUCTURED_EXTENDED_FEATURE_FLAGS_ENUMERATION: u32 = 0x7;
        const LEAF_PROCESSOR_EXTENDED_STATE_ENUMERATION: u32 = 0xd;
        const LEAF_EXTENDED_FEATURE_INFO: u32 = 0x8000_0001;
        const LEAF_SVM_FEATURES: u32 = 0x8000_000a;
        const EAX_FREQUENCY_INFO: u32 = 0x16;
        const LEAF_HYPERVISOR_INFO: u32 = 0x4000_0000;
        const LEAF_HYPERVISOR_FEATURE: u32 = 0x4000_0001;
        const VENDOR_STR: &[u8; 12] = b"RVMRVMRVMRVM";
        let vendor_regs = [
            u32::from_le_bytes([VENDOR_STR[0], VENDOR_STR[1], VENDOR_STR[2], VENDOR_STR[3]]),
            u32::from_le_bytes([VENDOR_STR[4], VENDOR_STR[5], VENDOR_STR[6], VENDOR_STR[7]]),
            u32::from_le_bytes([VENDOR_STR[8], VENDOR_STR[9], VENDOR_STR[10], VENDOR_STR[11]]),
        ];

        let regs_clone = *self.regs();
        let function = regs_clone.rax as u32;
        let res = match function {
            LEAF_FEATURE_INFO => {
                const FEATURE_VMX: u32 = 1 << 5;
                const FEATURE_PCID: u32 = 1 << 17;
                const FEATURE_HYPERVISOR: u32 = 1 << 31;
                const FEATURE_MCE: u32 = 1 << 7;
                const FEATURE_MTRR: u32 = 1 << 12;
                const FEATURE_X2APIC: u32 = 1 << 21;
                const FEATURE_TSC_DEADLINE: u32 = 1 << 24;
                const FEATURE_APIC: u32 = 1 << 9;
                const MAX_LOGICAL_PROCESSORS_MASK: u32 = 0xff << 16;
                const INITIAL_APIC_ID_MASK: u32 = 0xff << 24;
                let mut res = cpuid!(regs_clone.rax, regs_clone.rcx);
                // Do not expose nested hardware virtualization to the guest.
                res.ecx &= !FEATURE_VMX;
                res.ecx &= !FEATURE_PCID;
                res.ecx |= FEATURE_X2APIC;
                res.ecx &= !FEATURE_TSC_DEADLINE;
                res.ecx |= FEATURE_HYPERVISOR;
                res.edx &= !FEATURE_MCE;
                // Memory-type MTRRs are not virtualized; hide them from the guest.
                res.edx &= !FEATURE_MTRR;
                res.edx |= FEATURE_APIC;
                res.ebx &= !(MAX_LOGICAL_PROCESSORS_MASK | INITIAL_APIC_ID_MASK);
                res.ebx |= 1 << 16;
                res
            }
            0xb | 0x1f => CpuIdResult {
                eax: 0,
                ebx: 0,
                ecx: regs_clone.rcx as u32,
                edx: 0,
            },
            LEAF_STRUCTURED_EXTENDED_FEATURE_FLAGS_ENUMERATION => {
                let mut res = cpuid!(regs_clone.rax, regs_clone.rcx);
                if regs_clone.rcx == 0 {
                    // EBX feature flags.
                    const FEATURE_FSGSBASE: u32 = 1 << 0;
                    const FEATURE_SMEP: u32 = 1 << 7;
                    const FEATURE_SMAP: u32 = 1 << 20;
                    // ECX feature flags.
                    const FEATURE_UMIP: u32 = 1 << 2;
                    const FEATURE_PKU: u32 = 1 << 3;
                    const FEATURE_OSPKE: u32 = 1 << 4;
                    const FEATURE_WAITPKG: u32 = 1 << 5;
                    const FEATURE_CET_SS: u32 = 1 << 7;
                    const FEATURE_LA57: u32 = 1 << 16;
                    const FEATURE_PKS: u32 = 1 << 31;
                    // EDX feature flags.
                    const FEATURE_IBT: u32 = 1 << 20;

                    res.ebx &= !(FEATURE_FSGSBASE | FEATURE_SMEP | FEATURE_SMAP);
                    res.ecx &= !(FEATURE_UMIP
                        | FEATURE_PKU
                        | FEATURE_OSPKE
                        | FEATURE_WAITPKG
                        | FEATURE_CET_SS
                        | FEATURE_LA57
                        | FEATURE_PKS);
                    res.edx &= !FEATURE_IBT;
                }
                res
            }
            LEAF_PROCESSOR_EXTENDED_STATE_ENUMERATION => {
                let state = self.cpu.extended_state().cpuid(regs_clone.rcx as u32);
                CpuIdResult {
                    eax: state.eax,
                    ebx: state.ebx,
                    ecx: state.ecx,
                    edx: state.edx,
                }
            }
            LEAF_EXTENDED_FEATURE_INFO => {
                const FEATURE_SVM: u32 = 1 << 2;
                const FEATURE_EXTAPIC: u32 = 1 << 3;
                const FEATURE_IBS: u32 = 1 << 10;
                let mut res = cpuid!(regs_clone.rax, regs_clone.rcx);
                // Hide SVM until nested SVM exists. EXTAPIC and IBS require
                // APIC EILVT and IBS virtualization, which are not implemented.
                res.ecx &= !(FEATURE_SVM | FEATURE_EXTAPIC | FEATURE_IBS);
                res
            }
            LEAF_SVM_FEATURES => CpuIdResult {
                eax: 0,
                ebx: 0,
                ecx: 0,
                edx: 0,
            },
            LEAF_HYPERVISOR_INFO => CpuIdResult {
                eax: LEAF_HYPERVISOR_FEATURE,
                ebx: vendor_regs[0],
                ecx: vendor_regs[1],
                edx: vendor_regs[2],
            },
            LEAF_HYPERVISOR_FEATURE => CpuIdResult {
                eax: 0,
                ebx: 0,
                ecx: 0,
                edx: 0,
            },
            EAX_FREQUENCY_INFO => {
                const FALLBACK_TSC_FREQUENCY_MHZ: u32 = 3_000;
                let mut res = cpuid!(regs_clone.rax, regs_clone.rcx);
                if res.eax == 0 {
                    let frequency_mhz = crate::arch::x86_64::policy::host_tsc_frequency_mhz::<H>()
                        .unwrap_or(FALLBACK_TSC_FREQUENCY_MHZ);
                    warn!(
                        "handle_cpuid: Failed to get TSC frequency by CPUID, default to \
                         {frequency_mhz} MHz"
                    );
                    res.eax = frequency_mhz;
                }
                res
            }
            _ => cpuid!(regs_clone.rax, regs_clone.rcx),
        };

        let regs = self.regs_mut();
        regs.rax = res.eax as _;
        regs.rbx = res.ebx as _;
        regs.rcx = res.ecx as _;
        regs.rdx = res.edx as _;
        self.advance_rip(VM_EXIT_INSTR_LEN_CPUID)
    }

    fn handle_xsetbv(&mut self) -> X86VcpuResult {
        const XCR_XCR0: u64 = 0;
        const VM_EXIT_INSTR_LEN_XSETBV: u8 = 3;

        let index = self.cpu.registers().rcx.get_bits(0..32);
        let value = self.cpu.registers().rdx.get_bits(0..32) << 32
            | self.cpu.registers().rax.get_bits(0..32);

        if index == XCR_XCR0 {
            self.cpu.extended_state_mut().set_xcr0(value)?;
            self.advance_rip(VM_EXIT_INSTR_LEN_XSETBV)
        } else {
            x86_err!(Unsupported, "only xcr0 is supported")
        }
    }

    fn svm_io_exit_info(&self, exit_info: &SvmExitInfo) -> X86VcpuResult<SvmIoExitInfo> {
        let info = exit_info.exit_info_1;
        // SVM packs IO direction, string/repeat attributes, width, and port
        // into EXITINFO1 for IOIO exits.
        let is_in = info.get_bit(0);
        let is_string = info.get_bit(2);
        let is_repeat = info.get_bit(3);
        let width = X86AccessWidth::try_from(info.get_bits(4..7) as usize)
            .map_err(|_| x86_err_type!(InvalidData, "invalid SVM IOIO access width"))?;
        let address_size = if is_string {
            Some(X86AddressSize::from_bytes(
                info.get_bits(7..10) as usize * 2,
            )?)
        } else {
            None
        };
        let port = X86Port::new(info.get_bits(16..32) as u16);
        Ok(SvmIoExitInfo {
            is_in,
            is_string,
            is_repeat,
            width,
            address_size,
            segment: info.get_bits(10..13) as u8,
            port,
        })
    }

    fn handle_port_io_exit(&mut self, exit_info: &SvmExitInfo) -> X86VcpuResult<X86VmExit> {
        let io = self.svm_io_exit_info(exit_info)?;
        if !io.is_string {
            // The device service has not run yet, so the owned record carries
            // the retirement `RIP` instead of mutating it here.
            let next_rip = exit_info.exit_info_2;
            return Ok(if io.is_in {
                X86VmExit::PortIoRead {
                    port: io.port,
                    width: io.width,
                    next_rip,
                }
            } else {
                X86VmExit::PortIoWrite {
                    port: io.port,
                    width: io.width,
                    data: self.regs().rax.get_bits(io.width.bits_range()),
                    next_rip,
                }
            });
        }

        let address_size = io.address_size.ok_or(X86VcpuError::InvalidData)?;
        if io.is_repeat && address_size.low(self.regs().rcx) == 0 {
            self.set_rip(exit_info.exit_info_2)?;
            return Ok(X86VmExit::Nothing);
        }
        let direction = if io.is_in {
            X86PortIoDirection::In
        } else {
            X86PortIoDirection::Out
        };
        let index = match direction {
            X86PortIoDirection::In => self.regs().rdi,
            X86PortIoDirection::Out => self.regs().rsi,
        };
        let guest_linear = self.string_io_linear_address(io.segment, address_size, index)?;
        let guest_paddr = self.translate_guest_linear(guest_linear)?;
        let decrement = self
            .cpu
            .svm_controls()
            .expect("SVM policy CPU")
            .image()
            .state
            .rflags
            .get()
            & RFlags::DIRECTION_FLAG.bits()
            != 0;

        Ok(X86VmExit::PortIoString(X86PortIoStringExit::new(
            X86PortIoAccess {
                port: io.port,
                width: io.width,
                direction,
                guest_paddr,
            },
            X86PortIoIteration {
                address_size,
                index,
                count: self.regs().rcx,
                repeat: io.is_repeat,
                decrement,
                next_rip: exit_info.exit_info_2,
            },
        )))
    }

    fn string_io_linear_address(
        &self,
        segment: u8,
        address_size: X86AddressSize,
        index: u64,
    ) -> X86VcpuResult<X86GuestVirtAddr> {
        let state = &self
            .cpu
            .svm_controls()
            .expect("SVM policy CPU")
            .image()
            .state;
        let base = if self.get_cpu_mode() == VmCpuMode::Mode64 {
            match segment {
                4 => state.fs.base.get(),
                5 => state.gs.base.get(),
                _ => 0,
            }
        } else {
            match segment {
                0 => state.es.base.get(),
                1 => state.cs.base.get(),
                2 => state.ss.base.get(),
                3 => state.ds.base.get(),
                4 => state.fs.base.get(),
                5 => state.gs.base.get(),
                _ => return x86_err!(InvalidData, "invalid SVM string-I/O segment"),
            }
        };
        let linear = base
            .checked_add(address_size.low(index))
            .ok_or(X86VcpuError::InvalidData)?;
        usize::try_from(linear)
            .map(X86GuestVirtAddr::from_usize)
            .map_err(|_| X86VcpuError::InvalidData)
    }

    /// Commits one successfully emulated string-I/O element.
    pub fn complete_port_io_string(&mut self, exit: X86PortIoStringExit) -> X86VcpuResult {
        if exit.instruction_complete() {
            self.set_rip(exit.next_rip())?;
        }
        let regs = self.regs_mut();
        match exit.direction() {
            X86PortIoDirection::In => regs.rdi = exit.updated_index(),
            X86PortIoDirection::Out => regs.rsi = exit.updated_index(),
        }
        if let Some(count) = exit.updated_count() {
            regs.rcx = count;
        }
        Ok(())
    }

    fn read_edx_eax(&self) -> u64 {
        ((self.regs().rdx & 0xffff_ffff) << 32) | (self.regs().rax & 0xffff_ffff)
    }

    fn write_edx_eax(&mut self, val: u64) {
        self.regs_mut().rax = val & 0xffff_ffff;
        self.regs_mut().rdx = val >> 32;
    }

    fn handle_rdtsc(&mut self) -> X86VcpuResult {
        const VM_EXIT_INSTR_LEN_RDTSC: u8 = 2;

        let tsc = ax_cpu::timer::read_counter();
        let tsc_offset = self
            .cpu
            .svm_controls()
            .expect("SVM policy CPU")
            .image()
            .control
            .tsc_offset
            .get();
        self.write_edx_eax(tsc.wrapping_add(tsc_offset));
        self.advance_rip(VM_EXIT_INSTR_LEN_RDTSC)
    }

    fn external_interrupt_exit_vector(&self) -> Option<u8> {
        let info = self
            .cpu
            .svm_controls()
            .expect("SVM policy CPU")
            .image()
            .control
            .exit_int_info
            .get();
        svm_external_interrupt_exit_vector(info)
    }

    fn allow_external_interrupt(&self) -> bool {
        let vmcb = self.cpu.svm_controls().expect("SVM policy CPU").image();
        svm_external_interrupt_allowed(
            vmcb.state.rflags.get(),
            vmcb.control.int_state.get(),
            self.guest_gif,
        )
    }

    fn set_interrupt_window(&mut self, enable: bool) {
        let control = &mut self
            .cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .image_mut()
            .control;
        set_interrupt_window_control(control, enable);
    }

    fn inject_pending_events(&mut self) -> X86VcpuResult {
        if let Some(vector) = self.vlapic.take_pending_timer_interrupt()
            && let Err(error) = self.queue_fixed_apic_interrupt(vector, false)
        {
            warn!("ignoring invalid local APIC timer vector {vector:#x}: {error:?}");
        }
        if self.injecting_event.is_some() {
            return Ok(());
        }

        let injection = if self.reinjection_event.is_some() {
            select_svm_injection(self.reinjection_event, None)
        } else {
            if self.pending_events.is_empty() {
                return Ok(());
            }
            let interrupts_allowed = self.allow_external_interrupt();
            let selected =
                select_pending_event(&self.pending_events, interrupts_allowed, |vector| {
                    self.vlapic.can_accept_interrupt(vector)
                });
            if selected.is_none()
                && needs_interrupt_window(&self.pending_events, interrupts_allowed)
            {
                self.set_interrupt_window(true);
            }
            select_svm_injection(None, selected)
        };
        let Some(injection) = injection else {
            return Ok(());
        };
        let event = injection.event;

        if event.is_external_interrupt() {
            if injection.reinjected || self.allow_external_interrupt() {
                self.set_interrupt_window(false);
                if injection.needs_apic_accept() {
                    let vlapic = &mut self.vlapic;
                    prepare_external_interrupt_injection(
                        &mut self
                            .cpu
                            .svm_controls_mut()
                            .expect("SVM policy CPU")
                            .image_mut()
                            .control,
                        event,
                        |event| {
                            vlapic.accept_interrupt(event.vector, event.level_triggered);
                        },
                    );
                } else {
                    inject_external_interrupt_control(
                        &mut self
                            .cpu
                            .svm_controls_mut()
                            .expect("SVM policy CPU")
                            .image_mut()
                            .control,
                        event,
                    );
                }
                self.commit_svm_injection(injection);
            } else {
                self.set_interrupt_window(true);
            }
            return Ok(());
        }

        self.inject_event(event)?;
        self.commit_svm_injection(injection);
        Ok(())
    }

    fn commit_svm_injection(&mut self, injection: SvmInjectionEvent) {
        self.injecting_event = Some(injection);
        if injection.reinjected {
            self.reinjection_event = None;
        } else {
            let index = injection
                .pending_index
                .expect("new SVM injection has a pending queue index");
            self.pending_events.remove(index);
        }
    }

    fn complete_event_injection(&mut self) {
        let Some(injected) = self.injecting_event.take() else {
            return;
        };

        let vmcb = self
            .cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .image_mut();
        let exit_int_info = vmcb.control.exit_int_info.get();
        let exit_int_info_err = vmcb.control.exit_int_info_err.get();

        if let Some(interrupted) =
            interrupted_injected_event(exit_int_info, exit_int_info_err, injected.event)
        {
            self.reinjection_event = Some(interrupted);
            vmcb.control.exit_int_info.set(0);
            vmcb.control.exit_int_info_err.set(0);
            vmcb.control.clean_bits.set(0);
        }
    }

    fn clear_event_inj(&mut self) {
        let vmcb = self
            .cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .image_mut();
        vmcb.control.event_inj.set(0);
        vmcb.control.event_inj_err.set(0);
        vmcb.control.clean_bits.set(0);
    }

    fn inject_event(&mut self, event: PendingEvent) -> X86VcpuResult {
        let vmcb = self
            .cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .image_mut();
        let (event_info, error_code) = svm_event_injection_info(event);
        if let Some(err_code) = error_code {
            vmcb.control.event_inj_err.set(err_code);
        } else {
            vmcb.control.event_inj_err.set(0);
        }
        vmcb.control.event_inj.set(event_info);
        vmcb.control.clean_bits.set(0);
        Ok(())
    }

    fn gla2gva(&self, guest_rip: X86GuestVirtAddr) -> X86GuestVirtAddr {
        if self.get_cpu_mode() == VmCpuMode::Mode64 {
            guest_rip
        } else {
            guest_rip
                + self
                    .cpu
                    .svm_controls()
                    .expect("SVM policy CPU")
                    .image()
                    .state
                    .cs
                    .base
                    .get() as usize
        }
    }

    fn decode_npt_mmio_access(
        &mut self,
        exit_info: &SvmExitInfo,
        addr: X86GuestPhysAddr,
        write: bool,
    ) -> X86VcpuResult<Option<(X86VmExit, u8)>> {
        let addr_usize = addr.as_usize();
        let local_apic =
            (X86_LOCAL_APIC_GPA..X86_LOCAL_APIC_GPA + X86_LOCAL_APIC_SIZE).contains(&addr_usize);
        let ioapic = (X86_IOAPIC_BASE..X86_IOAPIC_BASE + X86_IOAPIC_SIZE).contains(&addr_usize);
        let device_mmio = self
            .intercepted_mmio
            .iter()
            .any(|range| range.contains(addr));
        if !local_apic && !ioapic && !device_mmio {
            return Ok(None);
        }

        let start = self.gla2gva(X86GuestVirtAddr::from(exit_info.guest_rip as usize));
        let mut rip = start;
        let mut rex = 0u8;
        let mut operand_size_override = false;
        if let Err(err) = self.skip_simple_prefixes(&mut rip, &mut rex, &mut operand_size_override)
        {
            debug!("failed to decode SVM NPF MMIO prefixes: {err:?}");
            return Ok(None);
        }

        let opcode = self.read_guest_u8(rip)?;
        rip += 1;
        let modrm = self.read_guest_u8(rip)?;
        rip += 1;
        if modrm >> 6 == 0b11 {
            debug!("SVM NPF MMIO access did not use a memory operand");
            return Ok(None);
        }

        if local_apic || ioapic {
            return self.decode_npt_apic_mmio_access(
                crate::arch::x86_64::policy::decode::X86ApicMmioDecode {
                    start,
                    rip,
                    modrm,
                    rex,
                    opcode,
                    addr,
                    write,
                    local_apic,
                },
            );
        }

        let rex_w = rex & 0x8 != 0;
        match (write, opcode) {
            (true, 0x88) => {
                let byte_reg =
                    crate::arch::x86_64::policy::decode::x86_byte_register((modrm >> 3) & 0x7, rex)
                        .ok_or(X86VcpuError::InvalidData)?;
                let end = self.skip_modrm_memory_operand(rip, modrm, rex)?;
                let data = self.read_byte_register(byte_reg);
                let exit = crate::arch::x86_64::policy::decode::mov_mmio_write_exit(
                    addr,
                    opcode,
                    operand_size_override,
                    rex_w,
                    data,
                )
                .ok_or(X86VcpuError::InvalidData)?;
                Ok(Some((exit, (end.as_usize() - start.as_usize()) as u8)))
            }
            (true, 0x89) => {
                let reg = ((modrm >> 3) & 0x7) | ((rex & 0x4) << 1);
                let end = self.skip_modrm_memory_operand(rip, modrm, rex)?;
                let data = if reg == 4 {
                    self.read_rsp()
                } else {
                    self.cpu.registers().get_reg_of_index(reg)
                };
                let exit = crate::arch::x86_64::policy::decode::mov_mmio_write_exit(
                    addr,
                    opcode,
                    operand_size_override,
                    rex_w,
                    data,
                )
                .ok_or(X86VcpuError::InvalidData)?;
                Ok(Some((exit, (end.as_usize() - start.as_usize()) as u8)))
            }
            (true, 0xc6 | 0xc7) if (modrm >> 3) & 0x7 == 0 => {
                let width = X86AccessWidth::for_mov_opcode(opcode, operand_size_override, rex_w)
                    .ok_or(X86VcpuError::InvalidData)?;
                let imm_addr = self.skip_modrm_memory_operand(rip, modrm, rex)?;
                let data = self.read_mmio_immediate(imm_addr, width)?;
                let exit = self.handle_decoded_npt_mmio_write(addr, data, false, width)?;
                let instr_len = imm_addr.as_usize()
                    + crate::arch::x86_64::policy::decode::mov_immediate_size(width)
                    - start.as_usize();
                Ok(Some((exit, instr_len as u8)))
            }
            (false, 0x8a) => {
                let byte_reg =
                    crate::arch::x86_64::policy::decode::x86_byte_register((modrm >> 3) & 0x7, rex)
                        .ok_or(X86VcpuError::InvalidData)?;
                let end = self.skip_modrm_memory_operand(rip, modrm, rex)?;
                let exit = X86VmExit::MmioRead {
                    addr,
                    width: X86AccessWidth::Byte,
                    reg: byte_reg.gpr as usize,
                    reg_width: X86AccessWidth::Byte,
                    signed_ext: false,
                    byte_reg: Some(byte_reg),
                    next_rip: UNRESOLVED_NEXT_RIP,
                };
                Ok(Some((exit, (end.as_usize() - start.as_usize()) as u8)))
            }
            (false, 0x8b) => {
                let width = X86AccessWidth::for_mov_opcode(opcode, operand_size_override, rex_w)
                    .ok_or(X86VcpuError::InvalidData)?;
                let reg = (((modrm >> 3) & 0x7) | ((rex & 0x4) << 1)) as usize;
                let end = self.skip_modrm_memory_operand(rip, modrm, rex)?;
                let exit = X86VmExit::MmioRead {
                    addr,
                    width,
                    reg,
                    reg_width: width,
                    signed_ext: false,
                    byte_reg: None,
                    next_rip: UNRESOLVED_NEXT_RIP,
                };
                Ok(Some((exit, (end.as_usize() - start.as_usize()) as u8)))
            }
            _ => {
                debug!("unsupported SVM NPF MMIO opcode {opcode:#x}, write={write}");
                Ok(None)
            }
        }
    }

    fn decode_npt_apic_mmio_access(
        &mut self,
        decode: crate::arch::x86_64::policy::decode::X86ApicMmioDecode,
    ) -> X86VcpuResult<Option<(X86VmExit, u8)>> {
        let crate::arch::x86_64::policy::decode::X86ApicMmioDecode {
            start,
            rip,
            modrm,
            rex,
            opcode,
            addr,
            write,
            local_apic,
        } = decode;

        match (write, opcode) {
            (_, opcode) if svm_mmio_register_write_opcode(write, opcode, local_apic) => {
                let reg = ((modrm >> 3) & 0x7) | ((rex & 0x4) << 1);
                let end = self.skip_modrm_memory_operand(rip, modrm, rex)?;
                let data = self.cpu.registers().get_reg_of_index(reg) as u32 as u64;
                let exit = self.handle_decoded_npt_mmio_write(
                    addr,
                    data,
                    local_apic,
                    X86AccessWidth::Dword,
                )?;
                Ok(Some((exit, (end.as_usize() - start.as_usize()) as u8)))
            }
            (true, 0xc7) if (modrm >> 3) & 0x7 == 0 => {
                let imm_addr = self.skip_modrm_memory_operand(rip, modrm, rex)?;
                let mut data = 0u32;
                for i in 0..size_of::<u32>() {
                    data |= (self.read_guest_u8(imm_addr + i)? as u32) << (i * 8);
                }
                let exit = self.handle_decoded_npt_mmio_write(
                    addr,
                    data as u64,
                    local_apic,
                    X86AccessWidth::Dword,
                )?;
                Ok(Some((
                    exit,
                    (imm_addr.as_usize() + size_of::<u32>() - start.as_usize()) as u8,
                )))
            }
            (false, 0x8b) => {
                let reg = (((modrm >> 3) & 0x7) | ((rex & 0x4) << 1)) as usize;
                let end = self.skip_modrm_memory_operand(rip, modrm, rex)?;
                let exit = if local_apic {
                    let val = self
                        .vlapic
                        .handle_mmio_read(
                            x86_vlapic::X86GuestPhysAddr::from_usize(addr.as_usize()),
                            x86_vlapic::X86AccessWidth::Dword,
                        )
                        .map_err(|_| X86VcpuError::BadState)?;
                    self.regs_mut()
                        .set_reg_of_index(reg as u8, val as u32 as u64);
                    X86VmExit::Nothing
                } else {
                    X86VmExit::MmioRead {
                        addr,
                        width: X86AccessWidth::Dword,
                        reg,
                        reg_width: X86AccessWidth::Dword,
                        signed_ext: false,
                        byte_reg: None,
                        next_rip: UNRESOLVED_NEXT_RIP,
                    }
                };
                Ok(Some((exit, (end.as_usize() - start.as_usize()) as u8)))
            }
            _ => {
                debug!("unsupported SVM NPF MMIO opcode {opcode:#x}, write={write}");
                Ok(None)
            }
        }
    }

    fn read_mmio_immediate(
        &self,
        imm_addr: X86GuestVirtAddr,
        width: X86AccessWidth,
    ) -> X86VcpuResult<u64> {
        match width {
            X86AccessWidth::Byte => Ok(self.read_guest_u8(imm_addr)? as u64),
            X86AccessWidth::Word => {
                let mut data = 0u64;
                for i in 0..size_of::<u16>() {
                    data |= (self.read_guest_u8(imm_addr + i)? as u64) << (i * 8);
                }
                Ok(data)
            }
            X86AccessWidth::Dword => {
                let mut data = 0u64;
                for i in 0..size_of::<u32>() {
                    data |= (self.read_guest_u8(imm_addr + i)? as u64) << (i * 8);
                }
                Ok(data)
            }
            X86AccessWidth::Qword => {
                // C7 with REX.W still encodes a 32-bit immediate; the CPU
                // sign-extends it to 64 bits before storing.
                let mut imm = 0u32;
                for i in 0..size_of::<u32>() {
                    imm |= (self.read_guest_u8(imm_addr + i)? as u32) << (i * 8);
                }
                Ok((imm as i32) as i64 as u64)
            }
        }
    }

    fn read_byte_register(&self, byte_reg: X86ByteRegister) -> u64 {
        if byte_reg.gpr == 4 {
            // RSP is saved in the VMCB state save area rather than the
            // world-switch GPR frame.
            // SAFETY: `vmcb` is the unique guest VMCB owned by this vCPU and
            // remains mapped for the duration of the borrow.
            let rsp = self
                .cpu
                .svm_controls()
                .expect("SVM policy CPU")
                .image()
                .state
                .rsp
                .get();
            return rsp & 0xff;
        }
        let value = self.cpu.registers().get_reg_of_index(byte_reg.gpr);
        u64::from(crate::arch::x86_64::policy::decode::x86_byte_register_value(value, byte_reg))
    }

    fn read_rsp(&self) -> u64 {
        // SAFETY: `vmcb` is the unique guest VMCB owned by this vCPU and
        // remains mapped for the duration of the borrow.
        self.cpu
            .svm_controls()
            .expect("SVM policy CPU")
            .image()
            .state
            .rsp
            .get()
    }

    fn write_rsp(&mut self, value: u64) {
        // SAFETY: `vmcb` is the unique guest VMCB owned by this vCPU and
        // remains mapped for the duration of the mutable borrow.
        self.cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .image_mut()
            .state
            .rsp
            .set(value);
    }

    fn write_byte_register(&mut self, byte_reg: X86ByteRegister, value: u8) {
        if byte_reg.gpr == 4 {
            // SAFETY: `vmcb` is the unique guest VMCB owned by this vCPU and
            // remains mapped for the duration of the mutable borrow.
            let vmcb = self
                .cpu
                .svm_controls_mut()
                .expect("SVM policy CPU")
                .image_mut();
            let old = vmcb.state.rsp.get();
            vmcb.state.rsp.set((old & !0xff) | u64::from(value));
            return;
        }
        let gpr = byte_reg.gpr;
        let old = self.cpu.registers().get_reg_of_index(gpr);
        let new =
            crate::arch::x86_64::policy::decode::x86_byte_register_merge(old, byte_reg, value);
        self.regs_mut().set_reg_of_index(gpr, new);
    }

    fn write_word_register(&mut self, reg: usize, value: u16) {
        if reg == 4 {
            // SAFETY: `vmcb` is the unique guest VMCB owned by this vCPU and
            // remains mapped for the duration of the mutable borrow.
            let vmcb = self
                .cpu
                .svm_controls_mut()
                .expect("SVM policy CPU")
                .image_mut();
            let old = vmcb.state.rsp.get();
            vmcb.state
                .rsp
                .set(crate::arch::x86_64::policy::decode::x86_word_register_merge(old, value));
            return;
        }
        let old = self.cpu.registers().get_reg_of_index(reg as u8);
        let new = crate::arch::x86_64::policy::decode::x86_word_register_merge(old, value);
        self.regs_mut().set_reg_of_index(reg as u8, new);
    }

    fn handle_decoded_npt_mmio_write(
        &mut self,
        addr: X86GuestPhysAddr,
        data: u64,
        local_apic: bool,
        width: X86AccessWidth,
    ) -> X86VcpuResult<X86VmExit> {
        if !local_apic {
            return Ok(X86VmExit::MmioWrite {
                addr,
                width,
                data,
                next_rip: UNRESOLVED_NEXT_RIP,
            });
        }

        let offset = addr.as_usize() - X86_LOCAL_APIC_GPA;
        if offset == X86_LOCAL_APIC_EOI_OFFSET {
            return Ok(X86VmExit::InterruptEnd {
                vector: self.handle_local_apic_eoi(),
            });
        }

        self.vlapic
            .handle_mmio_write(
                x86_vlapic::X86GuestPhysAddr::from_usize(addr.as_usize()),
                x86_vlapic::X86AccessWidth::Dword,
                data as usize,
            )
            .map_err(|_| X86VcpuError::BadState)?;
        Ok(X86VmExit::Nothing)
    }

    fn skip_simple_prefixes(
        &self,
        rip: &mut X86GuestVirtAddr,
        rex: &mut u8,
        operand_size_override: &mut bool,
    ) -> X86VcpuResult {
        loop {
            let byte = self.read_guest_u8(*rip)?;
            if crate::arch::x86_64::policy::decode::x86_simple_prefix_update(
                byte,
                rex,
                operand_size_override,
            ) {
                *rip += 1;
            } else {
                return Ok(());
            }
        }
    }

    fn skip_modrm_memory_operand(
        &self,
        mut cursor: X86GuestVirtAddr,
        modrm: u8,
        rex: u8,
    ) -> X86VcpuResult<X86GuestVirtAddr> {
        let rm = modrm & 0x7;
        let mut sib = None;

        if rm == 0b100 {
            let byte = self.read_guest_u8(cursor)?;
            cursor += 1;
            sib = Some(byte);
        }

        let disp_size =
            crate::arch::x86_64::policy::decode::x86_modrm_displacement_size(modrm, sib, rex)
                .ok_or_else(|| {
                    x86_err_type!(InvalidInput, "ModRM register operand is not memory")
                })?;
        cursor += disp_size;

        Ok(cursor)
    }

    fn read_guest_u8(&self, gva: X86GuestVirtAddr) -> X86VcpuResult<u8> {
        let gpa = self.translate_guest_linear(gva)?;
        host::read_guest_u8::<H>(gpa)
    }

    fn translate_guest_linear(&self, gva: X86GuestVirtAddr) -> X86VcpuResult<X86GuestPhysAddr> {
        let addr = gva.as_usize();
        match self.get_paging_level() {
            0 => Ok(X86GuestPhysAddr::from(addr)),
            4 => self.walk_guest_page_table_4level(addr),
            level => x86_err!(
                Unsupported,
                format_args!("unsupported SVM MMIO decode paging level {level}")
            ),
        }
    }

    fn get_paging_level(&self) -> usize {
        let vmcb = self.cpu.svm_controls().expect("SVM policy CPU").image();
        let mut level = 0;
        let cr0 = vmcb.state.cr0.get();
        let cr4 = vmcb.state.cr4.get();
        let efer = vmcb.state.efer.get();
        if cr0 & Cr0Flags::PAGING.bits() != 0 {
            if cr4 & Cr4Flags::PHYSICAL_ADDRESS_EXTENSION.bits() != 0 {
                if efer & EferFlags::LONG_MODE_ACTIVE.bits() != 0 {
                    level = 4;
                } else {
                    level = 3;
                }
            } else {
                level = 2;
            }
        }
        level
    }

    fn walk_guest_page_table_4level(&self, gva: usize) -> X86VcpuResult<X86GuestPhysAddr> {
        const PRESENT: u64 = 1 << 0;
        const HUGE_PAGE: u64 = 1 << 7;
        const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;
        const PAGE_4K_MASK: usize = 0xfff;
        const PAGE_2M_MASK: usize = 0x1f_ffff;
        const PAGE_1G_MASK: usize = 0x3fff_ffff;

        let mut table = self
            .cpu
            .svm_controls()
            .expect("SVM policy CPU")
            .image()
            .state
            .cr3
            .get()
            & ADDR_MASK;
        let indexes = [
            (gva >> 39) & 0x1ff,
            (gva >> 30) & 0x1ff,
            (gva >> 21) & 0x1ff,
            (gva >> 12) & 0x1ff,
        ];

        for (level, index) in indexes.into_iter().enumerate() {
            let entry = read_guest_phys_u64::<H>(table as usize + index * size_of::<u64>())?;
            if entry & PRESENT == 0 {
                return x86_err!(
                    InvalidInput,
                    format_args!("guest RIP page table entry is not present at level {level}")
                );
            }

            let paddr = (entry & ADDR_MASK) as usize;
            match level {
                1 if entry & HUGE_PAGE != 0 => {
                    return Ok(X86GuestPhysAddr::from(paddr + (gva & PAGE_1G_MASK)));
                }
                2 if entry & HUGE_PAGE != 0 => {
                    return Ok(X86GuestPhysAddr::from(paddr + (gva & PAGE_2M_MASK)));
                }
                3 => return Ok(X86GuestPhysAddr::from(paddr + (gva & PAGE_4K_MASK))),
                _ => table = paddr as u64,
            }
        }

        x86_err!(InvalidInput, "failed to translate guest RIP")
    }
}

fn inject_external_interrupt_control(control: &mut VmcbControlArea, event: PendingEvent) {
    control.event_inj.set(
        VmcbIntInfo::from(InterruptType::External, event.vector, false).bits()
            & !VmcbIntInfo::ERROR_CODE.bits(),
    );
    control.event_inj_err.set(0);
    control.clean_bits.set(0);
}

fn prepare_external_interrupt_injection(
    control: &mut VmcbControlArea,
    event: PendingEvent,
    accept_interrupt: impl FnOnce(PendingEvent),
) {
    // Match KVM's kvm_cpu_get_interrupt(): move the vector into APIC
    // in-service state before handing it to SVM's EVENTINJ field. The guest
    // may execute its EOI before the next VM exit.
    accept_interrupt(event);
    inject_external_interrupt_control(control, event);
}

fn svm_external_interrupt_allowed(rflags: u64, int_state: u32, guest_gif: bool) -> bool {
    guest_gif
        && rflags & RFlags::INTERRUPT_FLAG.bits() != 0
        && int_state & SVM_INT_STATE_INTERRUPT_SHADOW == 0
}

fn svm_external_interrupt_exit_vector(info: u32) -> Option<u8> {
    let int_info = VmcbIntInfo::from_bits_retain(info);
    let int_type = (info >> 8) & 0b111;
    (int_info.contains(VmcbIntInfo::VALID) && int_type == InterruptType::External as u32)
        .then_some((info & 0xff) as u8)
}

fn interrupted_injected_event(info: u32, err: u32, injected: PendingEvent) -> Option<PendingEvent> {
    let int_info = VmcbIntInfo::from_bits_retain(info);
    if !int_info.contains(VmcbIntInfo::VALID) {
        return None;
    }

    let vector = (info & 0xff) as u8;
    let int_type = (info >> 8) & 0b111;
    if vector != injected.vector || int_type != pending_event_interrupt_type(injected) {
        return None;
    }

    let err_code = if injected.is_exception() {
        if int_info.contains(VmcbIntInfo::ERROR_CODE) {
            Some(err)
        } else {
            injected.err_code
        }
    } else {
        None
    };

    Some(PendingEvent {
        vector,
        err_code,
        level_triggered: injected.level_triggered,
        kind: injected.kind,
    })
}

fn pending_event_interrupt_type(event: PendingEvent) -> u32 {
    match event.kind {
        PendingEventKind::ExternalInterrupt(_) => InterruptType::External as u32,
        PendingEventKind::Exception => InterruptType::Exception as u32,
    }
}

fn svm_event_injection_info(event: PendingEvent) -> (u32, Option<u32>) {
    let (interrupt_type, error_code) = match event.kind {
        PendingEventKind::ExternalInterrupt(_) => (InterruptType::External, None),
        PendingEventKind::Exception => (InterruptType::Exception, event.err_code),
    };
    (
        VmcbIntInfo::from(interrupt_type, event.vector, error_code.is_some()).bits(),
        error_code,
    )
}

fn svm_intr_exit_reason(_vector: Option<u8>) -> X86VmExit {
    // SVM_EXIT_INTR is a host IRQ exit point. Unlike VMX external-interrupt
    // exits, VMCB exit_int_info is not a reliable dispatch key for the host
    // IRQ framework, so the caller must let the host consume the pending IRQ.
    X86VmExit::PreemptionTimer
}

fn svm_hlt_exit_reason() -> X86VmExit {
    X86VmExit::Halt
}

fn svm_guest_gif_after_exit(exit_code: Result<SvmExitCode, u64>) -> Option<bool> {
    match exit_code {
        Ok(SvmExitCode::Clgi) => Some(false),
        Ok(SvmExitCode::Stgi) => Some(true),
        _ => None,
    }
}

fn svm_mmio_register_write_opcode(write: bool, opcode: u8, local_apic: bool) -> bool {
    // Linux xAPIC writes use alternative_io(): affected CPUs may patch the
    // usual movl into xchgl while keeping the same MMIO write side effect.
    // SVM can report the read phase of xchg first, so keep the side effect.
    matches!((write, opcode), (true, 0x89)) || (local_apic && opcode == 0x87)
}

fn set_interrupt_window_control(control: &mut VmcbControlArea, enable: bool) {
    if enable {
        let priority = 0xf << SVM_INT_CTL_V_INTR_PRIO_SHIFT;
        let int_control = (control.int_control.get() & !SVM_INT_CTL_V_INTR_PRIO_MASK)
            | SVM_INT_CTL_V_IRQ
            | priority
            | SVM_INT_CTL_V_INTR_MASKING;
        control.int_vector.set(0);
        control.int_control.set(int_control);
        control.set_intercept(SvmIntercept::Vintr, true);
    } else {
        control
            .int_control
            .set(control.int_control.get() & !SVM_INT_CTL_V_IRQ_INJECTION_BITS);
        control.set_intercept(SvmIntercept::Vintr, false);
    }
    control.clean_bits.set(0);
}

fn enable_virtual_interrupt_masking_control(control: &mut VmcbControlArea) {
    control
        .int_control
        .set(control.int_control.get() | SVM_INT_CTL_V_INTR_MASKING);
    control.clean_bits.set(0);
}

impl<H: X86HostOps, M: ControlMemory> Debug for SvmVcpu<H, M> {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        let state = &self
            .cpu
            .svm_controls()
            .expect("SVM policy CPU")
            .image()
            .state;
        let rflags = state.rflags.get();
        f.debug_struct("SvmVcpu")
            .field("entry", &self.entry)
            .field("npt_root", &self.npt_root)
            .field(
                "vmcb",
                &self
                    .cpu
                    .svm_controls()
                    .expect("SVM policy CPU")
                    .guest_address(),
            )
            .field("rip", &state.rip.get())
            .field("rflags", &rflags)
            .field("rflags_if", &(rflags & RFlags::INTERRUPT_FLAG.bits() != 0))
            .finish()
    }
}

impl<H: X86HostOps, M: ControlMemory> SvmVcpu<H, M> {
    pub fn new_with_config(
        vm_id: usize,
        vcpu_id: usize,
        config: X86VcpuCreateConfig<H::Runtime>,
        memory: ax_cpu::virtualization::SvmControlMemory<M>,
        xstate: GuestXstate<M>,
    ) -> X86VcpuResult<Self> {
        Self::create(vm_id, vcpu_id, memory, xstate, config)
    }

    pub fn set_entry(&mut self, entry: X86GuestPhysAddr) -> X86VcpuResult {
        self.entry = Some(entry);
        Ok(())
    }

    pub fn set_nested_page_table(&mut self, config: X86NestedPagingConfig) -> X86VcpuResult {
        self.npt_root = Some(config.root_paddr);
        self.cpu
            .svm_controls_mut()
            .expect("SVM policy CPU")
            .image_mut()
            .control
            .nested_cr3
            .set(config.root_paddr.as_usize() as u64);
        self.flush_guest_tlb();
        Ok(())
    }

    pub fn setup(&mut self, config: X86VcpuSetupConfig) -> X86VcpuResult {
        let entry = self
            .entry
            .ok_or(x86_err_type!(InvalidInput, "SVM guest entry is not set"))?;
        let npt_root = self
            .npt_root
            .ok_or(x86_err_type!(InvalidInput, "SVM NPT root is not set"))?;
        self.setup_vmcb(entry, npt_root, config)
    }

    pub fn run(&mut self) -> X86VcpuResult<X86VmExit> {
        {
            let exit_info = self.inner_run()?;
            if let Some(reason) = X86EntryFailure::svm(exit_info.exit_code) {
                return Ok(X86VmExit::FailEntry(reason));
            }
            let exit_code = match exit_info.exit_code {
                Ok(code) => code,
                Err(code) => {
                    warn!("SVM unknown VM-exit code: {code:#x}, exit_info: {exit_info:#x?}");
                    return Ok(X86VmExit::Halt);
                }
            };

            Ok(match exit_code {
                SvmExitCode::Vmmcall => {
                    self.advance_rip(3)?;
                    X86VmExit::Hypercall {
                        nr: self.regs().rax,
                        args: [
                            self.regs().rdi,
                            self.regs().rsi,
                            self.regs().rdx,
                            self.regs().rcx,
                            self.regs().r8,
                            self.regs().r9,
                        ],
                    }
                }
                SvmExitCode::Rdtsc => {
                    self.handle_rdtsc()?;
                    X86VmExit::PreemptionTimer
                }
                SvmExitCode::Ioio => self.handle_port_io_exit(&exit_info)?,
                SvmExitCode::Msr => {
                    let msr = self.regs().rcx as u32;
                    if (X2APIC_MSR_BASE..=X2APIC_MSR_END).contains(&msr) {
                        self.handle_apic_msr_access(&exit_info, msr)?
                    } else if exit_info.exit_info_1 == 0 {
                        // Device-serviced MSR reads keep the retirement `RIP`
                        // in the owned record; the task layer installs it only
                        // after the device service succeeded.
                        let addr = X86MsrAddr::new(self.regs().rcx as _);
                        self.retire_decoded_access(
                            X86VmExit::MsrRead {
                                addr,
                                next_rip: UNRESOLVED_NEXT_RIP,
                            },
                            2,
                        )?
                    } else {
                        let addr = X86MsrAddr::new(self.regs().rcx as _);
                        let value = self.read_edx_eax();
                        self.retire_decoded_access(
                            X86VmExit::MsrWrite {
                                addr,
                                value,
                                next_rip: UNRESOLVED_NEXT_RIP,
                            },
                            2,
                        )?
                    }
                }
                SvmExitCode::Npf => {
                    let info = self.nested_page_fault_info()?;
                    let write = info.access_flags.contains(X86AccessFlags::WRITE);
                    let read = info.access_flags.contains(X86AccessFlags::READ);
                    if (read || write)
                        && let Some((mmio_exit, instr_len)) =
                            self.decode_npt_mmio_access(&exit_info, info.fault_guest_paddr, write)?
                    {
                        self.retire_decoded_access(mmio_exit, instr_len)?
                    } else {
                        X86VmExit::NestedPageFault {
                            addr: info.fault_guest_paddr,
                            access_flags: info.access_flags,
                        }
                    }
                }
                SvmExitCode::Intr => {
                    // SVM has no VMX-style preemption timer. Use INTR exits
                    // as a periodic VMM poll point after first letting the
                    // host consume the pending physical IRQ.
                    let vector = self.external_interrupt_exit_vector();
                    H::service_pending_host_interrupt();
                    svm_intr_exit_reason(vector)
                }
                SvmExitCode::Hlt => {
                    self.advance_rip(1)?;
                    svm_hlt_exit_reason()
                }
                SvmExitCode::Pause => {
                    self.advance_rip(2)?;
                    X86VmExit::PreemptionTimer
                }
                SvmExitCode::Shutdown => X86VmExit::SystemDown,
                _ => {
                    warn!("SVM unsupported VM-exit: {exit_info:#x?}");
                    warn!("VCpu {self:#x?}");
                    X86VmExit::Halt
                }
            })
        }
    }

    pub fn bind(&mut self) -> X86VcpuResult {
        self.bind_to_current_processor()
    }

    pub fn unbind(&mut self) -> X86VcpuResult {
        self.unbind_from_current_processor()
    }

    pub fn set_gpr(&mut self, reg: usize, val: usize) {
        self.regs_mut().set_reg_of_index(reg as u8, val as u64);
    }

    /// Sets one byte-encoded guest register while preserving adjacent bytes.
    pub fn set_gpr_byte(&mut self, reg: X86ByteRegister, value: u8) -> X86VcpuResult {
        self.write_byte_register(reg, value);
        Ok(())
    }

    /// Sets one 16-bit guest register while preserving adjacent bytes.
    pub fn set_gpr_word(&mut self, reg: usize, value: u16) -> X86VcpuResult {
        self.write_word_register(reg, value);
        Ok(())
    }

    /// Sets the architectural RSP according to the destination-operand width.
    pub fn set_gpr_rsp(&mut self, width: X86AccessWidth, value: u64) -> X86VcpuResult {
        let old = self.read_rsp();
        self.write_rsp(crate::arch::x86_64::policy::decode::x86_rsp_merge(
            old, width, value,
        ));
        Ok(())
    }

    pub fn inject_interrupt(&mut self, vector: usize) -> X86VcpuResult {
        if vector > u8::MAX as usize || !is_valid_fixed_apic_vector(vector as u8) {
            return x86_err!(InvalidInput, "fixed APIC vector must be in 16..=255");
        }
        self.queue_fixed_apic_interrupt(vector as u8, false)
    }

    pub fn inject_interrupt_with_trigger(
        &mut self,
        vector: usize,
        level_triggered: bool,
    ) -> X86VcpuResult {
        if vector > u8::MAX as usize || !is_valid_fixed_apic_vector(vector as u8) {
            return x86_err!(InvalidInput, "fixed APIC vector must be in 16..=255");
        }
        self.queue_fixed_apic_interrupt(vector as u8, level_triggered)
    }

    pub fn inject_legacy_pic_interrupt(&mut self, vector: u8) -> X86VcpuResult {
        if vector == 0 {
            warn!("legacy PIC interrupt queued with vector 0");
            return x86_err!(InvalidInput, "legacy PIC vector must be nonzero");
        }
        self.queue_event(PendingEvent::external_interrupt(
            vector,
            false,
            PendingEventSource::LegacyPic,
        ));
        Ok(())
    }

    pub fn has_pending_event(&self) -> bool {
        self.injecting_event.is_some()
            || self.reinjection_event.is_some()
            || !self.pending_events.is_empty()
            || self.vlapic.has_pending_timer_interrupt()
    }

    pub fn handle_eoi(&mut self) -> Option<u8> {
        self.handle_local_apic_eoi()
    }

    /// Quiesces this vCPU's local-APIC timer for a task-side VM suspend.
    pub fn suspend_timer(&mut self) -> X86VcpuResult {
        self.vlapic.suspend_timer().map_err(Into::into)
    }

    /// Reinstalls this vCPU's local-APIC timer after a suspend.
    pub fn resume_timer(&mut self) -> X86VcpuResult {
        self.vlapic.resume_timer().map_err(Into::into)
    }

    /// Cancels this vCPU's local-APIC timer and retires its state.
    pub fn stop_timer(&mut self) -> X86VcpuResult {
        self.vlapic.stop_timer().map_err(Into::into)
    }

    pub fn set_return_value(&mut self, val: usize) {
        self.regs_mut().rax = val as u64;
    }
}

fn read_guest_phys_u64<H: X86HostOps>(gpa: usize) -> X86VcpuResult<u64> {
    let mut bytes = [0u8; 8];
    for (offset, byte) in bytes.iter_mut().enumerate() {
        *byte = host::read_guest_u8::<H>(X86GuestPhysAddr::from_usize(gpa + offset))?;
    }
    Ok(u64::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use core::{cell::Cell, mem::MaybeUninit};

    use ax_cpu::virtualization::{Readable, SvmIntercept, VmcbControlArea, Writeable};
    use x86_64::registers::rflags::RFlags;

    use super::{
        PendingEvent, PendingEventSource, SVM_INT_CTL_V_INTR_MASKING,
        SVM_INT_CTL_V_INTR_PRIO_SHIFT, SVM_INT_CTL_V_IRQ, SVM_INT_CTL_V_IRQ_INJECTION_BITS,
        SVM_INT_STATE_INTERRUPT_SHADOW, SvmExitCode, enable_virtual_interrupt_masking_control,
        inject_external_interrupt_control, interrupted_injected_event,
        pending_event_interrupt_type, prepare_external_interrupt_injection, select_svm_injection,
        set_interrupt_window_control, svm_event_injection_info, svm_external_interrupt_allowed,
        svm_external_interrupt_exit_vector, svm_guest_gif_after_exit, svm_hlt_exit_reason,
        svm_intr_exit_reason, svm_mmio_register_write_opcode,
    };
    use crate::arch::x86_64::policy::{
        X86VmExit,
        svm::flags::{InterruptType, VmcbIntInfo},
    };

    #[test]
    fn svm_external_irq_injection_uses_eventinj_not_v_irq_latch() {
        let mut control = unsafe { MaybeUninit::<VmcbControlArea>::zeroed().assume_init() };
        control.event_inj.set(0);
        control.int_control.set(SVM_INT_CTL_V_INTR_MASKING);

        inject_external_interrupt_control(
            &mut control,
            PendingEvent::external_interrupt(0x51, true, PendingEventSource::FixedApic),
        );

        let event = control.event_inj.get();
        assert_ne!(event & (1 << 31), 0);
        assert_eq!(event & 0xff, 0x51);
        assert_eq!(event & (1 << 11), 0);
        assert_eq!(control.int_control.get(), SVM_INT_CTL_V_INTR_MASKING);
    }

    #[test]
    fn svm_external_irq_is_accepted_before_guest_entry() {
        let mut control = unsafe { MaybeUninit::<VmcbControlArea>::zeroed().assume_init() };
        let accepted = Cell::new(false);
        let event = PendingEvent::external_interrupt(0x51, true, PendingEventSource::FixedApic);

        prepare_external_interrupt_injection(&mut control, event, |accepted_event| {
            assert_eq!(accepted_event, event);
            accepted.set(true);
        });

        assert!(accepted.get());
    }

    #[test]
    fn svm_control_enables_virtual_interrupt_masking() {
        let mut control = unsafe { MaybeUninit::<VmcbControlArea>::zeroed().assume_init() };
        control.int_control.set(0);

        enable_virtual_interrupt_masking_control(&mut control);

        assert_eq!(
            control.int_control.get() & SVM_INT_CTL_V_INTR_MASKING,
            SVM_INT_CTL_V_INTR_MASKING
        );
    }

    #[test]
    fn svm_external_irq_waits_for_guest_interrupt_window() {
        let if_enabled = RFlags::INTERRUPT_FLAG.bits();

        assert!(svm_external_interrupt_allowed(if_enabled, 0, true));
        assert!(!svm_external_interrupt_allowed(0, 0, true));
        assert!(!svm_external_interrupt_allowed(
            if_enabled,
            SVM_INT_STATE_INTERRUPT_SHADOW,
            true,
        ));
    }

    #[test]
    fn svm_external_irq_waits_for_guest_gif() {
        let if_enabled = RFlags::INTERRUPT_FLAG.bits();

        assert!(!svm_external_interrupt_allowed(if_enabled, 0, false));
    }

    #[test]
    fn svm_interrupt_window_uses_dummy_vintr_and_is_clearable() {
        let mut control = unsafe { MaybeUninit::<VmcbControlArea>::zeroed().assume_init() };
        control.int_control.set(SVM_INT_CTL_V_INTR_MASKING);

        set_interrupt_window_control(&mut control, true);

        assert_ne!(control.int_control.get() & SVM_INT_CTL_V_IRQ, 0);
        assert_eq!(
            control.int_control.get() & (0xf << SVM_INT_CTL_V_INTR_PRIO_SHIFT),
            0xf << SVM_INT_CTL_V_INTR_PRIO_SHIFT
        );
        assert_eq!(control.int_vector.get(), 0);
        assert!(control.intercepts(SvmIntercept::Vintr));
        assert_eq!(control.event_inj.get(), 0);

        set_interrupt_window_control(&mut control, false);

        assert_eq!(
            control.int_control.get() & SVM_INT_CTL_V_IRQ_INJECTION_BITS,
            0
        );
        assert_eq!(
            control.int_control.get() & SVM_INT_CTL_V_INTR_MASKING,
            SVM_INT_CTL_V_INTR_MASKING
        );
        assert!(!control.intercepts(SvmIntercept::Vintr));
    }

    #[test]
    fn svm_intr_exit_reports_external_interrupt_vector() {
        let vector = 0x51;
        let info = VmcbIntInfo::from(InterruptType::External, vector, false).bits();

        assert_eq!(svm_external_interrupt_exit_vector(info), Some(vector));
        assert_eq!(svm_external_interrupt_exit_vector(0), None);
        assert_eq!(
            svm_external_interrupt_exit_vector(
                VmcbIntInfo::from(InterruptType::Exception, 6, false).bits()
            ),
            None
        );
    }

    #[test]
    fn svm_intr_exit_is_host_poll_point_even_with_exit_int_info() {
        let vector = 0x51;
        let exit = svm_intr_exit_reason(Some(vector));

        assert!(matches!(exit, X86VmExit::PreemptionTimer));
    }

    #[test]
    fn svm_hlt_blocks_until_a_vcpu_event() {
        assert!(matches!(svm_hlt_exit_reason(), X86VmExit::Halt));
    }

    #[test]
    fn svm_clgi_and_stgi_update_guest_gif() {
        assert_eq!(svm_guest_gif_after_exit(Ok(SvmExitCode::Clgi)), Some(false));
        assert_eq!(svm_guest_gif_after_exit(Ok(SvmExitCode::Stgi)), Some(true));
    }

    #[test]
    fn svm_requeues_interrupted_event_injection() {
        let injected = PendingEvent::external_interrupt(0x51, true, PendingEventSource::FixedApic);
        let info = VmcbIntInfo::from(InterruptType::External, injected.vector, false).bits();

        assert_eq!(
            interrupted_injected_event(info, 0, injected),
            Some(injected)
        );
    }

    #[test]
    fn svm_reinjected_external_irq_skips_a_second_apic_accept() {
        let interrupted =
            PendingEvent::external_interrupt(0x51, true, PendingEventSource::FixedApic);

        let selected = select_svm_injection(Some(interrupted), None).unwrap();

        assert_eq!(selected.event, interrupted);
        assert!(!selected.needs_apic_accept());
    }

    #[test]
    fn svm_legacy_pic_injection_bypasses_vlapic_accept_and_keeps_source_on_requeue() {
        let pic_event = PendingEvent::external_interrupt(8, false, PendingEventSource::LegacyPic);
        let selected = select_svm_injection(None, Some((0, pic_event))).unwrap();
        assert!(!selected.needs_apic_accept());

        let info = VmcbIntInfo::from(InterruptType::External, pic_event.vector, false).bits();
        assert_eq!(
            interrupted_injected_event(info, 0, pic_event),
            Some(pic_event)
        );
        assert_eq!(
            pending_event_interrupt_type(pic_event),
            InterruptType::External as u32
        );
        let (pic_info, pic_error_code) = svm_event_injection_info(pic_event);
        assert_eq!((pic_info >> 8) & 0b111, InterruptType::External as u32);
        assert_eq!(pic_info & VmcbIntInfo::ERROR_CODE.bits(), 0);
        assert_eq!(pic_error_code, None);

        let double_fault = PendingEvent::exception(8, Some(0));
        let (double_fault_info, error_code) = svm_event_injection_info(double_fault);
        assert!(double_fault_info & VmcbIntInfo::ERROR_CODE.bits() != 0);
        assert_eq!(error_code, Some(0));
        assert_eq!(
            pending_event_interrupt_type(double_fault),
            InterruptType::Exception as u32
        );
        assert_eq!(
            interrupted_injected_event(double_fault_info, 0, double_fault),
            Some(double_fault)
        );
    }

    #[test]
    fn svm_ignores_unrelated_exit_int_info_for_event_completion() {
        let injected = PendingEvent::external_interrupt(0x51, true, PendingEventSource::FixedApic);
        let unrelated = VmcbIntInfo::from(InterruptType::External, 0x52, false).bits();

        assert_eq!(interrupted_injected_event(0, 0, injected), None);
        assert_eq!(interrupted_injected_event(unrelated, 0, injected), None);
    }

    #[test]
    fn svm_mmio_decoder_accepts_linux_xapic_xchg_write() {
        assert!(svm_mmio_register_write_opcode(true, 0x89, false));
        assert!(svm_mmio_register_write_opcode(true, 0x89, true));
        assert!(svm_mmio_register_write_opcode(true, 0x87, true));
        assert!(svm_mmio_register_write_opcode(false, 0x87, true));
        assert!(!svm_mmio_register_write_opcode(true, 0x87, false));
        assert!(!svm_mmio_register_write_opcode(false, 0x87, false));
        assert!(!svm_mmio_register_write_opcode(false, 0x8b, true));
    }
}
