use alloc::vec::Vec;

use dma_api::{ContiguousArray, DeviceDma, DmaDirection};

use crate::{JobMode, op::Operation};

/// CNA and CORE task descriptor structures and register-command packing.
pub mod cna;
mod def;
/// DPU task descriptor structure and register-command packing.
pub mod dpu;
/// High-level NPU operations and their register-command encoders.
pub mod op;

/// Common settings for one hardware submission.
#[derive(Debug, Clone)]
pub struct SubmitBase {
    /// Mode flags controlling PC mode, waiting, ping-pong, and fences.
    pub flags: JobMode,
    /// Device address of the task-descriptor array, or zero when unused.
    pub task_base_addr: u32,
    /// Index of the NPU core targeted by this submission.
    pub core_idx: usize,
    /// Interrupt bits that signal completion for this submission.
    pub int_mask: u32,
    /// Interrupt bits cleared before the submission starts.
    pub int_clear: u32,
    /// Number of 64-bit register-command words per task.
    pub regcfg_amount: u32,
}

/// Borrow-free snapshot of a [`Submit`] used to program the hardware.
#[derive(Debug, Clone)]
pub struct SubmitRef {
    /// Common submission settings.
    pub base: SubmitBase,
    /// Number of task descriptors in the submission.
    pub task_number: usize,
    /// 32-bit device address of the encoded register-command array.
    pub regcmd_base_addr: u32,
}

/// Prepared batch of NPU operations with DMA-backed register commands.
pub struct Submit {
    /// Common submission settings.
    pub base: SubmitBase,
    /// Contiguous DMA buffer holding `regcfg_amount * tasks.len()` command words.
    pub regcmd_all: ContiguousArray<u64>,
    /// High-level operations encoded into `regcmd_all`.
    pub tasks: Vec<Operation>,
}

impl Submit {
    /// Allocates and encodes register commands for `tasks`.
    ///
    /// The command buffer is page-aligned, zero-initialized, and prepared for
    /// device access.
    ///
    /// # Panics
    ///
    /// Panics when `tasks` is empty, when the DMA allocation fails, or when the
    /// register-command base address does not fit in 32 bits.
    pub fn new(dma: &DeviceDma, tasks: Vec<Operation>) -> Self {
        let base = SubmitBase {
            flags: JobMode::PC | JobMode::BLOCK | JobMode::PINGPONG,
            task_base_addr: 0,
            core_idx: 0,
            int_mask: 0x300, // wait for DPU to finish
            int_clear: 0x1ffff,
            regcfg_amount: tasks[0].reg_amount(),
        };

        let mut regcmd_all = dma
            .contiguous_array_zero_with_align::<u64>(
                base.regcfg_amount as usize * tasks.len(),
                0x1000,
                DmaDirection::Bidirectional,
            )
            .unwrap();

        assert!(
            regcmd_all.dma_addr().as_u64() <= u32::MAX as u64,
            "regcmd base address exceeds u32"
        );

        let amount = base.regcfg_amount as usize;
        for (i, task) in tasks.iter().enumerate() {
            let regcmd =
                unsafe { &mut regcmd_all.as_mut_slice_cpu()[i * amount..(i + 1) * amount] };
            task.fill_regcmd(regcmd);
        }
        regcmd_all.prepare_for_device(0..regcmd_all.bytes_len());

        Self {
            base,
            regcmd_all,
            tasks,
        }
    }

    /// Returns a snapshot of this submission and its DMA command base address.
    pub fn as_ref(&self) -> SubmitRef {
        SubmitRef {
            base: self.base.clone(),
            task_number: self.tasks.len(),
            regcmd_base_addr: self.regcmd_all.dma_addr().as_u64() as _,
        }
    }
}
