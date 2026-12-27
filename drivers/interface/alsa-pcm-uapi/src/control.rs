// SPDX-License-Identifier: GPL-2.0-or-later WITH Linux-syscall-note
// Adapted from TGOSKits PR #2497 by uranox (f167523e6d).
// ABI source: Linux v6.6 include/uapi/sound/asound.h.
//! LP64 control-device wire layouts. Union payloads remain unvalidated bytes.

use bytemuck::{Pod, Zeroable};

use crate::ioctl::command;

/// Linux `snd_ctl_card_info`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct CardInfo {
    /// Zero-based ALSA card number.
    pub card: i32,
    /// Alignment padding replacing the obsolete card type field; zero in responses.
    pub padding: u32,
    /// NUL-padded, user-selectable card identifier (up to 16 bytes).
    pub id: [u8; 16],
    /// NUL-padded driver name (up to 16 bytes).
    pub driver: [u8; 16],
    /// NUL-padded short sound-card name (up to 32 bytes).
    pub name: [u8; 32],
    /// NUL-padded descriptive sound-card name (up to 80 bytes).
    pub longname: [u8; 80],
    /// Reserved bytes retained for ABI compatibility; zero in responses.
    pub reserved: [u8; 16],
    /// NUL-padded mixer identification (up to 80 bytes).
    pub mixername: [u8; 80],
    /// NUL-padded, space-delimited component list (up to 128 bytes).
    pub components: [u8; 128],
}

/// Linux `snd_ctl_elem_id`; a nonzero numid takes precedence over the name.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct ElemId {
    /// Numeric control identifier; a nonzero value takes precedence over `name`.
    pub numid: u32,
    /// Control interface class (`SNDRV_CTL_ELEM_IFACE_*`).
    pub iface: i32,
    /// Device or client number within `iface`.
    pub device: u32,
    /// Subdevice (substream) number within `device`.
    pub subdevice: u32,
    /// NUL-padded ASCII control name (up to 44 bytes).
    pub name: [u8; 44],
    /// Index distinguishing controls that share `name` and interface fields.
    pub index: u32,
}

/// Linux `snd_ctl_elem_list`. `ids` is a user virtual address.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct ElemList {
    /// Index of the first element ID requested by userspace.
    pub offset: u32,
    /// Number of `ElemId` slots available at `ids`.
    pub space: u32,
    /// Number of element IDs written by the kernel.
    pub used: u32,
    /// Total number of control elements exposed by the card.
    pub count: u32,
    /// User virtual address of the output `ElemId` array; never a kernel pointer.
    pub ids: u64,
    /// Reserved bytes retained for ABI compatibility; zero in responses.
    pub reserved: [u8; 50],
    /// Explicit trailing alignment padding; zero in requests and responses.
    pub padding: [u8; 6],
}

/// Linux `snd_ctl_elem_info`. The payload's interpretation depends on kind.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct ElemInfo {
    /// Control element whose metadata is being queried.
    pub id: ElemId,
    /// Element value type (`SNDRV_CTL_ELEM_TYPE_*`).
    pub kind: i32,
    /// Bitmask of supported operations (`SNDRV_CTL_ELEM_ACCESS_*`).
    pub access: u32,
    /// Number of values represented by the control element.
    pub count: u32,
    /// Process ID that owns the control when ownership applies, otherwise zero.
    pub owner: i32,
    /// Union payload whose interpretation and layout depend on `kind`.
    pub value: [u64; 16],
    /// Reserved bytes retained for ABI compatibility; zero in responses.
    pub reserved: [u8; 64],
}

/// Linux `snd_ctl_elem_value`, retaining storage for the largest union member.
///
/// INTEGER values are signed LP64 longs in `value`. `indirect` is the obsolete
/// C bitfield, not a Rust bool; callers must reject unsupported access modes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct ElemValue {
    /// Control element to read or write.
    pub id: ElemId,
    /// Obsolete indirect-access bitfield word; reject unsupported values.
    pub indirect: u32,
    /// Explicit alignment padding before the union payload; zero in requests.
    pub padding: u32,
    /// Union payload storage; integer values use signed LP64 entries first.
    pub value: [i64; 128],
    /// Reserved bytes retained for ABI compatibility; zero in requests.
    pub reserved: [u8; 128],
}

/// Queries the control protocol version and returns an `i32`.
pub const PVERSION: u32 = command::<i32>(2, b'U', 0x00);
/// Queries static card information and fills [`CardInfo`].
pub const CARD_INFO: u32 = command::<CardInfo>(2, b'U', 0x01);
/// Enumerates control element IDs through [`ElemList`].
pub const ELEM_LIST: u32 = command::<ElemList>(3, b'U', 0x10);
/// Queries metadata for one control element through [`ElemInfo`].
pub const ELEM_INFO: u32 = command::<ElemInfo>(3, b'U', 0x11);
/// Reads one control element's value through [`ElemValue`].
pub const ELEM_READ: u32 = command::<ElemValue>(3, b'U', 0x12);
/// Writes one control element's value through [`ElemValue`].
pub const ELEM_WRITE: u32 = command::<ElemValue>(3, b'U', 0x13);
/// Subscribes (`1`) or unsubscribes (`0`) to control events; `-1` queries the state.
pub const SUBSCRIBE_EVENTS: u32 = command::<i32>(3, b'U', 0x16);
/// Finds the next PCM device number above the supplied `i32`, or returns `-1`.
pub const PCM_NEXT_DEVICE: u32 = command::<i32>(2, b'U', 0x30);
/// Queries PCM stream information through the control device using [`crate::Info`].
pub const PCM_INFO: u32 = command::<crate::Info>(3, b'U', 0x31);
/// Sets the preferred PCM subdevice through an `i32`, or clears it with `-1`.
pub const PCM_PREFER_SUBDEVICE: u32 = command::<i32>(1, b'U', 0x32);

#[cfg(test)]
mod tests {
    use core::mem::offset_of;

    use super::*;

    #[test]
    fn control_wire_layout_matches_linux_lp64() {
        assert_eq!(size_of::<CardInfo>(), 376);
        assert_eq!(size_of::<ElemId>(), 64);
        assert_eq!(size_of::<ElemList>(), 80);
        assert_eq!(offset_of!(ElemList, ids), 16);
        assert_eq!(size_of::<ElemInfo>(), 272);
        assert_eq!(offset_of!(ElemInfo, value), 80);
        assert_eq!(size_of::<ElemValue>(), 1224);
        assert_eq!(offset_of!(ElemValue, value), 72);
        assert_eq!(CARD_INFO, 0x8178_5501);
        assert_eq!(ELEM_LIST, 0xc050_5510);
        assert_eq!(ELEM_INFO, 0xc110_5511);
        assert_eq!(ELEM_READ, 0xc4c8_5512);

        let mut bytes = [0_u8; 1224];
        bytes[..4].copy_from_slice(&7_u32.to_le_bytes());
        bytes[72..80].copy_from_slice(&(-12_i64).to_le_bytes());
        let decoded = bytemuck::pod_read_unaligned::<ElemValue>(&bytes);
        assert_eq!(decoded.id.numid, 7);
        assert_eq!(decoded.value[0], -12);
        assert_eq!(bytemuck::bytes_of(&decoded), &bytes);
    }
}
