//! UVC isochronous payload header wire format.

use bitflags::bitflags;

bitflags! {
    /// Bit masks for the UVC payload header information byte (`bmHeaderInfo`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct PayloadHeaderFlags: u8 {
        /// End-of-header indicator in `bmHeaderInfo` (bit 7).
        const EOH = 1 << 7;
        /// Device-reported error; consumers should discard the affected frame (bit 6).
        const ERR = 1 << 6;
        /// Marks a still-image payload rather than a video-stream packet (bit 5).
        const STI = 1 << 5;
        /// Reserved bit in `bmHeaderInfo` (bit 4).
        const RES = 1 << 4;
        /// Indicates that source clock reference fields follow the fixed header (bit 3).
        const SCR = 1 << 3;
        /// Indicates that a presentation timestamp follows the fixed header (bit 2).
        const PTS = 1 << 2;
        /// Marks the final payload packet of a video frame (bit 1).
        const EOF = 1 << 1;
        /// Frame identifier toggled by the device between consecutive frames (bit 0).
        const FID = 1 << 0;
    }
}

/// Decoded UVC isochronous payload header.
///
/// Payload bytes immediately follow the header at the offset returned by
/// [`UvcPayloadHeader::parse`].
#[derive(Debug, Clone, Default)]
pub struct UvcPayloadHeader {
    /// Declared header length in bytes (`bHeaderLength`), including optional fields.
    pub length: u8,
    /// Raw payload header information flags (`bmHeaderInfo`).
    pub info: u8,
    /// Frame identifier bit; compliant devices toggle it between frames.
    pub fid: bool,
    /// Set on the final payload packet of a frame.
    pub eof: bool,
    /// Presentation timestamp in 90 kHz units, present when `PTS` was set.
    pub pts: Option<u32>,
    /// Source clock reference `(stc, sof)` in device clock units, when `SCR` was set.
    pub scr: Option<(u32, u16)>,
    /// Set when the device reports a payload error through the `ERR` bit.
    pub has_err: bool,
}

impl UvcPayloadHeader {
    /// Parses a UVC payload header from the start of `buf`.
    ///
    /// Returns the decoded header and the header length in bytes, which is also
    /// the offset of the first payload byte. Returns `None` if `buf` is shorter
    /// than the two-byte prefix, if the declared header length is less than 2 or
    /// exceeds `buf`, or if a selected `PTS` or `SCR` field is truncated.
    pub fn parse(buf: &[u8]) -> Option<(Self, usize)> {
        let header_len = *buf.first()? as usize;
        let info = *buf.get(1)?;
        if header_len < 2 || header_len > buf.len() {
            return None;
        }
        let header = &buf[..header_len];
        let flags = PayloadHeaderFlags::from_bits_truncate(info);
        let mut offset = 2;
        let pts = if flags.contains(PayloadHeaderFlags::PTS) {
            let value = u32::from_le_bytes(header.get(offset..offset + 4)?.try_into().ok()?);
            offset += 4;
            Some(value)
        } else {
            None
        };
        let scr = if flags.contains(PayloadHeaderFlags::SCR) {
            let stc = u32::from_le_bytes(header.get(offset..offset + 4)?.try_into().ok()?);
            let sof = u16::from_le_bytes(header.get(offset + 4..offset + 6)?.try_into().ok()?);
            Some((stc, sof))
        } else {
            None
        };
        Some((
            Self {
                length: header_len as u8,
                info,
                fid: flags.contains(PayloadHeaderFlags::FID),
                eof: flags.contains(PayloadHeaderFlags::EOF),
                pts,
                scr,
                has_err: flags.contains(PayloadHeaderFlags::ERR),
            },
            header_len,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_fields_stay_within_header_length() {
        let bytes = [2, PayloadHeaderFlags::PTS.bits(), 1, 2, 3, 4];
        assert!(UvcPayloadHeader::parse(&bytes).is_none());
        let bytes = [
            12,
            (PayloadHeaderFlags::PTS | PayloadHeaderFlags::SCR).bits(),
            1,
            2,
            3,
            4,
            5,
            6,
            7,
            8,
            9,
            10,
        ];
        let (header, len) = UvcPayloadHeader::parse(&bytes).unwrap();
        assert_eq!(len, 12);
        assert_eq!(header.pts, Some(0x04030201));
        assert_eq!(header.scr, Some((0x08070605, 0x0a09)));
    }
}
