//! Position-independent StarryOS kernel image parsing and validation.
//!
//! Nothing here allocates the target image. The parser only accepts bytes the
//! loader is allowed to read, and the placement checks run against the copied
//! image before anything is published.

use alloc::vec::Vec;

use crate::{Errno, StarryError, StarryResult};

pub(crate) const PT_LOAD: u32 = 1;
pub(crate) const PT_DYNAMIC: u32 = 2;
pub(crate) const PT_INTERP: u32 = 3;
pub(crate) const PT_NOTE: u32 = 4;
pub(crate) const PF_X: u32 = 1;
#[cfg(test)]
pub(crate) const PF_R: u32 = 4;
pub(crate) const PF_W: u32 = 2;

const ELF_HEADER_SIZE: usize = 64;
const PROGRAM_HEADER_SIZE: u16 = 56;
const RELA_SIZE: usize = 24;
const MAX_PROGRAM_HEADERS_BYTES: u64 = 1024 * 1024;
const MAX_NOTE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_DYNAMIC_BYTES: u64 = 64 * 1024;

/// Architecture-specific properties of the accepted image format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ArchSpec {
    pub machine: u16,
    pub relative_relocation: u32,
    pub entry_alignment: u64,
    pub first_instruction: FirstInstruction,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FirstInstruction {
    #[cfg(any(target_arch = "aarch64", test))]
    Fixed4,
    #[cfg(any(
        target_arch = "riscv64",
        test,
        not(any(target_arch = "aarch64", target_arch = "riscv64"))
    ))]
    RiscV,
}

#[cfg(any(
    target_arch = "riscv64",
    test,
    not(any(target_arch = "aarch64", target_arch = "riscv64"))
))]
pub(crate) const RISCV_SPEC: ArchSpec = ArchSpec {
    machine: 243,
    relative_relocation: 3,
    entry_alignment: 2,
    first_instruction: FirstInstruction::RiscV,
};

#[cfg(any(target_arch = "aarch64", test))]
pub(crate) const AARCH64_SPEC: ArchSpec = ArchSpec {
    machine: 183,
    relative_relocation: 1027,
    entry_alignment: 4,
    first_instruction: FirstInstruction::Fixed4,
};

pub(crate) fn native_spec() -> ArchSpec {
    #[cfg(target_arch = "aarch64")]
    {
        AARCH64_SPEC
    }
    #[cfg(target_arch = "riscv64")]
    {
        RISCV_SPEC
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "riscv64")))]
    {
        // Host unit tests exercise the parser without a native hot path.
        RISCV_SPEC
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Segment {
    pub vaddr: u64,
    pub memsz: u64,
    pub file_offset: u64,
    pub filesz: u64,
    pub flags: u32,
}

impl Segment {
    fn end(&self) -> Option<u64> {
        self.vaddr.checked_add(self.memsz)
    }

    fn file_end(&self) -> Option<u64> {
        self.vaddr.checked_add(self.filesz)
    }

    fn contains_mem(&self, start: u64, len: u64) -> bool {
        let Some(end) = start.checked_add(len) else {
            return false;
        };
        self.vaddr <= start && self.end().is_some_and(|self_end| end <= self_end)
    }

    fn contains_file(&self, start: u64, len: u64) -> bool {
        let Some(end) = start.checked_add(len) else {
            return false;
        };
        self.vaddr <= start && self.file_end().is_some_and(|self_end| end <= self_end)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HotNote {
    pub entry_offset: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct Layout {
    pub min_vaddr: u64,
    pub span: u64,
    pub entry_offset: u64,
    pub rela_offset: u64,
    pub rela_len: u64,
    pub first_instruction_len: u8,
    pub segments: Vec<Segment>,
}

impl Layout {
    pub fn rela_vaddr(&self) -> u64 {
        self.min_vaddr + self.rela_offset
    }

    pub fn final_entry(&self, image_base: u64, instruction_alignment: u64) -> StarryResult<u64> {
        let entry = image_base
            .checked_add(self.entry_offset)
            .ok_or_else(enoexec)?;
        if instruction_alignment < 4 && !instruction_alignment.is_power_of_two() {
            return Err(enoexec());
        }
        if entry % instruction_alignment != 0 {
            return Err(enoexec());
        }
        let instruction_end = self
            .entry_offset
            .checked_add(self.first_instruction_len as u64)
            .ok_or_else(enoexec)?;
        if instruction_end > self.span {
            return Err(enoexec());
        }
        Ok(entry)
    }

    /// Validates every RELATIVE write against the copied image bytes.
    pub fn validate_relocations(
        &self,
        image: &[u8],
        image_base: u64,
        spec: ArchSpec,
    ) -> StarryResult<()> {
        let rela_offset = usize::try_from(self.rela_offset).map_err(|_| enoexec())?;
        let rela_len = usize::try_from(self.rela_len).map_err(|_| enoexec())?;
        let table = image
            .get(rela_offset..rela_offset + rela_len)
            .ok_or_else(enoexec)?;
        let rela_end = self
            .rela_vaddr()
            .checked_add(self.rela_len)
            .ok_or_else(enoexec)?;

        for entry in table.as_chunks::<RELA_SIZE>().0 {
            let r_offset = u64::from_le_bytes(entry[0..8].try_into().unwrap());
            let r_info = u64::from_le_bytes(entry[8..16].try_into().unwrap());
            let relocation_type = r_info as u32;
            let symbol = (r_info >> 32) as u32;
            if relocation_type == 0 {
                continue;
            }
            if relocation_type != spec.relative_relocation || symbol != 0 {
                return Err(enoexec());
            }
            let target_offset = r_offset.checked_sub(self.min_vaddr).ok_or_else(enoexec)?;
            let target_vaddr = r_offset;
            let target_end = target_vaddr.checked_add(8).ok_or_else(enoexec)?;
            if target_offset % 8 != 0
                || target_offset
                    .checked_add(8)
                    .is_none_or(|end| end > self.span)
                || image_base
                    .checked_add(target_offset)
                    .is_none_or(|address| address % 8 != 0)
            {
                return Err(enoexec());
            }
            if target_vaddr < rela_end && self.rela_vaddr() < target_end {
                return Err(enoexec());
            }
            if !self
                .segments
                .iter()
                .any(|segment| segment.flags & PF_W != 0 && segment.contains_mem(target_vaddr, 8))
            {
                return Err(enoexec());
            }
        }
        Ok(())
    }

    /// Re-checks the first instruction against the copied image.
    pub fn validate_instruction(&self, image: &[u8]) -> StarryResult<()> {
        let start = usize::try_from(self.entry_offset).map_err(|_| enoexec())?;
        let len = self.first_instruction_len as usize;
        image.get(start..start + len).ok_or_else(enoexec)?;
        Ok(())
    }

    pub fn validate_image_bytes(
        &self,
        image: &[u8],
        image_base: u64,
        spec: ArchSpec,
    ) -> StarryResult<()> {
        if image.len() < usize::try_from(self.span).map_err(|_| enoexec())? {
            return Err(enoexec());
        }
        self.validate_instruction(image)?;
        self.validate_relocations(image, image_base, spec)
    }
}

pub(crate) fn enoexec() -> StarryError {
    StarryError::from(Errno::ENOEXEC)
}

/// Bounded random-access byte source.
pub(crate) trait ImageReader {
    fn file_size(&self) -> u64;
    fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> StarryResult<()>;
}

impl ImageReader for &[u8] {
    fn file_size(&self) -> u64 {
        self.len() as u64
    }

    fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> StarryResult<()> {
        let offset = usize::try_from(offset).map_err(|_| enoexec())?;
        let end = offset.checked_add(dst.len()).ok_or_else(enoexec)?;
        dst.copy_from_slice(self.get(offset..end).ok_or_else(enoexec)?);
        Ok(())
    }
}

fn read_vec(reader: &impl ImageReader, offset: u64, len: u64) -> StarryResult<Vec<u8>> {
    let len = usize::try_from(len).map_err(|_| enoexec())?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| StarryError::NoMemory)?;
    bytes.resize(len, 0);
    reader.read_exact_at(offset, &mut bytes)?;
    Ok(bytes)
}

fn get_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn get_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn get_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn align_up(value: usize, align: usize) -> Option<usize> {
    value
        .checked_add(align - 1)
        .map(|value| value & !(align - 1))
}

/// Everything the hot-entry probe must establish before any input fd is
/// consumed: a recognizable StarryOS image with a valid entry declaration.
pub(crate) struct Probe {
    min_vaddr: u64,
    span: u64,
    entry_offset: u64,
    first_instruction_len: u8,
    segments: Vec<Segment>,
    dynamic: Option<Segment>,
}

pub(crate) fn probe_layout(reader: &impl ImageReader, spec: ArchSpec) -> StarryResult<Probe> {
    let file_size = reader.file_size();
    if file_size < ELF_HEADER_SIZE as u64 {
        return Err(enoexec());
    }
    let mut header = [0u8; ELF_HEADER_SIZE];
    reader.read_exact_at(0, &mut header)?;

    if &header[0..4] != b"\x7fELF" || header[4] != 2 || header[5] != 1 || header[6] != 1 {
        return Err(enoexec());
    }
    if get_u16(&header, 16) != 3 {
        // ET_DYN only: Linux bzImage/Image/PE/raw are not StarryOS images.
        return Err(enoexec());
    }
    let machine = spec.machine;
    if get_u16(&header, 18) != machine {
        return Err(enoexec());
    }
    if get_u16(&header, 52) as usize != ELF_HEADER_SIZE
        || get_u16(&header, 54) != PROGRAM_HEADER_SIZE
    {
        return Err(enoexec());
    }
    let phnum = get_u16(&header, 56) as u64;
    let phoff = get_u64(&header, 32);
    if phnum == 0 {
        return Err(enoexec());
    }
    let phdr_bytes = phnum
        .checked_mul(PROGRAM_HEADER_SIZE as u64)
        .ok_or_else(enoexec)?;
    if phdr_bytes > MAX_PROGRAM_HEADERS_BYTES
        || phoff
            .checked_add(phdr_bytes)
            .is_none_or(|end| end > file_size)
    {
        return Err(enoexec());
    }
    let phdrs = read_vec(reader, phoff, phdr_bytes)?;

    let mut segments: Vec<Segment> = Vec::new();
    let mut note_segments: Vec<Segment> = Vec::new();
    let mut dynamic: Option<Segment> = None;
    for index in 0..phnum as usize {
        let ph = &phdrs[index * PROGRAM_HEADER_SIZE as usize..][..PROGRAM_HEADER_SIZE as usize];
        let p_type = get_u32(ph, 0);
        let flags = get_u32(ph, 4);
        let offset = get_u64(ph, 8);
        let vaddr = get_u64(ph, 16);
        let filesz = get_u64(ph, 32);
        let memsz = get_u64(ph, 40);
        let align = get_u64(ph, 48);
        if offset.checked_add(filesz).is_none_or(|end| end > file_size) {
            return Err(enoexec());
        }
        match p_type {
            PT_LOAD => {
                if memsz == 0 || filesz > memsz || vaddr.checked_add(memsz).is_none() {
                    return Err(enoexec());
                }
                if align > 1
                    && (!align.is_power_of_two() || vaddr % align != offset % align)
                {
                    return Err(enoexec());
                }
                segments.push(Segment {
                    vaddr,
                    memsz,
                    file_offset: offset,
                    filesz,
                    flags,
                });
            }
            PT_NOTE => note_segments.push(Segment {
                vaddr,
                memsz,
                file_offset: offset,
                filesz,
                flags,
            }),
            PT_DYNAMIC => {
                if dynamic.is_some() || filesz == 0 {
                    return Err(enoexec());
                }
                dynamic = Some(Segment {
                    vaddr,
                    memsz,
                    file_offset: offset,
                    filesz,
                    flags,
                });
            }
            PT_INTERP => return Err(enoexec()),
            _ => {}
        }
    }
    if segments.is_empty() {
        return Err(enoexec());
    }
    segments.sort_unstable_by_key(|segment| segment.vaddr);
    let min_vaddr = segments[0].vaddr;
    let mut max_end = min_vaddr;
    let mut previous_end = None;
    for segment in &segments {
        if previous_end.is_some_and(|end| segment.vaddr < end) {
            return Err(enoexec());
        }
        previous_end = segment.end();
        max_end = max_end.max(segment.end().ok_or_else(enoexec)?);
    }
    let span = max_end.checked_sub(min_vaddr).ok_or(enoexec())?;
    if span == 0 {
        return Err(enoexec());
    }
    if min_vaddr != someboot::kexec::VM_LOAD_ADDRESS as u64 {
        // Hot relocations convert writes with `image_start - VM_LOAD_ADDRESS`;
        // a different link base would move them outside the validated range.
        return Err(enoexec());
    }

    let note = parse_hot_note(reader, &note_segments, machine)?;

    let entry_vaddr = min_vaddr
        .checked_add(note.entry_offset)
        .ok_or(enoexec())?;
    let executable = segments
        .iter()
        .find(|segment| segment.flags & PF_X != 0 && segment.contains_file(entry_vaddr, 1))
        .ok_or(enoexec())?;
    let first_instruction_len = first_instruction_len(reader, executable, entry_vaddr, spec)?;
    if !executable.contains_file(entry_vaddr, first_instruction_len as u64) {
        return Err(enoexec());
    }

    Ok(Probe {
        min_vaddr,
        span,
        entry_offset: note.entry_offset,
        first_instruction_len,
        segments,
        dynamic,
    })
}

impl Probe {
    /// Validates the relocation table and its placement against the same
    /// conversion the hot relocations use (`r_offset - VM_LOAD_ADDRESS`).
    pub(crate) fn finalize(self, reader: &impl ImageReader) -> StarryResult<Layout> {
        let (rela_vaddr, rela_len) = parse_dynamic(reader, self.dynamic.as_ref())?;
        if rela_len % RELA_SIZE as u64 != 0 || rela_vaddr % 8 != 0 {
            return Err(enoexec());
        }
        let rela_offset = rela_vaddr.checked_sub(self.min_vaddr).ok_or(enoexec())?;
        let rela_end = rela_vaddr.checked_add(rela_len).ok_or(enoexec())?;
        self.segments
            .iter()
            .find(|segment| {
                segment.vaddr <= rela_vaddr && segment.file_end().is_some_and(|end| rela_end <= end)
            })
            .ok_or(enoexec())?;
        if rela_offset
            .checked_add(rela_len)
            .is_none_or(|end| end > self.span)
        {
            return Err(enoexec());
        }
        // The unique RELA table is defined by the linker symbols
        // `__rela_dyn_begin..__rela_dyn_end`, not only by DT_RELA*: a
        // mismatch would invalidate the proven writable range.
        let (begin, end) = rela_symbol_range(reader)?;
        if begin != rela_vaddr || end != rela_end {
            return Err(enoexec());
        }
        Ok(Layout {
            min_vaddr: self.min_vaddr,
            span: self.span,
            entry_offset: self.entry_offset,
            rela_offset,
            rela_len,
            first_instruction_len: self.first_instruction_len,
            segments: self.segments,
        })
    }
}

fn first_instruction_len(
    reader: &impl ImageReader,
    segment: &Segment,
    entry_vaddr: u64,
    spec: ArchSpec,
) -> StarryResult<u8> {
    match spec.first_instruction {
        #[cfg(any(target_arch = "aarch64", test))]
        FirstInstruction::Fixed4 => {
            let _ = reader;
            if entry_vaddr % 4 != 0 || !segment.contains_file(entry_vaddr, 4) {
                return Err(enoexec());
            }
            Ok(4)
        }
        #[cfg(any(
            target_arch = "riscv64",
            test,
            not(any(target_arch = "aarch64", target_arch = "riscv64"))
        ))]
        FirstInstruction::RiscV => {
            if entry_vaddr % 2 != 0 || !segment.contains_file(entry_vaddr, 2) {
                return Err(enoexec());
            }
            let file_offset = segment
                .file_offset
                .checked_add(entry_vaddr - segment.vaddr)
                .ok_or_else(enoexec)?;
            let mut unit = [0u8; 2];
            reader.read_exact_at(file_offset, &mut unit)?;
            let first = u16::from_le_bytes(unit);
            let len: u8 = if first & 0b11 != 0b11 {
                2
            } else if first & 0b1_1111 != 0b1_1111 {
                4
            } else {
                // Encodings longer than 32 bits are not supported by RV64GC.
                return Err(enoexec());
            };
            if !segment.contains_file(entry_vaddr, len as u64) {
                return Err(enoexec());
            }
            Ok(len)
        }
    }
}

fn parse_hot_note(
    reader: &impl ImageReader,
    note_segments: &[Segment],
    machine: u16,
) -> StarryResult<HotNote> {
    let mut found: Option<HotNote> = None;
    for segment in note_segments {
        if segment.filesz > MAX_NOTE_BYTES {
            return Err(enoexec());
        }
        let bytes = read_vec(reader, segment.file_offset, segment.filesz)?;
        let mut offset = 0usize;
        while offset + 12 <= bytes.len() {
            let namesz = get_u32(&bytes, offset) as usize;
            let descsz = get_u32(&bytes, offset + 4) as usize;
            let note_type = get_u32(&bytes, offset + 8);
            let name_start = offset + 12;
            let name_end = align_up(name_start, 4)
                .and_then(|start| start.checked_add(namesz))
                .ok_or_else(enoexec)?;
            let desc_start = align_up(name_end, 4).ok_or_else(enoexec)?;
            let desc_end = desc_start.checked_add(descsz).ok_or_else(enoexec)?;
            if desc_end > bytes.len() {
                return Err(enoexec());
            }
            if namesz == 0 && descsz == 0 && note_type == 0 {
                // Linkers pad note segments with zero fill; do not walk it as
                // a sequence of empty notes.
                if bytes[offset..].iter().all(|byte| *byte == 0) {
                    offset = bytes.len();
                }
                break;
            }
            let name = &bytes[name_start..name_end];
            if note_type == someboot::kexec::NOTE_TYPE && name == someboot::kexec::NOTE_NAME {
                if found.is_some() || descsz != someboot::kexec::NOTE_DESC_SIZE as usize {
                    return Err(enoexec());
                }
                found = Some(parse_note_descriptor(
                    &bytes[desc_start..desc_end],
                    machine,
                )?);
            }
            offset = align_up(desc_end, 4).ok_or_else(enoexec)?;
        }
        // Toolchains may pad the final note to the section alignment; accept
        // only zero padding and never interpret it as a note header. An
        // unpadded tail (offset past the buffer) is malformed, not padding.
        if offset > bytes.len() {
            return Err(enoexec());
        }
        if offset != bytes.len() && bytes[offset..].iter().any(|byte| *byte != 0) {
            return Err(enoexec());
        }
    }
    found.ok_or_else(enoexec)
}

fn parse_note_descriptor(desc: &[u8], machine: u16) -> StarryResult<HotNote> {
    if desc.len() != someboot::kexec::NOTE_DESC_SIZE as usize {
        return Err(enoexec());
    }
    if get_u32(desc, 0) != someboot::kexec::NOTE_MAGIC
        || get_u16(desc, 4) != someboot::kexec::NOTE_VERSION
        || get_u16(desc, 6) != someboot::kexec::NOTE_DESC_SIZE
        || get_u16(desc, 8) != machine
        || get_u16(desc, 10) & !someboot::kexec::NOTE_FLAG_HOT_ENTRY != 0
        || get_u16(desc, 10) & someboot::kexec::NOTE_FLAG_HOT_ENTRY == 0
        || get_u32(desc, 20) != someboot::kexec::RECORD_ABI
    {
        return Err(enoexec());
    }
    let _ = machine;
    Ok(HotNote {
        entry_offset: get_u64(desc, 12),
    })
}

/// Resolves `__rela_dyn_begin..__rela_dyn_end` from the ELF symbol table.
fn rela_symbol_range(reader: &impl ImageReader) -> StarryResult<(u64, u64)> {
    const SECTION_HEADER_SIZE: usize = 64;
    const SYMBOL_SIZE: u64 = 24;
    const SHT_SYMTAB: u32 = 2;
    const SHT_STRTAB: u32 = 3;
    const MAX_SECTION_HEADERS: u64 = 256;
    // Streaming scan bounds memory; the size caps only reject absurd tables.
    const MAX_TABLE_BYTES: u64 = 256 * 1024 * 1024;

    let mut header = [0u8; ELF_HEADER_SIZE];
    reader.read_exact_at(0, &mut header)?;
    let shoff = get_u64(&header, 40);
    let shentsize = get_u16(&header, 58) as usize;
    let shnum = get_u16(&header, 60) as u64;
    if shentsize != SECTION_HEADER_SIZE || shnum == 0 || shnum > MAX_SECTION_HEADERS {
        return Err(enoexec());
    }
    let sh_bytes = shnum
        .checked_mul(SECTION_HEADER_SIZE as u64)
        .ok_or(enoexec())?;
    if shoff
        .checked_add(sh_bytes)
        .is_none_or(|end| end > reader.file_size())
    {
        return Err(enoexec());
    }
    let shdrs = read_vec(reader, shoff, sh_bytes)?;
    let mut table: Option<(usize, u64, u64)> = None;
    for index in 0..shnum as usize {
        let sh = &shdrs[index * SECTION_HEADER_SIZE..][..SECTION_HEADER_SIZE];
        if get_u32(sh, 4) == SHT_SYMTAB {
            if table.is_some() {
                return Err(enoexec());
            }
            table = Some((get_u32(sh, 40) as usize, get_u64(sh, 24), get_u64(sh, 32)));
        }
    }
    let (link, sym_offset, sym_size) = table.ok_or(enoexec())?;
    if (link as u64) >= shnum
        || sym_size == 0
        || sym_size % SYMBOL_SIZE != 0
        || sym_size > MAX_TABLE_BYTES
    {
        return Err(enoexec());
    }
    let strtab = &shdrs[link * SECTION_HEADER_SIZE..][..SECTION_HEADER_SIZE];
    if get_u32(strtab, 4) != SHT_STRTAB {
        return Err(enoexec());
    }
    let str_offset = get_u64(strtab, 24);
    let str_size = get_u64(strtab, 32);
    if str_size > MAX_TABLE_BYTES
        || sym_offset
            .checked_add(sym_size)
            .is_none_or(|end| end > reader.file_size())
        || str_offset
            .checked_add(str_size)
            .is_none_or(|end| end > reader.file_size())
    {
        return Err(enoexec());
    }
    // Locate the two names in the string table first, then match symbol
    // entries by `st_name` offset: linked kernels can carry millions of
    // symbols, so per-entry string reads are far too slow on emulated CPUs.
    let mut begin_names = alloc::vec::Vec::new();
    let mut end_names = alloc::vec::Vec::new();
    let mut window = [0u8; CHUNK + NAME_OVERLAP];
    let mut base = 0u64;
    while base < str_size {
        let take = (str_size - base).min((CHUNK + NAME_OVERLAP) as u64) as usize;
        reader.read_exact_at(str_offset + base, &mut window[..take])?;
        let text = &window[..take];
        // Names start at the table start or right after a NUL; testing those
        // boundaries with a NUL-terminated pattern is an exact name match.
        let mut starts = alloc::vec![0usize];
        starts.extend(
            text.iter()
                .enumerate()
                .filter(|(_, byte)| **byte == 0)
                .map(|(at, _)| at + 1),
        );
        for start in starts {
            if start >= text.len() {
                continue;
            }
            let name_off = base + start as u64;
            for (pattern, sink) in [
                (b"__rela_dyn_begin\0".as_slice(), &mut begin_names),
                (b"__rela_dyn_end\0".as_slice(), &mut end_names),
            ] {
                if text[start..].starts_with(pattern) && !sink.contains(&name_off) {
                    sink.push(name_off);
                }
            }
        }
        if take <= CHUNK {
            break;
        }
        base += CHUNK as u64;
    }
    // Every referenced name must exist, and a name appearing at more than two
    // string-table offsets cannot describe a unique table honestly.
    if begin_names.is_empty() || end_names.is_empty() {
        return Err(enoexec());
    }
    if begin_names.len() > 2 || end_names.len() > 2 {
        return Err(enoexec());
    }
    // Stream the symbol entries in chunks and keep only matching names.
    // Every read is a multiple of the entry size so entries never straddle
    // chunk boundaries; the remainder is left for the next iteration.
    let mut begin = None;
    let mut end = None;
    let mut chunk = [0u8; CHUNK];
    let mut offset = 0u64;
    while offset < sym_size {
        let remaining = (sym_size - offset) as usize;
        let take = remaining.min(CHUNK) / SYMBOL_SIZE as usize * SYMBOL_SIZE as usize;
        reader.read_exact_at(sym_offset + offset, &mut chunk[..take])?;
        offset += take as u64;
        for entry in chunk[..take].as_chunks::<{ SYMBOL_SIZE as usize }>().0 {
            let name_off = get_u32(entry, 0) as u64;
            let value = get_u64(entry, 8);
            if begin_names.contains(&name_off) && begin.replace(value).is_some() {
                return Err(enoexec());
            }
            if end_names.contains(&name_off) && end.replace(value).is_some() {
                return Err(enoexec());
            }
        }
    }
    // Every referenced name must exist; the symbol scan below must resolve
    // exactly one value for each side of the unique table.
    match (begin, end) {
        (Some(begin), Some(end)) if end >= begin => Ok((begin, end)),
        _ => Err(enoexec()),
    }
}

const NAME_OVERLAP: usize = 32;
const CHUNK: usize = 64 * 1024;

fn parse_dynamic(reader: &impl ImageReader, dynamic: Option<&Segment>) -> StarryResult<(u64, u64)> {
    let dynamic = dynamic.ok_or_else(enoexec)?;
    // The linker may extend PT_DYNAMIC past the last dynamic entry when
    // following sections share the segment; parse complete entries only.
    if dynamic.filesz > MAX_DYNAMIC_BYTES || dynamic.filesz < 16 {
        return Err(enoexec());
    }
    let bytes = read_vec(reader, dynamic.file_offset, dynamic.filesz)?;
    let mut rela = None;
    let mut rela_size = None;
    let mut rela_ent = None;
    for entry in bytes.as_chunks::<16>().0 {
        let tag = u64::from_le_bytes(entry[0..8].try_into().unwrap());
        let value = u64::from_le_bytes(entry[8..16].try_into().unwrap());
        match tag {
            0 => break,
            7 => rela = Some(value),
            8 => rela_size = Some(value),
            9 => rela_ent = Some(value),
            _ => {}
        }
    }
    let rela = rela.ok_or_else(enoexec)?;
    let rela_size = rela_size.ok_or_else(enoexec)?;
    let rela_ent = rela_ent.ok_or_else(enoexec)?;
    if rela_ent != RELA_SIZE as u64 {
        return Err(enoexec());
    }
    Ok((rela, rela_size))
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    const BASE: u64 = someboot::kexec::VM_LOAD_ADDRESS as u64;
    const TEXT_OFFSET: u64 = 0x1000;
    const DATA_OFFSET: u64 = 0x1200;
    const NOTE_OFFSET: u64 = 0x1400;
    const RELA_VADDR: u64 = BASE + 0x300;

    fn note(machine: u16, entry_offset: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&9u32.to_le_bytes());
        bytes.extend_from_slice(&24u32.to_le_bytes());
        bytes.extend_from_slice(&someboot::kexec::NOTE_TYPE.to_le_bytes());
        bytes.extend_from_slice(someboot::kexec::NOTE_NAME);
        bytes.extend_from_slice(&[0; 3]);
        bytes.extend_from_slice(&someboot::kexec::NOTE_MAGIC.to_le_bytes());
        bytes.extend_from_slice(&someboot::kexec::NOTE_VERSION.to_le_bytes());
        bytes.extend_from_slice(&someboot::kexec::NOTE_DESC_SIZE.to_le_bytes());
        bytes.extend_from_slice(&machine.to_le_bytes());
        bytes.extend_from_slice(&someboot::kexec::NOTE_FLAG_HOT_ENTRY.to_le_bytes());
        bytes.extend_from_slice(&entry_offset.to_le_bytes());
        bytes.extend_from_slice(&someboot::kexec::RECORD_ABI.to_le_bytes());
        bytes
    }

    fn write_u16(file: &mut [u8], offset: usize, value: u16) {
        file[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn write_u32(file: &mut [u8], offset: usize, value: u32) {
        file[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn write_u64(file: &mut [u8], offset: usize, value: u64) {
        file[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn write_phdr(
        file: &mut [u8],
        index: usize,
        p_type: u32,
        flags: u32,
        offset: u64,
        vaddr: u64,
        filesz: u64,
        memsz: u64,
        align: u64,
    ) {
        let at = ELF_HEADER_SIZE + index * PROGRAM_HEADER_SIZE as usize;
        write_u32(file, at, p_type);
        write_u32(file, at + 4, flags);
        write_u64(file, at + 8, offset);
        write_u64(file, at + 16, vaddr);
        write_u64(file, at + 24, vaddr);
        write_u64(file, at + 32, filesz);
        write_u64(file, at + 40, memsz);
        write_u64(file, at + 48, align);
    }

    /// Two PT_LOADs (RX text, RW data with RELA + DYNAMIC) and one PT_NOTE.
    fn valid_file(spec: ArchSpec) -> Vec<u8> {
        let mut file = vec![0u8; 0x2000];
        file[..4].copy_from_slice(b"\x7fELF");
        file[4] = 2;
        file[5] = 1;
        file[6] = 1;
        write_u16(&mut file, 16, 3);
        write_u16(&mut file, 18, spec.machine);
        write_u32(&mut file, 20, 1);
        write_u64(&mut file, 24, BASE + 0x10);
        write_u64(&mut file, 32, 64);
        write_u16(&mut file, 52, 64);
        write_u16(&mut file, 54, 56);
        write_u16(&mut file, 56, 4);
        write_u64(&mut file, 40, 0x1900);
        write_u16(&mut file, 58, 64);
        write_u16(&mut file, 60, 3);
        write_u16(&mut file, 62, 2);

        write_phdr(
            &mut file,
            0,
            PT_LOAD,
            PF_X | 4,
            TEXT_OFFSET,
            BASE,
            0x200,
            0x200,
            0x1000,
        );
        write_phdr(
            &mut file,
            1,
            PT_LOAD,
            PF_W | 4,
            DATA_OFFSET,
            BASE + 0x200,
            0x200,
            0x400,
            0x1000,
        );
        write_phdr(
            &mut file,
            2,
            PT_NOTE,
            0,
            NOTE_OFFSET,
            BASE + 0x400,
            0x40,
            0x40,
            4,
        );
        write_phdr(
            &mut file,
            3,
            PT_DYNAMIC,
            PF_R | PF_W,
            DATA_OFFSET,
            BASE + 0x200,
            0x40,
            0x40,
            8,
        );

        // Hot entry: a valid 16-bit RISC-V instruction / AArch64 NOP.
        let entry = TEXT_OFFSET as usize + 0x10;
        file[entry] = 0x01;
        file[entry + 1] = 0x00;
        file[entry + 2] = 0x00;
        file[entry + 3] = 0x00;

        // DYNAMIC at data offset 0: RELA at (BASE + 0x300), size 48, ent 24.
        let dynamic = DATA_OFFSET as usize;
        write_u64(&mut file, dynamic, 7);
        write_u64(&mut file, dynamic + 8, RELA_VADDR);
        write_u64(&mut file, dynamic + 16, 8);
        write_u64(&mut file, dynamic + 24, 48);
        write_u64(&mut file, dynamic + 32, 9);
        write_u64(&mut file, dynamic + 40, 24);
        write_u64(&mut file, dynamic + 48, 0);

        // RELA at data offset 0x100 (vaddr BASE + 0x300).
        let rela = DATA_OFFSET as usize + 0x100;
        write_u64(&mut file, rela, BASE + 0x500);
        write_u64(&mut file, rela + 8, spec.relative_relocation as u64);
        write_u64(&mut file, rela + 16, 0);
        write_u64(&mut file, rela + 24, BASE + 0x500);
        write_u64(&mut file, rela + 32, 0);
        write_u64(&mut file, rela + 40, 0);

        let note_bytes = note(spec.machine, 0x10);
        let note_at = NOTE_OFFSET as usize;
        file[note_at..note_at + note_bytes.len()].copy_from_slice(&note_bytes);
        write_symtab(&mut file, RELA_VADDR, 48);
        file
    }

    /// `.symtab`/`.strtab`/section headers declaring `__rela_dyn_begin..end`.
    fn write_symtab(file: &mut [u8], rela_vaddr: u64, rela_len: u64) {
        const SYMTAB: usize = 0x1800;
        const STRTAB: usize = 0x1880;
        const SHDRS: usize = 0x1900;
        file[STRTAB] = 0;
        file[STRTAB + 1..STRTAB + 17].copy_from_slice(b"__rela_dyn_begin");
        file[STRTAB + 17] = 0;
        file[STRTAB + 18..STRTAB + 32].copy_from_slice(b"__rela_dyn_end");
        file[STRTAB + 32] = 0;
        // Symbol 1: __rela_dyn_begin.
        write_u32(file, SYMTAB + 24, 1);
        write_u64(file, SYMTAB + 32, rela_vaddr);
        // Symbol 2: __rela_dyn_end.
        write_u32(file, SYMTAB + 48, 18);
        write_u64(file, SYMTAB + 56, rela_vaddr + rela_len);
        // Section 1: SHT_SYMTAB linked to section 2 (SHT_STRTAB).
        write_u32(file, SHDRS + 64 + 4, 2);
        write_u64(file, SHDRS + 64 + 24, SYMTAB as u64);
        write_u64(file, SHDRS + 64 + 32, 72);
        write_u32(file, SHDRS + 64 + 40, 2);
        write_u64(file, SHDRS + 64 + 48, 8);
        write_u64(file, SHDRS + 64 + 56, 24);
        // Section 2: SHT_STRTAB.
        write_u32(file, SHDRS + 128 + 4, 3);
        write_u64(file, SHDRS + 128 + 24, STRTAB as u64);
        write_u64(file, SHDRS + 128 + 32, 33);
    }

    fn copied_image(layout: &Layout, file: &[u8]) -> Vec<u8> {
        let mut image = vec![0u8; layout.span as usize];
        for segment in &layout.segments {
            let dst = (segment.vaddr - layout.min_vaddr) as usize;
            let src = segment.file_offset as usize;
            image[dst..dst + segment.filesz as usize]
                .copy_from_slice(&file[src..src + segment.filesz as usize]);
        }
        image
    }

    fn parse(file: &[u8], spec: ArchSpec) -> StarryResult<Layout> {
        probe_layout(&file, spec)?.finalize(&file)
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn accepts_valid_riscv_layout_and_relocations() {
        let file = valid_file(RISCV_SPEC);
        let layout = parse(&file, RISCV_SPEC).unwrap();
        assert_eq!(layout.min_vaddr, BASE);
        assert_eq!(layout.entry_offset, 0x10);
        assert_eq!(layout.first_instruction_len, 2);
        assert_eq!(layout.rela_offset, 0x300);
        let image = copied_image(&layout, &file);
        layout
            .validate_image_bytes(&image, BASE, RISCV_SPEC)
            .unwrap();
        assert_eq!(
            layout
                .final_entry(BASE, RISCV_SPEC.entry_alignment)
                .unwrap(),
            BASE + 0x10
        );
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn accepts_valid_aarch64_layout() {
        let file = valid_file(AARCH64_SPEC);
        let layout = parse(&file, AARCH64_SPEC).unwrap();
        assert_eq!(layout.first_instruction_len, 4);
        let image = copied_image(&layout, &file);
        layout
            .validate_image_bytes(&image, BASE, AARCH64_SPEC)
            .unwrap();
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn rejects_linux_and_foreign_machine_images() {
        let file = valid_file(RISCV_SPEC);
        assert!(parse(&file, AARCH64_SPEC).is_err());

        let mut exec = valid_file(RISCV_SPEC);
        write_u16(&mut exec, 16, 2);
        assert!(parse(&exec, RISCV_SPEC).is_err());
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn rejects_missing_or_duplicate_hot_note() {
        let mut file = valid_file(RISCV_SPEC);
        // Remove the note type from the only PT_NOTE payload.
        let note_type = NOTE_OFFSET as usize + 8;
        write_u32(&mut file, note_type, 0);
        assert!(parse(&file, RISCV_SPEC).is_err());

        let mut duplicate = valid_file(RISCV_SPEC);
        duplicate.resize(0x3000, 0);
        // Add a second PT_NOTE pointing at a second copy of the note.
        write_u16(&mut duplicate, 56, 4);
        let second_offset = 0x1500u64;
        let note_bytes = note(RISCV_SPEC.machine, 0x10);
        duplicate[second_offset as usize..second_offset as usize + note_bytes.len()]
            .copy_from_slice(&note_bytes);
        write_phdr(
            &mut duplicate,
            3,
            PT_NOTE,
            0,
            second_offset,
            BASE + 0x500,
            0x40,
            0x40,
            4,
        );
        assert!(parse(&duplicate, RISCV_SPEC).is_err());
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn rejects_entry_outside_executable_file_bytes() {
        let mut file = valid_file(RISCV_SPEC);
        let note_at = NOTE_OFFSET as usize;
        let desc_entry = note_at + 12 + 12 + 12;
        write_u64(&mut file, desc_entry, 0x1fe);
        // The instruction starts inside p_filesz but crosses into memory that
        // only BSS covers; a 4-byte RISC-V instruction must be truncated.
        let entry = TEXT_OFFSET as usize + 0x1fe;
        file[entry] = 0x03;
        file[entry + 1] = 0x00;
        file[entry + 2] = 0x00;
        file[entry + 3] = 0x00;
        assert!(parse(&file, RISCV_SPEC).is_err());
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn rejects_note_version_abi_and_rela_bounds() {
        let mut version = valid_file(RISCV_SPEC);
        write_u16(&mut version, NOTE_OFFSET as usize + 12 + 12 + 4, 2);
        assert!(parse(&version, RISCV_SPEC).is_err());

        let mut abi = valid_file(RISCV_SPEC);
        write_u32(&mut abi, NOTE_OFFSET as usize + 12 + 12 + 20, 2);
        assert!(parse(&abi, RISCV_SPEC).is_err());

        let mut rela_outside = valid_file(RISCV_SPEC);
        write_u64(&mut rela_outside, DATA_OFFSET as usize + 8, BASE + 0x5000);
        assert!(parse(&rela_outside, RISCV_SPEC).is_err());

        let mut rela_unaligned = valid_file(RISCV_SPEC);
        write_u64(&mut rela_unaligned, DATA_OFFSET as usize + 8, RELA_VADDR + 1);
        assert!(parse(&rela_unaligned, RISCV_SPEC).is_err());

        let mut rela_short = valid_file(RISCV_SPEC);
        write_u64(&mut rela_short, DATA_OFFSET as usize + 24, 25);
        assert!(parse(&rela_short, RISCV_SPEC).is_err());
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn rejects_relocation_writes_to_read_only_or_table() {
        let file = valid_file(RISCV_SPEC);
        let layout = parse(&file, RISCV_SPEC).unwrap();
        let mut image = copied_image(&layout, &file);
        let rela = layout.rela_offset as usize;

        // Write into the executable text segment.
        image[rela..rela + 8].copy_from_slice(&(BASE + 0x10).to_le_bytes());
        assert!(
            layout
                .validate_image_bytes(&image, BASE, RISCV_SPEC)
                .is_err()
        );

        // Write over the relocation table itself.
        let mut image = copied_image(&layout, &file);
        image[rela..rela + 8].copy_from_slice(&RELA_VADDR.to_le_bytes());
        assert!(
            layout
                .validate_image_bytes(&image, BASE, RISCV_SPEC)
                .is_err()
        );

        // Misaligned target.
        let mut image = copied_image(&layout, &file);
        image[rela..rela + 8].copy_from_slice(&(BASE + 0x501).to_le_bytes());
        assert!(
            layout
                .validate_image_bytes(&image, BASE, RISCV_SPEC)
                .is_err()
        );
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn rejects_note_with_unpadded_tail() {
        let mut file = valid_file(RISCV_SPEC);
        // A descriptor ending three bytes before the end of PT_NOTE walks the
        // note cursor past the buffer; malformed tails must be ENOEXEC, not a
        // slice panic.
        write_u32(&mut file, NOTE_OFFSET as usize, 1);
        write_u32(&mut file, NOTE_OFFSET as usize + 4, 30);
        write_u32(&mut file, NOTE_OFFSET as usize + 8, 1);
        write_phdr(
            &mut file,
            2,
            PT_NOTE,
            0,
            NOTE_OFFSET,
            BASE + 0x400,
            47,
            0x40,
            4,
        );
        assert!(parse(&file, RISCV_SPEC).is_err());
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn rejects_rela_symbol_mismatch() {
        let mut file = valid_file(RISCV_SPEC);
        // __rela_dyn_end disagrees with DT_RELASZ: the proven write range
        // would no longer describe the consumed table.
        write_u64(&mut file, 0x1838, RELA_VADDR + 24 + 8);
        assert!(parse(&file, RISCV_SPEC).is_err());
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn rejects_foreign_load_base() {
        let mut file = valid_file(RISCV_SPEC);
        // Shift every vaddr consistently: an image not linked at
        // VM_LOAD_ADDRESS moves hot writes outside the validated range.
        let shift = |file: &mut [u8], at: usize| {
            write_u64(file, at, get_u64(file, at) + 0x1000);
        };
        shift(&mut file, 24);
        for ph in 0..4 {
            shift(&mut file, ELF_HEADER_SIZE + ph * PROGRAM_HEADER_SIZE as usize + 16);
            shift(&mut file, ELF_HEADER_SIZE + ph * PROGRAM_HEADER_SIZE as usize + 24);
        }
        shift(&mut file, DATA_OFFSET as usize + 8);
        shift(&mut file, 0x1820);
        shift(&mut file, 0x1838);
        assert!(parse(&file, RISCV_SPEC).is_err());
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn rejects_unaligned_final_entry() {
        let file = valid_file(RISCV_SPEC);
        let layout = parse(&file, RISCV_SPEC).unwrap();
        assert!(layout.final_entry(BASE + 1, 2).is_err());
    }

    #[cfg_attr(axtest, axtest::axtest)]
    #[cfg_attr(not(axtest), test)]
    fn accepts_dynamic_segment_with_trailing_bytes() {
        let mut bytes = Vec::new();
        for (tag, value) in [(7u64, RELA_VADDR), (8, 0x18), (9, RELA_SIZE as u64), (0, 0)] {
            bytes.extend_from_slice(&tag.to_le_bytes());
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.extend_from_slice(&[0xaa; 4]);
        let dynamic = Segment {
            vaddr: 0,
            memsz: bytes.len() as u64,
            file_offset: 0,
            filesz: bytes.len() as u64,
            flags: PF_R,
        };
        assert_eq!(
            parse_dynamic(&bytes.as_slice(), Some(&dynamic)).unwrap(),
            (RELA_VADDR, 0x18)
        );
    }
}
