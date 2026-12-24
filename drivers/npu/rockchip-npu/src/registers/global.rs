//! Global NPU control register block.

use tock_registers::{register_structs, registers::ReadWrite};

register_structs! {
    /// Global control registers shared by the NPU engines.
    pub GlobalRegs {
        (0x0000 => _reserved0),
        /// 32-bit enable mask; each bit enables the corresponding NPU engine.
        (0x0008 => pub enable_mask: ReadWrite<u32, GLOBAL::Register>),
        (0x000C => @END),
    }
}

tock_registers::register_bitfields! {u32,
    GLOBAL [
        ENABLE_MASK OFFSET(0) NUMBITS(32) []
    ]
}
