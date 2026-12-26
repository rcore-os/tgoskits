//! ELF identity, load plan and hot-entry probe. RELA metadata is deliberately
//! deferred until the caller has accepted the rest of the boot inputs.

use alloc::vec::Vec;

use byteorder::{ByteOrder, LittleEndian as Le};

use super::{
    Architecture, ImageError, ImageReader, InvalidImage, LINK_BASE, Layout, NOTE_DESC_SIZE,
    NOTE_FLAG_HOT_ENTRY, NOTE_MAGIC, NOTE_NAME, NOTE_TYPE, NOTE_VERSION, RECORD_ABI, Segment,
    read_table, rela,
};

const ELF_HEADER_SIZE: usize = 64;
const PROGRAM_HEADER_SIZE: usize = 56;
const MAX_PROGRAM_HEADERS_BYTES: u64 = 1024 * 1024;
const MAX_NOTE_BYTES: u64 = 2 * 1024 * 1024;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_NOTE: u32 = 4;
const PF_X: u32 = 1;
#[cfg(feature = "x86_64-elf")]
const MAX_INSTRUCTION_LEN: usize = 15;
#[cfg(not(feature = "x86_64-elf"))]
const MAX_INSTRUCTION_LEN: usize = 2;

/// Recognized kernel with an executable, file-backed hot entry. Borrows the
/// original reader so finalization cannot accidentally switch sources.
pub struct Probe<'a, R> {
    reader: &'a R,
    arch: Architecture,
    segments: Vec<Segment>,
    entry_offset: u64,
    instruction_len: usize,
    dynamic: Option<Segment>,
    load_alignment: u64,
    header: [u8; ELF_HEADER_SIZE],
}

/// Check little-endian ELF64 `ET_DYN`, load segments and the unique hot-entry
/// declaration. The minimum virtual address must match [`LINK_BASE`]; neither
/// `p_paddr` nor `e_entry` determines hot placement.
pub fn probe_layout<R: ImageReader>(
    reader: &R,
    arch: Architecture,
) -> Result<Probe<'_, R>, ImageError<R::Error>> {
    probe_layout_for(reader, arch, RECORD_ABI)
}

/// Experimental local receiver contract. Not an upstream ABI assignment.
/// Requires x86_64 post-EBS HandoffRecord v4 and a separate ACPI 2 RSDP.
#[cfg(feature = "x86_64-elf")]
pub fn probe_x86_acpi<R: ImageReader>(reader: &R) -> Result<Probe<'_, R>, ImageError<R::Error>> {
    probe_layout_for(reader, Architecture::X86_64, 0x8000_0004)
}

fn probe_layout_for<R: ImageReader>(
    reader: &R,
    arch: Architecture,
    record_abi: u32,
) -> Result<Probe<'_, R>, ImageError<R::Error>> {
    #[cfg(not(feature = "x86_64-elf"))]
    if arch == Architecture::X86_64 {
        return Err(InvalidImage::UnsupportedArchitecture.into());
    }
    let mut header = [0; ELF_HEADER_SIZE];
    if reader.file_size() < ELF_HEADER_SIZE as u64 {
        return Err(InvalidImage::Truncated.into());
    }
    reader
        .read_exact_at(0, &mut header)
        .map_err(ImageError::Read)?;
    if &header[..7] != b"\x7fELF\x02\x01\x01"
        || Le::read_u16(&header[16..]) != 3
        || Le::read_u16(&header[18..]) != arch.machine()
        || Le::read_u32(&header[20..]) != 1
        || Le::read_u16(&header[52..]) as usize != ELF_HEADER_SIZE
        || Le::read_u16(&header[54..]) as usize != PROGRAM_HEADER_SIZE
    {
        return Err(InvalidImage::Header.into());
    }
    let phoff = Le::read_u64(&header[32..]);
    let phnum = Le::read_u16(&header[56..]) as u64;
    let phdr_bytes = phnum * PROGRAM_HEADER_SIZE as u64;
    if phnum == 0 || phdr_bytes > MAX_PROGRAM_HEADERS_BYTES {
        return Err(InvalidImage::Header.into());
    }
    let phdrs = read_table(reader, phoff, phdr_bytes)?;
    let mut segments = Vec::new();
    let mut dynamic = None;
    let mut load_alignment = 1;
    let mut note_budget = MAX_NOTE_BYTES;
    let mut entry = None;
    for ph in phdrs.as_chunks::<PROGRAM_HEADER_SIZE>().0 {
        let offset = Le::read_u64(&ph[8..]);
        let filesz = Le::read_u64(&ph[32..]);
        if offset
            .checked_add(filesz)
            .is_none_or(|end| end > reader.file_size())
        {
            return Err(InvalidImage::Segment.into());
        }
        match Le::read_u32(ph) {
            PT_LOAD => {
                let segment = load_segment(ph, offset, filesz)?;
                load_alignment = load_alignment.max(Le::read_u64(&ph[48..]));
                segments.try_reserve(1).map_err(|_| ImageError::NoMemory)?;
                segments.push(segment);
            }
            PT_NOTE => {
                // Repeated headers may alias the same file range. Bound total work.
                note_budget = note_budget.checked_sub(filesz).ok_or(InvalidImage::Note)?;
                let notes = read_table(reader, offset, filesz)?;
                parse_notes(&notes, arch.machine(), record_abi, &mut entry)?;
            }
            PT_DYNAMIC => {
                let segment =
                    load_segment(ph, offset, filesz).map_err(|_| InvalidImage::Dynamic)?;
                if filesz == 0 || dynamic.replace(segment).is_some() {
                    return Err(InvalidImage::Dynamic.into());
                }
            }
            PT_INTERP => return Err(InvalidImage::Segment.into()),
            _ => {}
        }
    }
    segments.sort_unstable_by_key(|segment| segment.image_offset);
    if segments.first().is_none_or(|first| first.image_offset != 0)
        || segments
            .windows(2)
            .any(|pair| pair[0].image_offset + pair[0].memsz > pair[1].image_offset)
    {
        return Err(InvalidImage::Segment.into());
    }
    let entry_offset = entry.ok_or(InvalidImage::Note)?;
    let instruction_len = check_entry(reader, arch, &segments, entry_offset)?;
    Ok(Probe {
        reader,
        arch,
        segments,
        entry_offset,
        instruction_len,
        dynamic,
        load_alignment,
        header,
    })
}

impl<R: ImageReader> Probe<'_, R> {
    /// Copy from the probed source into a new, exclusively owned allocation.
    ///
    /// The allocator takes the span and alignment in bytes and returns
    /// the physical base and its contiguous storage,
    /// including any lease needed to keep it available. All padding is cleared.
    /// Errors drop this candidate without touching any published image.
    pub fn prepare<D: AsMut<[u8]>>(
        self,
        allocate: impl FnOnce(u64, u64) -> Result<(u64, D), ImageError<R::Error>>,
    ) -> Result<(D, super::Placement), ImageError<R::Error>> {
        let reader = self.reader;
        let layout = self.finalize()?;
        let (base, mut owner) = allocate(layout.span, layout.load_alignment)?;
        let bytes = owner.as_mut();
        if (bytes.len() as u64) < layout.span || base.checked_add(bytes.len() as u64).is_none() {
            return Err(InvalidImage::Placement.into());
        }
        bytes.fill(0);
        for load in layout.segments().iter().filter(|load| load.filesz != 0) {
            // Probe bounded each file range by its segment and the proven span.
            let start = load.image_offset as usize;
            let dest = &mut bytes[start..start + load.filesz as usize];
            reader
                .read_exact_at(load.file_offset, dest)
                .map_err(ImageError::Read)?;
        }
        let placement = layout.validate_image_bytes(bytes, base)?;
        Ok((owner, placement))
    }

    /// Prove that `DT_RELA*` and the two linker symbols describe exactly the
    /// same file-backed table. Relocation contents are checked after copying.
    pub fn finalize(self) -> Result<Layout, ImageError<R::Error>> {
        let dynamic = self.dynamic.ok_or(InvalidImage::Dynamic)?;
        // The dynamic tags must describe the bytes actually mapped by PT_LOAD.
        if !self.segments.iter().any(|load| {
            load.contains_file(dynamic.image_offset, dynamic.filesz)
                && load.file_offset + (dynamic.image_offset - load.image_offset)
                    == dynamic.file_offset
                && dynamic.image_offset + dynamic.memsz <= load.image_offset + load.memsz
        }) {
            return Err(InvalidImage::Dynamic.into());
        }
        let (rela_offset, rela_len) = rela::table(
            self.reader,
            &self.header,
            (dynamic.file_offset, dynamic.filesz),
            &self.segments,
        )?;
        let last = self.segments.last().ok_or(InvalidImage::Segment)?;
        Ok(Layout {
            arch: self.arch,
            span: last.image_offset + last.memsz,
            load_alignment: self.load_alignment,
            segments: self.segments,
            entry_offset: self.entry_offset,
            instruction_len: self.instruction_len,
            rela_offset,
            rela_len,
        })
    }
}

fn load_segment(ph: &[u8], file_offset: u64, filesz: u64) -> Result<Segment, InvalidImage> {
    let flags = Le::read_u32(&ph[4..]);
    let vaddr = Le::read_u64(&ph[16..]);
    let memsz = Le::read_u64(&ph[40..]);
    let align = Le::read_u64(&ph[48..]);
    if memsz == 0
        || filesz > memsz
        || vaddr.checked_add(memsz).is_none()
        || (align > 1 && (!align.is_power_of_two() || vaddr % align != file_offset % align))
    {
        return Err(InvalidImage::Segment);
    }
    let image_offset = vaddr.checked_sub(LINK_BASE).ok_or(InvalidImage::Segment)?;
    Ok(Segment {
        image_offset,
        memsz,
        file_offset,
        filesz,
        flags,
    })
}

fn check_entry<R: ImageReader>(
    reader: &R,
    arch: Architecture,
    segments: &[Segment],
    offset: u64,
) -> Result<usize, ImageError<R::Error>> {
    let address = LINK_BASE.checked_add(offset).ok_or(InvalidImage::Entry)?;
    if !address.is_multiple_of(arch.entry_alignment()) {
        return Err(InvalidImage::Entry.into());
    }
    let segment = segments
        .iter()
        .find(|segment| {
            segment.flags & PF_X != 0 && segment.contains_file(offset, arch.entry_alignment())
        })
        .ok_or(InvalidImage::Entry)?;
    let source = segment.file_offset + (offset - segment.image_offset);
    let prefix_len = match arch {
        Architecture::Aarch64 => 0,
        Architecture::Riscv64 => 2,
        Architecture::X86_64 => {
            let remaining = segment.image_offset + segment.filesz - offset;
            remaining.min(MAX_INSTRUCTION_LEN as u64) as usize
        }
    };
    let mut prefix = [0; MAX_INSTRUCTION_LEN];
    let prefix = &mut prefix[..prefix_len];
    if prefix_len != 0 {
        // The prefix must itself be file-backed before the first read.
        reader
            .read_exact_at(source, prefix)
            .map_err(ImageError::Read)?;
    }
    let len = arch.instruction_len(prefix)?;
    if !segment.contains_file(offset, len as u64) {
        return Err(InvalidImage::Entry.into());
    }
    Ok(len)
}

fn parse_notes(
    mut bytes: &[u8],
    machine: u16,
    record_abi: u32,
    entry: &mut Option<u64>,
) -> Result<(), InvalidImage> {
    while bytes.len() >= 12 {
        let namesz = Le::read_u32(bytes) as usize;
        let descsz = Le::read_u32(&bytes[4..]) as usize;
        let kind = Le::read_u32(&bytes[8..]);
        if namesz == 0 && descsz == 0 && kind == 0 {
            break;
        }
        bytes = &bytes[12..];
        let name = note_field(&mut bytes, namesz)?;
        let desc = note_field(&mut bytes, descsz)?;
        if kind != NOTE_TYPE || name != NOTE_NAME {
            continue;
        }
        if entry.is_some()
            || desc.len() != NOTE_DESC_SIZE as usize
            || Le::read_u32(desc) != NOTE_MAGIC
            || Le::read_u16(&desc[4..]) != NOTE_VERSION
            || Le::read_u16(&desc[6..]) != NOTE_DESC_SIZE
            || Le::read_u16(&desc[8..]) != machine
            || Le::read_u16(&desc[10..]) != NOTE_FLAG_HOT_ENTRY
            || Le::read_u32(&desc[20..]) != record_abi
        {
            return Err(InvalidImage::Note);
        }
        *entry = Some(Le::read_u64(&desc[12..]));
    }
    // Linkers may zero-pad the end of a segment, but not hide another note.
    if bytes.iter().any(|&byte| byte != 0) {
        return Err(InvalidImage::Note);
    }
    Ok(())
}

fn note_field<'a>(bytes: &mut &'a [u8], len: usize) -> Result<&'a [u8], InvalidImage> {
    let padded = len.checked_next_multiple_of(4).ok_or(InvalidImage::Note)?;
    let (field, rest) = bytes.split_at_checked(padded).ok_or(InvalidImage::Note)?;
    *bytes = rest;
    Ok(&field[..len])
}
