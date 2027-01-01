//! ArceOS guest test for AxVisor's VirtIO block backend.

#[cfg(feature = "arceos")]
mod guest;

#[cfg(feature = "arceos")]
pub use guest::run;

#[cfg(not(feature = "arceos"))]
pub fn run() {}
