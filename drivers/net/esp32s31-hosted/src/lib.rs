//! ESP32-S31 ESP-Hosted shared-memory Wi-Fi host driver.
//!
//! The firmware on hart 0 owns the radios and the 802.11 MAC; this crate
//! implements the host transport, scan/auth/association sequencing, WPA2-PSK
//! 4-way handshake, and the RDIF network device consumed by `ax-net`.

#![no_std]

extern crate alloc;

mod device;
mod protocol;
mod shm;
mod spin;
mod state;

pub use device::{Core, DRIVER_NAME, EspHostedDevice, EspHostedOptions};
pub use state::EspError;
