//! The deliberately narrow ELF profile emitted by module/ and rust-lld.
//! This code only reads/writes bounded byte slices; it cannot execute a file.

use core::ops::Range;

use object::{
    LittleEndian as LE, elf, pod,
    read::elf::{Dyn, FileHeader, ProgramHeader},
};

pub(crate) const PAGE: usize = 4096;
const MAX_SIZE: usize = 1024 * 1024;
const TABLE_SIZE: usize = 24;
type Header = elf::FileHeader64<LE>;
type Rela = elf::Rela64<LE>;
type Symbol = elf::Sym64<LE>;
type Result<T> = core::result::Result<T, &'static str>;

struct Segment<'a> {
    offset: usize,
    data: &'a [u8],
    end: usize,
}

impl<'a> Segment<'a> {
    fn parse(ph: &elf::ProgramHeader64<LE>, file: &'a [u8]) -> Result<Self> {
        let offset = ph.p_vaddr(LE) as usize;
        let data = ph.data(LE, file).map_err(|_| "truncated LOAD")?;
        let size = ph.p_memsz(LE) as usize;
        let end = offset.checked_add(size).ok_or("LOAD overflow")?;
        if size == 0
            || end > MAX_SIZE
            || data.len() > size
            || ph.p_align(LE) != PAGE as u64
            || offset % PAGE != ph.p_offset(LE) as usize % PAGE
        {
            return Err("invalid LOAD size or alignment");
        }
        Ok(Self { offset, data, end })
    }

    fn pages(&self) -> Range<usize> {
        self.offset / PAGE * PAGE..self.end.next_multiple_of(PAGE)
    }

    fn file_range(&self, offset: usize, len: usize) -> Option<&'a [u8]> {
        let start = offset.checked_sub(self.offset)?;
        self.data.get(start..start.checked_add(len)?)
    }
}

pub(crate) struct Image<'a> {
    // The linker emits metadata, text, .data.rel.ro and private data/BSS.
    segments: [Segment<'a>; 4],
    abi: &'static [u8; 8],
    pub entry: usize,
    pub relocations: &'a [Rela],
}

impl<'a> Image<'a> {
    pub fn parse(file: &'a [u8], abi: &'static [u8; 8]) -> Result<Self> {
        let header = Header::parse(file).map_err(|_| "invalid ELF64")?;
        if !header.is_little_endian()
            || header.e_machine(LE) != elf::EM_AARCH64
            || header.e_type(LE) != elf::ET_DYN
            || header.e_version(LE) != 1
            || usize::from(header.e_ehsize(LE)) != size_of::<Header>()
        {
            return Err("expected little-endian AArch64 PIE");
        }
        let phdrs = header
            .program_headers(LE, file)
            .map_err(|_| "invalid program headers")?;
        let mut loads = phdrs.iter().filter(|p| p.p_type(LE) == elf::PT_LOAD);
        let mut next = |flags| {
            let ph = loads.next().ok_or("missing LOAD")?;
            if ph.p_flags(LE) != flags {
                return Err("unexpected LOAD permissions");
            }
            Segment::parse(ph, file)
        };
        let segments = [
            next(elf::PF_R)?,
            next(elf::PF_R | elf::PF_X)?,
            next(elf::PF_R | elf::PF_W)?,
            next(elf::PF_R | elf::PF_W)?,
        ];
        if phdrs.len() != 9
            || loads.next().is_some()
            || segments[0].offset != 0
            || segments[0].data.as_ptr() != file.as_ptr()
            || segments
                .windows(2)
                .any(|pair| pair[0].pages().end != pair[1].pages().start)
        {
            return Err("invalid or overlapping LOAD pages");
        }
        // In this profile the table is the entire .data.rel.ro, immediately
        // before .dynamic. Match the expected module *before* executing entry.
        let table = segments[2].offset;
        if !table.is_multiple_of(8) || !segments[2].data.starts_with(abi) {
            return Err("wrong module identity or unaligned interface");
        }
        let mut dynamic = None;
        let mut relro = false;
        for ph in phdrs {
            match ph.p_type(LE) {
                elf::PT_LOAD => {}
                elf::PT_PHDR | elf::PT_GNU_EH_FRAME if ph.p_flags(LE) == elf::PF_R => {}
                elf::PT_GNU_STACK if ph.p_flags(LE) == elf::PF_R | elf::PF_W => {}
                elf::PT_GNU_RELRO
                    if !relro
                        && ph.p_flags(LE) == elf::PF_R
                        && ph.p_vaddr(LE) as usize == table
                        && ph.p_memsz(LE) as usize == segments[2].end - table
                        && ph
                            .data(LE, file)
                            .is_ok_and(|b| core::ptr::eq(b, segments[2].data)) =>
                {
                    relro = true;
                }
                elf::PT_DYNAMIC if dynamic.is_none() => {
                    let bytes = segments[2]
                        .file_range(ph.p_vaddr(LE) as usize, ph.p_filesz(LE) as usize)
                        .ok_or("DYNAMIC outside RELRO")?;
                    if ph.p_flags(LE) != elf::PF_R | elf::PF_W
                        || ph.p_vaddr(LE) as usize != table + TABLE_SIZE
                        || ph.p_memsz(LE) != ph.p_filesz(LE)
                        || !core::ptr::eq(bytes, ph.data(LE, file).map_err(|_| "invalid DYNAMIC")?)
                        || !bytes.len().is_multiple_of(size_of::<elf::Dyn64<LE>>())
                    {
                        return Err("invalid DYNAMIC layout");
                    }
                    dynamic = ph.dynamic(LE, file).map_err(|_| "invalid DYNAMIC")?;
                }
                _ => return Err("unsupported program header"),
            }
        }
        if !relro {
            return Err("missing RELRO");
        }
        let entry = header.e_entry(LE) as usize;
        let relocations = check_dynamic(dynamic.ok_or("missing DYNAMIC")?, &segments, entry)?;
        Ok(Self {
            segments,
            abi,
            entry,
            relocations,
        })
    }

    pub fn size(&self) -> usize {
        self.segments[3].pages().end
    }

    pub fn pages(&self) -> [Range<usize>; 4] {
        self.segments.each_ref().map(Segment::pages)
    }

    pub fn materialize(&self, memory: &mut [u8], base: usize) -> Result<()> {
        if base == 0
            || !base.is_multiple_of(PAGE)
            || memory.len() != self.size()
            || base.checked_add(memory.len()).is_none()
        {
            return Err("invalid module mapping");
        }
        memory.fill(0); // including BSS, arena, queue and all page padding
        for segment in &self.segments {
            memory[segment.offset..segment.offset + segment.data.len()]
                .copy_from_slice(segment.data);
        }
        for rela in self.relocations {
            let offset = rela.r_offset.get(LE) as usize;
            let addend = rela.r_addend.get(LE) as usize;
            memory[offset..offset + 8].copy_from_slice(&(base + addend).to_le_bytes());
        }
        Ok(())
    }

    // Interpret the returned table as bytes, never as unchecked Rust fn pointers.
    pub fn interface(&self, memory: &[u8], base: usize, address: usize) -> Result<[usize; 2]> {
        let offset = address.checked_sub(base).ok_or("table below module")?;
        if offset != self.segments[2].offset
            || memory.len() != self.size()
            || &memory[offset..offset + 8] != self.abi
        {
            return Err("invalid module interface");
        }
        let mut callbacks = [0; 2];
        for (index, callback) in callbacks.iter_mut().enumerate() {
            let slot = offset + (index + 1) * 8;
            let value = usize::from_le_bytes(memory[slot..slot + 8].try_into().unwrap());
            let code = value.checked_sub(base).ok_or("callback below module")?;
            if self.relocations[index].r_addend.get(LE) as usize != code {
                return Err("unexpected callback address");
            }
            *callback = value;
        }
        Ok(callbacks)
    }
}

fn check_dynamic<'a>(
    dynamic: &[elf::Dyn64<LE>],
    segments: &[Segment<'a>; 4],
    entry: usize,
) -> Result<&'a [Rela]> {
    // Require all 13 distinct tags of this linker profile, excluding imports,
    // additional relocation streams, constructors and duplicate tags.
    let value = |tag| {
        dynamic
            .iter()
            .find(|d| d.d_tag(LE) == tag)
            .map(|d| d.d_val(LE) as usize)
            .ok_or("missing dynamic tag")
    };
    if dynamic.len() != 13
        || dynamic[12].d_tag(LE) != elf::DT_NULL
        || value(elf::DT_FLAGS_1)? != elf::DF_1_PIE.0 as usize
        || value(elf::DT_DEBUG)? != 0
        || value(elf::DT_RELACOUNT)? != 2
        || value(elf::DT_RELASZ)? != 2 * size_of::<Rela>()
        || value(elf::DT_RELAENT)? != size_of::<Rela>()
        || value(elf::DT_SYMENT)? != size_of::<Symbol>()
    {
        return Err("unsupported dynamic layout");
    }
    let data = |tag, size| {
        segments[0]
            .file_range(value(tag)?, size)
            .ok_or("dynamic data outside metadata")
    };
    data(elf::DT_GNU_HASH, 16)?;
    data(elf::DT_HASH, 8)?;
    let strings = data(elf::DT_STRTAB, value(elf::DT_STRSZ)?)?;
    let symbols: &[Symbol] =
        pod::slice_from_all_bytes(data(elf::DT_SYMTAB, 4 * size_of::<Symbol>())?)
            .map_err(|_| "invalid symbol table")?;
    let relocations: &[Rela] =
        pod::slice_from_all_bytes(data(elf::DT_RELA, 2 * size_of::<Rela>())?)
            .map_err(|_| "invalid RELA")?;

    // An aligned address in .text is not enough: bind each call to its own
    // defined function, never to the other callback or a mid-function gadget.
    let mut exports = [0; 3];
    for symbol in &symbols[1..] {
        let name = strings
            .get(symbol.st_name.get(LE) as usize..)
            .ok_or("invalid symbol name")?;
        let index = if name.starts_with(b"component_entry\0") {
            0
        } else if name.starts_with(b"component_initialize\0") {
            1
        } else if name.starts_with(b"component_shutdown\0") {
            2
        } else {
            return Err("unexpected export");
        };
        let offset = symbol.st_value.get(LE) as usize;
        let size = symbol.st_size.get(LE) as usize;
        if symbol.st_type() != elf::STT_FUNC
            || symbol.st_bind() != elf::STB_GLOBAL
            || symbol.st_shndx.get(LE) == elf::SHN_UNDEF
            || !offset.is_multiple_of(4)
            || size < 4
            || segments[1].file_range(offset, size).is_none()
            || exports[index] != 0
            || exports.contains(&offset)
        {
            return Err("invalid or duplicate code export");
        }
        exports[index] = offset;
    }
    if entry != exports[0] {
        return Err("entry does not match component_entry");
    }
    for (i, rela) in relocations.iter().enumerate() {
        if rela.r_type(LE, false) != elf::R_AARCH64_RELATIVE
            || rela.r_sym(LE, false) != 0
            || rela.r_offset.get(LE) as usize != segments[2].offset + (i + 1) * 8
            || rela.r_addend.get(LE) as usize != exports[i + 1]
        {
            return Err("invalid interface relocation");
        }
    }
    Ok(relocations)
}

#[cfg(test)]
mod tests;
