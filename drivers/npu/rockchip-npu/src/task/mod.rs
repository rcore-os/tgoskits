use crate::JobMode;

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

/// Hardware fields for one PC command chunk.
#[derive(Debug, Clone)]
pub struct SubmitRef {
    /// Common submission settings.
    pub base: SubmitBase,
    /// Number of task descriptors in the submission.
    pub task_number: usize,
    /// 32-bit device address of the encoded register-command array.
    pub regcmd_base_addr: u32,
}
