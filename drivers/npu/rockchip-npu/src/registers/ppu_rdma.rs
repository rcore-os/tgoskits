//! PPU read-DMA register definitions.

use tock_registers::{
    register_structs,
    registers::{ReadOnly, ReadWrite},
};

register_structs! {
    /// Memory-mapped read-DMA registers used by the PPU.
    #[allow(non_snake_case)]
    pub PpuRdmaRegs {
        /// Read-only PPU read-DMA scheduler status.
        (0x0000 => pub s_status: ReadOnly<u32>),
        /// Scheduler pointer into the PPU read-DMA command sequence.
        (0x0004 => pub s_pointer: ReadWrite<u32>),
        /// Enables PPU read-DMA execution.
        (0x0008 => pub operation_enable: ReadWrite<u32>),
        /// Width of the source data cube read for PPU.
        (0x000C => pub cube_in_width: ReadWrite<u32>),
        /// Height of the source data cube read for PPU.
        (0x0010 => pub cube_in_height: ReadWrite<u32>),
        /// Channel count of the source data cube read for PPU.
        (0x0014 => pub cube_in_channel: ReadWrite<u32>),
        /// Device DMA base address of the PPU source surface.
        (0x0018 => pub src_base_addr: ReadWrite<u32>),
        /// Source line stride for PPU read DMA.
        (0x001C => pub src_line_stride: ReadWrite<u32>),
        /// Source surface stride for PPU read DMA.
        (0x0020 => pub src_surf_stride: ReadWrite<u32>),
        /// Data format used by the PPU read-DMA transfer.
        (0x0024 => pub data_format: ReadWrite<u32>),
        /// Maximum outstanding read-transaction setting.
        (0x0028 => pub outstanding_cfg: ReadWrite<u32>),
        /// Read-channel arbitration weight 0.
        (0x002C => pub rd_weight0: ReadWrite<u32>),
        /// Write-channel arbitration weight 0.
        (0x0030 => pub wr_weight0: ReadWrite<u32>),
        /// DMA ID-error configuration and reporting.
        (0x0034 => pub cfg_id_error: ReadWrite<u32>),
        /// Read-channel arbitration weight 1.
        (0x0038 => pub rd_weight1: ReadWrite<u32>),
        /// DMA FIFO clear control.
        (0x003C => pub cfg_dma_fifo_clr: ReadWrite<u32>),
        /// DMA arbitration configuration.
        (0x0040 => pub cfg_dma_arb: ReadWrite<u32>),
        /// Read-channel QoS setting for PPU DMA.
        (0x0044 => pub cfg_dma_rd_qos: ReadWrite<u32>),
        /// Read-channel DMA transfer configuration.
        (0x0048 => pub cfg_dma_rd_cfg: ReadWrite<u32>),
        /// Write-channel DMA transfer configuration.
        (0x004C => pub cfg_dma_wr_cfg: ReadWrite<u32>),
        /// Write-strobe control for PPU DMA.
        (0x0050 => pub cfg_dma_wstrb: ReadWrite<u32>),
        /// PPU DMA configuration and status word.
        (0x0054 => pub cfg_status: ReadWrite<u32>),
        (0x0058 => @END),
    }
}
