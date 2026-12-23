// SPDX-License-Identifier: GPL-2.0-or-later WITH Linux-syscall-note
// Adapted from TGOSKits PR #2497 by uranox (f167523e6d).
//! PCM ioctl numbers using the Linux asm-generic encoding.
//!
//! A constant's presence is not an implementation capability advertisement.

use core::mem::size_of;

use crate::{HwParams, Info, Status, SwParams, SyncPtr, XferI};

pub(crate) const fn command<T>(direction: u32, group: u8, number: u8) -> u32 {
    (direction << 30) | ((size_of::<T>() as u32) << 16) | ((group as u32) << 8) | number as u32
}

/// Queries the PCM protocol version and returns an `i32` (`_IOR`).
pub const PVERSION: u32 = command::<i32>(2, b'A', 0x00);
/// Queries PCM stream information and fills [`Info`] (`_IOR`).
pub const INFO: u32 = command::<Info>(2, b'A', 0x01);
/// Enables or disables PCM timestamping with an `i32` mode (`_IOW`).
pub const TSTAMP: u32 = command::<i32>(1, b'A', 0x02);
/// Selects the PCM timestamp source with an `i32` type value (`_IOW`).
pub const TTSTAMP: u32 = command::<i32>(1, b'A', 0x03);
/// Reports the encoded userspace PCM protocol version as an `i32` (`_IOW`).
pub const USER_PVERSION: u32 = command::<u32>(1, b'A', 0x04);
/// Refines hardware constraints in [`HwParams`] without committing them.
pub const HW_REFINE: u32 = command::<HwParams>(3, b'A', 0x10);
/// Validates and commits hardware parameters in [`HwParams`].
pub const HW_PARAMS: u32 = command::<HwParams>(3, b'A', 0x11);
/// Releases configured PCM hardware resources without an argument.
pub const HW_FREE: u32 = command::<()>(0, b'A', 0x12);
/// Validates and updates software parameters in [`SwParams`].
pub const SW_PARAMS: u32 = command::<SwParams>(3, b'A', 0x13);
/// Reads PCM runtime state and counters into [`Status`].
pub const STATUS: u32 = command::<Status>(2, b'A', 0x20);
/// Reads the current playback or capture delay in frames (`i64`).
pub const DELAY: u32 = command::<i64>(2, b'A', 0x21);
/// Synchronizes the hardware pointer and reports stream errors.
pub const HWSYNC: u32 = command::<()>(0, b'A', 0x22);
/// Exchanges hardware status and application controls through [`SyncPtr`].
pub const SYNC_PTR: u32 = command::<SyncPtr>(3, b'A', 0x23);
/// Reads extended runtime status and audio-timestamp data through [`Status`] (`_IOWR`).
pub const STATUS_EXT: u32 = command::<Status>(3, b'A', 0x24);
/// Prepares a configured stream for playback or capture.
pub const PREPARE: u32 = command::<()>(0, b'A', 0x40);
/// Resets stream state and pointers to a clean setup state.
pub const RESET: u32 = command::<()>(0, b'A', 0x41);
/// Starts a prepared PCM stream.
pub const START: u32 = command::<()>(0, b'A', 0x42);
/// Stops the stream immediately and discards queued frames.
pub const DROP: u32 = command::<()>(0, b'A', 0x43);
/// Drains queued playback data and then stops the stream.
pub const DRAIN: u32 = command::<()>(0, b'A', 0x44);
/// Writes interleaved playback frames described by [`XferI`] (`_IOW`).
pub const WRITEI_FRAMES: u32 = command::<XferI>(1, b'A', 0x50);
/// Reads interleaved captured frames into [`XferI`] (`_IOR`).
pub const READI_FRAMES: u32 = command::<XferI>(2, b'A', 0x51);
