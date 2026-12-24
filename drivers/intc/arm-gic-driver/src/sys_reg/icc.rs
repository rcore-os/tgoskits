// SPDX-License-Identifier: Apache-2.0 OR MIT
//
// ICC (Interrupt Controller CPU interface) System registers

// System Register Enable 寄存器
define_readwrite_register! {
    /// System Register Enable register for EL1.
    ///
    /// Controls the EL1 system-register CPU-interface access mode and the legacy
    /// IRQ/FIQ bypass behavior.
    ICC_SRE_EL1 {
        /// Enables EL1 access through the GIC system-register interface.
        SRE OFFSET(0) NUMBITS(1) [],
        /// Disables FIQ bypass when set; clear enables bypass.
        DFB OFFSET(1) NUMBITS(1) [],
        /// Disables IRQ bypass when set; clear enables bypass.
        DIB OFFSET(2) NUMBITS(1) [],
    }
}

define_readwrite_register! {
    /// System Register Enable register for EL2.
    ///
    /// Enables the EL2 system-register interface and controls lower-exception-level
    /// access to the CPU-interface registers.
    ICC_SRE_EL2 {
        /// Enables EL2 access to the ICC and ICH system-register interface.
        SRE OFFSET(0) NUMBITS(1) [],
        /// Disables FIQ bypass when set; clear enables bypass.
        DFB OFFSET(1) NUMBITS(1) [],
        /// Disables IRQ bypass when set; clear enables bypass.
        DIB OFFSET(2) NUMBITS(1) [],
        /// Allows EL1 accesses to `ICC_SRE_EL1` without trapping to EL2.
        ENABLE OFFSET(3) NUMBITS(1) [],
    }
}

define_readwrite_register! {
    /// System Register Enable register for EL3.
    ///
    /// Enables the EL3 system-register interface and controls lower-exception-level
    /// access to the GIC system registers.
    ICC_SRE_EL3 {
        /// Enables EL3 access to the GIC system-register interface.
        SRE OFFSET(0) NUMBITS(1) [],
        /// Disables FIQ bypass when set; clear enables bypass.
        DFB OFFSET(1) NUMBITS(1) [],
        /// Disables IRQ bypass when set; clear enables bypass.
        DIB OFFSET(2) NUMBITS(1) [],
        /// Allows lower exception levels to access the system-register interface.
        ENABLE OFFSET(3) NUMBITS(1) [],
    }
}

// Interrupt Group Enable 寄存器
define_readwrite_register! {
    /// Group 0 interrupt enable register for EL1.
    ICC_IGRPEN0_EL1 {
        /// Enables signaling of Group 0 interrupts to the current PE at EL1.
        ENABLE OFFSET(0) NUMBITS(1) [],
    }
}

define_readwrite_register! {
    /// Group 1 interrupt enable register for EL1.
    ICC_IGRPEN1_EL1 {
        /// Enables signaling of Group 1 interrupts to the current PE at EL1.
        ENABLE OFFSET(0) NUMBITS(1) [],
    }
}

define_readwrite_register! {
    /// Group 0 interrupt enable register for EL2.
    ICC_IGRPEN0_EL2 {
        /// Enables signaling of Group 0 interrupts to the current PE at EL2.
        ENABLE OFFSET(0) NUMBITS(1) [],
    }
}

define_readwrite_register! {
    /// Group 1 interrupt enable register for EL2.
    ICC_IGRPEN1_EL2 {
        /// Enables signaling of Group 1 interrupts to the current PE at EL2.
        ENABLE OFFSET(0) NUMBITS(1) [],
    }
}

define_readwrite_register! {
    /// Group 1 interrupt enable register for EL3.
    ICC_IGRPEN1_EL3 {
        /// Enables signaling of Group 1 interrupts to the current PE at EL3.
        ENABLE OFFSET(0) NUMBITS(1) [],
    }
}

// Control 寄存器
define_readwrite_register! {
    /// CPU-interface control register for EL1.
    ///
    /// Controls priority-drop behavior, common binary-point selection, and reports
    /// implemented CPU-interface capabilities.
    ICC_CTLR_EL1 {
        /// Common Binary Point Register: shares `ICC_BPR0_EL1` with Group 1.
        CBPR OFFSET(0) NUMBITS(1) [],
        /// Enables two-step EOI: `ICC_EOIR1_EL1` drops priority and `ICC_DIR_EL1`
        /// deactivates the interrupt.
        EOIMODE OFFSET(1) NUMBITS(1) [],
        /// Enables the priority mask hint when set.
        PMHE OFFSET(6) NUMBITS(1) [],
        /// Number of implemented priority bits, minus one.
        PRIBITS OFFSET(8) NUMBITS(3) [],
        /// Number of implemented interrupt-ID bits, minus one.
        IDBITS OFFSET(11) NUMBITS(4) [],
        /// Reports support for System Error Interrupt signaling.
        SEIS OFFSET(14) NUMBITS(1) [],
        /// Reports that affinity level 3 is implemented for routing.
        A3V OFFSET(15) NUMBITS(1) [],
        /// Reports support for extended interrupt-range selection.
        RSS OFFSET(18) NUMBITS(1) [],
        /// Selects the extended interrupt-ID range when supported.
        EXTRANGE OFFSET(19) NUMBITS(1) [],
    }
}

define_readwrite_register! {
    /// CPU-interface control register for EL3.
    ICC_CTLR_EL3 {
        /// Common Binary Point Register: shares `ICC_BPR0_EL1` with Group 1.
        CBPR OFFSET(0) NUMBITS(1) [],
        /// Enables two-step EOI: priority drop and deactivation are separate writes.
        EOIMODE OFFSET(1) NUMBITS(1) [],
        /// Enables the priority mask hint when set.
        PMHE OFFSET(6) NUMBITS(1) [],
        /// Number of implemented priority bits, minus one.
        PRIBITS OFFSET(8) NUMBITS(3) [],
        /// Number of implemented interrupt-ID bits, minus one.
        IDBITS OFFSET(11) NUMBITS(4) [],
        /// Reports support for System Error Interrupt signaling.
        SEIS OFFSET(14) NUMBITS(1) [],
        /// Reports that affinity level 3 is implemented for routing.
        A3V OFFSET(15) NUMBITS(1) [],
        /// Disables System Error Interrupt signaling to Non-secure state.
        NDSEIS OFFSET(17) NUMBITS(1) [],
        /// Reports support for extended interrupt-range selection.
        RSS OFFSET(18) NUMBITS(1) [],
        /// Selects the extended interrupt-ID range when supported.
        EXTRANGE OFFSET(19) NUMBITS(1) [],
    }
}

// Interrupt Acknowledge 寄存器
define_readonly_register! {
    /// Interrupt acknowledge register for Group 0 interrupts.
    ICC_IAR0_EL1 {
        /// Highest-priority pending Group 0 INTID, or a special INTID (1020-1023).
        INTID OFFSET(0) NUMBITS(24) [],
    }
}

define_readonly_register! {
    /// Interrupt acknowledge register for Group 1 interrupts.
    ICC_IAR1_EL1 {
        /// Highest-priority pending Group 1 INTID, or a special INTID (1020-1023).
        INTID OFFSET(0) NUMBITS(24) [],
    }
}

// End of Interrupt 寄存器
define_writeonly_register! {
    /// End-of-interrupt register for Group 0 interrupts.
    ICC_EOIR0_EL1 {
        /// Group 0 INTID whose active-priority entry is being removed.
        INTID OFFSET(0) NUMBITS(24) [],
    }
}

define_writeonly_register! {
    /// End-of-interrupt register for Group 1 interrupts.
    ICC_EOIR1_EL1 {
        /// Group 1 INTID whose priority is dropped by this EOI write.
        INTID OFFSET(0) NUMBITS(24) [],
    }
}

// Highest Priority Pending Interrupt 寄存器
define_readonly_register! {
    /// Highest-priority pending interrupt register for Group 0.
    ICC_HPPIR0_EL1 {
        /// Highest-priority pending Group 0 INTID, including special INTIDs.
        INTID OFFSET(0) NUMBITS(24) [],
    }
}

define_readonly_register! {
    /// Highest-priority pending interrupt register for Group 1.
    ICC_HPPIR1_EL1 {
        /// Highest-priority pending Group 1 INTID, including special INTIDs.
        INTID OFFSET(0) NUMBITS(24) [],
    }
}

// Binary Point 寄存器
define_readwrite_register! {
    /// Binary-point register for Group 0 priority preemption.
    ICC_BPR0_EL1 {
        /// Binary point controlling how much of the priority field is preemptable.
        BINARYPOINT OFFSET(0) NUMBITS(3) [],
    }
}

define_readwrite_register! {
    /// Binary-point register for Group 1 priority preemption.
    ICC_BPR1_EL1 {
        /// Binary point controlling how much of the priority field is preemptable.
        BINARYPOINT OFFSET(0) NUMBITS(3) [],
    }
}

// Priority Mask 寄存器
define_readwrite_register! {
    /// Priority mask register for the current CPU interface.
    ICC_PMR_EL1 {
        /// Interrupts with a numerically greater or equal priority are masked.
        PRIORITY OFFSET(0) NUMBITS(8) [],
    }
}

// Running Priority 寄存器
define_readonly_register! {
    /// Running-priority register for the current CPU interface.
    ICC_RPR_EL1 {
        /// Priority of the highest-priority active interrupt, or `0xFF` when idle.
        PRIORITY OFFSET(0) NUMBITS(8) [],
    }
}

// Active Priority Group 0 寄存器
define_readwrite_register! {
    /// Active Priorities Group 0 Register 0.
    ICC_AP0R0_EL1 {
        /// Active-priority state for the Group 0 priorities covered by register 0.
        ACTIVE OFFSET(0) NUMBITS(32) [],
    }
}

define_readwrite_register! {
    /// Active Priorities Group 0 Register 1.
    ICC_AP0R1_EL1 {
        /// Active-priority state for the Group 0 priorities covered by register 1.
        ACTIVE OFFSET(0) NUMBITS(32) [],
    }
}

define_readwrite_register! {
    /// Active Priorities Group 0 Register 2.
    ICC_AP0R2_EL1 {
        /// Active-priority state for the Group 0 priorities covered by register 2.
        ACTIVE OFFSET(0) NUMBITS(32) [],
    }
}

define_readwrite_register! {
    /// Active Priorities Group 0 Register 3.
    ICC_AP0R3_EL1 {
        /// Active-priority state for the Group 0 priorities covered by register 3.
        ACTIVE OFFSET(0) NUMBITS(32) [],
    }
}

// Active Priority Group 1 寄存器
define_readwrite_register! {
    /// Active Priorities Group 1 Register 0.
    ICC_AP1R0_EL1 {
        /// Non-maskable interrupt active state for Group 1.
        NMI OFFSET(63) NUMBITS(1) [],
        /// Active-priority state for the Group 1 priorities covered by register 0.
        ACTIVE OFFSET(0) NUMBITS(32) [],
    }
}

define_readwrite_register! {
    /// Active Priorities Group 1 Register 1.
    ICC_AP1R1_EL1 {
        /// Active-priority state for the Group 1 priorities covered by register 1.
        ACTIVE OFFSET(0) NUMBITS(32) [],
    }
}

define_readwrite_register! {
    /// Active Priorities Group 1 Register 2.
    ICC_AP1R2_EL1 {
        /// Active-priority state for the Group 1 priorities covered by register 2.
        ACTIVE OFFSET(0) NUMBITS(32) [],
    }
}

define_readwrite_register! {
    /// Active Priorities Group 1 Register 3.
    ICC_AP1R3_EL1 {
        /// Active-priority state for the Group 1 priorities covered by register 3.
        ACTIVE OFFSET(0) NUMBITS(32) [],
    }
}

// Deactivate Interrupt 寄存器
define_writeonly_register! {
    /// Deactivate Interrupt register used with two-step EOI.
    ICC_DIR_EL1 {
        /// INTID of the interrupt to deactivate.
        INTID OFFSET(0) NUMBITS(24) [],
    }
}

// Software Generated Interrupt 寄存器
define_writeonly_register! {
    /// Software-generated interrupt register for Group 0 SGIs.
    ICC_SGI0R_EL1 {
        /// Bitmap of target PEs at affinity level 0; bit `n` selects `AFF0 = n`.
        TARGETLIST OFFSET(0) NUMBITS(16) [],
        /// Affinity level 1 of the targeted PEs.
        AFF1 OFFSET(16) NUMBITS(8) [],
        /// SGI number (`0..=15`) to generate.
        INTID OFFSET(24) NUMBITS(4) [],
        /// Affinity level 2 of the targeted PEs.
        AFF2 OFFSET(32) NUMBITS(8) [],
        /// Interrupt Routing Mode: set targets all PEs except the requester.
        IRM OFFSET(40) NUMBITS(1) [],
        /// Range selector extending the targeted PE range when supported.
        RS OFFSET(44) NUMBITS(4) [],
        /// Affinity level 3 of the targeted PEs.
        AFF3 OFFSET(48) NUMBITS(8) [],
    }
}

define_writeonly_register! {
    /// Software-generated interrupt register for Group 1 SGIs.
    ICC_SGI1R_EL1 {
        /// Bitmap of target PEs at affinity level 0; bit `n` selects `AFF0 = n`.
        TARGETLIST OFFSET(0) NUMBITS(16) [],
        /// Affinity level 1 of the targeted PEs.
        AFF1 OFFSET(16) NUMBITS(8) [],
        /// SGI number (`0..=15`) to generate.
        INTID OFFSET(24) NUMBITS(4) [],
        /// Affinity level 2 of the targeted PEs.
        AFF2 OFFSET(32) NUMBITS(8) [],
        /// Interrupt Routing Mode: set targets all PEs except the requester.
        IRM OFFSET(40) NUMBITS(1) [],
        /// Range selector extending the targeted PE range when supported.
        RS OFFSET(44) NUMBITS(4) [],
        /// Affinity level 3 of the targeted PEs.
        AFF3 OFFSET(48) NUMBITS(8) [],
    }
}

define_writeonly_register! {
    /// Alternate Group 1 SGI register used for EL2-originated Group 1 interrupts.
    ICC_ASGI1R_EL1 {
        /// Bitmap of target PEs at affinity level 0; bit `n` selects `AFF0 = n`.
        TARGETLIST OFFSET(0) NUMBITS(16) [],
        /// Affinity level 1 of the targeted PEs.
        AFF1 OFFSET(16) NUMBITS(8) [],
        /// SGI number (`0..=15`) to generate.
        INTID OFFSET(24) NUMBITS(4) [],
        /// Affinity level 2 of the targeted PEs.
        AFF2 OFFSET(32) NUMBITS(8) [],
        /// Interrupt Routing Mode: set targets all PEs except the requester.
        IRM OFFSET(40) NUMBITS(1) [],
        /// Range selector extending the targeted PE range when supported.
        RS OFFSET(44) NUMBITS(4) [],
        /// Affinity level 3 of the targeted PEs.
        AFF3 OFFSET(48) NUMBITS(8) [],
    }
}
