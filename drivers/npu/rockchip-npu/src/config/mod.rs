//! RKNPU configuration bindings translated from the C `struct rknpu_config`.
//!
//! This module provides a `#[repr(C)]` Rust equivalent suitable for FFI
//! or direct translation of kernel-style configuration data.

/// Supported Rockchip NPU hardware families.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum RknpuType {
    /// RK3588 integrated three-core NPU.
    Rk3588,
}

/// Hardware selection passed when constructing an [`crate::Rknpu`] device.
#[derive(Debug, Clone)]
pub struct RknpuConfig {
    /// NPU family that determines register layout and platform capabilities.
    pub rknpu_type: RknpuType,
}
