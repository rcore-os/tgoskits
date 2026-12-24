// SPDX-License-Identifier: GPL-2.0-or-later WITH Linux-syscall-note
// Adapted from TGOSKits PR #2497 by uranox (f167523e6d).
// ABI source: Linux v6.6 include/uapi/sound/asound.h.
// ALSA UAPI copyright (c) 1994-2003 Jaroslav Kysela and Abramo Bagnara.

//! Wire structures for the Linux 64-bit little-endian ALSA PCM interface.
//!
//! These are unvalidated request/response representations, not driver state.
//! User addresses remain integers; decoding a structure grants no permission
//! to dereference them. All padding is explicit so a zeroed response cannot
//! expose uninitialized Rust padding. This crate does not implement ALSA.

#![no_std]

#[cfg(not(all(target_pointer_width = "64", target_endian = "little")))]
compile_error!("alsa-pcm-uapi currently supports only 64-bit little-endian layouts");

use bytemuck::{Pod, Zeroable};

pub mod control;
pub mod ioctl;

/// Linux `snd_pcm_info`, also used by the control device's PCM_INFO ioctl.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct Info {
    /// PCM device number within the card.
    pub device: u32,
    /// Subdevice number within `device`.
    pub subdevice: u32,
    /// Stream direction (`0` for playback, `1` for capture).
    pub stream: i32,
    /// Card number that owns this PCM device.
    pub card: i32,
    /// NUL-padded, user-selectable device identifier (up to 64 bytes).
    pub id: [u8; 64],
    /// NUL-padded device name (up to 80 bytes).
    pub name: [u8; 80],
    /// NUL-padded subdevice name (up to 32 bytes).
    pub subname: [u8; 32],
    /// PCM device class (`SNDRV_PCM_CLASS_*`).
    pub dev_class: i32,
    /// PCM subdevice subclass (`SNDRV_PCM_SUBCLASS_*`).
    pub dev_subclass: i32,
    /// Total number of subdevices provisioned for this device.
    pub subdevices_count: u32,
    /// Number of subdevices currently available for opening.
    pub subdevices_avail: u32,
    /// Hardware synchronization identifier bytes (`snd_pcm_sync_id`).
    pub sync: [u8; 16],
    /// Reserved bytes retained for ABI compatibility; zero in responses.
    pub reserved: [u8; 64],
}

/// Linux `snd_mask`: bit positions identify protocol values, not Rust enums.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct Mask {
    /// 256-bit mask whose set positions identify supported protocol values.
    pub bits: [u32; 8],
}

/// Linux `snd_interval`, with the C bitfield represented as raw wire bits.
///
/// Bits 0..=3 are openmin, openmax, integer, and empty respectively.
/// Consumers must validate flags and bounds before using this interval.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct Interval {
    /// Lower bound; inclusive unless the open-minimum flag is set.
    pub min: u32,
    /// Upper bound; inclusive unless the open-maximum flag is set.
    pub max: u32,
    /// Raw bitfield: open-min, open-max, integer, and empty in bits 0 through 3.
    pub flags: u32,
}

/// Linux `snd_pcm_hw_params` for parameter refinement and commitment.
///
/// Masks correspond to parameter IDs 0..=2; intervals to IDs 8..=19.
/// In particular, rates are constraints, not a single requested integer.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct HwParams {
    /// `SNDRV_PCM_HW_PARAMS_*` request and result flags.
    pub flags: u32,
    /// Active masks for access, format, and subformat parameters (IDs 0 through 2).
    pub masks: [Mask; 3],
    /// Reserved mask storage; zeroed and ignored by consumers.
    pub reserved_masks: [Mask; 5],
    /// Active intervals for parameter IDs 8 through 19.
    pub intervals: [Interval; 12],
    /// Reserved interval storage; zeroed and ignored by consumers.
    pub reserved_intervals: [Interval; 9],
    /// Bitmask of parameter masks requested for refinement.
    pub rmask: u32,
    /// Bitmask of parameters changed by the kernel during refinement.
    pub cmask: u32,
    /// Kernel-reported setup information flags (`SNDRV_PCM_INFO_*`).
    pub info: u32,
    /// Number of most-significant bits used by the selected sample format.
    pub msbits: u32,
    /// Numerator of the exact selected sample rate; zero if none is fixed.
    pub rate_num: u32,
    /// Denominator paired with `rate_num`; zero when `rate_num` is zero.
    pub rate_den: u32,
    /// Hardware FIFO size in frames.
    pub fifo_size: u64,
    /// Reserved bytes retained for ABI compatibility; zero in responses.
    pub reserved: [u8; 64],
}

/// Linux `snd_pcm_sw_params`; frame-valued fields are not byte counts.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct SwParams {
    /// Timestamp reporting mode (`SNDRV_PCM_TSTAMP_*`).
    pub tstamp_mode: i32,
    /// Period advancement step; must be nonzero, normally one.
    pub period_step: u32,
    /// Legacy minimum sleep ticks; modern devices ignore this field.
    pub sleep_min: u32,
    /// Explicit alignment padding before `avail_min`; zero in requests.
    pub padding: u32,
    /// Minimum available frames required to wake a waiter.
    pub avail_min: u64,
    /// Obsolete transfer alignment in frames; ignored by current implementations.
    pub xfer_align: u64,
    /// Hardware-available frame threshold that automatically starts playback.
    pub start_threshold: u64,
    /// Available-frame threshold that automatically stops or enters XRUN.
    pub stop_threshold: u64,
    /// Distance-to-boundary threshold for silence filling, in frames.
    pub silence_threshold: u64,
    /// Size of the silence-fill block, in frames.
    pub silence_size: u64,
    /// Ring-buffer pointer wrap boundary, in frames.
    pub boundary: u64,
    /// Encoded PCM protocol version governing field interpretation.
    pub proto: u32,
    /// Audio timestamp source (`SNDRV_PCM_AUDIO_TSTAMP_TYPE_*`) for newer protocols.
    pub tstamp_type: u32,
    /// Reserved bytes retained for ABI compatibility; zero in requests.
    pub reserved: [u8; 56],
}

/// Linux `snd_xferi`, shared by interleaved capture and playback commands.
///
/// `result` is a signed frame count/error output. The ioctl return value is
/// separate. `buffer` is a user virtual address, never a DMA address.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct XferI {
    /// Signed transfer result in frames, or a negative error code on failure.
    pub result: i64,
    /// User virtual address of interleaved frame bytes; never a DMA address.
    pub buffer: u64,
    /// Number of complete interleaved frames requested.
    pub frames: u64,
}

/// Native 64-bit Linux time representation, independent of the host libc.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct Timespec {
    /// Whole seconds since the Unix epoch.
    pub seconds: i64,
    /// Nanosecond fraction in the range `0..1_000_000_000`.
    pub nanoseconds: i64,
}

/// Linux `snd_pcm_status` on LP64, including the extended timestamp fields.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct Status {
    /// Current PCM stream state (`SNDRV_PCM_STATE_*`).
    pub state: i32,
    /// Explicit alignment padding before `trigger_tstamp`; zero in responses.
    pub padding: u32,
    /// Timestamp when the stream was last started, stopped, or paused.
    pub trigger_tstamp: Timespec,
    /// Reference timestamp associated with `hw_ptr`.
    pub tstamp: Timespec,
    /// Application ring pointer modulo the software boundary, in frames.
    pub appl_ptr: u64,
    /// Hardware ring pointer modulo the software boundary, in frames.
    pub hw_ptr: u64,
    /// Current stream delay in frames, interpreted according to direction.
    pub delay: i64,
    /// Frames currently available for playback writes or capture reads.
    pub avail: u64,
    /// Largest value of `avail` observed since the previous status query.
    pub avail_max: u64,
    /// Capture overrange detections accumulated since the previous status query.
    pub overrange: u64,
    /// Stream state to restore after suspend (`SNDRV_PCM_STATE_*`).
    pub suspended_state: i32,
    /// Timestamp configuration and validity bits exchanged with userspace.
    pub audio_tstamp_data: u32,
    /// Audio sample-clock, wall-clock, or PHC timestamp for this status sample.
    pub audio_tstamp: Timespec,
    /// Driver-side timestamp paired with `audio_tstamp`.
    pub driver_tstamp: Timespec,
    /// Accuracy of `audio_tstamp` in nanoseconds when indicated as valid.
    pub audio_tstamp_accuracy: u32,
    /// Reserved bytes retained for ABI compatibility; zero in responses.
    pub reserved: [u8; 20],
}

/// Status member of Linux `snd_pcm_sync_ptr`'s 64-byte status union.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct SyncStatus {
    /// Current PCM stream state (`SNDRV_PCM_STATE_*`).
    pub state: i32,
    /// Explicit alignment padding before `hw_ptr`; zero in responses.
    pub padding: u32,
    /// Hardware ring pointer modulo the software boundary, in frames.
    pub hw_ptr: u64,
    /// Timestamp associated with `hw_ptr`.
    pub tstamp: Timespec,
    /// Stream state to restore after suspend (`SNDRV_PCM_STATE_*`).
    pub suspended_state: i32,
    /// Explicit alignment padding before `audio_tstamp`; zero in responses.
    pub padding_after_state: u32,
    /// Audio timestamp associated with `hw_ptr`.
    pub audio_tstamp: Timespec,
    /// Reserved bytes filling the 64-byte status union member; zero.
    pub reserved: [u8; 8],
}

/// Control member of Linux `snd_pcm_sync_ptr`'s 64-byte control union.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct SyncControl {
    /// Application ring pointer modulo the software boundary, in frames.
    pub appl_ptr: u64,
    /// Minimum available frames required to wake a waiter.
    pub avail_min: u64,
    /// Reserved bytes filling the 64-byte control union member; zero.
    pub reserved: [u8; 48],
}

/// Linux `snd_pcm_sync_ptr`, including explicit union tail storage.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct SyncPtr {
    /// Bitmask of `SYNC_HWSYNC`, `SYNC_APPL`, and `SYNC_AVAIL_MIN` directives.
    pub flags: u32,
    /// Explicit alignment padding before the status union member; zero.
    pub padding: u32,
    /// Hardware status snapshot occupying the 64-byte status union.
    pub status: SyncStatus,
    /// Pointer and wakeup controls occupying the 64-byte control union.
    pub control: SyncControl,
}

/// Request hardware pointer synchronization before returning status.
pub const SYNC_HWSYNC: u32 = 1;
/// When set, return the application pointer instead of applying the input.
pub const SYNC_APPL: u32 = 1 << 1;
/// When set, return avail_min instead of applying the input.
pub const SYNC_AVAIL_MIN: u32 = 1 << 2;

#[cfg(test)]
mod tests {
    use core::mem::{align_of, offset_of, size_of};

    use super::*;

    #[test]
    fn parameter_wire_layout_matches_linux_lp64() {
        assert_eq!(size_of::<Info>(), 288);
        assert_eq!(offset_of!(Info, sync), 208);
        assert_eq!(size_of::<Status>(), 152);
        assert_eq!(offset_of!(Status, appl_ptr), 40);
        assert_eq!(offset_of!(Status, audio_tstamp), 96);
        assert_eq!(ioctl::INFO, 0x8120_4101);
        assert_eq!(ioctl::STATUS, 0x8098_4120);
        assert_eq!(ioctl::STATUS_EXT, 0xc098_4124);
        assert_eq!(size_of::<HwParams>(), 608);
        assert_eq!(align_of::<HwParams>(), 8);
        assert_eq!(offset_of!(HwParams, intervals), 260);
        assert_eq!(offset_of!(HwParams, rmask), 512);
        assert_eq!(offset_of!(HwParams, fifo_size), 536);
        assert_eq!(size_of::<SwParams>(), 136);
        assert_eq!(offset_of!(SwParams, avail_min), 16);
        assert_eq!(offset_of!(SwParams, boundary), 64);
        assert_eq!(offset_of!(SwParams, reserved), 80);
        assert_eq!(ioctl::HW_REFINE, 0xc260_4110);
        assert_eq!(ioctl::HW_PARAMS, 0xc260_4111);
        assert_eq!(ioctl::SW_PARAMS, 0xc088_4113);
    }

    #[test]
    fn frame_and_sync_messages_decode_at_linux_offsets() {
        let mut transfer = [0_u8; 24];
        transfer[..8].copy_from_slice(&(-32_i64).to_le_bytes());
        transfer[8..16].copy_from_slice(&0x1234_5678_9000_u64.to_le_bytes());
        transfer[16..].copy_from_slice(&480_u64.to_le_bytes());
        let decoded = bytemuck::pod_read_unaligned::<XferI>(&transfer);
        assert_eq!(decoded.result, -32);
        assert_eq!(decoded.buffer, 0x1234_5678_9000);
        assert_eq!(decoded.frames, 480);
        assert_eq!(ioctl::READI_FRAMES, 0x8018_4151);
        assert_eq!(ioctl::WRITEI_FRAMES, 0x4018_4150);

        let mut sync = [0_u8; 136];
        sync[..4].copy_from_slice(&(SYNC_APPL | SYNC_AVAIL_MIN).to_le_bytes());
        sync[8..12].copy_from_slice(&3_i32.to_le_bytes());
        sync[16..24].copy_from_slice(&960_u64.to_le_bytes());
        sync[72..80].copy_from_slice(&480_u64.to_le_bytes());
        sync[80..88].copy_from_slice(&160_u64.to_le_bytes());
        let decoded = bytemuck::pod_read_unaligned::<SyncPtr>(&sync);
        assert_eq!(decoded.status.state, 3);
        assert_eq!(decoded.status.hw_ptr, 960);
        assert_eq!(decoded.control.appl_ptr, 480);
        assert_eq!(decoded.control.avail_min, 160);
        assert_eq!(bytemuck::bytes_of(&decoded), &sync);
        assert_eq!(ioctl::SYNC_PTR, 0xc088_4123);
    }
}
