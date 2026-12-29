use super::{IvshmemMessageId, IvshmemMessageTransferError};
use crate::{IVSHMEM_MESSAGE_HEADER_SIZE, IVSHMEM_SLOT_FRAGMENT_CAPACITY, IVSHMEM_SLOT_SIZE};

const MESSAGE_VERSION_V1: u8 = 1;
const VERSION_OFFSET: usize = 0;
const FLAGS_OFFSET: usize = 1;
const HEADER_LEN_OFFSET: usize = 2;
const FRAGMENT_LEN_OFFSET: usize = 4;
const MESSAGE_ID_OFFSET: usize = 8;
const MESSAGE_LEN_OFFSET: usize = 16;

const FLAG_FIRST: u8 = 1 << 0;
const FLAG_LAST: u8 = 1 << 1;
const FLAG_ABORT: u8 = 1 << 2;
const KNOWN_FLAGS: u8 = FLAG_FIRST | FLAG_LAST | FLAG_ABORT;

pub(super) struct FrameSpec {
    pub(super) message_id: IvshmemMessageId,
    pub(super) message_len: u64,
    pub(super) first: bool,
    pub(super) last: bool,
    pub(super) abort: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct DecodedHeader {
    pub(super) message_id: IvshmemMessageId,
    pub(super) message_len: u64,
    pub(super) fragment_len: usize,
    pub(super) first: bool,
    pub(super) last: bool,
    pub(super) abort: bool,
}

#[cfg(test)]
#[derive(Debug)]
pub(super) struct DecodedFrame<'a> {
    pub(super) message_id: IvshmemMessageId,
    pub(super) message_len: u64,
    pub(super) fragment: &'a [u8],
    pub(super) first: bool,
    pub(super) last: bool,
    pub(super) abort: bool,
}

pub(super) fn encode_header(
    header: &mut [u8; IVSHMEM_MESSAGE_HEADER_SIZE],
    spec: FrameSpec,
    fragment_len: usize,
) -> Result<(), IvshmemMessageTransferError> {
    validate_outgoing_frame(&spec, fragment_len)?;

    header.fill(0);
    header[VERSION_OFFSET] = MESSAGE_VERSION_V1;
    header[FLAGS_OFFSET] = encode_flags(&spec);
    header[HEADER_LEN_OFFSET..FRAGMENT_LEN_OFFSET]
        .copy_from_slice(&(IVSHMEM_MESSAGE_HEADER_SIZE as u16).to_le_bytes());
    header[FRAGMENT_LEN_OFFSET..MESSAGE_ID_OFFSET]
        .copy_from_slice(&(fragment_len as u32).to_le_bytes());
    header[MESSAGE_ID_OFFSET..MESSAGE_LEN_OFFSET]
        .copy_from_slice(&spec.message_id.get().to_le_bytes());
    header[MESSAGE_LEN_OFFSET..IVSHMEM_MESSAGE_HEADER_SIZE]
        .copy_from_slice(&spec.message_len.to_le_bytes());
    Ok(())
}

#[cfg(test)]
pub(super) fn encode_frame(
    slot: &mut [u8; IVSHMEM_SLOT_SIZE],
    spec: FrameSpec,
    fragment: &[u8],
) -> Result<(), IvshmemMessageTransferError> {
    let mut header = [0u8; IVSHMEM_MESSAGE_HEADER_SIZE];
    encode_header(&mut header, spec, fragment.len())?;
    slot.fill(0);
    slot[..IVSHMEM_MESSAGE_HEADER_SIZE].copy_from_slice(&header);
    slot[IVSHMEM_MESSAGE_HEADER_SIZE..IVSHMEM_MESSAGE_HEADER_SIZE + fragment.len()]
        .copy_from_slice(fragment);
    Ok(())
}

pub(super) fn decode_header(header: &[u8]) -> Result<DecodedHeader, IvshmemMessageTransferError> {
    let version = header[VERSION_OFFSET];
    if version != MESSAGE_VERSION_V1 {
        return Err(IvshmemMessageTransferError::UnsupportedVersion { version });
    }

    let flags = header[FLAGS_OFFSET];
    if flags & !KNOWN_FLAGS != 0 {
        return Err(IvshmemMessageTransferError::UnknownFlags { flags });
    }

    let header_len = read_u16(header, HEADER_LEN_OFFSET) as usize;
    if header_len != IVSHMEM_MESSAGE_HEADER_SIZE {
        return Err(IvshmemMessageTransferError::MalformedHeader);
    }

    let fragment_len = usize::try_from(read_u32(header, FRAGMENT_LEN_OFFSET))
        .map_err(|_| IvshmemMessageTransferError::MalformedHeader)?;
    let fragment_capacity = IVSHMEM_SLOT_SIZE - header_len;
    if fragment_len > fragment_capacity {
        return Err(IvshmemMessageTransferError::FragmentTooLarge {
            length: fragment_len,
            capacity: fragment_capacity,
        });
    }

    let raw_message_id = read_u64(header, MESSAGE_ID_OFFSET);
    let message_id = IvshmemMessageId::new(raw_message_id)
        .ok_or(IvshmemMessageTransferError::MalformedHeader)?;
    let message_len = read_u64(header, MESSAGE_LEN_OFFSET);
    let first = flags & FLAG_FIRST != 0;
    let last = flags & FLAG_LAST != 0;
    let abort = flags & FLAG_ABORT != 0;
    validate_decoded_flags(message_len, fragment_len, first, last, abort)?;

    Ok(DecodedHeader {
        message_id,
        message_len,
        fragment_len,
        first,
        last,
        abort,
    })
}

#[cfg(test)]
pub(super) fn decode_frame(
    slot: &[u8; IVSHMEM_SLOT_SIZE],
) -> Result<DecodedFrame<'_>, IvshmemMessageTransferError> {
    let header = decode_header(&slot[..IVSHMEM_MESSAGE_HEADER_SIZE])?;
    Ok(DecodedFrame {
        message_id: header.message_id,
        message_len: header.message_len,
        fragment: &slot
            [IVSHMEM_MESSAGE_HEADER_SIZE..IVSHMEM_MESSAGE_HEADER_SIZE + header.fragment_len],
        first: header.first,
        last: header.last,
        abort: header.abort,
    })
}

fn validate_outgoing_frame(
    spec: &FrameSpec,
    fragment_len: usize,
) -> Result<(), IvshmemMessageTransferError> {
    if fragment_len > IVSHMEM_SLOT_FRAGMENT_CAPACITY {
        return Err(IvshmemMessageTransferError::FragmentTooLarge {
            length: fragment_len,
            capacity: IVSHMEM_SLOT_FRAGMENT_CAPACITY,
        });
    }
    validate_decoded_flags(
        spec.message_len,
        fragment_len,
        spec.first,
        spec.last,
        spec.abort,
    )
}

fn validate_decoded_flags(
    message_len: u64,
    fragment_len: usize,
    first: bool,
    last: bool,
    abort: bool,
) -> Result<(), IvshmemMessageTransferError> {
    if abort {
        if first || last || fragment_len != 0 {
            return Err(IvshmemMessageTransferError::MalformedHeader);
        }
        return Ok(());
    }

    if message_len == 0 {
        if !first || !last || fragment_len != 0 {
            return Err(IvshmemMessageTransferError::MalformedHeader);
        }
    } else if fragment_len == 0 {
        return Err(IvshmemMessageTransferError::MalformedHeader);
    }
    Ok(())
}

fn encode_flags(spec: &FrameSpec) -> u8 {
    let first = if spec.first { FLAG_FIRST } else { 0 };
    let last = if spec.last { FLAG_LAST } else { 0 };
    let abort = if spec.abort { FLAG_ABORT } else { 0 };
    first | last | abort
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_uses_the_frozen_little_endian_v1_layout() {
        let mut slot = [0u8; IVSHMEM_SLOT_SIZE];
        let message_id = IvshmemMessageId::new(0x0807_0605_0403_0201).unwrap();
        encode_frame(
            &mut slot,
            FrameSpec {
                message_id,
                message_len: 0x1817_1615_1413_1211,
                first: true,
                last: true,
                abort: false,
            },
            b"abc",
        )
        .unwrap();

        assert_eq!(
            &slot[..27],
            &[
                1, 3, 24, 0, 3, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 17, 18, 19, 20, 21, 22, 23, 24,
                b'a', b'b', b'c',
            ]
        );
        let frame = decode_frame(&slot).unwrap();
        assert_eq!(frame.message_id, message_id);
        assert_eq!(frame.message_len, 0x1817_1615_1413_1211);
        assert_eq!(frame.fragment, b"abc");
        assert!(frame.first);
        assert!(frame.last);
        assert!(!frame.abort);
    }

    #[test]
    fn codec_rejects_unknown_version_flags_and_oversized_fragments() {
        let mut slot = valid_slot();
        slot[VERSION_OFFSET] = 2;
        assert_eq!(
            decode_frame(&slot).unwrap_err(),
            IvshmemMessageTransferError::UnsupportedVersion { version: 2 }
        );

        let mut slot = valid_slot();
        slot[FLAGS_OFFSET] |= 0x80;
        assert_eq!(
            decode_frame(&slot).unwrap_err(),
            IvshmemMessageTransferError::UnknownFlags { flags: 0x83 }
        );

        let mut slot = valid_slot();
        let oversized_length = IVSHMEM_SLOT_FRAGMENT_CAPACITY + 1;
        slot[FRAGMENT_LEN_OFFSET..MESSAGE_ID_OFFSET]
            .copy_from_slice(&(oversized_length as u32).to_le_bytes());
        assert_eq!(
            decode_frame(&slot).unwrap_err(),
            IvshmemMessageTransferError::FragmentTooLarge {
                length: oversized_length,
                capacity: IVSHMEM_SLOT_FRAGMENT_CAPACITY,
            }
        );
    }

    #[test]
    fn codec_rejects_invalid_header_and_abort_shapes() {
        let mut slot = valid_slot();
        slot[HEADER_LEN_OFFSET..FRAGMENT_LEN_OFFSET].copy_from_slice(&23u16.to_le_bytes());
        assert_eq!(
            decode_frame(&slot).unwrap_err(),
            IvshmemMessageTransferError::MalformedHeader
        );

        let mut slot = valid_slot();
        slot[HEADER_LEN_OFFSET..FRAGMENT_LEN_OFFSET]
            .copy_from_slice(&((IVSHMEM_SLOT_SIZE + 1) as u16).to_le_bytes());
        assert_eq!(
            decode_frame(&slot).unwrap_err(),
            IvshmemMessageTransferError::MalformedHeader
        );

        let mut slot = valid_slot();
        slot[FLAGS_OFFSET] = FLAG_ABORT;
        assert_eq!(
            decode_frame(&slot).unwrap_err(),
            IvshmemMessageTransferError::MalformedHeader
        );
    }

    #[test]
    fn arbitrary_slots_never_panic_during_decode() {
        for seed in 0u16..=u8::MAX as u16 {
            let mut slot = [0u8; IVSHMEM_SLOT_SIZE];
            for (index, byte) in slot.iter_mut().enumerate() {
                *byte = (seed as u8).wrapping_mul(31).wrapping_add(index as u8);
            }
            let _ = decode_frame(&slot);
        }
    }

    fn valid_slot() -> [u8; IVSHMEM_SLOT_SIZE] {
        let mut slot = [0u8; IVSHMEM_SLOT_SIZE];
        encode_frame(
            &mut slot,
            FrameSpec {
                message_id: IvshmemMessageId::new(1).unwrap(),
                message_len: 1,
                first: true,
                last: true,
                abort: false,
            },
            b"x",
        )
        .unwrap();
        slot
    }
}
