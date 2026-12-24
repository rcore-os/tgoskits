//! CORE compute-engine register definitions.

use tock_registers::{
    register_structs,
    registers::{ReadOnly, ReadWrite},
};

register_structs! {
    /// CORE engine control and output-dimension registers.
    #[allow(non_snake_case)]
    pub CoreRegs {
        /// Read-only scheduler status for the CORE engine.
        (0x0000 => pub s_status: ReadOnly<u32>),
        /// Scheduler pointer into the current command sequence.
        (0x0004 => pub s_pointer: ReadWrite<u32>),
        /// Enables and starts CORE engine execution.
        (0x0008 => pub operation_enable: ReadWrite<u32>),
        /// Controls MAC clock gating within the CORE engine.
        (0x000C => pub mac_gating: ReadWrite<u32>),
        /// Miscellaneous precision and quantization configuration.
        (0x0010 => pub misc_cfg: ReadWrite<u32>),
        /// Packed output width and height (height in the upper half).
        (0x0014 => pub dataout_size0: ReadWrite<u32>),
        /// Output channel count for the CORE result.
        (0x0018 => pub dataout_size1: ReadWrite<u32>),
        /// Clipping and truncation controls for the CORE output.
        (0x001C => pub clip_truncate: ReadWrite<u32>),
        (0x0020 => @END),
    }
}
