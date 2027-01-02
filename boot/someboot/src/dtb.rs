//! Bounded DTB framing shared by early memory discovery and EFI publication.

use core::ops::Range;

pub(crate) const MAX_DEPTH: usize = 16;

/// Gates every raw token/name/block read without constructing a second tree.
/// Boot input is bounded to 16 MiB and 16 nested node levels.
pub(crate) fn checked_tree<E: Copy>(
    bytes: &[u8],
    invalid: E,
    check_reservation: impl Fn(u64, u64) -> Result<(), E>,
) -> Result<fdt_raw::Fdt<'_>, E> {
    use core::ffi::CStr;

    use fdt_raw::{Token, data::Bytes};

    let header = fdt_raw::Header::from_bytes(bytes).map_err(|_| invalid)?;
    let total = header.totalsize as usize;
    if !(40..=crate::handoff::MAX_DTB).contains(&total)
        || header.version < 17
        || header.last_comp_version > 17
        || header.last_comp_version > header.version
    {
        return Err(invalid);
    }
    let bytes = bytes.get(..total).ok_or(invalid)?;
    let block = |start: u32, size: u32, alignment: usize| {
        let start = start as usize;
        let end = start.checked_add(size as usize).ok_or(invalid)?;
        if start < 40
            || end > total
            || !start.is_multiple_of(alignment)
            || !end.is_multiple_of(alignment)
        {
            return Err(invalid);
        }
        Ok(start..end)
    };
    let structure = block(header.off_dt_struct, header.size_dt_struct, 4)?;
    let strings = block(header.off_dt_strings, header.size_dt_strings, 1)?;
    let overlaps = |a: &Range<usize>, b: &Range<usize>| {
        !a.is_empty() && !b.is_empty() && a.start < b.end && b.start < a.end
    };
    if structure.is_empty() || overlaps(&structure, &strings) {
        return Err(invalid);
    }
    let reserve_start = header.off_mem_rsvmap as usize;
    if reserve_start < 40 || !reserve_start.is_multiple_of(8) {
        return Err(invalid);
    }
    let mut reserve = Bytes::new(bytes.get(reserve_start..).ok_or(invalid)?).reader();
    loop {
        let address = reserve.read_u64().ok_or(invalid)?;
        let size = reserve.read_u64().ok_or(invalid)?;
        if address == 0 && size == 0 {
            break;
        }
        if size != 0 {
            check_reservation(address, size)?;
        }
    }
    let reserve = reserve_start..reserve_start + reserve.position();
    if overlaps(&reserve, &structure) || overlaps(&reserve, &strings) {
        return Err(invalid);
    }
    let strings = &bytes[strings];
    let mut reader = Bytes::new(&bytes[structure]).reader();
    let mut depth = 0usize;
    let mut seen_root = false;
    let mut seen_reserved_memory = false;
    let mut children = [false; MAX_DEPTH];
    loop {
        match reader.read_token().map_err(|_| invalid)? {
            Token::BeginNode => {
                if depth == children.len() || depth == 0 && seen_root {
                    return Err(invalid);
                }
                let remaining = reader.remain();
                let name = CStr::from_bytes_until_nul(remaining.as_slice()).map_err(|_| invalid)?;
                let text = name.to_str().map_err(|_| invalid)?;
                if depth == 1
                    && text == "reserved-memory"
                    && core::mem::replace(&mut seen_reserved_memory, true)
                {
                    return Err(invalid);
                }
                if depth == 0 && !text.is_empty()
                    || depth != 0 && (text.is_empty() || text.contains('/'))
                {
                    return Err(invalid);
                }
                let length = name.to_bytes_with_nul().len();
                reader.read_bytes(length).ok_or(invalid)?;
                reader.read_bytes((4 - length % 4) % 4).ok_or(invalid)?;
                if depth > 0 {
                    children[depth - 1] = true;
                }
                children[depth] = false;
                depth += 1;
                seen_root = true;
            }
            Token::Prop => {
                if depth == 0 || children[depth - 1] {
                    return Err(invalid);
                }
                let length = reader.read_u32().ok_or(invalid)? as usize;
                let offset = reader.read_u32().ok_or(invalid)? as usize;
                let name = CStr::from_bytes_until_nul(strings.get(offset..).ok_or(invalid)?)
                    .map_err(|_| invalid)?;
                if name.to_bytes().is_empty() || name.to_str().is_err() {
                    return Err(invalid);
                }
                reader.read_bytes(length).ok_or(invalid)?;
                reader.read_bytes((4 - length % 4) % 4).ok_or(invalid)?;
            }
            Token::EndNode => depth = depth.checked_sub(1).ok_or(invalid)?,
            Token::Nop => {}
            Token::End if seen_root && depth == 0 && reader.remain().is_empty() => break,
            _ => return Err(invalid),
        }
    }
    fdt_raw::Fdt::from_bytes(bytes).map_err(|_| invalid)
}
