// Copyright 2025 The Axvisor Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use core::ptr::NonNull;

use bit::BitIndex;
use tock_registers::interfaces::{ReadWriteable, Readable, Writeable};

pub use crate::regs::lvt::LVT_TIMER::TimerMode::Value as TimerMode;
use crate::{
    X86AccessWidth, X86HostPhysAddr, X86VcpuId, X86VlapicError, X86VlapicResult, X86VmId,
    consts::{
        APIC_LVT_DS, APIC_LVT_M, APIC_LVT_VECTOR, ApicRegOffset, LAPIC_TRIG_EDGE,
        RESET_SPURIOUS_INTERRUPT_VECTOR, xapic::DEFAULT_APIC_BASE,
    },
    host::{PhysFrame, X86VlapicHostOps, X86VlapicRuntimeOps},
    regs::{
        APIC_BASE, ApicBaseRegisterMsr,
        DESTINATION_FORMAT::{self, Model::Value as APICDestinationFormat},
        ERROR_STATUS, ErrorStatusRegisterLocal, ErrorStatusRegisterValue, INTERRUPT_COMMAND_HIGH,
        INTERRUPT_COMMAND_LOW::{
            self, DeliveryMode::Value as APICDeliveryMode,
            DestinationShorthand::Value as APICDestination,
        },
        InterruptCommandRegisterLowLocal, LocalAPICRegs, SPURIOUS_INTERRUPT_VECTOR,
        SpuriousInterruptVectorRegisterLocal,
        lvt::{
            LVT_CMCI, LVT_ERROR, LVT_LINT0, LVT_LINT1, LVT_PERFORMANCE_COUNTER,
            LVT_THERMAL_MONITOR, LVT_TIMER, LocalVectorTable,
        },
    },
    timer::ApicTimer,
    utils::fls32,
};

const APIC_BASE_ENABLE: u64 = 1 << 11;
const APIC_BASE_X2APIC_ENABLE: u64 = 1 << 10;
const APIC_BASE_BSP: u64 = 1 << 8;
const APIC_VERSION_INTEGRATED: u32 = 0x14;
const APIC_VERSION_MAX_LVT_ENTRIES: u32 = 6 << 16;

/// Virtual-APIC Registers.
pub struct VirtualApicRegs<H: X86VlapicHostOps> {
    /// The virtual-APIC page is a 4-KByte region of memory
    /// that the processor uses to virtualize certain accesses to APIC registers and to manage virtual interrupts.
    /// The physical address of the virtual-APIC page is the virtual-APIC address,
    /// a 64-bit VM-execution control field in the VMCS (see Section 25.6.8).
    virtual_lapic: NonNull<LocalAPICRegs>,

    /// Todo: distinguish between APIC ID and vCPU ID.
    vapic_id: u32,
    esr_pending: ErrorStatusRegisterLocal,
    esr_firing: i32,

    virtual_timer: ApicTimer<H>,
    runtime: H::Runtime,

    /// Vector number for the highest priority bit that is set in the ISR
    isrv: u32,

    apic_base: ApicBaseRegisterMsr,

    /// Copies of some registers in the virtual APIC page,
    /// to be able to detect what changed (e.g. svr_last)
    svr_last: SpuriousInterruptVectorRegisterLocal,
    /// Copies of some registers in the virtual APIC page,
    /// to maintain a coherent snapshot of the register (e.g. lvt_last)
    lvt_last: LocalVectorTable,
    apic_page: PhysFrame<H>,
}

impl<H: X86VlapicHostOps> VirtualApicRegs<H> {
    /// Create new virtual-APIC registers by allocating a 4-KByte page for the virtual-APIC page.
    pub fn new(runtime: H::Runtime, vm_id: X86VmId, vcpu_id: X86VcpuId) -> Self {
        let apic_frame = PhysFrame::<H>::alloc_zero().expect("allocate virtual-APIC page failed");
        let regs = Self {
            // virtual-APIC ID is the same as the VCPU ID.
            vapic_id: vcpu_id as _,
            esr_pending: ErrorStatusRegisterLocal::new(0),
            esr_firing: 0,
            virtual_lapic: NonNull::new(apic_frame.as_mut_ptr().cast()).unwrap(),
            apic_page: apic_frame,
            svr_last: SpuriousInterruptVectorRegisterLocal::new(RESET_SPURIOUS_INTERRUPT_VECTOR),
            lvt_last: LocalVectorTable::default(),
            isrv: 0,
            apic_base: ApicBaseRegisterMsr::new(
                DEFAULT_APIC_BASE as u64
                    | APIC_BASE_ENABLE
                    | if vcpu_id == 0 { APIC_BASE_BSP } else { 0 },
            ),
            virtual_timer: ApicTimer::<H>::new(runtime.clone(), vm_id, vcpu_id),
            runtime,
        };
        regs.regs().ID.set((vcpu_id as u32) << 24);
        regs.regs()
            .VERSION
            .set(APIC_VERSION_INTEGRATED | APIC_VERSION_MAX_LVT_ENTRIES);
        regs
    }

    const fn regs(&self) -> &LocalAPICRegs {
        unsafe { self.virtual_lapic.as_ref() }
    }

    /// Virtual-APIC address (64 bits).
    /// This field contains the physical address of the 4-KByte virtual-APIC page.
    /// The processor uses the virtual-APIC page to virtualize certain accesses to APIC registers and to manage virtual interrupts;
    /// see Chapter 30.
    pub fn virtual_apic_page_addr(&self) -> X86HostPhysAddr {
        self.apic_page.start_paddr()
    }

    /// Gets the APIC base MSR value.
    #[allow(dead_code)]
    pub fn apic_base(&self) -> u64 {
        self.apic_base.get()
    }

    /// Sets the APIC base MSR value.
    pub fn set_apic_base(&mut self, value: u64) -> X86VlapicResult {
        if value & APIC_BASE_X2APIC_ENABLE != 0 && value & APIC_BASE_ENABLE == 0 {
            return Err(X86VlapicError::InvalidInput);
        }

        self.apic_base.set(value);
        Ok(())
    }

    /// Returns whether the x2APIC mode is enabled.
    pub fn is_x2apic_enabled(&self) -> bool {
        self.apic_base.is_set(APIC_BASE::XAPIC_ENABLED)
            && self.apic_base.is_set(APIC_BASE::X2APIC_Enabled)
    }

    /// Returns whether the xAPIC mode is enabled.
    #[allow(dead_code)]
    pub fn is_xapic_enabled(&self) -> bool {
        self.apic_base.is_set(APIC_BASE::XAPIC_ENABLED)
            && !self.apic_base.is_set(APIC_BASE::X2APIC_Enabled)
    }

    /// Returns the current timer mode.
    pub fn timer_mode(&self) -> X86VlapicResult<TimerMode> {
        self.regs()
            .LVT_TIMER
            .read_as_enum(LVT_TIMER::TimerMode)
            .ok_or(X86VlapicError::InvalidData)
    }

    /// 30.1.4 EOI Virtualization
    /// IF any bits set in VISR
    ///     THEN SVI := highest index of bit set in VISR
    ///     ELSE SVI := 0;
    /// FI;
    fn find_isrv(&self) -> u32 {
        let mut isrv = 0;
        // i ranges effectively from 7 to 0; ISR[0] must be covered because
        // vectors 16-31 (e.g. legacy PIC lines) can be accepted into service.
        for i in (0..8).rev() {
            let val = self.regs().ISR[i].get() as u32;
            if val != 0 {
                isrv = ((i as u32) << 5) | fls32(val) as u32;
                break;
            }
        }

        isrv
    }

    fn update_ppr(&mut self) {
        let isrv = self.isrv;
        let tpr = self.regs().TPR.get();
        // IF VTPR[7:4] ≥ SVI[7:4]
        let ppr = if prio(tpr) >= prio(isrv) {
            // THEN VPPR := VTPR & FFH;
            tpr
        } else {
            // ELSE VPPR := SVI & F0H;
            isrv & 0xf0
        };
        self.regs().PPR.set(ppr as _);
    }

    /// Process the EOI operation triggered by a write to the EOI register.
    /// 11.8.5 Signaling Interrupt Servicing Completion
    /// 30.1.4 EOI Virtualization
    fn process_eoi(&mut self) -> Option<u8> {
        let vector = self.isrv;

        if vector == 0 {
            return None;
        }

        let (idx, bitpos) = extract_index_and_bitpos_u32(vector);

        // Upon receiving an EOI, the APIC clears the highest priority bit in the ISR
        // and dispatches the next highest priority interrupt to the processor.

        // VISR[Vector] := 0; (see Section 30.1.1 for definition of VISR)
        let mut isr = self.regs().ISR[idx].get();
        isr &= !(1 << bitpos);
        self.regs().ISR[idx].set(isr);

        // IF any bits set in VISR
        // THEN SVI := highest index of bit set in VISR
        // ELSE SVI := 0;
        self.isrv = self.find_isrv();

        // perform PPR virtualiation (see Section 30.1.3);
        self.update_ppr();

        // The trigger mode register (TMR) indicates the trigger mode of the interrupt (see Figure 11-20).
        // Upon acceptance of an interrupt into the IRR, the corresponding TMR bit is cleared for edge-triggered interrupts and set for leveltriggered interrupts.
        // If a TMR bit is set when an EOI cycle for its corresponding interrupt vector is generated, an EOI message is sent to all I/O APICs.
        // (see 11.8.4 Interrupt Acceptance for Fixed Interrupts)
        let broadcast_eoi = BitIndex::bit(&(self.regs().TMR[idx].get() as u32), bitpos)
            && !self
                .regs()
                .SVR
                .is_set(SPURIOUS_INTERRUPT_VECTOR::EOIBroadcastSuppression);

        debug!("Gratuitous EOI vector: {vector:#010X}");
        broadcast_eoi.then_some(vector as u8)
    }

    /// 11.5.3 Error Handling: latch `mask` into the pending ESR bits and
    /// deliver the interrupt programmed in LVT_ERROR. `esr_firing` guards
    /// against reentry while the error vector itself is being sent.
    fn set_err(&mut self, mask: ErrorStatusRegisterValue) {
        self.esr_pending.modify(mask);

        if self.esr_firing != 0 {
            return;
        }
        self.esr_firing = 1;

        let lvt = self.regs().LVT_ERROR.get();
        if (lvt & APIC_LVT_M) == 0 {
            let vec = lvt & APIC_LVT_VECTOR;
            if vec >= 16 {
                self.set_intr(self.vapic_id, vec, LAPIC_TRIG_EDGE);
            }
        }

        self.esr_firing = 0;
    }

    fn is_dest_field_matched(&self, dest: u32) -> X86VlapicResult<bool> {
        let mut ret = false;

        let ldr = self.regs().LDR.get();

        if self.is_x2apic_enabled() {
            return Ok(true);
        } else {
            match self
                .regs()
                .DFR
                .read_as_enum::<APICDestinationFormat>(DESTINATION_FORMAT::Model)
                .ok_or(X86VlapicError::InvalidData)?
            {
                APICDestinationFormat::Flat => {
                    // In the "Flat Model" the MDA is interpreted as an 8-bit wide
                    // bitmask. This model is available in the xAPIC mode only.
                    let logical_id = ldr >> 24;
                    let dest_logical_id = dest & 0xff;
                    if logical_id & dest_logical_id != 0 {
                        ret = true;
                    }
                }
                APICDestinationFormat::Cluster => {
                    // In the "Cluster Model" the MDA is used to identify a
                    // specific cluster and a set of APICs in that cluster.
                    let logical_id = (ldr >> 24) & 0xf;
                    let cluster_id = ldr >> 28;
                    let dest_logical_id = dest & 0xf;
                    let dest_cluster_id = (dest >> 4) & 0xf;
                    if (cluster_id == dest_cluster_id) && ((logical_id & dest_logical_id) != 0) {
                        ret = true;
                    }
                }
            }
        }
        Ok(ret)
    }

    /// This function populates 'dmask' with the set of vcpus that match the
    /// addressing specified by the (dest, phys, lowprio) tuple.
    fn calculate_dest_no_shorthand(
        &self,
        is_broadcast: bool,
        dest: u32,
        is_phys: bool,
        lowprio: bool,
    ) -> X86VlapicResult<u64> {
        let mut dmask = 0;

        if is_broadcast {
            // Broadcast in both logical and physical modes.
            dmask = self.runtime.active_vcpu_mask() as u64;
        } else if is_phys {
            // Physical mode: "dest" is local APIC ID.
            // Todo: distinguish between APIC ID and vCPU ID.
            // x2APIC destinations are full 32-bit ICR_HI values; an ID outside
            // the dmask width matches no vCPU instead of shifting out of bounds.
            dmask = if dest < u64::BITS { 1u64 << dest } else { 0 };
        } else if lowprio {
            // lowprio is not supported.
            // Refer to 11.6.2.4 Lowest Priority Delivery Mode.
            unimplemented!("lowprio");
        } else {
            // Logical mode: "dest" is message destination addr
            // to be compared with the logical APIC ID in LDR.

            let vcpu_mask = self.runtime.active_vcpu_mask();
            for i in 0..self.runtime.vcpu_count() {
                if vcpu_mask & (1 << i) != 0 {
                    if !self.is_dest_field_matched(dest)? {
                        continue;
                    }
                    dmask |= 1 << i;
                }
            }
        }

        Ok(dmask)
    }

    fn calculate_dest(
        &self,
        shorthand: APICDestination,
        is_broadcast: bool,
        dest: u32,
        is_phys: bool,
        lowprio: bool,
    ) -> X86VlapicResult<u64> {
        let mut dmask = 0;
        match shorthand {
            APICDestination::NoShorthand => {
                dmask = self.calculate_dest_no_shorthand(is_broadcast, dest, is_phys, lowprio)?;
            }
            APICDestination::SELF => {
                BitIndex::set_bit(&mut dmask, self.vapic_id as usize, true);
            }
            APICDestination::AllIncludingSelf => {
                dmask = self.runtime.active_vcpu_mask() as u64;
            }
            APICDestination::AllExcludingSelf => {
                dmask = self.runtime.active_vcpu_mask() as u64;
                dmask &= !(1 << self.vapic_id);
            }
        }

        Ok(dmask)
    }

    fn handle_self_ipi(&mut self, vector: u32) {
        if vector < 16 {
            self.set_err(ERROR_STATUS::SendIllegalVector::SET);
            warn!("[VLAPIC] ignoring illegal self IPI vector {vector:#x}");
            return;
        }

        self.set_intr(self.vapic_id, vector, LAPIC_TRIG_EDGE);
    }

    fn set_intr(&mut self, vcpu_id: u32, vector: u32, _level: bool) {
        if vector > u8::MAX as u32 {
            warn!("[VLAPIC] ignoring out-of-range vector {vector:#x}");
            return;
        }

        debug!("[VLAPIC] injecting vector {vector:#x} to vcpu {vcpu_id}");
        let _ = self
            .runtime
            .inject_interrupt(vcpu_id as usize, vector as u8);
    }

    /// Returns whether the local APIC priority permits accepting `vector`.
    pub fn can_accept_interrupt(&self, vector: u8) -> bool {
        interrupt_priority_above_ppr(vector, self.regs().PPR.get() as u8)
    }

    /// Record interrupt acceptance in the virtual APIC page.
    pub fn accept_interrupt(&mut self, vector: u8, level_triggered: bool) {
        let vector = vector as u32;
        let (idx, bitpos) = extract_index_and_bitpos_u32(vector);
        let bit = 1 << bitpos;

        self.regs().ISR[idx].set(self.regs().ISR[idx].get() | bit);
        self.regs().TMR[idx].set(if level_triggered {
            self.regs().TMR[idx].get() | bit
        } else {
            self.regs().TMR[idx].get() & !bit
        });
        self.isrv = self.find_isrv();
        self.update_ppr();
    }

    pub fn has_pending_timer_interrupt(&self) -> bool {
        self.virtual_timer.has_pending_interrupt()
    }

    pub fn take_pending_timer_interrupt(&self) -> Option<u8> {
        self.virtual_timer.take_pending_interrupt()
    }

    /// Quiesces the local-APIC timer for a task-side VM suspend while keeping
    /// the guest registers, canonical deadline and pending edge intact.
    pub fn suspend_timer(&mut self) -> X86VlapicResult {
        self.virtual_timer.suspend_timer()
    }

    /// Reinstalls the local-APIC timer quiesced by [`Self::suspend_timer`].
    pub fn resume_timer(&mut self) -> X86VlapicResult {
        self.virtual_timer.resume_timer()
    }

    /// Cancels the local-APIC timer and retires its guest-visible state.
    pub fn stop_timer(&mut self) -> X86VlapicResult {
        self.virtual_timer.stop_timer()
    }

    fn inject_nmi(&mut self, vcpu_id: u32) {
        warn!("[VLAPIC] ignoring NMI IPI to vcpu {vcpu_id}: NMI injection is not implemented yet");
    }

    fn process_init_sipi(
        &mut self,
        vcpu_id: u32,
        mode: APICDeliveryMode,
        icr_low: InterruptCommandRegisterLowLocal,
    ) {
        debug!(
            "[VLAPIC] ignoring {:?} IPI to vcpu {} in current single-vCPU bring-up path, icr_low: \
             {:#010X}",
            mode,
            vcpu_id,
            icr_low.get()
        );
    }

    /// Figure 11-13. Logical Destination Register (LDR)
    fn write_ldr(&mut self) {
        const LDR_RESERVED: u32 = 0x00ffffff;

        let mut ldr = self.regs().LDR.get();
        let apic_id = ldr >> 24;
        ldr &= !LDR_RESERVED;

        self.regs().LDR.set(ldr);
        debug!("[VLAPIC] apic_id={apic_id:#010X} write LDR register to {ldr:#010X}");
    }

    fn write_dfr(&mut self) {
        use crate::regs::DESTINATION_FORMAT;

        const APIC_DFR_RESERVED: u32 = 0x0fff_ffff;
        const APIC_DFR_MODEL_MASK: u32 = 0xf000_0000;

        let mut dfr = self.regs().DFR.get();
        dfr &= APIC_DFR_MODEL_MASK;
        dfr |= APIC_DFR_RESERVED;
        self.regs().DFR.set(dfr);

        debug!("[VLAPIC] write DFR register to {dfr:#010X}");

        match self.regs().DFR.read_as_enum(DESTINATION_FORMAT::Model) {
            Some(DESTINATION_FORMAT::Model::Value::Flat) => {
                debug!("[VLAPIC] DFR in Flat Model");
            }
            Some(DESTINATION_FORMAT::Model::Value::Cluster) => {
                debug!("[VLAPIC] DFR in Cluster Model");
            }
            None => {
                debug!("[VLAPIC] DFR in Unknown Model {dfr:#010X}");
            }
        }
    }

    /// Figure 11-14. Spurious-Interrupt Vector Register (SVR)
    /// Handle writes to the SVR register.
    fn write_svr(&mut self) -> X86VlapicResult {
        let new = self.regs().SVR.extract();
        let old = self.svr_last;

        self.svr_last = new;

        if old.is_set(SPURIOUS_INTERRUPT_VECTOR::APICSoftwareEnableDisable)
            && !new.is_set(SPURIOUS_INTERRUPT_VECTOR::APICSoftwareEnableDisable)
        {
            debug!("[VLAPIC] vlapic [{}] is software-disabled", self.vapic_id);
            // The apic is now disabled so stop the apic timer
            // and mask all the LVT entries.
            self.virtual_timer.stop_timer()?;
            self.mask_lvts()?;
            warn!("VM wire mode should be changed to INTR here, unimplemented");
        } else if !old.is_set(SPURIOUS_INTERRUPT_VECTOR::APICSoftwareEnableDisable)
            && new.is_set(SPURIOUS_INTERRUPT_VECTOR::APICSoftwareEnableDisable)
        {
            debug!("[VLAPIC] vlapic [{}] is software-enabled", self.vapic_id);

            // The apic is now enabled so restart the apic timer
            // if it is configured in periodic mode.
            if self.virtual_timer.is_periodic() {
                debug!("Restarting the apic timer");
                self.virtual_timer.restart_timer()?;
            }
        }

        Ok(())
    }

    fn write_esr(&mut self) {
        let esr = self.regs().ESR.get();
        debug!("[VLAPIC] write ESR register to {esr:#010X}");
        self.regs().ESR.set(self.esr_pending.get());
        self.esr_pending.set(0);
    }

    fn write_icr(&mut self) -> X86VlapicResult {
        self.regs()
            .ICR_LO
            .modify(INTERRUPT_COMMAND_LOW::DeliveryStatus::Idle);

        let icr_low = self.regs().ICR_LO.extract();

        let (dest, is_broadcast) = if self.is_x2apic_enabled() {
            use crate::consts::x2apic::X2APIC_BROADCAST_DEST_ID;
            let dest = self.regs().ICR_HI.get();
            (dest, dest == X2APIC_BROADCAST_DEST_ID)
        } else {
            use crate::consts::xapic::XAPIC_BROADCAST_DEST_ID;
            let dest = self.regs().ICR_HI.read(INTERRUPT_COMMAND_HIGH::Destination);
            (dest, dest == XAPIC_BROADCAST_DEST_ID)
        };

        let vec = icr_low.read(INTERRUPT_COMMAND_LOW::Vector);
        let mode = icr_low
            .read_as_enum::<APICDeliveryMode>(INTERRUPT_COMMAND_LOW::DeliveryMode)
            .ok_or(X86VlapicError::InvalidData)?;
        let is_phys = !icr_low.is_set(INTERRUPT_COMMAND_LOW::DestinationMode);
        let shorthand = icr_low
            .read_as_enum::<APICDestination>(INTERRUPT_COMMAND_LOW::DestinationShorthand)
            .ok_or(X86VlapicError::InvalidData)?;

        if mode == APICDeliveryMode::Fixed && vec < 16 {
            self.set_err(ERROR_STATUS::SendIllegalVector::SET);
            debug!("[VLAPIC] Ignoring invalid IPI {vec:#010X}");
        } else if (shorthand == APICDestination::SELF
            || shorthand == APICDestination::AllIncludingSelf)
            && (mode == APICDeliveryMode::NMI
                || mode == APICDeliveryMode::INIT
                || mode == APICDeliveryMode::StartUp)
        {
            debug!("[VLAPIC] Invalid ICR value {vec:#010X}");
        } else {
            debug!(
                "icrlow {:#010X} icrhi {:#010X} triggered ipi {:#010X}",
                icr_low.get(),
                self.regs().ICR_HI.get(),
                vec
            );
            let dmask = self.calculate_dest(shorthand, is_broadcast, dest, is_phys, false)?;

            // TODO: we need to get the specific vcpu number somehow.
            for i in 0..self.runtime.vcpu_count() as u32 {
                if dmask & (1 << i) != 0 {
                    match mode {
                        APICDeliveryMode::Fixed => {
                            self.set_intr(i, vec, LAPIC_TRIG_EDGE);
                            debug!("[VLAPIC] sending IPI {vec} to vcpu {i}");
                        }
                        APICDeliveryMode::NMI => {
                            self.inject_nmi(i);
                            debug!("[VLAPIC] sending NMI to vcpu {i}");
                        }
                        APICDeliveryMode::INIT | APICDeliveryMode::StartUp => {
                            self.process_init_sipi(i, mode, icr_low);
                        }
                        APICDeliveryMode::SMI => {
                            warn!("[VLPAIC] SMI IPI do not support");
                        }
                        _ => {
                            error!("Unhandled icrlo write with mode {mode:?}\n");
                        }
                    }
                }
            }
        }

        Ok(())
    }

    fn extract_lvt_val(&self, offset: ApicRegOffset) -> u32 {
        match offset {
            ApicRegOffset::LvtCMCI => self.regs().LVT_CMCI.get(),
            ApicRegOffset::LvtTimer => self.regs().LVT_TIMER.get(),
            ApicRegOffset::LvtThermal => self.regs().LVT_THERMAL.get(),
            ApicRegOffset::LvtPmc => self.regs().LVT_PMI.get(),
            ApicRegOffset::LvtLint0 => self.regs().LVT_LINT0.get(),
            ApicRegOffset::LvtLint1 => self.regs().LVT_LINT1.get(),
            ApicRegOffset::LvtErr => self.regs().LVT_ERROR.get(),
            _ => {
                warn!("[VLAPIC] read unsupported APIC register: {offset:?}");
                0
            }
        }
    }

    fn write_lvt(&mut self, offset: ApicRegOffset) -> X86VlapicResult {
        let mut val = self.extract_lvt_val(offset);

        // Mask::Masked, Delivery Status:SendPending, Vector::SET(0xff)
        let mut mask = APIC_LVT_M | APIC_LVT_DS | APIC_LVT_VECTOR;

        match offset {
            ApicRegOffset::LvtTimer => {
                mask |= LVT_TIMER::TimerMode::SET.mask();
                val &= mask;
                self.regs().LVT_TIMER.set(val); // Duplicated, which one should be removed?
                self.lvt_last.lvt_timer.set(val);

                self.virtual_timer.write_lvt(val)?;
            }
            ApicRegOffset::LvtErr => {
                val &= mask;
                self.regs().LVT_ERROR.set(val);
                self.lvt_last.lvt_err.set(val);
            }
            ApicRegOffset::LvtLint0 => {
                mask |= LVT_LINT0::TriggerMode::SET.mask();
                mask |= LVT_LINT0::RemoteIRR::SET.mask();
                mask |= LVT_LINT0::InterruptInputPinPolarity::SET.mask();
                mask |= LVT_LINT0::DeliveryMode::SET.mask();
                val &= mask;

                // vlapic mask/unmask LINT0 for ExtINT?
                if (val & LVT_LINT0::DeliveryMode::SET.mask())
                    == LVT_LINT0::DeliveryMode::ExtINT.mask()
                {
                    let last = self.lvt_last.lvt_lint0;
                    if last.is_set(LVT_LINT0::Mask) && val & LVT_LINT0::Mask::SET.mask() == 0 {
                        // mask -> unmask: may from every vlapic in the vm
                        debug!("vpic wire mode change to LAPIC, unimplemented");
                    } else if !last.is_set(LVT_LINT0::Mask)
                        && val & LVT_LINT0::Mask::SET.mask() != 0
                    {
                        // unmask -> mask: only from the vlapic LINT0-ExtINT enabled
                        debug!("vpic wire mode change to NULL, unimplemented");
                    } else {
                        // APIC_LVT_M unchanged. No action required.
                    }
                }

                self.regs().LVT_LINT0.set(val);
                self.lvt_last.lvt_lint0.set(val);
            }
            ApicRegOffset::LvtLint1 => {
                mask |= LVT_LINT1::TriggerMode::SET.mask();
                mask |= LVT_LINT1::RemoteIRR::SET.mask();
                mask |= LVT_LINT1::InterruptInputPinPolarity::SET.mask();
                mask |= LVT_LINT1::DeliveryMode::SET.mask();
                val &= mask;

                self.regs().LVT_LINT1.set(val);
                self.lvt_last.lvt_lint1.set(val);
            }
            ApicRegOffset::LvtCMCI => {
                mask |= LVT_CMCI::DeliveryMode::SET.mask();
                val &= mask;
                self.regs().LVT_CMCI.set(val);
                self.lvt_last.lvt_cmci.set(val);
            }
            ApicRegOffset::LvtPmc => {
                mask |= LVT_PERFORMANCE_COUNTER::DeliveryMode::SET.mask();
                val &= mask;
                self.regs().LVT_PMI.set(val);
                self.lvt_last.lvt_perf_count.set(val);
            }
            ApicRegOffset::LvtThermal => {
                mask |= LVT_THERMAL_MONITOR::DeliveryMode::SET.mask();
                val &= mask;
                self.regs().LVT_THERMAL.set(val);
                self.lvt_last.lvt_thermal.set(val);
            }
            _ => {
                warn!("[VLAPIC] write unsupported APIC register: {offset:?}");
                return Err(X86VlapicError::InvalidInput);
            }
        }
        Ok(())
    }

    fn mask_lvts(&mut self) -> X86VlapicResult {
        self.regs().LVT_CMCI.modify(LVT_CMCI::Mask::SET);
        self.write_lvt(ApicRegOffset::LvtCMCI)?;

        self.regs().LVT_TIMER.modify(LVT_TIMER::Mask::SET);
        self.write_lvt(ApicRegOffset::LvtTimer)?;

        self.regs()
            .LVT_THERMAL
            .modify(LVT_THERMAL_MONITOR::Mask::SET);
        self.write_lvt(ApicRegOffset::LvtThermal)?;

        self.regs()
            .LVT_PMI
            .modify(LVT_PERFORMANCE_COUNTER::Mask::SET);
        self.write_lvt(ApicRegOffset::LvtPmc)?;

        self.regs().LVT_LINT0.modify(LVT_LINT0::Mask::SET);
        self.write_lvt(ApicRegOffset::LvtLint0)?;

        self.regs().LVT_LINT1.modify(LVT_LINT1::Mask::SET);
        self.write_lvt(ApicRegOffset::LvtLint1)?;

        self.regs().LVT_ERROR.modify(LVT_ERROR::Mask::SET);
        self.write_lvt(ApicRegOffset::LvtErr)?;

        Ok(())
    }

    fn write_icrtmr(&mut self) -> X86VlapicResult {
        self.virtual_timer.write_icr(self.regs().ICR_TIMER.get())
    }

    fn write_dcr(&mut self) -> X86VlapicResult {
        self.virtual_timer.write_dcr(self.regs().DCR_TIMER.get());
        Ok(())
    }
}

fn interrupt_priority_above_ppr(vector: u8, ppr: u8) -> bool {
    vector & 0xf0 > ppr & 0xf0
}

fn extract_index_u32(vector: u32) -> usize {
    vector as usize >> 5
}

fn extract_index_and_bitpos_u32(vector: u32) -> (usize, usize) {
    (extract_index_u32(vector), vector as usize & 0x1F)
}

/// Figure 11-18. Task-Priority Register (TPR)
/// [7:4]: Task-Priority Class
/// [3:0]: Task-Priority Sub-Class
fn prio(x: u32) -> u32 {
    (x >> 4) & 0xf
}

impl<H: X86VlapicHostOps> VirtualApicRegs<H> {
    pub fn handle_read(
        &self,
        offset: ApicRegOffset,
        width: X86AccessWidth,
    ) -> X86VlapicResult<usize> {
        let mut value: usize = 0;
        match offset {
            ApicRegOffset::ID => {
                // Intel SDM Vol. 3A §10.12.1.2: xAPIC MMIO stores the 8-bit APIC ID in
                // bits 31:24 (`0xfee0_0020`), whereas x2APIC MSR `0x802` exposes the
                // unshifted 32-bit x2APIC ID in bits 31:0.
                value = if self.is_x2apic_enabled() {
                    self.vapic_id as usize
                } else {
                    self.regs().ID.get() as _
                };
            }
            ApicRegOffset::Version => {
                value = self.regs().VERSION.get() as _;
            }
            ApicRegOffset::TPR => {
                value = self.regs().TPR.get() as _;
            }
            ApicRegOffset::PPR => {
                value = self.regs().PPR.get() as _;
            }
            ApicRegOffset::EOI => {
                // value = self.regs().EOI.get() as _;
                warn!("[VLAPIC] read EOI register: {value:#010X}");
            }
            ApicRegOffset::LDR => {
                value = self.regs().LDR.get() as _;
            }
            ApicRegOffset::DFR => {
                value = self.regs().DFR.get() as _;
            }
            ApicRegOffset::SIVR => {
                value = self.regs().SVR.get() as _;
            }
            ApicRegOffset::ISR(index) => {
                value = self.regs().ISR[index.as_usize()].get() as _;
            }
            ApicRegOffset::TMR(index) => {
                value = self.regs().TMR[index.as_usize()].get() as _;
            }
            ApicRegOffset::IRR(index) => {
                value = self.regs().IRR[index.as_usize()].get() as _;
            }
            ApicRegOffset::ESR => {
                value = self.regs().ESR.get() as _;
            }
            ApicRegOffset::ICRLow => {
                value = self.regs().ICR_LO.get() as _;
                if self.is_x2apic_enabled() && width == X86AccessWidth::Qword {
                    let icr_hi = self.regs().ICR_HI.get() as usize;
                    value |= icr_hi << 32;
                    debug!("[VLAPIC] read ICR register: {value:#018X}");
                } else if self.is_x2apic_enabled() ^ (width == X86AccessWidth::Qword) {
                    warn!(
                        "[VLAPIC] Illegal read attempt of ICR register at width {:?} with X2APIC \
                         {}",
                        width,
                        if self.is_x2apic_enabled() {
                            "enabled"
                        } else {
                            "disabled"
                        }
                    );
                    return Err(X86VlapicError::InvalidInput);
                }
            }
            ApicRegOffset::ICRHi => {
                value = self.regs().ICR_HI.get() as _;
            }
            // Local Vector Table registers.
            ApicRegOffset::LvtCMCI => {
                value = self.lvt_last.lvt_cmci.get() as _;
            }
            ApicRegOffset::LvtTimer => {
                value = self.lvt_last.lvt_timer.get() as _;
            }
            ApicRegOffset::LvtThermal => {
                value = self.lvt_last.lvt_thermal.get() as _;
            }
            ApicRegOffset::LvtPmc => {
                value = self.lvt_last.lvt_perf_count.get() as _;
            }
            ApicRegOffset::LvtLint0 => {
                value = self.lvt_last.lvt_lint0.get() as _;
            }
            ApicRegOffset::LvtLint1 => {
                value = self.lvt_last.lvt_lint1.get() as _;
            }
            ApicRegOffset::LvtErr => {
                value = self.lvt_last.lvt_err.get() as _;
            }
            // Timer registers.
            ApicRegOffset::TimerInitCount => {
                match self.timer_mode() {
                    Ok(TimerMode::OneShot) | Ok(TimerMode::Periodic) => {
                        value = self.regs().ICR_TIMER.get() as _;
                    }
                    Ok(TimerMode::TSCDeadline) => {
                        // if TSCDEADLINE mode always return 0
                        value = 0;
                    }
                    _ => {
                        warn!("[VLAPIC] read TimerInitCount register: invalid timer mode");
                    }
                }
                debug!("[VLAPIC] read TimerInitCount register: {value:#010X}");
            }
            ApicRegOffset::TimerCurCount => {
                value = self.virtual_timer.read_ccr() as _;
            }
            ApicRegOffset::TimerDivConf => {
                value = self.regs().DCR_TIMER.get() as _;
            }
            _ => {
                warn!("[VLAPIC] read unknown APIC register: {offset:?}");
            }
        }
        debug!("[VLAPIC] read {offset} register: {value:#010X}");
        Ok(value)
    }

    pub fn handle_write(
        &mut self,
        offset: ApicRegOffset,
        val: usize,
        width: X86AccessWidth,
    ) -> X86VlapicResult {
        let data32 = val as u32;

        match offset {
            ApicRegOffset::ID => {
                // Force APIC ID to be read-only.
                // self.regs().ID.set(val as _);
            }
            ApicRegOffset::TPR => {
                self.regs().TPR.set(data32 & 0xff);
            }
            ApicRegOffset::EOI => {
                let _ = self.process_eoi();
            }
            ApicRegOffset::LDR => {
                self.regs().LDR.set(data32);
                self.write_ldr();
            }
            ApicRegOffset::DFR => {
                self.regs().DFR.set(data32);
                self.write_dfr();
            }
            ApicRegOffset::SIVR => {
                self.regs().SVR.set(data32);
                self.write_svr()?;
            }
            ApicRegOffset::ESR => {
                self.regs().ESR.set(data32);
                self.write_esr();
            }
            ApicRegOffset::ICRLow => {
                if self.is_x2apic_enabled() && width == X86AccessWidth::Qword {
                    debug!("[VLAPIC] write ICR register: {val:#018X} in X2APIC mode");
                    self.regs().ICR_HI.set((val >> 32) as u32);
                } else if self.is_x2apic_enabled() ^ (width == X86AccessWidth::Qword) {
                    warn!(
                        "[VLAPIC] Illegal read attempt of ICR register at width {:?} with X2APIC \
                         {}",
                        width,
                        if self.is_x2apic_enabled() {
                            "enabled"
                        } else {
                            "disabled"
                        }
                    );
                    return Err(X86VlapicError::InvalidInput);
                }
                self.regs().ICR_LO.set(data32);
                self.write_icr()?;
            }
            ApicRegOffset::ICRHi => {
                if self.is_x2apic_enabled() {
                    warn!("[VLAPIC] write ICRHi register: unsupported in x2APIC mode");
                    return Err(X86VlapicError::InvalidInput);
                }
                self.regs()
                    .ICR_HI
                    .set(data32 & INTERRUPT_COMMAND_HIGH::Destination::SET.mask());
            }
            // Local Vector Table registers.
            ApicRegOffset::LvtCMCI => {
                self.regs().LVT_CMCI.set(data32);
                self.write_lvt(offset)?;
            }
            ApicRegOffset::LvtTimer => {
                self.regs().LVT_TIMER.set(data32);
                self.write_lvt(offset)?;
            }
            ApicRegOffset::LvtThermal => {
                self.regs().LVT_THERMAL.set(data32);
                self.write_lvt(offset)?;
            }
            ApicRegOffset::LvtPmc => {
                self.regs().LVT_PMI.set(data32);
                self.write_lvt(offset)?;
            }
            ApicRegOffset::LvtLint0 => {
                self.regs().LVT_LINT0.set(data32);
                self.write_lvt(offset)?;
            }
            ApicRegOffset::LvtLint1 => {
                self.regs().LVT_LINT1.set(data32);
                self.write_lvt(offset)?;
            }
            ApicRegOffset::LvtErr => {
                self.regs().LVT_ERROR.set(data32);
                self.write_lvt(offset)?;
            }
            // Timer registers.
            ApicRegOffset::TimerInitCount => {
                // if TSCDEADLINE mode ignore icr_timer
                if self.timer_mode()? == TimerMode::TSCDeadline {
                    warn!(
                        "[VLAPIC] write TimerInitCount register: ignore icr_timer in TSCDEADLINE \
                         mode"
                    );
                    return Ok(());
                }
                self.regs().ICR_TIMER.set(data32);
                self.write_icrtmr()?;
            }
            ApicRegOffset::TimerDivConf => {
                self.regs().DCR_TIMER.set(data32);
                self.write_dcr()?;
            }
            ApicRegOffset::SelfIPI => {
                if self.is_x2apic_enabled() {
                    self.regs().SELF_IPI.set(data32);
                    self.handle_self_ipi(data32 & 0xff);
                } else {
                    warn!("[VLAPIC] write SelfIPI register: unsupported in xAPIC mode");
                    return Err(X86VlapicError::InvalidInput);
                }
            }
            _ => {
                warn!("[VLAPIC] write unsupported APIC register: {offset:?}");
                return Err(X86VlapicError::InvalidInput);
            }
        }

        debug!("[VLAPIC] write {offset} register: {val:#010X}");

        Ok(())
    }

    /// Process a guest EOI and return the vector that needs an IO APIC EOI broadcast.
    pub fn handle_eoi(&mut self) -> Option<u8> {
        self.process_eoi()
    }
}

#[cfg(test)]
mod interrupt_priority_tests {
    use super::interrupt_priority_above_ppr;

    #[test]
    fn fixed_interrupt_must_have_a_higher_priority_class_than_ppr() {
        assert!(!interrupt_priority_above_ppr(0x5f, 0x50));
        assert!(!interrupt_priority_above_ppr(0x50, 0x5f));
        assert!(!interrupt_priority_above_ppr(0x4f, 0x50));
        assert!(interrupt_priority_above_ppr(0x6f, 0x5f));
        assert!(interrupt_priority_above_ppr(0x50, 0x4f));
    }
}

#[cfg(test)]
mod vlapic_tests {
    extern crate std;

    use self::std::{
        alloc::{Layout, alloc_zeroed, dealloc},
        sync::Mutex,
        vec::Vec,
    };
    use super::*;
    use crate::{
        X86HostVirtAddr, X86InterruptVector, X86TimerCallback, X86VlapicHostOps,
        X86VlapicRuntimeOps, host::X86_PAGE_SIZE_4K,
    };

    static INJECTED_INTERRUPTS: Mutex<Vec<(X86VcpuId, X86InterruptVector)>> =
        Mutex::new(Vec::new());
    static TEST_SERIAL: Mutex<()> = Mutex::new(());

    struct TestHost;

    #[derive(Clone)]
    struct TestRuntime {
        vm_id: X86VmId,
        vcpu_id: X86VcpuId,
    }

    impl TestHost {
        fn reset_injections() {
            INJECTED_INTERRUPTS.lock().unwrap().clear();
        }

        fn injected() -> Vec<(X86VcpuId, X86InterruptVector)> {
            INJECTED_INTERRUPTS.lock().unwrap().clone()
        }
    }

    impl X86VlapicHostOps for TestHost {
        type TimerHandle = usize;
        type Runtime = TestRuntime;

        fn alloc_frame() -> Option<X86HostPhysAddr> {
            let layout = Layout::from_size_align(X86_PAGE_SIZE_4K, X86_PAGE_SIZE_4K).unwrap();
            // SAFETY: one 4-KiB frame; `dealloc_frame` returns it with the
            // same layout.
            let ptr = unsafe { alloc_zeroed(layout) };
            (!ptr.is_null()).then(|| X86HostPhysAddr::from_usize(ptr as usize))
        }

        fn dealloc_frame(paddr: X86HostPhysAddr) {
            let layout = Layout::from_size_align(X86_PAGE_SIZE_4K, X86_PAGE_SIZE_4K).unwrap();
            // SAFETY: the frame came from `alloc_frame` with this layout.
            unsafe { dealloc(paddr.as_usize() as *mut u8, layout) };
        }

        fn phys_to_virt(paddr: X86HostPhysAddr) -> X86HostVirtAddr {
            X86HostVirtAddr::from_usize(paddr.as_usize())
        }

        fn virt_to_phys(vaddr: X86HostVirtAddr) -> X86HostPhysAddr {
            X86HostPhysAddr::from_usize(vaddr.as_usize())
        }

        fn current_time_nanos() -> u64 {
            0
        }

        fn unbound_runtime(vm_id: X86VmId, vcpu_id: X86VcpuId) -> Self::Runtime {
            Self::Runtime { vm_id, vcpu_id }
        }
    }

    impl X86VlapicRuntimeOps for TestRuntime {
        type TimerHandle = usize;

        fn vm_id(&self) -> X86VmId {
            self.vm_id
        }

        fn vcpu_id(&self) -> X86VcpuId {
            self.vcpu_id
        }

        fn vcpu_count(&self) -> usize {
            2
        }

        fn active_vcpu_mask(&self) -> usize {
            0b11
        }

        fn inject_interrupt(
            &self,
            target_vcpu_id: X86VcpuId,
            vector: X86InterruptVector,
        ) -> X86VlapicResult {
            INJECTED_INTERRUPTS
                .lock()
                .unwrap()
                .push((target_vcpu_id, vector));
            Ok(())
        }

        fn inject_pit_irq(&self) -> X86VlapicResult {
            Ok(())
        }

        fn register_timer(
            &self,
            _deadline_nanos: u64,
            _callback: X86TimerCallback,
        ) -> X86VlapicResult<Self::TimerHandle> {
            Err(crate::X86VlapicError::TimerUnavailable)
        }

        unsafe fn register_hard_timer(
            &self,
            deadline_nanos: u64,
            callback: X86TimerCallback,
        ) -> X86VlapicResult<Self::TimerHandle> {
            self.register_timer(deadline_nanos, callback)
        }

        fn wait_timer_progress(&self) {}

        fn cancel_timer(&self, _handle: Self::TimerHandle) -> X86VlapicResult {
            Ok(())
        }

        fn cancel_timer_nowait(&self, handle: Self::TimerHandle) -> X86VlapicResult {
            self.cancel_timer(handle)
        }
    }

    fn new_vlapic(vcpu_id: X86VcpuId) -> VirtualApicRegs<TestHost> {
        let runtime = <TestHost as X86VlapicHostOps>::unbound_runtime(0, vcpu_id);
        VirtualApicRegs::new(runtime, 0, vcpu_id)
    }

    /// Vectors below 32 live in ISR[0]; accepting one must become the
    /// in-service vector, and its EOI must report the vector (level
    /// triggered, EOI broadcast not suppressed) and clear the ISR bit.
    #[test]
    fn accepted_low_vector_updates_isrv_and_completes_eoi() {
        let mut vlapic = new_vlapic(0);

        vlapic.accept_interrupt(0x1f, true);

        assert_eq!(vlapic.isrv, 0x1f);
        assert_eq!(vlapic.regs().ISR[0].get(), 1 << 31);
        assert_eq!(vlapic.process_eoi(), Some(0x1f));
        assert_eq!(vlapic.regs().ISR[0].get(), 0);
        assert_eq!(vlapic.isrv, 0);
    }

    /// An unmasked LVT_ERROR vector must be delivered as an edge interrupt,
    /// with the ESR bits latched for the next ESR read and the reentrancy
    /// guard released afterwards.
    #[test]
    fn set_err_delivers_unmasked_error_vector_and_latches_esr() {
        let _serial = TEST_SERIAL.lock().unwrap();
        TestHost::reset_injections();
        let mut vlapic = new_vlapic(0);
        vlapic.regs().LVT_ERROR.set(0x32);

        vlapic.set_err(ERROR_STATUS::SendIllegalVector::SET);

        let injected = TestHost::injected();
        assert_eq!(injected.as_slice(), &[(0, 0x32)]);
        assert_eq!(vlapic.esr_firing, 0);
        vlapic.write_esr();
        assert_ne!(vlapic.regs().ESR.get(), 0);
    }

    /// A masked LVT_ERROR entry records the pending ESR bits without
    /// injecting the error vector, and still leaves the guard released.
    #[test]
    fn set_err_with_masked_lvt_records_pending_without_injecting() {
        let _serial = TEST_SERIAL.lock().unwrap();
        TestHost::reset_injections();
        let mut vlapic = new_vlapic(0);
        vlapic.regs().LVT_ERROR.set(APIC_LVT_M | 0x32);

        vlapic.set_err(ERROR_STATUS::SendIllegalVector::SET);

        assert!(TestHost::injected().is_empty());
        assert_eq!(vlapic.esr_firing, 0);
        vlapic.write_esr();
        assert_ne!(vlapic.regs().ESR.get(), 0);
    }

    /// LVT_ERROR vectors 16..=31 are deliverable fixed vectors on the local
    /// APIC; the vLAPIC must send them so the injection queue contract
    /// (vectors 16..=255) is exercised below vector 32 as well.
    #[test]
    fn set_err_delivers_error_vector_below_32() {
        let _serial = TEST_SERIAL.lock().unwrap();
        TestHost::reset_injections();
        let mut vlapic = new_vlapic(0);
        vlapic.regs().LVT_ERROR.set(0x1f);

        vlapic.set_err(ERROR_STATUS::SendIllegalVector::SET);

        let injected = TestHost::injected();
        assert_eq!(injected.as_slice(), &[(0, 0x1f)]);
        assert_eq!(vlapic.esr_firing, 0);
    }

    /// x2APIC carries a full 32-bit physical destination; an ID outside the
    /// dmask width must match no vCPU instead of shifting out of bounds.
    #[test]
    fn physical_destination_beyond_dmask_width_matches_no_vcpu() {
        let vlapic = new_vlapic(0);

        let in_range = vlapic
            .calculate_dest_no_shorthand(false, 0, true, false)
            .unwrap();
        let out_of_range = vlapic
            .calculate_dest_no_shorthand(false, u64::BITS, true, false)
            .unwrap();

        assert_eq!(in_range, 1);
        assert_eq!(out_of_range, 0);
    }

    #[test]
    fn x2apic_id_read_returns_unshifted_32bit_apic_id() {
        let _serial = TEST_SERIAL.lock().unwrap();
        let mut vlapic = new_vlapic(1);
        assert_eq!(
            vlapic
                .handle_read(ApicRegOffset::ID, X86AccessWidth::Dword)
                .unwrap(),
            1 << 24
        );

        let base = vlapic.apic_base() | APIC_BASE_X2APIC_ENABLE;
        vlapic.set_apic_base(base).unwrap();
        assert_eq!(
            vlapic
                .handle_read(ApicRegOffset::ID, X86AccessWidth::Qword)
                .unwrap(),
            1
        );
    }
}
