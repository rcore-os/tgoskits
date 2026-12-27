use core::hint::spin_loop;

use log::warn;
use tock_registers::{interfaces::*, register_bitfields, register_structs, registers::*};

use crate::{
    IntId, arch,
    define::{SPI_RANGE, Trigger},
    v3::Affinity,
    version::IrqVecReadable,
};

/// Access context for CTLR register operations
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityState {
    /// Access from Secure state in two security states configuration
    Secure,
    /// Access from Non-secure state in two security states configuration
    NonSecure,
    /// Access in single security state configuration
    Single,
}

register_structs! {
    #[allow(non_snake_case)]
    pub DistributorReg {
        /// Distributor Control Register.
        (0x0000 => pub CTLR: ReadWrite<u32, CTLR_BASE::Register>),
        /// Interrupt Controller Type Register.
        (0x0004 => pub TYPER: ReadOnly<u32, TYPER::Register>),
        /// Distributor Implementer Identification Register.
        (0x0008 => pub IIDR: ReadOnly<u32, IIDR::Register>),
        /// Type Modifier Register.
        (0x000c => pub TYPER2: ReadOnly<u32, TYPER2::Register>),
        /// Status Register.
        (0x0010 => pub STATUSR: ReadWrite<u32, STATUSR::Register>),
        (0x0014 => _rsv1: [u32; 11]),
        /// Set SPI Register.
        (0x0040 => pub SETSPI_NSR: WriteOnly<u32, SETSPI_NSR::Register>),
        (0x0044 => _rsv2),
        /// Clear SPI Register.
        (0x0048 => pub CLRSPI_NSR: WriteOnly<u32, CLRSPI_NSR::Register>),
        (0x004c => _rsv3),
        /// Set SPI, Secure Register.
        (0x0050 => pub SETSPI_SR: WriteOnly<u32, SETSPI_SR::Register>),
        (0x0054 => _rsv4),
        /// Clear SPI, Secure Register.
        (0x0058 => pub CLRSPI_SR: WriteOnly<u32, CLRSPI_SR::Register>),
        (0x005c => _rsv5: [u32; 9]),
        /// Interrupt Group Registers.
        (0x0080 => pub IGROUPR: [ReadWrite<u32>; 0x20]),
        /// Interrupt Set-Enable Registers.
        (0x0100 => pub ISENABLER: [ReadWrite<u32>; 0x20]),
        /// Interrupt Clear-Enable Registers.
        (0x0180 => pub ICENABLER: [ReadWrite<u32>; 0x20]),
        /// Interrupt Set-Pending Registers.
        (0x0200 => pub ISPENDR: [ReadWrite<u32>; 0x20]),
        /// Interrupt Clear-Pending Registers.
        (0x0280 => pub ICPENDR: [ReadWrite<u32>; 0x20]),
        /// Interrupt Set-Active Registers.
        (0x0300 => pub ISACTIVER: [ReadWrite<u32>; 0x20]),
        /// Interrupt Clear-Active Registers.
        (0x0380 => pub ICACTIVER: [ReadWrite<u32>; 0x20]),
        /// Interrupt Priority Registers.
        (0x0400 => pub IPRIORITYR: [ReadWrite<u8>; 1024]),
        /// Interrupt Processor Targets Registers (legacy only).
        (0x0800 => pub ITARGETSR: [ReadWrite<u8>; 1024]),
        /// Interrupt Configuration Registers.
        (0x0c00 => pub ICFGR: [ReadWrite<u32>; 0x40]),
        /// Interrupt Group Modifier Registers.
        (0x0d00 => pub IGRPMODR: [ReadWrite<u32>; 0x20]),
        (0x0d80 => _rsv6: [u32; 32]),
        /// Non-secure Access Control Registers.
        (0x0e00 => pub NSACR: [ReadWrite<u32>; 0x40]),
        /// Software Generated Interrupt Register (legacy only).
        (0x0f00 => pub SGIR: WriteOnly<u32, SGIR::Register>),
        (0x0f04 => _rsv7: [u32; 3]),
        /// SGI Clear-Pending Registers (legacy only).
        (0x0f10 => pub CPENDSGIR: [ReadWrite<u32>; 0x4]),
        /// SGI Set-Pending Registers (legacy only).
        (0x0f20 => pub SPENDSGIR: [ReadWrite<u32>; 0x4]),
        (0x0f30 => _rsv8: [u32; 20]),
        /// Non-maskable Interrupt Registers.
        (0x0f80 => pub INMIR: [ReadWrite<u32>; 0x20]),
        (0x1000 => _rsv9: [u32; 5184]),
        /// Interrupt Routing Registers.
        (0x6100 => pub IROUTER: [ReadWrite<u64>; 988]),
        (0x7FE0 => @END),
    }
}

const GICD_IGROUPR: usize = 0x0080;
const GICD_ICENABLER: usize = 0x0180;
const GICD_ICPENDR: usize = 0x0280;
const GICD_ICACTIVER: usize = 0x0380;
const GICD_IPRIORITYR: usize = 0x0400;
const GICD_ICFGR: usize = 0x0c00;

/// Bits of `GICD_IROUTER<n>` that select the target: Aff0..Aff3 and the
/// Interrupt_Routing_Mode bit. Reserved bits are excluded so a read-back still
/// compares equal to the value that was just stored.
const IROUTER_TARGET_MASK: u64 = 0xff | (0xff << 8) | (0xff << 16) | (1u64 << 31) | (0xffu64 << 32);

#[inline(always)]
fn reg32_addr(base: *const DistributorReg, offset: usize, index: usize) -> *mut u32 {
    (base as usize + offset + index * core::mem::size_of::<u32>()) as *mut u32
}

#[inline(always)]
fn reg8_addr(base: *const DistributorReg, offset: usize, index: usize) -> *mut u8 {
    (base as usize + offset + index) as *mut u8
}

#[inline(always)]
fn mmio_write32(addr: *mut u32, value: u32) {
    #[cfg(not(target_arch = "aarch64"))]
    let _ = (addr, value);
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!(
            "str {value:w}, [{addr}]",
            addr = in(reg) addr,
            value = in(reg) value,
            options(nostack, preserves_flags)
        );
    }
}

#[inline(always)]
fn mmio_write8(addr: *mut u8, value: u8) {
    #[cfg(not(target_arch = "aarch64"))]
    let _ = (addr, value);
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!(
            "strb {value:w}, [{addr}]",
            addr = in(reg) addr,
            value = in(reg) value,
            options(nostack, preserves_flags)
        );
    }
}

fn write_reg32_range(base: *const DistributorReg, offset: usize, num_regs: usize, value: u32) {
    for i in 0..num_regs {
        mmio_write32(reg32_addr(base, offset, i), value);
    }
}

#[allow(dead_code)]
impl DistributorReg {
    pub fn get_security_state(&self) -> SecurityState {
        if self.is_single_security_state() || !self.has_security_extensions() {
            SecurityState::Single
        } else {
            // In two security states configuration, use GICD_NSACR access behavior to determine security state
            // According to ARM GIC specification:
            // - When DS == 0 and access is Secure: GICD_NSACR is RW
            // - When DS == 0 and access is Non-secure: GICD_NSACR is RAZ/WI
            self.detect_security_state_via_nsacr()
        }
    }

    /// Check if single security state is configured
    pub fn is_single_security_state(&self) -> bool {
        self.CTLR.is_set(CTLR_BASE::DS)
    }

    /// Detect security state using GICD_NSACR access behavior
    ///
    /// According to ARM GIC specification for GICD_NSACR<n> registers:
    /// - When GICD_CTLR.DS == 0 and access is Secure: RW access
    /// - When GICD_CTLR.DS == 0 and access is Non-secure: RAZ/WI access
    ///
    /// This method attempts to write to GICD_NSACR0 and reads it back.
    /// If the written value persists, we're in Secure state.
    /// If it reads as zero, we're in Non-secure state.
    fn detect_security_state_via_nsacr(&self) -> SecurityState {
        // Only valid in two security states configuration
        if self.is_single_security_state() {
            return SecurityState::Single;
        }

        // Read current value of GICD_NSACR0
        let original_value = self.NSACR[0].get();

        // Test pattern - use bits that are guaranteed to be writable in secure state
        // We use bits for interrupts 32-63 (first register after SGI/PPI range)
        let test_pattern = 0x55555555u32; // Alternating pattern

        // Write test pattern to GICD_NSACR0
        self.NSACR[0].set(test_pattern);

        // Memory barrier to ensure write completes
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);

        // Read back the value
        let read_value = self.NSACR[0].get();

        // Restore original value
        self.NSACR[0].set(original_value);

        // Determine security state based on read-back behavior
        if read_value == test_pattern {
            // Write succeeded and persisted - we're in Secure state
            SecurityState::Secure
        } else if read_value == 0 {
            // Write was ignored (RAZ/WI behavior) - we're in Non-secure state
            SecurityState::NonSecure
        } else {
            // Partial write success indicates some bits are reserved
            // This still suggests we're in Secure state but some bits are read-only
            SecurityState::Secure
        }
    }

    /// Get the maximum number of supported INTIDs
    pub fn max_intid(&self) -> u32 {
        let id_bits = self.TYPER.read(TYPER::IDbits);
        1u32 << (id_bits + 1)
    }

    /// Get the number of interrupt lines (SPIs)
    pub fn max_spi_num(&self) -> u32 {
        let it_lines_number = self.TYPER.read(TYPER::ITLinesNumber);
        (it_lines_number + 1) * 32
    }

    /// Get the number of CPUs supported
    pub fn max_cpu_num(&self) -> u32 {
        let cpu_number = self.TYPER.read(TYPER::CPUNumber);
        cpu_number + 1
    }

    /// Check if Security Extensions are implemented
    pub fn has_security_extensions(&self) -> bool {
        self.TYPER.is_set(TYPER::SecurityExtn)
    }

    /// Disable all interrupts
    pub fn irq_disable_all(&self, max_interrupts: u32) {
        let num_regs = max_interrupts.div_ceil(32) as usize;
        let num_regs = num_regs.min(self.ICENABLER.len());

        write_reg32_range(self, GICD_ICENABLER, num_regs, u32::MAX);
    }

    /// Enable specific interrupt
    pub fn irq_enable(&self, intid: u32) {
        if intid >= 32 {
            // Only SPIs can be controlled via distributor
            let reg_idx = (intid / 32) as usize;
            let bit_idx = intid % 32;
            if reg_idx < self.ISENABLER.len() {
                self.ISENABLER[reg_idx].set(1 << bit_idx);
            }
        }
    }

    /// Disable specific interrupt
    pub fn irq_disable(&self, intid: u32) {
        if intid >= 32 {
            // Only SPIs can be controlled via distributor
            let reg_idx = (intid / 32) as usize;
            let bit_idx = intid % 32;
            if reg_idx < self.ICENABLER.len() {
                self.ICENABLER[reg_idx].set(1 << bit_idx);
            }
        }
    }

    /// Set interrupt as pending
    pub fn set_pending(&self, intid: u32) {
        if intid >= 32 {
            // Only SPIs can be controlled via distributor
            let reg_idx = (intid / 32) as usize;
            let bit_idx = intid % 32;
            if reg_idx < self.ISPENDR.len() {
                self.ISPENDR[reg_idx].set(1 << bit_idx);
            }
        }
    }

    /// Clear pending interrupt
    pub fn clear_pending(&self, intid: u32) {
        if intid >= 32 {
            // Only SPIs can be controlled via distributor
            let reg_idx = (intid / 32) as usize;
            let bit_idx = intid % 32;
            if reg_idx < self.ICPENDR.len() {
                self.ICPENDR[reg_idx].set(1 << bit_idx);
            }
        }
    }

    /// Clear all pending interrupts
    pub fn pending_clear_all(&self, max_interrupts: u32) {
        let num_regs = max_interrupts.div_ceil(32) as usize;
        let num_regs = num_regs.min(self.ICPENDR.len());

        write_reg32_range(self, GICD_ICPENDR, num_regs, u32::MAX);
    }

    /// Clear all active interrupts
    pub fn active_clear_all(&self, max_interrupts: u32) {
        let num_regs = max_interrupts.div_ceil(32) as usize;
        let num_regs = num_regs.min(self.ICACTIVER.len());

        write_reg32_range(self, GICD_ICACTIVER, num_regs, u32::MAX);
    }

    /// Set interrupt priority
    pub fn set_priority(&self, intid: u32, priority: u8) {
        if intid >= 32 && (intid as usize) < self.IPRIORITYR.len() {
            self.IPRIORITYR[intid as usize].set(priority);
        }
    }

    /// Get interrupt priority
    pub fn get_priority(&self, intid: u32) -> u8 {
        if intid >= 32 && (intid as usize) < self.IPRIORITYR.len() {
            self.IPRIORITYR[intid as usize].get()
        } else {
            0
        }
    }

    /// Set default priorities for all interrupts
    pub fn set_default_priorities(&self, max_interrupts: u32) {
        let num_priorities = max_interrupts.min(self.IPRIORITYR.len() as u32);

        // Set default priority (0xA0 - middle priority) for all interrupts
        for i in 32..num_priorities {
            // Skip SGIs and PPIs
            mmio_write8(reg8_addr(self, GICD_IPRIORITYR, i as usize), 0xA0);
        }
    }

    /// Configure interrupt groups - set all interrupts to Group 1 by default
    pub fn groups_all_to_1(&self, max_interrupts: u32) {
        let num_regs = max_interrupts.div_ceil(32) as usize;
        let num_regs = num_regs.min(self.IGROUPR.len());

        write_reg32_range(self, GICD_IGROUPR, num_regs, u32::MAX);
    }

    /// Set interrupt group and modifier
    pub fn set_interrupt_group(&self, intid: u32, group: u32, group_modifier: bool) {
        if intid >= 32 {
            // Only SPIs can be controlled via distributor
            let reg_idx = (intid / 32) as usize;
            let bit_idx = intid % 32;

            if reg_idx < self.IGROUPR.len() {
                let current = self.IGROUPR[reg_idx].get();
                if group != 0 {
                    self.IGROUPR[reg_idx].set(current | (1 << bit_idx));
                } else {
                    self.IGROUPR[reg_idx].set(current & !(1 << bit_idx));
                }
            }

            if reg_idx < self.IGRPMODR.len() {
                let current = self.IGRPMODR[reg_idx].get();
                if group_modifier {
                    self.IGRPMODR[reg_idx].set(current | (1 << bit_idx));
                } else {
                    self.IGRPMODR[reg_idx].set(current & !(1 << bit_idx));
                }
            }
        }
    }

    /// Configure interrupt configuration (edge/level triggered)
    pub fn set_interrupt_config(&self, id: IntId, trigger: Trigger) {
        let int_num = id.to_u32();
        let reg_index = (int_num / 16) as usize;
        let bit_offset = (int_num % 16) * 2 + 1; // Each interrupt uses 2 bits, we use bit 1 for edge/level

        assert!(
            reg_index < self.ICFGR.len(),
            "Invalid interrupt ID for config: {id:?}"
        );

        let current = self.ICFGR[reg_index].get();
        let mask = 1 << bit_offset;

        let new_value = match trigger {
            Trigger::Level => current & !mask, // Clear bit for level-triggered
            Trigger::Edge => current | mask,   // Set bit for edge-triggered
        };

        self.ICFGR[reg_index].set(new_value);
    }

    /// Configure interrupt configuration for all interrupts
    pub fn configure_interrupt_config(&self, max_interrupts: u32) {
        let num_regs = max_interrupts.div_ceil(16) as usize;
        let num_regs = num_regs.min(self.ICFGR.len());

        // Configure all interrupts as level-sensitive (0x0) by default
        write_reg32_range(self, GICD_ICFGR, num_regs, 0);
    }

    /// Set interrupt routing (affinity) using IROUTER registers.
    ///
    /// A write to `GICD_IROUTER<n>` is architecturally UNPREDICTABLE while SPI
    /// `n` is enabled, and RK3588 drops such a write. An enabled SPI is
    /// therefore masked, the distributor write is retired, the route is stored,
    /// and the previous enable bit is restored.
    ///
    /// A route that already selects the requested target returns before that
    /// cycle: the distributor state cannot change, and masking a live source
    /// only adds jitter to its interrupt.
    pub fn set_interrupt_route(
        &self,
        intid: u32,
        aff: Option<Affinity>,
    ) -> Result<(), &'static str> {
        if !SPI_RANGE.contains(&intid) {
            return Err("GICD_IROUTER requires a standard SPI");
        }
        let router_idx = (intid - SPI_RANGE.start) as usize;

        let mut route_value = 0u64;
        match aff {
            Some(Affinity {
                aff0,
                aff1,
                aff2,
                aff3,
            }) => {
                // Set specific affinity routing
                route_value |= aff0 as u64;
                route_value |= (aff1 as u64) << 8;
                route_value |= (aff2 as u64) << 16;
                route_value |= (aff3 as u64) << 32;
                // Ensure Interrupt_Routing_Mode is 0 for specific routing
                route_value &= !(1u64 << 31);
            }
            None => {
                // Set "any participating PE" routing mode
                route_value |= 1u64 << 31;
            }
        }
        // `Some` stores specific affinities with Interrupt_Routing_Mode = 0 and
        // `None` stores the any-participating-PE mode, so the mode bit cannot
        // be confused with a specific affinity whose levels are all zero.
        if self.IROUTER[router_idx].get() & IROUTER_TARGET_MASK == route_value {
            return Ok(());
        }
        let was_enabled = self.ISENABLER.get_irq_bit(intid);
        if was_enabled {
            self.irq_disable(intid);
            // A timed-out RWP still leaves the SPI disabled. Skip the route
            // write rather than store IROUTER while the previous enable may
            // still be retiring, but restore the enable bit: a source the guest
            // already allowed to interrupt must not stay masked forever, and
            // its previous route is still programmed.
            if let Err(error) = self.wait_for_rwp() {
                self.irq_enable(intid);
                warn!(
                    "GICv3 SPI {intid} route update aborted while masking; affinity={aff:?}: \
                     {error}"
                );
                return Err(error);
            }
        } else {
            // A separate mask may still be retiring after ISENABLER has
            // changed. Do not write IROUTER until that transition completes.
            self.wait_for_rwp()?;
        }
        self.IROUTER[router_idx].set(route_value);
        let wait_result = if was_enabled {
            self.wait_for_rwp()
        } else {
            Ok(())
        };
        if was_enabled {
            self.irq_enable(intid);
        }
        if let Err(error) = wait_result {
            warn!("GICv3 SPI {intid} route update did not retire; affinity={aff:?}: {error}");
            return Err(error);
        }
        Ok(())
    }

    /// Get interrupt routing information
    pub fn get_interrupt_route(&self, intid: u32) -> Option<Affinity> {
        if SPI_RANGE.contains(&intid) {
            let router_idx = (intid - 32) as usize;

            if router_idx < self.IROUTER.len() {
                let route_value = self.IROUTER[router_idx].get();
                let aff0 = (route_value & 0xFF) as u8;
                let aff1 = ((route_value >> 8) & 0xFF) as u8;
                let aff2 = ((route_value >> 16) & 0xFF) as u8;
                let aff3 = ((route_value >> 32) & 0xFF) as u8;
                let routing_mode = (route_value & (1u64 << 31)) != 0;

                return if routing_mode {
                    None
                } else {
                    Some(Affinity {
                        aff0,
                        aff1,
                        aff2,
                        aff3,
                    })
                };
            }
        }
        None
    }

    /// Generate message-based SPI (Non-secure)
    pub fn generate_spi_ns(&self, intid: u32) {
        if (32..1020).contains(&intid) {
            self.SETSPI_NSR.write(SETSPI_NSR::INTID.val(intid));
        }
    }

    /// Generate message-based SPI (Secure)
    pub fn generate_spi_s(&self, intid: u32) {
        if (32..1020).contains(&intid) {
            self.SETSPI_SR.write(SETSPI_SR::INTID.val(intid));
        }
    }

    /// Clear message-based SPI (Non-secure)
    pub fn clear_spi_ns(&self, intid: u32) {
        if (32..1020).contains(&intid) {
            self.CLRSPI_NSR.write(CLRSPI_NSR::INTID.val(intid));
        }
    }

    /// Clear message-based SPI (Secure)
    pub fn clear_spi_s(&self, intid: u32) {
        if (32..1020).contains(&intid) {
            self.CLRSPI_SR.write(CLRSPI_SR::INTID.val(intid));
        }
    }

    /// Check if Extended SPI range is supported
    pub fn has_extended_spi(&self) -> bool {
        self.TYPER.is_set(TYPER::ESPI)
    }

    /// Get the Extended SPI range if supported
    pub fn extended_spi_range(&self) -> u32 {
        // This would read TYPER2.ESPI_range field when implemented
        0 // Placeholder return
    }

    /// Check if Message-based SPIs are supported
    pub fn has_message_based_spi(&self) -> bool {
        self.TYPER.read(TYPER::MBIS) != 0
    }

    /// Check if LPIs are supported
    pub fn has_lpis(&self) -> bool {
        self.TYPER.read(TYPER::LPIS) != 0
    }

    /// Check if Direct Virtual LPI injection is supported
    pub fn has_direct_vlpi(&self) -> bool {
        self.TYPER.read(TYPER::DVIS) != 0
    }

    fn set_all_routing_to_current(&self, max_interrupts: u32) {
        let current = Affinity::current();
        for i in SPI_RANGE.start..max_interrupts.min(SPI_RANGE.end) {
            // Set all SPIs to route to current CPU
            if let Err(error) = self.set_interrupt_route(i, Some(current)) {
                warn!("GICv3 failed to route SPI {i} to {current:?}: {error}");
            }
        }
    }

    /// Initialize for two security states configuration (from Secure state)
    /// This handles the case where DS=0 and security extensions are present
    pub fn reset_registers(&self) {
        // Get the maximum number of interrupts
        let max_spis = self.max_spi_num();

        // Clear all pending and active interrupts
        self.pending_clear_all(max_spis);
        self.active_clear_all(max_spis);

        // Disable all interrupts
        self.irq_disable_all(max_spis);

        // Set all interrupts to Group 1 by default
        self.groups_all_to_1(max_spis);

        // Set default priorities
        self.set_default_priorities(max_spis);

        // Configure all interrupts as level-sensitive
        self.configure_interrupt_config(max_spis);

        self.set_all_routing_to_current(max_spis);
    }

    /// Wait for register write pending to clear
    pub fn wait_for_rwp(&self) -> Result<(), &'static str> {
        let mut time_out_count = 10000;
        while self.CTLR.is_set(CTLR_BASE::RWP) {
            spin_loop();
            time_out_count -= 1;
            if time_out_count == 0 {
                return Err("GICv3 Distributor CTLR RWP wait timeout.");
            }
        }
        arch::isb();
        Ok(())
    }
}

register_bitfields! [
    u32,
    /// GICD_CTLR register - unified bitfield covering all security configurations
    pub CTLR_BASE [
        /// Disable Security - single security state when set
        DS OFFSET(6) NUMBITS(1) [
            TwoSecurityStates = 0,
            SingleSecurityState = 1,
        ],
        /// Register Write Pending - read only
        RWP OFFSET(31) NUMBITS(1) [],
    ],
    /// When access is Secure, in a system that supports two Security states
    pub CTLR_S [
        EnableGrp0 OFFSET(0) NUMBITS(1) [],
        EnableGrp1NS OFFSET(1) NUMBITS(1) [],
        EnableGrp1S OFFSET(2) NUMBITS(1) [],
        ARE_S OFFSET(4) NUMBITS(1) [],
        ARE_NS OFFSET(5) NUMBITS(1) [],
        DS OFFSET(6) NUMBITS(1) [],
        E1NWF OFFSET(7) NUMBITS(1) [],
        RWP OFFSET(31) NUMBITS(1) [],
    ],
    /// When access is Non-secure, in a system that supports two Security states
    pub CTLR_NS [
        EnableGrp1 OFFSET(0) NUMBITS(1) [],
        EnableGrp1A OFFSET(1) NUMBITS(1) [],
        ARE_NS OFFSET(4) NUMBITS(1) [],
        RWP OFFSET(31) NUMBITS(1) [],
    ],
    /// When in a system that supports only a single Security state
    pub CTLR_ONE [
        EnableGrp0 OFFSET(0) NUMBITS(1) [],
        EnableGrp1 OFFSET(1) NUMBITS(1) [],
        ARE OFFSET(4) NUMBITS(1) [],
        DS OFFSET(6) NUMBITS(1) [],
        E1NWF OFFSET(7) NUMBITS(1) [],
        nASSGIreq OFFSET(8) NUMBITS(1) [],
        RWP OFFSET(31) NUMBITS(1) [],
    ],

    /// Interrupt Controller Type Register
    pub TYPER [
        /// Number of interrupt lines supported
        ITLinesNumber OFFSET(0) NUMBITS(5) [],
        /// Number of CPU interfaces implemented minus one
        CPUNumber OFFSET(5) NUMBITS(3) [],
        /// Extended SPI range supported
        ESPI OFFSET(8) NUMBITS(1) [],
        /// Non-maskable interrupt property supported
        NMI OFFSET(9) NUMBITS(1) [],
        /// Indicates whether the GIC implements Security Extensions
        SecurityExtn OFFSET(10) NUMBITS(1) [
            SingleSecurity = 0,
            TwoSecurity = 1,
        ],
        /// Number of Lockable Shared Peripheral Interrupts
        LSPI OFFSET(11) NUMBITS(5) [],
        /// Interrupt identifier bits supported
        IDbits OFFSET(19) NUMBITS(5) [],
        /// Affinity 3 supported
        A3V OFFSET(24) NUMBITS(1) [],
        /// No1ofN behavior supported
        No1N OFFSET(25) NUMBITS(1) [],
        /// Common not Private base supported
        CommonLPIAff OFFSET(26) NUMBITS(2) [],
        /// Message based SPIs supported
        MBIS OFFSET(16) NUMBITS(1) [],
        /// Low Power Interrupt supported
        LPIS OFFSET(17) NUMBITS(1) [],
        /// Dirty tracking for Direct LPI Injection supported
        DVIS OFFSET(18) NUMBITS(1) [],
    ],

    /// Type Modifier Register
    pub TYPER2 [
        /// Virtual PE identifier width
        VID OFFSET(0) NUMBITS(5) [],
        /// Virtual LPIs supported
        VIL OFFSET(7) NUMBITS(1) [],
        /// Support for SGIs without an active state
        nASSGIcap OFFSET(8) NUMBITS(1) [],
    ],

    /// Status Register
    pub STATUSR [
        /// Register Write Pending
        RRD OFFSET(0) NUMBITS(1) [],
        /// Write register in progress
        WRD OFFSET(1) NUMBITS(1) [],
        /// Register write request failed
        RWOD OFFSET(2) NUMBITS(1) [],
        /// Wake-up request denied
        WROD OFFSET(3) NUMBITS(1) [],
    ],

    /// Distributor Implementer Identification Register
    pub IIDR [
        /// Implementer identification number
        Implementer OFFSET(0) NUMBITS(12) [],
        /// Revision number
        Revision OFFSET(12) NUMBITS(4) [],
        /// Variant number
        Variant OFFSET(16) NUMBITS(4) [],
        /// Product identification number
        ProductId OFFSET(24) NUMBITS(8) []
    ],

    /// Software Generated Interrupt Register (legacy only)
    pub SGIR [
        /// SGI interrupt ID
        SGIINTID OFFSET(0) NUMBITS(4) [],
        /// Non-secure access (only relevant when Security Extensions are implemented)
        NSATT OFFSET(15) NUMBITS(1) [],
        /// CPU target list
        CPUTargetList OFFSET(16) NUMBITS(8) [],
        /// Target list filter
        TargetListFilter OFFSET(24) NUMBITS(2) [
            /// Forward to CPUs listed in CPUTargetList
            TargetList = 0,
            /// Forward to all CPUs except the requesting CPU
            AllOther = 0b01,
            /// Forward only to the requesting CPU
            Current = 0b10,
        ],
    ],

    /// Set SPI Register
    pub SETSPI_NSR [
        /// Interrupt ID
        INTID OFFSET(0) NUMBITS(13) [],
    ],

    /// Set SPI Register (Secure)
    pub SETSPI_SR [
        /// Interrupt ID
        INTID OFFSET(0) NUMBITS(13) [],
    ],

    /// Clear SPI Register
    pub CLRSPI_NSR [
        /// Interrupt ID
        INTID OFFSET(0) NUMBITS(13) [],
    ],

    /// Clear SPI Register (Secure)
    pub CLRSPI_SR [
        /// Interrupt ID
        INTID OFFSET(0) NUMBITS(13) [],
    ],

    /// Peripheral ID2 Register
    pub PIDR2 [
        /// Architecture revision
        ArchRev OFFSET(4) NUMBITS(4) [],
    ],
];

register_bitfields! [
    u64,
    /// Interrupt Routing Register
    pub IROUTER [
        /// Affinity level 0
        Aff0 OFFSET(0) NUMBITS(8) [],
        /// Affinity level 1
        Aff1 OFFSET(8) NUMBITS(8) [],
        /// Affinity level 2
        Aff2 OFFSET(16) NUMBITS(8) [],
        /// Interrupt Routing Mode
        Interrupt_Routing_Mode OFFSET(31) NUMBITS(1) [
            /// Specific PE routing
            Specific = 0,
            /// Any participating PE
            Any = 1,
        ],
        /// Affinity level 3
        Aff3 OFFSET(32) NUMBITS(8) [],
    ],
];

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    /// `DistributorReg` ends immediately after the last `IROUTER` entry, so
    /// one aligned window backs every register the struct maps.
    const DISTRIBUTOR_WINDOW: usize = 0x8000;

    /// Fake distributor window. `IROUTER` is a 64-bit register, so the backing
    /// store must be 8-byte aligned for the volatile accesses.
    #[repr(align(8))]
    struct FakeDistributor([u8; DISTRIBUTOR_WINDOW]);

    impl FakeDistributor {
        fn new() -> std::boxed::Box<Self> {
            std::boxed::Box::new(Self([0; DISTRIBUTOR_WINDOW]))
        }

        fn regs(&self) -> &DistributorReg {
            // Safety: the window is aligned for `DistributorReg`'s widest
            // register and large enough for every field it maps.
            unsafe { &*(self.0.as_ptr().cast::<DistributorReg>()) }
        }
    }

    /// The first SPI: `IROUTER[0]`, `ISENABLER[1]` and `ICENABLER[1]`.
    const SPI: u32 = 32;
    const SPI_REG: usize = (SPI / 32) as usize;
    const SPI_BIT: u32 = 1 << (SPI % 32);

    fn affinity(aff0: u8) -> Affinity {
        Affinity {
            aff0,
            ..Default::default()
        }
    }

    /// The periodic guest-entry retarget must be free when the distributor
    /// already selects the CPU that is about to enter the guest.
    #[test]
    fn already_routed_spi_is_left_untouched() {
        let distributor = FakeDistributor::new();
        let regs = distributor.regs();
        // Reserved `IROUTER` bits survive a skipped store, so a surviving
        // non-zero bit proves the register was not rewritten.
        const RESERVED: u64 = 1 << 40;
        regs.IROUTER[0].set(affinity(1).aff0 as u64 | RESERVED);
        // The guest owns the enable bit; the driver must not disturb it.
        regs.irq_enable(SPI);

        assert!(regs.set_interrupt_route(SPI, Some(affinity(1))).is_ok());

        assert_eq!(
            regs.ICENABLER[SPI_REG].get(),
            0,
            "a route that is already correct must not mask the SPI"
        );
        assert_eq!(
            regs.IROUTER[0].get(),
            affinity(1).aff0 as u64 | RESERVED,
            "a route that is already correct must not be rewritten"
        );
    }

    /// Any-participating-PE routing shares no affinity bits with a specific
    /// target, so the mode bit has to take part in the comparison.
    #[test]
    fn any_pe_route_is_not_confused_with_a_specific_affinity() {
        let distributor = FakeDistributor::new();
        let regs = distributor.regs();
        // Both ends of the architectural SPI range must support a real
        // single-target round trip, including the final IROUTER slot.
        let last = SPI_RANGE.end - 1;
        regs.set_interrupt_route(last, Some(affinity(3))).unwrap();
        assert_eq!(regs.get_interrupt_route(last), Some(affinity(3)));
        regs.set_interrupt_route(last, None).unwrap();
        assert_eq!(regs.get_interrupt_route(last), None);

        regs.IROUTER[0].set(1u64 << 31);

        assert!(regs.set_interrupt_route(SPI, Some(affinity(0))).is_ok());

        assert_eq!(
            regs.IROUTER[0].get(),
            0,
            "specific routing must replace any-participating-PE mode"
        );

        assert!(regs.set_interrupt_route(SPI, None).is_ok());

        assert_eq!(
            regs.IROUTER[0].get(),
            1u64 << 31,
            "any-participating-PE mode must replace specific routing"
        );
    }

    /// A genuinely different route keeps the mask, retire, store and unmask
    /// sequence, because `IROUTER` is not writable while the SPI is enabled.
    #[test]
    fn different_route_masks_and_rewrites_router() {
        let distributor = FakeDistributor::new();
        let regs = distributor.regs();
        // The framework masked this SPI separately. A clear enable bit
        // alone does not imply that the distributor retired the mask.
        regs.CTLR.write(CTLR_BASE::RWP::SET);
        assert!(regs.set_interrupt_route(SPI, Some(affinity(1))).is_err());
        assert_eq!(regs.IROUTER[0].get(), 0);
        regs.CTLR.set(0);
        regs.IROUTER[0].set(4);
        // The restore stores the enable bit by itself, so a second bit in the
        // same register disappears exactly when that store runs. A fake window
        // cannot model ICENABLER clearing ISENABLER, and that store is what
        // proves the SPI is not left masked.
        const NEIGHBOUR_BIT: u32 = 1 << 1;
        regs.ISENABLER[SPI_REG].set(SPI_BIT | NEIGHBOUR_BIT);

        assert!(regs.set_interrupt_route(SPI, Some(affinity(1))).is_ok());

        assert_eq!(regs.IROUTER[0].get(), 1);
        assert_eq!(
            regs.ICENABLER[SPI_REG].get(),
            SPI_BIT,
            "an enabled SPI is masked before the IROUTER store"
        );
        assert_eq!(
            regs.ISENABLER[SPI_REG].get(),
            SPI_BIT,
            "the SPI is enabled again after the route is stored"
        );
    }
}
