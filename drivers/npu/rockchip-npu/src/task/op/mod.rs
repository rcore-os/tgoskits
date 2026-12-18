//! High-level operations and their register-command encoders.

use crate::op::matmul::MatMul;

/// Matrix-multiplication operations and their register-command encoders.
pub mod matmul;

#[allow(unused)]
#[derive(Clone, Copy, Debug)]
#[repr(u8)]
enum Precision {
    Int8    = 0x0,
    Float16 = 0x2,
    Int32   = 0x4,
    Float32 = 0x5,
}

/// High-level NPU operation prepared for submission.
pub enum Operation {
    /// Signed 8-bit matrix multiplication with signed 32-bit output.
    MatMulu8(MatMul<i8, i32>),
}

impl Operation {
    /// Returns the 112 64-bit command words required for this operation.
    pub fn reg_amount(&self) -> u32 {
        112
    }

    /// Writes this operation's register commands into `regcmd`.
    ///
    /// Panics if `regcmd` contains fewer than [`Self::reg_amount`] words.
    pub fn fill_regcmd(&self, regcmd: &mut [u64]) {
        match self {
            Operation::MatMulu8(op) => {
                op.fill_regcmd(regcmd);
            }
        }
    }
}

/// Encoding interface implemented by concrete NPU operations.
pub trait OperationTrait {
    /// Writes the operation's register commands into `regcmd`.
    ///
    /// Implementations require at least 112 command words.
    fn fill_regcmd(&self, regcmd: &mut [u64]);
}
