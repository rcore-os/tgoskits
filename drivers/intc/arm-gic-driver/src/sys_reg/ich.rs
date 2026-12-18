// SPDX-License-Identifier: Apache-2.0 OR MIT
//
// ICH (Interrupt Controller Hypervisor) System registers

use tock_registers::{
    LocalRegisterCopy,
    fields::{Field, FieldValue},
    interfaces::{ReadWriteable, Readable, Writeable},
};

// Active Priority Group 0 寄存器 (EL2)
define_readwrite_register! {
    /// Active Priorities Group 0 Register 0 for EL2 virtual interfaces.
    ICH_AP0R0_EL2 {
        /// Active-priority state for virtual Group 0 priorities in slice 0.
        ACTIVE OFFSET(0) NUMBITS(32) [],
    }
}

define_readwrite_register! {
    /// Active Priorities Group 0 Register 1 for EL2 virtual interfaces.
    ICH_AP0R1_EL2 {
        /// Active-priority state for virtual Group 0 priorities in slice 1.
        ACTIVE OFFSET(0) NUMBITS(32) [],
    }
}

define_readwrite_register! {
    /// Active Priorities Group 0 Register 2 for EL2 virtual interfaces.
    ICH_AP0R2_EL2 {
        /// Active-priority state for virtual Group 0 priorities in slice 2.
        ACTIVE OFFSET(0) NUMBITS(32) [],
    }
}

define_readwrite_register! {
    /// Active Priorities Group 0 Register 3 for EL2 virtual interfaces.
    ICH_AP0R3_EL2 {
        /// Active-priority state for virtual Group 0 priorities in slice 3.
        ACTIVE OFFSET(0) NUMBITS(32) [],
    }
}

// Active Priority Group 1 寄存器 (EL2)
define_readwrite_register! {
    /// Active Priorities Group 1 Register 0 for EL2 virtual interfaces.
    ICH_AP1R0_EL2 {
        /// Non-maskable interrupt active state for virtual Group 1 interrupts.
        NMI OFFSET(63) NUMBITS(1) [],
        /// Active-priority state for virtual Group 1 priorities in slice 0.
        ACTIVE OFFSET(0) NUMBITS(32) [],
    }
}

define_readwrite_register! {
    /// Active Priorities Group 1 Register 1 for EL2 virtual interfaces.
    ICH_AP1R1_EL2 {
        /// Active-priority state for virtual Group 1 priorities in slice 1.
        ACTIVE OFFSET(0) NUMBITS(32) [],
    }
}

define_readwrite_register! {
    /// Active Priorities Group 1 Register 2 for EL2 virtual interfaces.
    ICH_AP1R2_EL2 {
        /// Active-priority state for virtual Group 1 priorities in slice 2.
        ACTIVE OFFSET(0) NUMBITS(32) [],
    }
}

define_readwrite_register! {
    /// Active Priorities Group 1 Register 3 for EL2 virtual interfaces.
    ICH_AP1R3_EL2 {
        /// Active-priority state for virtual Group 1 priorities in slice 3.
        ACTIVE OFFSET(0) NUMBITS(32) [],
    }
}

// Hypervisor Control Register
define_readwrite_register! {
    /// Hypervisor Control Register for the EL2 virtual CPU interface.
    ICH_HCR_EL2 {
        /// Global enable for the virtual CPU interface.
        EN OFFSET(0) NUMBITS(1) [],
        /// Enables underflow maintenance interrupts.
        UIE OFFSET(1) NUMBITS(1) [],
        /// Enables maintenance interrupts for missing list-register entries.
        LRENPIE OFFSET(2) NUMBITS(1) [],
        /// Enables maintenance interrupts when no list register is pending.
        NPIE OFFSET(3) NUMBITS(1) [],
        /// Enables virtual Group 0 enable maintenance interrupts.
        VGRP0EIE OFFSET(4) NUMBITS(1) [],
        /// Enables virtual Group 0 disable maintenance interrupts.
        VGRP0DIE OFFSET(5) NUMBITS(1) [],
        /// Enables virtual Group 1 enable maintenance interrupts.
        VGRP1EIE OFFSET(6) NUMBITS(1) [],
        /// Enables virtual Group 1 disable maintenance interrupts.
        VGRP1DIE OFFSET(7) NUMBITS(1) [],
        /// Controls whether virtual SGI deactivation increments `EOICOUNT`.
        VSGIEOICOUNT OFFSET(8) NUMBITS(1) [],
        /// Traps virtual CPU-interface completion accesses to EL2.
        TC OFFSET(10) NUMBITS(1) [],
        /// Traps all virtual Group 0 CPU-interface accesses to EL2.
        TALL0 OFFSET(11) NUMBITS(1) [],
        /// Traps all virtual Group 1 CPU-interface accesses to EL2.
        TALL1 OFFSET(12) NUMBITS(1) [],
        /// Traps virtual System Error Interrupt accesses to EL2.
        TSEI OFFSET(13) NUMBITS(1) [],
        /// Traps EL1 writes to `ICC_DIR_EL1` when FEAT_GICv3_TDIR is present.
        TDIR OFFSET(14) NUMBITS(1) [],
        /// Directly-injected virtual interrupt mask when `ICH_VTR_EL2.DVIM` is set.
        DVIM OFFSET(15) NUMBITS(1) [],
        /// Count of virtual EOI/DIR completions that deactivated an interrupt.
        EOICOUNT OFFSET(27) NUMBITS(5) [],
    }
}

// VGIC Type Register
define_readonly_register! {
    /// Virtual GIC type register reporting supported virtualization features.
    ICH_VTR_EL2 {
        /// Number of implemented list registers, minus one.
        LISTREGS OFFSET(0) NUMBITS(4) [],
        /// Reports support for trapping `DIR` accesses through `ICH_HCR_EL2.TDIR`.
        TDS OFFSET(19) NUMBITS(1) [],
        /// Reports support for GICv4 nested-virtualization features.
        NV4 OFFSET(20) NUMBITS(1) [],
        /// Reports affinity level 3 support for the virtual CPU interface.
        A3V OFFSET(21) NUMBITS(1) [],
        /// Reports System Error Interrupt signaling support for virtual interrupts.
        SEIS OFFSET(22) NUMBITS(1) [],
        /// Encoded number of virtual interrupt-ID bits, minus one.
        IDBITS OFFSET(23) NUMBITS(4) [],
        /// Number of virtual preemption bits, minus one.
        PREBITS OFFSET(26) NUMBITS(3) [],
        /// Number of virtual priority bits, minus one.
        PRIBITS OFFSET(29) NUMBITS(3) [],
    }
}

// Maintenance Interrupt Status Register
define_readonly_register! {
    /// Maintenance interrupt status register.
    ICH_MISR_EL2 {
        /// Reports an asserted EOI maintenance interrupt.
        EOI OFFSET(0) NUMBITS(1) [],
        /// Reports an asserted underflow maintenance interrupt.
        U OFFSET(1) NUMBITS(1) [],
        /// Reports an asserted list-register entry-not-present maintenance interrupt.
        LRENP OFFSET(2) NUMBITS(1) [],
        /// Reports an asserted no-pending-interrupt maintenance interrupt.
        NP OFFSET(3) NUMBITS(1) [],
        /// Reports an asserted virtual Group 0 enable maintenance interrupt.
        VGRP0E OFFSET(4) NUMBITS(1) [],
        /// Reports an asserted virtual Group 0 disable maintenance interrupt.
        VGRP0D OFFSET(5) NUMBITS(1) [],
        /// Reports an asserted virtual Group 1 enable maintenance interrupt.
        VGRP1E OFFSET(6) NUMBITS(1) [],
        /// Reports an asserted virtual Group 1 disable maintenance interrupt.
        VGRP1D OFFSET(7) NUMBITS(1) [],
    }
}

// End of Interrupt Status Register
define_readonly_register! {
    /// End-of-interrupt status register for list registers.
    ICH_EISR_EL2 {
        /// Bitmap of list registers that report an end-of-interrupt status.
        STATUS OFFSET(0) NUMBITS(16) [],
    }
}

// Empty List Register Status Register
define_readonly_register! {
    /// Empty-list-register status register.
    ICH_ELRSR_EL2 {
        /// Bitmap where each set bit identifies an empty list register.
        STATUS OFFSET(0) NUMBITS(16) [],
    }
}

// Virtual Machine Control Register
define_readwrite_register! {
    /// Virtual Machine Control Register holding the guest's CPU-interface state.
    ICH_VMCR_EL2 {
        /// Virtual Group 0 interrupt enable.
        VENG0 OFFSET(0) NUMBITS(1) [],
        /// Virtual Group 1 interrupt enable.
        VENG1 OFFSET(1) NUMBITS(1) [],
        /// Virtual acknowledge-control setting.
        VACKCTL OFFSET(2) NUMBITS(1) [],
        /// Virtual FIQ enable setting.
        VFIQEN OFFSET(3) NUMBITS(1) [],
        /// Virtual common binary-point selection.
        VCBPR OFFSET(4) NUMBITS(1) [],
        /// Virtual EOI mode selection.
        VEOIM OFFSET(9) NUMBITS(1) [],
        /// Virtual Group 1 binary-point value.
        VBPR1 OFFSET(18) NUMBITS(3) [],
        /// Virtual Group 0 binary-point value.
        VBPR0 OFFSET(21) NUMBITS(3) [],
        /// Virtual priority mask.
        VPMR OFFSET(24) NUMBITS(8) [],
    }
}

crate::documented_bitfields! {
    u64,
    /// Bitfields shared by the hypervisor list registers (`ICH_LR<n>_EL2`).
    pub ICH_LR_EL2 [
        /// Virtual interrupt ID presented to the guest.
        VINTID OFFSET(0) NUMBITS(32) [],
        /// Pending and active state of the virtual interrupt.
        STATE OFFSET(62) NUMBITS(2) [
            /// List register is empty.
            Invalid = 0b00,
            /// Virtual interrupt is pending.
            Pending = 0b01,
            /// Virtual interrupt is active.
            Active = 0b10,
            /// Virtual interrupt is both pending and active.
            PendingAndActive = 0b11
        ],
        /// Set when the virtual interrupt is backed by a physical interrupt.
        HW OFFSET(61) NUMBITS(1) [],
        /// Selects Group 1 when set and Group 0 when clear.
        GROUP OFFSET(60) NUMBITS(1) [],
        /// Set when the virtual interrupt has the non-maskable property.
        NMI OFFSET(59) NUMBITS(1) [],
        /// Eight-bit virtual interrupt priority.
        PRIORITY OFFSET(48) NUMBITS(8) [],
        /// Requests an EOI maintenance interrupt on virtual interrupt deactivation.
        EOI OFFSET(41) NUMBITS(1) [],
        /// Physical INTID associated with a hardware-backed virtual interrupt.
        PINTID OFFSET(32) NUMBITS(16) [],
    ]
}

macro_rules! define_ich_lr_register {
    ($n:stmt)=>{
        paste::paste! {
           #[doc = concat!(
               "Hypervisor list register ",
               stringify!($n),
               " system-register accessors."
           )]
           pub mod [<ich_lr $n _el2>] {
            use super::ICH_LR_EL2;
            use tock_registers::interfaces::*;
            #[cfg(target_arch = "aarch64")]
            use core::arch::asm;

            #[doc = concat!(
                "Zero-sized access handle for `ICH_LR",
                stringify!($n),
                "_EL2`."
            )]
            pub struct Reg;

            impl Readable for Reg {
                type T = u64;
                type R = ICH_LR_EL2::Register;

                #[inline(always)]
                fn get(&self) -> Self::T {
                    #[cfg(target_arch = "aarch64")]
                    {
                        let reg: u64;
                        unsafe { asm!(concat!("mrs {0}, ", stringify!( [<ICH_LR $n _EL2>])), out(reg) reg) }
                        reg
                    }
                    #[cfg(not(target_arch = "aarch64"))]
                    { 0 }
                }
            }

            impl Writeable for Reg {
                type T = u64;
                type R = ICH_LR_EL2::Register;

                #[inline(always)]
                fn set(&self, value: Self::T) {
                    #[cfg(target_arch = "aarch64")]
                    unsafe { asm!(concat!("msr ", stringify!([<ICH_LR $n _EL2>]), ", {0}"), in(reg) value) }
                    #[cfg(not(target_arch = "aarch64"))]
                    let _ = value;
                }
            }

            #[doc = concat!(
                "System-register handle for `ICH_LR",
                stringify!($n),
                "_EL2`."
            )]
            pub const [<ICH_LR $n _EL2>]: Reg = Reg{};
        }
        pub use  [<ich_lr $n _el2>]::[<ICH_LR $n _EL2>];
        }
    };
}

define_ich_lr_register!(0);
define_ich_lr_register!(1);
define_ich_lr_register!(2);
define_ich_lr_register!(3);
define_ich_lr_register!(4);
define_ich_lr_register!(5);
define_ich_lr_register!(6);
define_ich_lr_register!(7);
define_ich_lr_register!(8);
define_ich_lr_register!(9);
define_ich_lr_register!(10);
define_ich_lr_register!(11);
define_ich_lr_register!(12);
define_ich_lr_register!(13);
define_ich_lr_register!(14);
define_ich_lr_register!(15);

macro_rules! ich_lr_el2_case {
    ($n:expr, $body:ident()) => {
        match $n {
            0 => ICH_LR0_EL2.$body(),
            1 => ICH_LR1_EL2.$body(),
            2 => ICH_LR2_EL2.$body(),
            3 => ICH_LR3_EL2.$body(),
            4 => ICH_LR4_EL2.$body(),
            5 => ICH_LR5_EL2.$body(),
            6 => ICH_LR6_EL2.$body(),
            7 => ICH_LR7_EL2.$body(),
            8 => ICH_LR8_EL2.$body(),
            9 => ICH_LR9_EL2.$body(),
            10 => ICH_LR10_EL2.$body(),
            11 => ICH_LR11_EL2.$body(),
            12 => ICH_LR12_EL2.$body(),
            13 => ICH_LR13_EL2.$body(),
            14 => ICH_LR14_EL2.$body(),
            15 => ICH_LR15_EL2.$body(),
            _ => panic!("Invalid ICH_LR_EL2 register number: {}", $n),
        }
    };
    ($n:expr, $body:ident($arg:expr)) => {
        match $n {
            0 => ICH_LR0_EL2.$body($arg),
            1 => ICH_LR1_EL2.$body($arg),
            2 => ICH_LR2_EL2.$body($arg),
            3 => ICH_LR3_EL2.$body($arg),
            4 => ICH_LR4_EL2.$body($arg),
            5 => ICH_LR5_EL2.$body($arg),
            6 => ICH_LR6_EL2.$body($arg),
            7 => ICH_LR7_EL2.$body($arg),
            8 => ICH_LR8_EL2.$body($arg),
            9 => ICH_LR9_EL2.$body($arg),
            10 => ICH_LR10_EL2.$body($arg),
            11 => ICH_LR11_EL2.$body($arg),
            12 => ICH_LR12_EL2.$body($arg),
            13 => ICH_LR13_EL2.$body($arg),
            14 => ICH_LR14_EL2.$body($arg),
            15 => ICH_LR15_EL2.$body($arg),
            _ => panic!("Invalid ICH_LR_EL2 register number: {}", $n),
        }
    };
}

/// Reads hypervisor list register `n` (`0..=15`) into a local register copy.
///
/// # Panics
///
/// Panics when `n` is greater than 15.
pub fn ich_lr_el2_get(n: usize) -> LocalRegisterCopy<u64, ICH_LR_EL2::Register> {
    ich_lr_el2_case!(n, extract())
}

/// Writes `value` directly into hypervisor list register `n` (`0..=15`).
///
/// # Panics
///
/// Panics when `n` is greater than 15.
pub fn ich_lr_el2_set(n: usize, value: LocalRegisterCopy<u64, ICH_LR_EL2::Register>) {
    ich_lr_el2_case!(n, set(value.get()));
}

/// Writes `field` to hypervisor list register `n`, zeroing all other fields.
///
/// # Panics
///
/// Panics when `n` is greater than 15.
pub fn ich_lr_el2_write(n: usize, field: FieldValue<u64, ICH_LR_EL2::Register>) {
    ich_lr_el2_case!(n, write(field));
}

/// Modifies `field` in hypervisor list register `n` while preserving other fields.
///
/// # Panics
///
/// Panics when `n` is greater than 15.
pub fn ich_lr_el2_modify(n: usize, field: FieldValue<u64, ICH_LR_EL2::Register>) {
    ich_lr_el2_case!(n, modify(field));
}

/// Returns whether the bits selected by `field` are set in list register `n`.
///
/// # Panics
///
/// Panics when `n` is greater than 15.
pub fn ich_lr_el2_is_set(n: usize, field: Field<u64, ICH_LR_EL2::Register>) -> bool {
    ich_lr_el2_case!(n, is_set(field))
}
