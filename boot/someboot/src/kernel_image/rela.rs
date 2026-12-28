//! Match the linker's RELA range to the dynamic table, then validate the
//! actual copied bytes. The loader must not substitute a section by name.

use arrayvec::ArrayVec;
use byteorder::{ByteOrder, LittleEndian as Le};

use super::{
    ImageError, ImageReader, InvalidImage, LINK_BASE, Layout, Segment, buffer, read_table,
};

const RELA_SIZE: usize = 24;
const MAX_DYNAMIC_BYTES: u64 = 64 * 1024;
const SECTION_HEADER_SIZE: usize = 64;
const SYMBOL_SIZE: usize = 24;
const MAX_SECTION_HEADERS: u64 = 256;
const MAX_TABLE_BYTES: u64 = 256 * 1024 * 1024;
const SHT_SYMTAB: u32 = 2;
const SHT_STRTAB: u32 = 3;
const PF_W: u32 = 2;

pub(super) fn table<R: ImageReader>(
    reader: &R,
    header: &[u8; 64],
    (offset, size): (u64, u64),
    segments: &[Segment],
) -> Result<(u64, u64), ImageError<R::Error>> {
    if !(16..=MAX_DYNAMIC_BYTES).contains(&size) {
        return Err(InvalidImage::Dynamic.into());
    }
    let bytes = read_table(reader, offset, size)?;
    let (address, len) = dynamic_table(&bytes)?;
    let start = address
        .checked_sub(LINK_BASE)
        .ok_or(InvalidImage::Dynamic)?;
    if !address.is_multiple_of(8)
        || !len.is_multiple_of(RELA_SIZE as u64)
        || !segments
            .iter()
            .any(|segment| segment.contains_file(start, len))
    {
        return Err(InvalidImage::Dynamic.into());
    }
    // The containing PT_LOAD has already proved that address + len fits.
    if symbol_range(reader, header)? != (address, address + len) {
        return Err(InvalidImage::Symbols.into());
    }
    Ok((start, len))
}

fn dynamic_table(bytes: &[u8]) -> Result<(u64, u64), InvalidImage> {
    let mut address = None;
    let mut len = None;
    let mut entry_size = None;
    // PT_DYNAMIC may extend into following sections. Only complete entries
    // before DT_NULL belong to the dynamic table.
    for entry in bytes.as_chunks::<16>().0 {
        let field = match Le::read_u64(entry) {
            0 => {
                return match (address, len, entry_size) {
                    (Some(address), Some(len), Some(size)) if size == RELA_SIZE as u64 => {
                        Ok((address, len))
                    }
                    _ => Err(InvalidImage::Dynamic),
                };
            }
            7 => &mut address,    // DT_RELA
            8 => &mut len,        // DT_RELASZ
            9 => &mut entry_size, // DT_RELAENT
            // The hot entry applies only RELA. Reject REL/RELR table
            // addresses or nonzero sizes, including incomplete declarations.
            17 => return Err(InvalidImage::Dynamic), // DT_REL
            18 if Le::read_u64(&entry[8..]) != 0 => return Err(InvalidImage::Dynamic), // DT_RELSZ
            35 if Le::read_u64(&entry[8..]) != 0 => return Err(InvalidImage::Dynamic), // DT_RELRSZ
            36 => return Err(InvalidImage::Dynamic), // DT_RELR
            _ => continue,
        };
        if field.replace(Le::read_u64(&entry[8..])).is_some() {
            return Err(InvalidImage::Dynamic);
        }
    }
    Err(InvalidImage::Dynamic) // No complete DT_NULL terminator.
}

impl Layout {
    pub(super) fn validate_relocations(&self, image: &[u8], base: u64) -> Result<(), InvalidImage> {
        let end = self.rela_offset + self.rela_len;
        let table = &image[self.rela_offset as usize..end as usize];
        for entry in table.as_chunks::<RELA_SIZE>().0 {
            let info = Le::read_u64(&entry[8..]);
            if info as u32 == 0 {
                continue; // NONE never writes.
            }
            // Comparing the full field also requires the symbol index to be zero.
            if info != u64::from(self.arch.relative_relocation()) {
                return Err(InvalidImage::Relocation);
            }
            let address = Le::read_u64(entry);
            let target = address
                .checked_sub(LINK_BASE)
                .ok_or(InvalidImage::Relocation)?;
            let target_end = target.checked_add(8).ok_or(InvalidImage::Relocation)?;
            if target_end > self.span
                || !target.is_multiple_of(8)
                || !(base + target).is_multiple_of(8)
                || (target < end && self.rela_offset < target_end)
            {
                return Err(InvalidImage::Relocation);
            }
            // Sorted, disjoint PT_LOADs: only the last one starting at or
            // before target could own the complete write (including BSS).
            let count = self.segments.partition_point(|s| s.image_offset <= target);
            let segment = &self.segments[count - 1]; // First segment starts at zero.
            if segment.flags & PF_W == 0 || target_end > segment.image_offset + segment.memsz {
                return Err(InvalidImage::Relocation);
            }
        }
        Ok(())
    }
}

struct FileTable {
    offset: u64,
    len: u64,
}

impl FileTable {
    fn from_section(section: &[u8], file_size: u64) -> Result<Self, InvalidImage> {
        let offset = Le::read_u64(&section[24..]);
        let len = Le::read_u64(&section[32..]);
        if len == 0
            || len > MAX_TABLE_BYTES
            || offset.checked_add(len).is_none_or(|end| end > file_size)
        {
            return Err(InvalidImage::Symbols);
        }
        Ok(Self { offset, len })
    }
}

fn symbol_range<R: ImageReader>(
    reader: &R,
    header: &[u8; 64],
) -> Result<(u64, u64), ImageError<R::Error>> {
    let shoff = Le::read_u64(&header[40..]);
    let shnum = Le::read_u16(&header[60..]) as u64;
    if Le::read_u16(&header[58..]) as usize != SECTION_HEADER_SIZE
        || !(1..=MAX_SECTION_HEADERS).contains(&shnum)
    {
        return Err(InvalidImage::Symbols.into());
    }
    let bytes = read_table(reader, shoff, shnum * SECTION_HEADER_SIZE as u64)?;
    let sections = bytes.as_chunks::<SECTION_HEADER_SIZE>().0;
    let mut matches = sections
        .iter()
        .filter(|sh| Le::read_u32(&sh[4..]) == SHT_SYMTAB);
    let symtab = matches.next().ok_or(InvalidImage::Symbols)?;
    if matches.next().is_some() || Le::read_u64(&symtab[56..]) != SYMBOL_SIZE as u64 {
        return Err(InvalidImage::Symbols.into());
    }
    let link = Le::read_u32(&symtab[40..]) as usize;
    let strtab = sections.get(link).ok_or(InvalidImage::Symbols)?;
    if Le::read_u32(&strtab[4..]) != SHT_STRTAB {
        return Err(InvalidImage::Symbols.into());
    }
    let symbols = FileTable::from_section(symtab, reader.file_size())?;
    let strings = FileTable::from_section(strtab, reader.file_size())?;
    if !symbols.len.is_multiple_of(SYMBOL_SIZE as u64) {
        return Err(InvalidImage::Symbols.into());
    }

    // Linked kernels can have millions of symbols. Scan each table once
    // using the same bounded heap buffer, not a kernel-stack-sized array or
    // a separate read per symbol. Keep only the two relevant names.
    let mut scratch = buffer((symbols.len.max(strings.len) as usize).min(CHUNK + BEGIN.len()))?;
    let (begin_names, end_names) = find_names(reader, strings, &mut scratch)?;
    let mut begin = None;
    let mut end = None;
    let mut cursor = 0;
    while cursor < symbols.len {
        let take = ((symbols.len - cursor) as usize).min(CHUNK) / SYMBOL_SIZE * SYMBOL_SIZE;
        reader
            .read_exact_at(symbols.offset + cursor, &mut scratch[..take])
            .map_err(ImageError::Read)?;
        for entry in scratch[..take].as_chunks::<SYMBOL_SIZE>().0 {
            let name = Le::read_u32(entry);
            let slot = if begin_names.contains(&name) {
                &mut begin
            } else if end_names.contains(&name) {
                &mut end
            } else {
                continue;
            };
            let section = Le::read_u16(&entry[6..]);
            // Accept section-defined and absolute linker symbols, not imports.
            if section == 0
                || (section != 0xfff1 && section as usize >= sections.len())
                || slot.replace(Le::read_u64(&entry[8..])).is_some()
            {
                return Err(InvalidImage::Symbols.into());
            }
        }
        cursor += take as u64;
    }
    Ok((
        begin.ok_or(InvalidImage::Symbols)?,
        end.ok_or(InvalidImage::Symbols)?,
    ))
}

const CHUNK: usize = 64 * 1024;
const BEGIN: &[u8] = b"__rela_dyn_begin\0";
const END: &[u8] = b"__rela_dyn_end\0";
// Accept at most two string-table copies per name, but only one symbol.
type Names = ArrayVec<u32, 2>;

fn find_names<R: ImageReader>(
    reader: &R,
    strings: FileTable,
    scratch: &mut [u8],
) -> Result<(Names, Names), ImageError<R::Error>> {
    let mut begin = Names::new();
    let mut end = Names::new();
    let mut base = 0;
    while base < strings.len {
        // Look ahead across chunk boundaries, but count each offset once.
        let take = ((strings.len - base) as usize).min(scratch.len());
        let bytes = &mut scratch[..take];
        reader
            .read_exact_at(strings.offset + base, bytes)
            .map_err(ImageError::Read)?;
        let step = take.min(CHUNK);
        for i in 0..step {
            // ELF string offsets may refer to a suffix of another name.
            if bytes[i] == b'_' {
                let name = &bytes[i..];
                let offset = (base + i as u64) as u32;
                if name.starts_with(BEGIN) {
                    begin.try_push(offset).map_err(|_| InvalidImage::Symbols)?;
                } else if name.starts_with(END) {
                    end.try_push(offset).map_err(|_| InvalidImage::Symbols)?;
                }
            }
        }
        base += step as u64;
    }
    if begin.is_empty() || end.is_empty() {
        return Err(InvalidImage::Symbols.into());
    }
    Ok((begin, end))
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::{InvalidImage, LINK_BASE, RELA_SIZE, dynamic_table};

    const RELA_ADDRESS: u64 = LINK_BASE + 0x1000;

    fn parse_with(extra: &[(u64, u64)]) -> Result<(u64, u64), InvalidImage> {
        let rela = [
            (7, RELA_ADDRESS),
            (8, RELA_SIZE as u64),
            (9, RELA_SIZE as u64),
        ];
        let mut bytes = Vec::new();
        for &(tag, value) in rela.iter().chain(extra).chain(&[(0, 0)]) {
            bytes.extend_from_slice(&tag.to_le_bytes());
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        dynamic_table(&bytes)
    }

    #[test]
    fn accepts_rela_without_an_unsupported_table() {
        for extra in [
            &[][..],
            &[(19, 16)],
            &[(18, 0), (19, 16)],
            &[(35, 0), (37, 8)],
        ] {
            assert_eq!(
                parse_with(extra),
                Ok((RELA_ADDRESS, RELA_SIZE as u64)),
                "dynamic entries {extra:?}"
            );
        }
    }

    #[test]
    fn rejects_rel_table_declarations() {
        let rel = (17, RELA_ADDRESS + 0x1000);
        let rel_size = (18, 16);
        let rel_entry = (19, 16);
        assert_eq!(
            parse_with(&[rel, rel_size, rel_entry]),
            Err(InvalidImage::Dynamic)
        );
        assert_eq!(parse_with(&[rel]), Err(InvalidImage::Dynamic));
        assert_eq!(parse_with(&[rel_size]), Err(InvalidImage::Dynamic));
    }

    #[test]
    fn rejects_relr_table_declarations() {
        let relr = (36, RELA_ADDRESS + 0x1000);
        let relr_size = (35, 8);
        let relr_entry = (37, 8);
        assert_eq!(
            parse_with(&[relr, relr_size, relr_entry]),
            Err(InvalidImage::Dynamic)
        );
        assert_eq!(parse_with(&[relr]), Err(InvalidImage::Dynamic));
        assert_eq!(parse_with(&[relr_size]), Err(InvalidImage::Dynamic));
    }
}
