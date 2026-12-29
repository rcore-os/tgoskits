//! SDMA data-movement register definitions.

use tock_registers::{register_structs, registers::ReadWrite};

register_structs! {
    /// Memory-mapped SDMA arbitration and transfer registers.
    #[allow(non_snake_case)]
    pub SdmaRegs {
        /// Maximum outstanding DMA transactions permitted for SDMA.
        (0x0000 => pub cfg_outstanding: ReadWrite<u32>),
        /// Read-channel arbitration weight 0.
        (0x0004 => pub rd_weight0: ReadWrite<u32>),
        /// Write-channel arbitration weight 0.
        (0x0008 => pub wr_weight0: ReadWrite<u32>),
        /// DMA ID-error configuration and reporting.
        (0x000C => pub cfg_id_error: ReadWrite<u32>),
        /// Read-channel arbitration weight 1.
        (0x0010 => pub rd_weight1: ReadWrite<u32>),
        /// DMA FIFO clear control.
        (0x0014 => pub cfg_dma_fifo_clr: ReadWrite<u32>),
        /// DMA arbitration configuration.
        (0x0018 => pub cfg_dma_arb: ReadWrite<u32>),
        /// Read-channel QoS setting for SDMA.
        (0x001C => pub cfg_dma_rd_qos: ReadWrite<u32>),
        /// Read-channel DMA transfer configuration.
        (0x0020 => pub cfg_dma_rd_cfg: ReadWrite<u32>),
        /// Write-channel DMA transfer configuration.
        (0x0024 => pub cfg_dma_wr_cfg: ReadWrite<u32>),
        /// Write-strobe control for SDMA.
        (0x0028 => pub cfg_dma_wstrb: ReadWrite<u32>),
        /// SDMA configuration and status word.
        (0x002C => pub cfg_status: ReadWrite<u32>),
        (0x0030 => @END),
    }
}
