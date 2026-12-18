//! Minimal helper crate used by libusb-style integration tests.

#![cfg_attr(target_os = "none", no_std)]
#![cfg(not(target_os = "none"))]

/// Adds two unsigned 64-bit integers and returns their sum.
pub fn add(left: u64, right: u64) -> u64 {
    left + right
}
