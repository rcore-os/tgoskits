//! Address translation for stopped x86 guests using four-level paging.

const FRAME: u64 = 0x000f_ffff_ffff_f000;
const PRESENT: u64 = 1;
const PS: u64 = 1 << 7;
const LARGE_PAT: u64 = 1 << 12;

/// Translate a canonical 48-bit linear address using the guest's CR3.
///
/// The reader supplies one little-endian entry at the given guest physical
/// address. Invalid mappings or physical widths outside 32..=52 return
/// `Ok(None)`. Read errors propagate unchanged. This walk checks address
/// formation only. It neither checks access rights nor updates A/D bits.
pub fn translate_guest_4level<E>(
    cr3: u64,
    gva: u64,
    phys_bits: u32,
    mut read: impl FnMut(u64) -> Result<u64, E>,
) -> Result<Option<u64>, E> {
    if !(32..=52).contains(&phys_bits)
        || cr3 >> phys_bits != 0
        || !matches!((gva as i64) >> 47, 0 | -1)
    {
        return Ok(None);
    }

    let mut table = cr3 & FRAME;
    for shift in [39, 30, 21, 12] {
        let index = (gva >> shift) & 0x1ff;
        let entry = read(table + index * 8)?;
        let frame = entry & FRAME;
        if entry & PRESENT == 0 || frame >> phys_bits != 0 {
            return Ok(None);
        }
        if shift == 12 {
            // Bit 7 is PAT here. Bit 12 is part of the 4 KiB frame.
            return Ok(Some(frame | (gva & 0xfff)));
        }
        if entry & PS != 0 {
            let offset = (1_u64 << shift) - 1;
            // No PML4 leaf. Only PAT may be set below a large page's base.
            if shift == 39 || frame & offset & !LARGE_PAT != 0 {
                return Ok(None);
            }
            return Ok(Some((frame & !offset) | (gva & offset)));
        }
        table = frame;
    }
    Ok(None)
}
