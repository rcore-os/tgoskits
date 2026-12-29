//! Register-level driver and userspace ABI constants for the Kendryte K230 KPU.
//!
//! The crate provides the physical memory map, mmap offsets, ioctl commands, and
//! register operations shared by the K230 KPU device integration.

#![no_std]

use core::{hint::spin_loop, ptr};

/// Physical base address of the K230 KPU control/status MMIO window.
pub const KPU_CFG_PADDR: usize = 0x8040_0000;
/// Size in bytes of the K230 KPU control/status MMIO window.
pub const KPU_CFG_SIZE: usize = 0x800;
/// Physical base address of the KPU L2/argument-table window.
pub const KPU_L2_PADDR: usize = 0x8000_0000;
/// Size in bytes of the KPU L2/argument-table window.
pub const KPU_L2_SIZE: usize = 0x20_0000;
/// Interrupt number assigned to the K230 KPU.
pub const KPU_IRQ: usize = 189;
/// Physical base address of the QEMU smoke-test output buffer.
pub const KPU_FAKE_OUTPUT_PADDR: usize = 0x1009_0000;
/// Size in bytes of the QEMU smoke-test output buffer.
pub const KPU_FAKE_OUTPUT_SIZE: usize = 0x10_0000;
/// Physical base address of the runtime read-only data mirror window.
pub const KPU_RUNTIME_RDATA_PADDR: usize = 0x1000_0000;
/// Size in bytes of the runtime read-only data mirror window.
pub const KPU_RUNTIME_RDATA_SIZE: usize = 0x9_0000;
/// Physical base address of the runtime command-buffer mirror window.
pub const KPU_RUNTIME_COMMAND_PADDR: usize = 0x1019_0000;
/// Size in bytes of the runtime command-buffer mirror window.
pub const KPU_RUNTIME_COMMAND_SIZE: usize = 0x37_0000;
/// Physical base address of the runtime direct-I/O scratch window.
pub const KPU_RUNTIME_DIRECT_IO_PADDR: usize = 0x1050_0000;
/// Size in bytes of the runtime direct-I/O scratch window.
pub const KPU_RUNTIME_DIRECT_IO_SIZE: usize = 0xb0_0000;
/// Physical base address of the runtime MMZ DDR allocation window.
pub const KPU_RUNTIME_DDR_PADDR: usize = 0x3c00_0000;
/// Size in bytes of the runtime MMZ DDR allocation window.
pub const KPU_RUNTIME_DDR_SIZE: usize = 0x400_0000;

/// KPU-visible address of the runtime read-only data payload.
pub const KPU_RUNTIME_RDATA_BASE: usize = 0x1000_0020;
/// Physical address of the runtime GNNE function-command buffer.
pub const KPU_RUNTIME_FUNCTION_COMMAND_PADDR: usize = 0x1032_b020;
/// Physical address of the runtime argument table stored in KPU L2.
pub const KPU_RUNTIME_ARG_TABLE_PADDR: usize = KPU_L2_PADDR;
/// KPU-visible address of the direct-I/O source tensor payload.
pub const KPU_RUNTIME_DIRECT_SOURCE_PADDR: usize = 0x1050_0020;
/// KPU-visible address of the direct-I/O output tensor payload.
pub const KPU_RUNTIME_DIRECT_OUTPUT_PADDR: usize = 0x1050_1020;

/// Byte offset of the command-range start-address register.
pub const COMMAND_START: usize = 0x100;
/// Byte offset of the command-range end-address register.
pub const COMMAND_END: usize = 0x104;
/// Byte offset of the command-range high-address register.
pub const COMMAND_HI: usize = 0x108;
/// Byte offset of the KPU control register.
pub const CONTROL: usize = 0x128;
/// Byte offset of the low 32 bits of the 64-bit status register.
pub const STATUS_LO: usize = 0x130;
/// Byte offset of the high 32 bits of the 64-bit status register.
pub const STATUS_HI: usize = 0x134;

/// Control-register value that clears the KPU completion indication.
pub const CONTROL_CLEAR: u32 = 0x4;
/// Control-register value that starts execution of the programmed command range.
pub const CONTROL_START: u32 = 0x9;
/// Status bits that are set when the KPU has completed the submitted command.
pub const DONE_STATUS: u64 = 0x0000_0004_0000_0004;

/// Ioctl command that copies the 64-bit KPU status word to userspace.
pub const KPU_IOC_GET_STATUS: u32 = 0x4b00;
/// Ioctl command that clears the KPU completion indication.
pub const KPU_IOC_CLEAR: u32 = 0x4b01;
/// Ioctl command that programs a `CommandRange` without starting execution.
pub const KPU_IOC_PROGRAM_COMMAND: u32 = 0x4b02;
/// Ioctl command that starts a previously programmed command range.
pub const KPU_IOC_START: u32 = 0x4b03;
/// Ioctl command that clears, programs, and starts a `CommandRange`.
pub const KPU_IOC_RUN: u32 = 0x4b04;
/// Ioctl command that polls until completion or the supplied poll limit expires.
pub const KPU_IOC_WAIT_DONE: u32 = 0x4b05;
/// Ioctl command that copies `KpuInfo` to userspace.
pub const KPU_IOC_GET_INFO: u32 = 0x4b06;
/// Ioctl command that copies the cumulative IRQ-handler count to userspace.
pub const KPU_IOC_GET_IRQ_COUNT: u32 = 0x4b07;

/// `/dev/kpu` mmap offset for the KPU CFG MMIO window.
pub const KPU_MMAP_CFG_OFFSET: u64 = 0;
/// `/dev/kpu` mmap offset for the KPU L2/argument-table window.
pub const KPU_MMAP_L2_OFFSET: u64 = 0x1000;
/// `/dev/kpu` mmap offset for the QEMU smoke-test output buffer.
pub const KPU_MMAP_FAKE_OUTPUT_OFFSET: u64 = 0x2000;
/// `/dev/kpu` mmap offset for the runtime read-only data mirror.
pub const KPU_MMAP_RUNTIME_RDATA_OFFSET: u64 = 0x3000;
/// `/dev/kpu` mmap offset for the runtime command-buffer mirror.
pub const KPU_MMAP_RUNTIME_COMMAND_OFFSET: u64 = 0x4000;
/// `/dev/kpu` mmap offset for the runtime direct-I/O scratch window.
pub const KPU_MMAP_RUNTIME_DIRECT_IO_OFFSET: u64 = 0x5000;
/// `/dev/kpu` mmap offset for the runtime MMZ DDR allocation window.
pub const KPU_MMAP_RUNTIME_DDR_OFFSET: u64 = 0x6000;

/// Sentinel IRQ value used when the platform has no usable KPU interrupt.
pub const KPU_IRQ_NONE: u32 = u32::MAX;
/// `KpuInfo::flags` bit indicating that device resources came from the FDT.
pub const KPU_INFO_F_FDT: u32 = 0x1;
/// `KpuInfo::flags` bit indicating that completion can wait on the KPU IRQ.
pub const KPU_INFO_F_IRQ_WAIT: u32 = 0x2;
/// `KpuInfo::flags` bit indicating that the fake output window is available.
pub const KPU_INFO_F_FAKE_OUTPUT: u32 = 0x4;
/// `KpuInfo::flags` bit indicating that runtime scratch windows are available.
pub const KPU_INFO_F_RUNTIME_SCRATCH: u32 = 0x8;

/// Errors returned while validating or executing KPU commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// The command range does not fit within one 4 GiB physical-address window.
    #[error("KPU command range crosses a 4 GiB boundary")]
    CommandRangeCrosses4G,
    /// The command range has no bytes because its start is not below its end.
    #[error("KPU command range is empty")]
    CommandRangeEmpty,
    /// The KPU did not report completion within the configured poll limit.
    #[error("KPU command timed out")]
    TimedOut,
}

/// A half-open physical-address range `[start_paddr, end_paddr)` of KPU commands.
///
/// This type is part of the `/dev/kpu` C ABI and must remain `repr(C)`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandRange {
    /// Inclusive physical address of the first command byte.
    pub start_paddr: u64,
    /// Exclusive physical address immediately after the final command byte.
    pub end_paddr: u64,
}

/// Device resources and capabilities reported by the `/dev/kpu` ioctl interface.
///
/// This type is part of the `/dev/kpu` C ABI and must remain `repr(C)`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KpuInfo {
    /// Physical base address of the CFG MMIO register window, in bytes.
    pub cfg_paddr: u64,
    /// Size of the CFG MMIO register window, in bytes.
    pub cfg_size: u64,
    /// Physical base address of the L2/argument-table window, in bytes.
    pub l2_paddr: u64,
    /// Size of the L2/argument-table window, in bytes.
    pub l2_size: u64,
    /// Hardware interrupt number, or [`KPU_IRQ_NONE`] when no IRQ is available.
    pub irq: u32,
    /// Capability bitmask composed of the `KPU_INFO_F_*` constants.
    pub flags: u32,
}

/// Register-level handle for a mapped K230 KPU CFG MMIO window.
#[derive(Debug, Clone, Copy)]
pub struct Kpu {
    base_vaddr: usize,
}

impl Kpu {
    /// # Safety
    ///
    /// `base_vaddr` must point to a valid mapped K230 KPU CFG MMIO window.
    pub const unsafe fn new(base_vaddr: usize) -> Self {
        Self { base_vaddr }
    }

    /// Programs the start, end, and high-address registers for `range`.
    ///
    /// This does not clear completion state or start the KPU. Returns
    /// [`Error::CommandRangeEmpty`] or [`Error::CommandRangeCrosses4G`] when
    /// `range` cannot be encoded in the command registers.
    pub fn program_command(&self, range: CommandRange) -> Result<(), Error> {
        let (start, end, hi) = command_words(range)?;
        self.write_reg(COMMAND_START, start);
        self.write_reg(COMMAND_END, end);
        self.write_reg(COMMAND_HI, hi);
        Ok(())
    }

    /// Clears completion state, programs `range`, and starts KPU execution.
    ///
    /// This returns after starting the KPU without waiting for completion. It
    /// returns the same validation errors as [`Self::program_command`]. Because
    /// completion is cleared first, it remains cleared when validation fails.
    pub fn run_command(&self, range: CommandRange) -> Result<(), Error> {
        self.clear_done();
        self.program_command(range)?;
        self.start();
        Ok(())
    }

    /// Clears the KPU completion indication by writing [`CONTROL_CLEAR`].
    pub fn clear_done(&self) {
        self.write_reg(CONTROL, CONTROL_CLEAR);
    }

    /// Starts execution of the currently programmed command range.
    pub fn start(&self) {
        self.write_reg(CONTROL, CONTROL_START);
    }

    /// Reads the 64-bit KPU status register assembled from low and high words.
    pub fn status(&self) -> u64 {
        let lo = self.read_reg(STATUS_LO) as u64;
        let hi = self.read_reg(STATUS_HI) as u64;
        (hi << 32) | lo
    }

    /// Returns whether all [`DONE_STATUS`] bits are present in the status word.
    pub fn is_done(&self) -> bool {
        self.status() & DONE_STATUS == DONE_STATUS
    }

    /// Polls for completion up to `poll_limit` times with a spin hint between polls.
    ///
    /// Returns `Ok(())` as soon as [`Self::is_done`] is true, or
    /// [`Error::TimedOut`] when the limit is exhausted. A limit of zero never
    /// polls and therefore returns [`Error::TimedOut`].
    pub fn wait_done(&self, poll_limit: usize) -> Result<(), Error> {
        for _ in 0..poll_limit {
            if self.is_done() {
                return Ok(());
            }
            spin_loop();
        }
        Err(Error::TimedOut)
    }

    /// Volatile-reads the 32-bit KPU register at byte `offset`.
    ///
    /// `offset` must be 4-byte aligned and lie within the mapped CFG window.
    pub fn read_reg(&self, offset: usize) -> u32 {
        unsafe { ptr::read_volatile((self.base_vaddr + offset) as *const u32) }
    }

    /// Volatile-writes `value` to the 32-bit KPU register at byte `offset`.
    ///
    /// `offset` must be 4-byte aligned and lie within the mapped CFG window.
    pub fn write_reg(&self, offset: usize, value: u32) {
        unsafe { ptr::write_volatile((self.base_vaddr + offset) as *mut u32, value) }
    }
}

/// Encodes `range` as `(start_low, end_low, high)` command-register words.
///
/// The KPU command registers store one shared high 32-bit word plus separate
/// low words. Returns [`Error::CommandRangeEmpty`] when `start_paddr >=
/// end_paddr`, and [`Error::CommandRangeCrosses4G`] when the endpoints are in
/// different 4 GiB windows.
pub fn command_words(range: CommandRange) -> Result<(u32, u32, u32), Error> {
    if range.start_paddr >= range.end_paddr {
        return Err(Error::CommandRangeEmpty);
    }
    if range.start_paddr >> 32 != range.end_paddr >> 32 {
        return Err(Error::CommandRangeCrosses4G);
    }
    Ok((
        range.start_paddr as u32,
        range.end_paddr as u32,
        (range.start_paddr >> 32) as u32,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_words_accept_same_4g_window() {
        assert_eq!(
            command_words(CommandRange {
                start_paddr: 0x1_0000_1000,
                end_paddr: 0x1_0000_2000,
            }),
            Ok((0x1000, 0x2000, 0x1))
        );
    }

    #[test]
    fn command_words_reject_empty_range() {
        assert_eq!(
            command_words(CommandRange {
                start_paddr: 0x1000,
                end_paddr: 0x1000,
            }),
            Err(Error::CommandRangeEmpty)
        );
    }

    #[test]
    fn command_words_reject_crossing_4g_window() {
        assert_eq!(
            command_words(CommandRange {
                start_paddr: 0xffff_ff00,
                end_paddr: 0x1_0000_0100,
            }),
            Err(Error::CommandRangeCrosses4G)
        );
    }

    #[test]
    fn uapi_layout_and_constants_are_stable() {
        assert_eq!(core::mem::size_of::<CommandRange>(), 16);
        assert_eq!(core::mem::offset_of!(CommandRange, start_paddr), 0);
        assert_eq!(core::mem::offset_of!(CommandRange, end_paddr), 8);

        assert_eq!(KPU_IOC_GET_STATUS, 0x4b00);
        assert_eq!(KPU_IOC_CLEAR, 0x4b01);
        assert_eq!(KPU_IOC_PROGRAM_COMMAND, 0x4b02);
        assert_eq!(KPU_IOC_START, 0x4b03);
        assert_eq!(KPU_IOC_RUN, 0x4b04);
        assert_eq!(KPU_IOC_WAIT_DONE, 0x4b05);
        assert_eq!(KPU_IOC_GET_INFO, 0x4b06);
        assert_eq!(KPU_IOC_GET_IRQ_COUNT, 0x4b07);
        assert_eq!(KPU_MMAP_CFG_OFFSET, 0);
        assert_eq!(KPU_MMAP_L2_OFFSET, 0x1000);
        assert_eq!(KPU_MMAP_FAKE_OUTPUT_OFFSET, 0x2000);
        assert_eq!(KPU_MMAP_RUNTIME_RDATA_OFFSET, 0x3000);
        assert_eq!(KPU_MMAP_RUNTIME_COMMAND_OFFSET, 0x4000);
        assert_eq!(KPU_MMAP_RUNTIME_DIRECT_IO_OFFSET, 0x5000);
        assert_eq!(KPU_MMAP_RUNTIME_DDR_OFFSET, 0x6000);
        assert_eq!(KPU_CFG_PADDR, 0x8040_0000);
        assert_eq!(KPU_L2_PADDR, 0x8000_0000);
        assert_eq!(KPU_FAKE_OUTPUT_PADDR, 0x1009_0000);
        assert_eq!(KPU_RUNTIME_RDATA_PADDR, 0x1000_0000);
        assert_eq!(KPU_RUNTIME_COMMAND_PADDR, 0x1019_0000);
        assert_eq!(KPU_RUNTIME_DIRECT_IO_PADDR, 0x1050_0000);
        assert_eq!(KPU_RUNTIME_DDR_PADDR, 0x3c00_0000);
        assert_eq!(KPU_RUNTIME_RDATA_BASE, 0x1000_0020);
        assert_eq!(KPU_RUNTIME_FUNCTION_COMMAND_PADDR, 0x1032_b020);
        assert_eq!(KPU_RUNTIME_ARG_TABLE_PADDR, 0x8000_0000);
        assert_eq!(KPU_RUNTIME_DIRECT_SOURCE_PADDR, 0x1050_0020);
        assert_eq!(KPU_RUNTIME_DIRECT_OUTPUT_PADDR, 0x1050_1020);
        assert_eq!(KPU_CFG_SIZE, 0x800);
        assert_eq!(KPU_L2_SIZE, 0x20_0000);
        assert_eq!(KPU_FAKE_OUTPUT_SIZE, 0x10_0000);
        assert_eq!(KPU_RUNTIME_RDATA_SIZE, 0x9_0000);
        assert_eq!(KPU_RUNTIME_COMMAND_SIZE, 0x37_0000);
        assert_eq!(KPU_RUNTIME_DIRECT_IO_SIZE, 0xb0_0000);
        assert_eq!(KPU_RUNTIME_DDR_SIZE, 0x400_0000);
        assert_eq!(KPU_IRQ_NONE, u32::MAX);
        assert_eq!(KPU_INFO_F_FDT, 0x1);
        assert_eq!(KPU_INFO_F_IRQ_WAIT, 0x2);
        assert_eq!(KPU_INFO_F_FAKE_OUTPUT, 0x4);
        assert_eq!(KPU_INFO_F_RUNTIME_SCRATCH, 0x8);
        assert_eq!(COMMAND_START, 0x100);
        assert_eq!(COMMAND_END, 0x104);
        assert_eq!(COMMAND_HI, 0x108);
        assert_eq!(CONTROL, 0x128);
        assert_eq!(STATUS_LO, 0x130);
        assert_eq!(STATUS_HI, 0x134);
        assert_eq!(DONE_STATUS, 0x0000_0004_0000_0004);

        assert_eq!(core::mem::size_of::<KpuInfo>(), 40);
        assert_eq!(core::mem::offset_of!(KpuInfo, cfg_paddr), 0);
        assert_eq!(core::mem::offset_of!(KpuInfo, cfg_size), 8);
        assert_eq!(core::mem::offset_of!(KpuInfo, l2_paddr), 16);
        assert_eq!(core::mem::offset_of!(KpuInfo, l2_size), 24);
        assert_eq!(core::mem::offset_of!(KpuInfo, irq), 32);
        assert_eq!(core::mem::offset_of!(KpuInfo, flags), 36);
    }
}
