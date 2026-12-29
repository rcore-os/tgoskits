//! Validate the exact bytes to publish under the EFI DTB configuration-table GUID.

use super::HandoffError;
#[cfg(test)]
use super::MAX_DTB;

pub(super) fn validate(bytes: &[u8]) -> Result<&[u8], HandoffError> {
    let tree = crate::dtb::checked_tree(bytes, HandoffError::InvalidDtb, |address, size| {
        address
            .checked_add(size)
            .map(|_| ())
            .ok_or(HandoffError::InvalidDtb)
    })?;
    Ok(&bytes[..tree.header().totalsize as usize])
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use fdt_raw::Token;

    use super::{HandoffError, MAX_DTB, validate};
    use crate::dtb::MAX_DEPTH as MAX_NODE_DEPTH;
    const HEADER_SIZE: usize = core::mem::size_of::<fdt_raw::Header>();

    const FDT_MAGIC: u32 = 0xd00d_feed;

    fn push_u32(out: &mut Vec<u8>, value: u32) {
        out.extend_from_slice(&value.to_be_bytes());
    }

    fn push_u64(out: &mut Vec<u8>, value: u64) {
        out.extend_from_slice(&value.to_be_bytes());
    }

    fn push_padded(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend_from_slice(bytes);
        let pad = (4 - bytes.len() % 4) % 4;
        out.resize(out.len() + pad, 0);
    }

    fn build_dtb(reserve: &[(u64, u64)], structure: &[u8], strings: &[u8]) -> Vec<u8> {
        let off_mem_rsvmap = HEADER_SIZE;
        let reserve_bytes = (reserve.len() + 1) * 16;
        let off_dt_struct = off_mem_rsvmap + reserve_bytes;
        let off_dt_strings = off_dt_struct + structure.len();
        let totalsize = off_dt_strings + strings.len();

        let mut out = Vec::with_capacity(totalsize);
        push_u32(&mut out, FDT_MAGIC);
        push_u32(&mut out, totalsize as u32);
        push_u32(&mut out, off_dt_struct as u32);
        push_u32(&mut out, off_dt_strings as u32);
        push_u32(&mut out, off_mem_rsvmap as u32);
        push_u32(&mut out, 17);
        push_u32(&mut out, 16);
        push_u32(&mut out, 0);
        push_u32(&mut out, strings.len() as u32);
        push_u32(&mut out, structure.len() as u32);
        for &(address, size) in reserve {
            push_u64(&mut out, address);
            push_u64(&mut out, size);
        }
        push_u64(&mut out, 0);
        push_u64(&mut out, 0);
        out.extend_from_slice(structure);
        out.extend_from_slice(strings);
        out
    }

    fn minimal_structure() -> Vec<u8> {
        let mut s = Vec::new();
        push_u32(&mut s, u32::from(Token::Nop));
        push_u32(&mut s, u32::from(Token::BeginNode));
        push_padded(&mut s, b"\0");
        push_u32(&mut s, u32::from(Token::Prop));
        push_u32(&mut s, 6);
        push_u32(&mut s, 0);
        push_padded(&mut s, b"hello\0");
        push_u32(&mut s, u32::from(Token::Prop));
        push_u32(&mut s, 0);
        push_u32(&mut s, 6);
        push_u32(&mut s, u32::from(Token::EndNode));
        push_u32(&mut s, u32::from(Token::End));
        s
    }

    fn minimal_strings() -> &'static [u8] {
        b"model\0flag\0"
    }

    fn set_header_u32(dtb: &mut [u8], field_index: usize, value: u32) {
        let start = field_index * 4;
        dtb[start..start + 4].copy_from_slice(&value.to_be_bytes());
    }

    #[test]
    fn validates_whole_tree_and_excludes_trailing_bytes() {
        let valid = build_dtb(&[(0x1000, 0x2000)], &minimal_structure(), minimal_strings());
        assert_eq!(validate(&valid), Ok(valid.as_slice()));

        let mut padded = valid.clone();
        padded.extend_from_slice(b"trailing");
        assert_eq!(validate(&padded), Ok(valid.as_slice()));
    }

    #[test]
    fn rejects_invalid_headers_and_size_bounds() {
        assert_eq!(validate(&[]), Err(HandoffError::InvalidDtb));
        assert_eq!(
            validate(&[0; HEADER_SIZE - 1]),
            Err(HandoffError::InvalidDtb)
        );

        let valid = build_dtb(&[], &minimal_structure(), minimal_strings());
        assert_eq!(
            validate(&valid[..valid.len() - 1]),
            Err(HandoffError::InvalidDtb)
        );

        let mut bad_magic = valid.clone();
        set_header_u32(&mut bad_magic, 0, 0xdead_beef);
        assert_eq!(validate(&bad_magic), Err(HandoffError::InvalidDtb));

        let mut too_small = valid.clone();
        set_header_u32(&mut too_small, 1, (HEADER_SIZE - 1) as u32);
        assert_eq!(validate(&too_small), Err(HandoffError::InvalidDtb));

        let mut oversized = valid.clone();
        set_header_u32(&mut oversized, 1, (MAX_DTB + 1) as u32);
        assert_eq!(validate(&oversized), Err(HandoffError::InvalidDtb));

        let mut bad_version = valid.clone();
        set_header_u32(&mut bad_version, 5, 16);
        assert_eq!(validate(&bad_version), Err(HandoffError::InvalidDtb));

        let mut bad_compat = valid.clone();
        set_header_u32(&mut bad_compat, 6, 18);
        assert_eq!(validate(&bad_compat), Err(HandoffError::InvalidDtb));
    }

    #[test]
    fn rejects_overlapping_unaligned_and_malformed_blocks() {
        let valid = build_dtb(&[], &minimal_structure(), minimal_strings());

        let mut bad_struct_align = valid.clone();
        set_header_u32(&mut bad_struct_align, 2, (HEADER_SIZE + 18) as u32);
        assert_eq!(validate(&bad_struct_align), Err(HandoffError::InvalidDtb));

        let mut empty_struct = valid.clone();
        set_header_u32(&mut empty_struct, 9, 0);
        assert_eq!(validate(&empty_struct), Err(HandoffError::InvalidDtb));

        let mut overlap_strings = valid.clone();
        let off_struct = u32::from_be_bytes(valid[8..12].try_into().unwrap());
        set_header_u32(&mut overlap_strings, 3, off_struct);
        assert_eq!(validate(&overlap_strings), Err(HandoffError::InvalidDtb));

        let mut bad_rsv_align = valid.clone();
        set_header_u32(&mut bad_rsv_align, 4, (HEADER_SIZE + 4) as u32);
        assert_eq!(validate(&bad_rsv_align), Err(HandoffError::InvalidDtb));

        let mut rsv_overflow = valid.clone();
        let rsv = HEADER_SIZE;
        rsv_overflow[rsv..rsv + 8].copy_from_slice(&u64::MAX.to_be_bytes());
        rsv_overflow[rsv + 8..rsv + 16].copy_from_slice(&1_u64.to_be_bytes());
        assert_eq!(validate(&rsv_overflow), Err(HandoffError::InvalidDtb));
    }

    #[test]
    fn rejects_malformed_structure_tokens_and_nesting() {
        // Property after a child node violates DTB ordering.
        let mut prop_after_child = Vec::new();
        push_u32(&mut prop_after_child, u32::from(Token::BeginNode));
        push_padded(&mut prop_after_child, b"\0");
        push_u32(&mut prop_after_child, u32::from(Token::BeginNode));
        push_padded(&mut prop_after_child, b"child\0");
        push_u32(&mut prop_after_child, u32::from(Token::EndNode));
        push_u32(&mut prop_after_child, u32::from(Token::Prop));
        push_u32(&mut prop_after_child, 0);
        push_u32(&mut prop_after_child, 6);
        push_u32(&mut prop_after_child, u32::from(Token::EndNode));
        push_u32(&mut prop_after_child, u32::from(Token::End));
        assert_eq!(
            validate(&build_dtb(&[], &prop_after_child, minimal_strings())),
            Err(HandoffError::InvalidDtb)
        );

        // Trailing token after FDT_END.
        let mut trailing_tok = minimal_structure();
        push_u32(&mut trailing_tok, u32::from(Token::Nop));
        assert_eq!(
            validate(&build_dtb(&[], &trailing_tok, minimal_strings())),
            Err(HandoffError::InvalidDtb)
        );

        // Child name containing '/'.
        let mut slash_name = Vec::new();
        push_u32(&mut slash_name, u32::from(Token::BeginNode));
        push_padded(&mut slash_name, b"\0");
        push_u32(&mut slash_name, u32::from(Token::BeginNode));
        push_padded(&mut slash_name, b"a/b\0");
        push_u32(&mut slash_name, u32::from(Token::EndNode));
        push_u32(&mut slash_name, u32::from(Token::EndNode));
        push_u32(&mut slash_name, u32::from(Token::End));
        assert_eq!(
            validate(&build_dtb(&[], &slash_name, minimal_strings())),
            Err(HandoffError::InvalidDtb)
        );

        // Property name offset out of bounds.
        let mut bad_nameoff = Vec::new();
        push_u32(&mut bad_nameoff, u32::from(Token::BeginNode));
        push_padded(&mut bad_nameoff, b"\0");
        push_u32(&mut bad_nameoff, u32::from(Token::Prop));
        push_u32(&mut bad_nameoff, 0);
        push_u32(&mut bad_nameoff, 999);
        push_u32(&mut bad_nameoff, u32::from(Token::EndNode));
        push_u32(&mut bad_nameoff, u32::from(Token::End));
        assert_eq!(
            validate(&build_dtb(&[], &bad_nameoff, minimal_strings())),
            Err(HandoffError::InvalidDtb)
        );

        // Exceeding maximum nesting depth.
        let mut too_deep = Vec::new();
        push_u32(&mut too_deep, u32::from(Token::BeginNode));
        push_padded(&mut too_deep, b"\0");
        for _ in 0..MAX_NODE_DEPTH {
            push_u32(&mut too_deep, u32::from(Token::BeginNode));
            push_padded(&mut too_deep, b"n\0");
        }
        for _ in 0..=MAX_NODE_DEPTH {
            push_u32(&mut too_deep, u32::from(Token::EndNode));
        }
        push_u32(&mut too_deep, u32::from(Token::End));
        assert_eq!(
            validate(&build_dtb(&[], &too_deep, minimal_strings())),
            Err(HandoffError::InvalidDtb)
        );

        // Duplicate /reserved-memory node.
        let mut dup_rsv = Vec::new();
        push_u32(&mut dup_rsv, u32::from(Token::BeginNode));
        push_padded(&mut dup_rsv, b"\0");
        for _ in 0..2 {
            push_u32(&mut dup_rsv, u32::from(Token::BeginNode));
            push_padded(&mut dup_rsv, b"reserved-memory\0");
            push_u32(&mut dup_rsv, u32::from(Token::EndNode));
        }
        push_u32(&mut dup_rsv, u32::from(Token::EndNode));
        push_u32(&mut dup_rsv, u32::from(Token::End));
        assert_eq!(
            validate(&build_dtb(&[], &dup_rsv, minimal_strings())),
            Err(HandoffError::InvalidDtb)
        );

        // Missing FDT_END token.
        let mut missing_end = minimal_structure();
        missing_end.truncate(missing_end.len() - 4);
        assert_eq!(
            validate(&build_dtb(&[], &missing_end, minimal_strings())),
            Err(HandoffError::InvalidDtb)
        );
    }
}
