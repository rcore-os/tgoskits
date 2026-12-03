//! VirtIO-Sound control, information, and transfer wire formats.

use alloc::{boxed::Box, vec::Vec};

use rdif_audio::{Config, Direction, Error, Format, StreamId, StreamInfo};

use crate::group_for;

pub(crate) const MAX_STREAMS: usize = 4;
pub(crate) const PERIODS: usize = 4;
pub(crate) const PERIOD_FRAMES: usize = 512;
pub(crate) const FRAME_BYTES: usize = 4;
pub(crate) const PERIOD_BYTES: usize = PERIOD_FRAMES * FRAME_BYTES;
const S16: u8 = 5;
const RATE_48000: u8 = 7;
pub(crate) const CONFIG: Config = Config {
    format: Format::S16Le,
    rate_hz: 48_000,
    channels: 2,
    period_frames: PERIOD_FRAMES as u32,
    periods: PERIODS as u16,
};

pub(crate) const RESPONSE_OFFSET: usize = 32;
pub(crate) const RESPONSE_HEADER: usize = 4;
pub(crate) const INFO_BYTES: usize = 32;
pub(crate) const PCM_OFFSET: usize = 4;
pub(crate) const PCM_STATUS: usize = 8;
pub(crate) const EVENT_BYTES: usize = 8;
const PCM_INFO: u32 = 0x0100;

#[derive(Clone, Copy, Eq, PartialEq)]
#[repr(u32)]
pub(crate) enum Command {
    SetParams = 0x0101,
    Prepare   = 0x0102,
    Release   = 0x0103,
    Start     = 0x0104,
    Stop      = 0x0105,
}

pub(crate) fn query(count: usize) -> [u8; 16] {
    let mut command = [0; 16];
    put_u32(&mut command, 0, PCM_INFO);
    put_u32(&mut command, 8, count as u32);
    put_u32(&mut command, 12, INFO_BYTES as u32);
    command
}

impl Command {
    pub(crate) fn encode(self, stream: StreamId, buffer: &mut [u8; 24]) -> &[u8] {
        put_u32(buffer, 0, self as u32);
        put_u32(buffer, 4, u32::from(stream.0));
        if self == Self::SetParams {
            put_u32(buffer, 8, (PERIOD_BYTES * PERIODS) as u32);
            put_u32(buffer, 12, PERIOD_BYTES as u32);
            buffer[20..23].copy_from_slice(&[CONFIG.channels as u8, S16, RATE_48000]);
            buffer
        } else {
            &buffer[..8]
        }
    }
}

pub(crate) fn streams(bytes: &[u8]) -> Result<Box<[StreamInfo]>, Error> {
    let mut supported = Vec::new();
    let (entries, remainder) = bytes.as_chunks::<INFO_BYTES>();
    if !remainder.is_empty() {
        return Err(Error::Device);
    }
    for (id, entry) in entries.iter().enumerate() {
        let direction = match entry[24] {
            0 => Direction::Playback,
            1 => Direction::Capture,
            _ => return Err(Error::Device),
        };
        let formats = u64::from_le_bytes(entry[8..16].try_into().map_err(|_| Error::Device)?);
        let rates = u64::from_le_bytes(entry[16..24].try_into().map_err(|_| Error::Device)?);
        if formats & (1 << S16) == 0
            || rates & (1 << RATE_48000) == 0
            || !(1..=2).contains(&entry[25])
            || entry[26] < 2
        {
            continue;
        }
        supported.push(StreamInfo {
            id: StreamId(id as u16),
            direction,
            group: group_for(direction),
            configs: Box::new([CONFIG]),
        });
    }
    if supported.is_empty() {
        return Err(Error::Unsupported);
    }
    Ok(supported.into_boxed_slice())
}

pub(crate) fn status(bytes: [u8; 4]) -> Result<(), Error> {
    match u32::from_le_bytes(bytes) {
        0x8000 => Ok(()),
        0x8001 => Err(Error::Invalid),
        0x8002 => Err(Error::Unsupported),
        _ => Err(Error::Device),
    }
}

pub(crate) fn completion_bytes(
    direction: Direction,
    len: usize,
    packet_bytes: usize,
) -> Result<usize, Error> {
    match direction {
        // QEMU/Linux both use a device-writable status descriptor after TX PCM.
        Direction::Playback if len == PCM_STATUS => Ok(packet_bytes),
        Direction::Capture
            if (PCM_STATUS..=packet_bytes + PCM_STATUS).contains(&len)
                && (len - PCM_STATUS).is_multiple_of(FRAME_BYTES) =>
        {
            Ok(len - PCM_STATUS)
        }
        _ => Err(Error::Xrun),
    }
}

fn put_u32(buffer: &mut [u8], offset: usize, value: u32) {
    buffer[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}
