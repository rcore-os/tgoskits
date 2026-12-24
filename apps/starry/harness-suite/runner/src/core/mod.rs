//! Engine core: dimension contract, real-effect assertions, orchestration and
//! matrix reporting. Nothing here knows an agent name, tool name or protocol.

pub mod assert;
pub mod dimension;
pub mod gate;
pub mod report;
pub mod runner;

pub use assert::{assert_file_bytes, run_shell};
pub use dimension::{DimCtx, DimResult, Dimension, SessionOutcome, Status};
pub use gate::matrix_gate;
pub use report::print_matrix;
pub use runner::{RunOptions, run_agent, run_dimension};
