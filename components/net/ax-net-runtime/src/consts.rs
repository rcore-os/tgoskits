//! Default per-interface link MTU in bytes.

pub const STANDARD_MTU: usize = 1500;

/// Linux loopback has no Ethernet frame buffer limit.
pub const LOOPBACK_MTU: usize = 64 * 1024;
