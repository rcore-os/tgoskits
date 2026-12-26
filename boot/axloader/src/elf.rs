//! Pure ELF64 validation shared by the loader frontends.

extern crate alloc;

use alloc::{string::ToString, vec::Vec};

use httpboot_protocol::DeviceOperationError;
use thiserror::Error;

use crate::{
    boot_job::operation_error,
    target::{RelocationSpec, TargetSpec, ranges_overlap},
};

/// The executable flag from an ELF program header.
pub const ELF_PF_X: u32 = 1;
const ELF_PF_W: u32 = 2;
/// Both EFI frontends place ELF images on four-KiB pages.
pub const EFI_PAGE_SIZE: u64 = 4096;

const ELF_MAGIC: &[u8; 4] = b"\x7fELF";
const ELF_CLASS_64: u8 = 2;
const ELF_DATA_LSB: u8 = 1;
const ELF_VERSION_CURRENT: u8 = 1;
const PT_LOAD: u32 = 1;
const SHT_SYMTAB: u32 = 2;
const SHT_RELA: u32 = 4;
const SHT_REL: u32 = 9;
const SHT_DYNSYM: u32 = 11;
const SHT_STRTAB: u32 = 3;
const SHT_RELR: u32 = 19;
const SHF_ALLOC: u64 = 2;
const ELF64_RELA_SIZE: usize = 24;
const ELF64_RELOCATION_SIZE: u64 = 8;
const ELF_RELOCATION_NONE: u32 = 0;

/// Errors encountered while validating an EFI ELF image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ElfError {
    /// The input is shorter than the 64-byte ELF64 header.
    #[error("ELF image is too small")]
    TooSmall,
    /// The ELF identification bytes do not contain the ELF magic value.
    #[error("invalid ELF magic")]
    BadMagic,
    /// The image is not 64-bit ELF.
    #[error("only ELF64 is supported")]
    UnsupportedClass,
    /// The image is not little-endian.
    #[error("only little-endian ELF images are supported")]
    UnsupportedEndian,
    /// The ELF identification or header version is not the current version.
    #[error("unsupported ELF version")]
    UnsupportedVersion,
    /// The image targets a different machine than the loader contract.
    #[error(
        "ELF e_machine={actual} does not match the loader target (expected e_machine={expected})"
    )]
    UnsupportedMachine {
        /// The `e_machine` value found in the ELF header.
        actual: u16,
        /// The `e_machine` value required by the loader target.
        expected: u16,
    },
    /// An ELF header offset is outside the range addressable by the host.
    #[error("ELF header offset is outside the image")]
    HeaderRange,
    /// The program-header table or one of its entries is outside the image.
    #[error("ELF program header table is outside the image")]
    ProgramHeaderRange,
    /// The image contains no loadable `PT_LOAD` program headers.
    #[error("ELF image has no loadable segments")]
    LoadSegmentMissing,
    /// A loadable segment has invalid sizes or file bounds, or overlaps another segment.
    #[error("invalid or overlapping ELF load segment")]
    SegmentRange,
    /// A load-segment address range or page count overflows its representation.
    #[error("ELF load segment address overflows")]
    SegmentAddressOverflow,
    /// The symbol or string table is outside the image, misaligned, or malformed.
    #[error("ELF symbol table is outside the image or malformed")]
    SymbolTableRange,
    /// A loadable relocation section or its linker-defined table does not match loaded bytes.
    #[error("ELF relocation section does not match its loaded file range")]
    RelocationSectionRange,
    /// A relocation target is outside a writable segment, misaligned, or overlaps its table,
    /// or the layout maps virtual and physical addresses differently.
    #[error(
        "ELF relocation target is not an aligned write within a writable load segment disjoint \
         from relocation records"
    )]
    RelocationTargetRange,
    /// The image contains a dynamic relocation kind or type unsupported by the target.
    #[error("ELF image uses an unsupported dynamic relocation")]
    UnsupportedRelocation,
    /// The target's required EFI entry symbol is absent from the ELF symbol tables.
    #[error("required EFI entry symbol `{symbol}` is missing")]
    EntrySymbolMissing {
        /// Name of the missing entry symbol required by the target.
        symbol: &'static str,
    },
    /// The entry symbol does not resolve to an aligned, file-backed address in an
    /// executable load segment.
    #[error("EFI entry symbol `{symbol}` is not in an executable load segment")]
    EntryNotExecutable {
        /// Name of the entry symbol that failed executable mapping.
        symbol: &'static str,
    },
}

impl ElfError {
    /// Converts a parser failure into the device control-plane error contract
    /// while retaining the complete underlying diagnostic.
    pub fn device_error(self) -> DeviceOperationError {
        let code = match &self {
            Self::UnsupportedMachine { .. } => "elf_machine_mismatch",
            Self::EntrySymbolMissing { .. } => "efi_entry_missing",
            Self::EntryNotExecutable { .. } => "efi_entry_not_executable",
            _ => "invalid_elf",
        };
        operation_error(code, self.to_string())
    }
}

/// A validated ELF64 PT_LOAD segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadSegment {
    /// Offset of the segment's file-backed bytes in the ELF file.
    pub file_offset: u64,
    /// Link-time virtual address at which the segment is mapped.
    pub virtual_address: u64,
    /// Physical load address declared by the segment header.
    pub physical_address: u64,
    /// Number of bytes copied from the ELF file into the segment.
    pub file_size: u64,
    /// In-memory size of the segment, including zero-filled tail bytes.
    pub memory_size: u64,
    /// ELF program-header permission flags, such as [`ELF_PF_X`].
    pub flags: u32,
}

/// A validated EFI ELF image, expressed at its link-time physical addresses.
///
/// Allocation, copying, cache maintenance, and target-specific load bias remain
/// owned by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElfImage {
    segments: Vec<LoadSegment>,
    entry_point: u64,
    link_load_address: u64,
    load_end: u64,
    page_count: usize,
}

impl ElfImage {
    /// Validates an ELF64 image against a target contract and resolves its EFI
    /// entry symbol to an executable PT_LOAD mapping.
    pub fn parse(image: &[u8], spec: TargetSpec) -> Result<Self, ElfError> {
        let header = Elf64Header::read(image).ok_or(ElfError::TooSmall)?;
        validate_header(&header, spec)?;
        let segments = load_segments(image, &header)?;
        validate_dynamic_relocations(image, &header, &segments, spec.relocation())?;

        let first_physical_address = segments
            .iter()
            .map(|segment| segment.physical_address)
            .min()
            .ok_or(ElfError::LoadSegmentMissing)?;
        let last_physical_end = segments
            .iter()
            .try_fold(0_u64, |last, segment| {
                segment
                    .physical_address
                    .checked_add(segment.memory_size)
                    .map(|end| last.max(end))
            })
            .ok_or(ElfError::SegmentAddressOverflow)?;
        let link_load_address = align_down(first_physical_address);
        let load_end = align_up(last_physical_end).ok_or(ElfError::SegmentAddressOverflow)?;
        if load_end < link_load_address {
            return Err(ElfError::SegmentAddressOverflow);
        }
        let span = load_end - link_load_address;
        let page_count =
            usize::try_from(span / EFI_PAGE_SIZE).map_err(|_| ElfError::SegmentAddressOverflow)?;

        let entry_symbol = find_symbol(image, &header, spec.entry_symbol)?.ok_or(
            ElfError::EntrySymbolMissing {
                symbol: spec.entry_symbol,
            },
        )?;
        let entry_point =
            virtual_to_executable_physical(entry_symbol, &segments, spec.entry_alignment()).ok_or(
                ElfError::EntryNotExecutable {
                    symbol: spec.entry_symbol,
                },
            )?;

        Ok(Self {
            segments,
            entry_point,
            link_load_address,
            load_end,
            page_count,
        })
    }

    /// Returns validated PT_LOAD segments sorted by physical address.
    pub fn segments(&self) -> &[LoadSegment] {
        &self.segments
    }

    /// Returns the entry point in the image's link-time physical address space.
    pub fn entry_point(&self) -> u64 {
        self.entry_point
    }

    /// Returns the page-aligned first link-time physical load address.
    pub fn link_load_address(&self) -> u64 {
        self.link_load_address
    }

    /// Returns the page-aligned exclusive end of the link-time load span.
    pub fn load_end(&self) -> u64 {
        self.load_end
    }

    /// Returns the number of four-KiB pages occupied by the image.
    pub fn page_count(&self) -> usize {
        self.page_count
    }
}

#[derive(Debug, Clone, Copy)]
struct Elf64Header {
    ident: [u8; 7],
    class: u8,
    data: u8,
    ident_version: u8,
    machine: u16,
    version: u32,
    program_header_offset: u64,
    section_header_offset: u64,
    program_header_size: u16,
    program_header_count: u16,
    section_header_size: u16,
    section_header_count: u16,
}

impl Elf64Header {
    fn read(image: &[u8]) -> Option<Self> {
        if image.len() < ELF64_HEADER_SIZE {
            return None;
        }
        let mut ident = [0; 7];
        ident.copy_from_slice(image.get(..7)?);
        Some(Self {
            ident,
            class: *image.get(4)?,
            data: *image.get(5)?,
            ident_version: *image.get(6)?,
            machine: read_u16(image, 18)?,
            version: read_u32(image, 20)?,
            program_header_offset: read_u64(image, 32)?,
            section_header_offset: read_u64(image, 40)?,
            program_header_size: read_u16(image, 54)?,
            program_header_count: read_u16(image, 56)?,
            section_header_size: read_u16(image, 58)?,
            section_header_count: read_u16(image, 60)?,
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct Elf64ProgramHeader {
    segment_type: u32,
    flags: u32,
    file_offset: u64,
    virtual_address: u64,
    physical_address: u64,
    file_size: u64,
    memory_size: u64,
}

impl Elf64ProgramHeader {
    fn read(image: &[u8], offset: usize) -> Option<Self> {
        Some(Self {
            segment_type: read_u32(image, offset)?,
            flags: read_u32(image, offset.checked_add(4)?)?,
            file_offset: read_u64(image, offset.checked_add(8)?)?,
            virtual_address: read_u64(image, offset.checked_add(16)?)?,
            physical_address: read_u64(image, offset.checked_add(24)?)?,
            file_size: read_u64(image, offset.checked_add(32)?)?,
            memory_size: read_u64(image, offset.checked_add(40)?)?,
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct Elf64SectionHeader {
    section_type: u32,
    flags: u64,
    address: u64,
    data_offset: u64,
    data_size: u64,
    link: u32,
    entry_size: u64,
}

impl Elf64SectionHeader {
    fn read(image: &[u8], offset: usize) -> Option<Self> {
        Some(Self {
            section_type: read_u32(image, offset.checked_add(4)?)?,
            flags: read_u64(image, offset.checked_add(8)?)?,
            address: read_u64(image, offset.checked_add(16)?)?,
            data_offset: read_u64(image, offset.checked_add(24)?)?,
            data_size: read_u64(image, offset.checked_add(32)?)?,
            link: read_u32(image, offset.checked_add(40)?)?,
            entry_size: read_u64(image, offset.checked_add(56)?)?,
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct Elf64Symbol {
    name_offset: u32,
    value: u64,
}

impl Elf64Symbol {
    fn read(image: &[u8], offset: usize) -> Option<Self> {
        Some(Self {
            name_offset: read_u32(image, offset)?,
            value: read_u64(image, offset.checked_add(8)?)?,
        })
    }
}

fn validate_header(header: &Elf64Header, spec: TargetSpec) -> Result<(), ElfError> {
    if header.ident[..4] != *ELF_MAGIC {
        return Err(ElfError::BadMagic);
    }
    if header.class != ELF_CLASS_64 {
        return Err(ElfError::UnsupportedClass);
    }
    if header.data != ELF_DATA_LSB {
        return Err(ElfError::UnsupportedEndian);
    }
    if header.ident_version != ELF_VERSION_CURRENT
        || header.version != u32::from(ELF_VERSION_CURRENT)
    {
        return Err(ElfError::UnsupportedVersion);
    }
    if !spec.matches_machine(header.machine) {
        return Err(ElfError::UnsupportedMachine {
            actual: header.machine,
            expected: spec.machine,
        });
    }
    Ok(())
}

fn load_segments(image: &[u8], header: &Elf64Header) -> Result<Vec<LoadSegment>, ElfError> {
    if usize::from(header.program_header_size) != ELF64_PROGRAM_HEADER_SIZE {
        return Err(ElfError::ProgramHeaderRange);
    }
    let table_offset =
        usize::try_from(header.program_header_offset).map_err(|_| ElfError::HeaderRange)?;
    let entry_size = usize::from(header.program_header_size);
    let table_size = usize::from(header.program_header_count)
        .checked_mul(entry_size)
        .ok_or(ElfError::ProgramHeaderRange)?;
    let table_end = table_offset
        .checked_add(table_size)
        .ok_or(ElfError::ProgramHeaderRange)?;
    if table_end > image.len() {
        return Err(ElfError::ProgramHeaderRange);
    }

    let mut segments = Vec::new();
    for index in 0..usize::from(header.program_header_count) {
        let offset = table_offset + index * entry_size;
        let header = Elf64ProgramHeader::read(image, offset).ok_or(ElfError::ProgramHeaderRange)?;
        if header.segment_type != PT_LOAD {
            continue;
        }
        if header.memory_size == 0 {
            return Err(ElfError::SegmentRange);
        }
        if header.file_size > header.memory_size {
            return Err(ElfError::SegmentRange);
        }
        let file_start = usize::try_from(header.file_offset).map_err(|_| ElfError::SegmentRange)?;
        let file_size = usize::try_from(header.file_size).map_err(|_| ElfError::SegmentRange)?;
        let file_end = file_start
            .checked_add(file_size)
            .ok_or(ElfError::SegmentRange)?;
        if file_end > image.len() {
            return Err(ElfError::SegmentRange);
        }
        let virtual_end = header
            .virtual_address
            .checked_add(header.memory_size)
            .ok_or(ElfError::SegmentAddressOverflow)?;
        if virtual_end <= header.virtual_address {
            return Err(ElfError::SegmentAddressOverflow);
        }
        segments.push(LoadSegment {
            file_offset: header.file_offset,
            virtual_address: header.virtual_address,
            physical_address: header.physical_address,
            file_size: header.file_size,
            memory_size: header.memory_size,
            flags: header.flags,
        });
    }

    if segments.is_empty() {
        return Err(ElfError::LoadSegmentMissing);
    }
    segments.sort_by_key(|segment| segment.physical_address);
    if segments.windows(2).any(|pair| {
        ranges_overlap(
            pair[0].physical_address,
            pair[0].memory_size,
            pair[1].physical_address,
        )
    }) {
        return Err(ElfError::SegmentRange);
    }
    Ok(segments)
}

fn validate_dynamic_relocations(
    image: &[u8],
    header: &Elf64Header,
    segments: &[LoadSegment],
    policy: Option<RelocationSpec>,
) -> Result<(), ElfError> {
    let Some(policy) = policy else {
        return Ok(());
    };
    // Native RISC-V and LoongArch allocate and copy PT_LOAD ranges by `p_paddr`,
    // while someboot applies RELA to `r_offset + load_offset`. Their linker ABIs
    // emit identical virtual and physical addresses; other layouts can move a
    // checked relocation target outside the populated writable segment.
    if segments
        .iter()
        .any(|segment| segment.virtual_address != segment.physical_address)
    {
        return Err(ElfError::RelocationTargetRange);
    }
    let section_count = usize::from(header.section_header_count);
    if section_count == 0 {
        // Entry symbol resolution rejects stripped images after validation.
        return Ok(());
    }
    let section_size = usize::from(header.section_header_size);
    if section_size < ELF64_SECTION_HEADER_SIZE {
        return Err(ElfError::RelocationSectionRange);
    }
    let table_offset = usize::try_from(header.section_header_offset)
        .map_err(|_| ElfError::RelocationSectionRange)?;
    let table_size = section_count
        .checked_mul(section_size)
        .ok_or(ElfError::RelocationSectionRange)?;
    let table_end = table_offset
        .checked_add(table_size)
        .ok_or(ElfError::RelocationSectionRange)?;
    if table_end > image.len() {
        return Err(ElfError::RelocationSectionRange);
    }

    // someboot consumes the linker-defined range, independently of section
    // types. Validate the bytes copied to that range even if its section was
    // removed or relabelled by the producer.
    let start =
        find_symbol(image, header, "__rela_dyn_begin")?.ok_or(ElfError::RelocationSectionRange)?;
    let end =
        find_symbol(image, header, "__rela_dyn_end")?.ok_or(ElfError::RelocationSectionRange)?;
    let size = end
        .checked_sub(start)
        .ok_or(ElfError::RelocationSectionRange)?;
    if !start.is_multiple_of(ELF64_RELOCATION_SIZE) || !size.is_multiple_of(ELF64_RELA_SIZE as u64)
    {
        return Err(ElfError::RelocationSectionRange);
    }
    let file_start = if size == 0 {
        0
    } else {
        segments
            .iter()
            .find_map(|segment| {
                let offset = start.checked_sub(segment.virtual_address)?;
                if offset.checked_add(size)? > segment.file_size {
                    return None;
                }
                segment.file_offset.checked_add(offset)
            })
            .ok_or(ElfError::RelocationSectionRange)?
    };
    let records =
        section_bytes(image, file_start, size).map_err(|_| ElfError::RelocationSectionRange)?;

    for index in 0..section_count {
        let section = Elf64SectionHeader::read(image, table_offset + index * section_size)
            .ok_or(ElfError::RelocationSectionRange)?;
        if !matches!(section.section_type, SHT_RELA | SHT_REL | SHT_RELR) || section.data_size == 0
        {
            continue;
        }
        let section_file_end = section
            .data_offset
            .checked_add(section.data_size)
            .ok_or(ElfError::RelocationSectionRange)?;
        let file_intersects_load = segments.iter().any(|segment| {
            segment.file_size != 0
                && segment.file_offset < section_file_end
                && segment
                    .file_offset
                    .checked_add(segment.file_size)
                    .is_some_and(|segment_file_end| section.data_offset < segment_file_end)
        });
        if section.flags & SHF_ALLOC == 0 && !file_intersects_load {
            continue;
        }
        if section.section_type != SHT_RELA {
            return Err(ElfError::UnsupportedRelocation);
        }
        // Every loaded RELA section must describe whole records at the
        // corresponding offset in the one table consumed by someboot.
        let offset = section
            .address
            .checked_sub(start)
            .ok_or(ElfError::RelocationSectionRange)?;
        if (section.entry_size != 0 && section.entry_size != ELF64_RELA_SIZE as u64)
            || !offset.is_multiple_of(ELF64_RELA_SIZE as u64)
            || !section.data_size.is_multiple_of(ELF64_RELA_SIZE as u64)
            || section
                .address
                .checked_add(section.data_size)
                .is_none_or(|limit| limit > end)
            || file_start.checked_add(offset) != Some(section.data_offset)
        {
            return Err(ElfError::RelocationSectionRange);
        }
    }

    // Validate the copied table once, including any records without section headers.
    for record in records.as_chunks::<ELF64_RELA_SIZE>().0 {
        let info = read_u64(record, 8).ok_or(ElfError::RelocationSectionRange)?;
        if info as u32 == ELF_RELOCATION_NONE {
            continue;
        }
        if info != u64::from(policy.relative) {
            return Err(ElfError::UnsupportedRelocation);
        }
        let target = read_u64(record, 0).ok_or(ElfError::RelocationSectionRange)?;
        let target_end = target
            .checked_add(ELF64_RELOCATION_SIZE)
            .ok_or(ElfError::RelocationTargetRange)?;
        if !relocation_target_is_writable(target, target_end, segments)
            || (target < end && start < target_end)
        {
            return Err(ElfError::RelocationTargetRange);
        }
    }
    Ok(())
}

fn relocation_target_is_writable(target: u64, target_end: u64, segments: &[LoadSegment]) -> bool {
    if !target.is_multiple_of(ELF64_RELOCATION_SIZE) {
        return false;
    }
    segments.iter().any(|segment| {
        segment.flags & ELF_PF_W != 0
            && target >= segment.virtual_address
            && segment
                .virtual_address
                .checked_add(segment.memory_size)
                .is_some_and(|segment_end| target_end <= segment_end)
    })
}

fn find_symbol(image: &[u8], header: &Elf64Header, name: &str) -> Result<Option<u64>, ElfError> {
    let section_count = usize::from(header.section_header_count);
    if section_count == 0 {
        return Ok(None);
    }
    let section_size = usize::from(header.section_header_size);
    if section_size < ELF64_SECTION_HEADER_SIZE {
        return Err(ElfError::SymbolTableRange);
    }
    let table_offset =
        usize::try_from(header.section_header_offset).map_err(|_| ElfError::SymbolTableRange)?;
    let table_size = section_count
        .checked_mul(section_size)
        .ok_or(ElfError::SymbolTableRange)?;
    let table_end = table_offset
        .checked_add(table_size)
        .ok_or(ElfError::SymbolTableRange)?;
    if table_end > image.len() {
        return Err(ElfError::SymbolTableRange);
    }

    for index in 0..section_count {
        let section = Elf64SectionHeader::read(image, table_offset + index * section_size)
            .ok_or(ElfError::SymbolTableRange)?;
        if section.section_type != SHT_SYMTAB && section.section_type != SHT_DYNSYM {
            continue;
        }
        let string_index = usize::try_from(section.link).map_err(|_| ElfError::SymbolTableRange)?;
        if string_index >= section_count {
            return Err(ElfError::SymbolTableRange);
        }
        let string_section =
            Elf64SectionHeader::read(image, table_offset + string_index * section_size)
                .ok_or(ElfError::SymbolTableRange)?;
        if string_section.section_type != SHT_STRTAB {
            return Err(ElfError::SymbolTableRange);
        }
        let symbols = section_bytes(image, section.data_offset, section.data_size)?;
        let strings = section_bytes(image, string_section.data_offset, string_section.data_size)?;
        let entry_size = if section.entry_size == 0 {
            ELF64_SYMBOL_SIZE
        } else {
            section.entry_size
        };
        if entry_size < ELF64_SYMBOL_SIZE {
            return Err(ElfError::SymbolTableRange);
        }
        let entry_size = usize::try_from(entry_size).map_err(|_| ElfError::SymbolTableRange)?;
        if symbols.len() % entry_size != 0 {
            return Err(ElfError::SymbolTableRange);
        }
        let mut offset = 0usize;
        while offset < symbols.len() {
            let symbol = Elf64Symbol::read(symbols, offset).ok_or(ElfError::SymbolTableRange)?;
            let name_offset =
                usize::try_from(symbol.name_offset).map_err(|_| ElfError::SymbolTableRange)?;
            if cstr_at(strings, name_offset).is_some_and(|symbol_name| symbol_name == name) {
                return Ok(Some(symbol.value));
            }
            offset += entry_size;
        }
    }
    Ok(None)
}

fn section_bytes(image: &[u8], offset: u64, size: u64) -> Result<&[u8], ElfError> {
    let start = usize::try_from(offset).map_err(|_| ElfError::SymbolTableRange)?;
    let len = usize::try_from(size).map_err(|_| ElfError::SymbolTableRange)?;
    let end = start.checked_add(len).ok_or(ElfError::SymbolTableRange)?;
    image.get(start..end).ok_or(ElfError::SymbolTableRange)
}

fn cstr_at(bytes: &[u8], offset: usize) -> Option<&str> {
    let tail = bytes.get(offset..)?;
    let len = tail.iter().position(|byte| *byte == 0)?;
    core::str::from_utf8(&tail[..len]).ok()
}

fn virtual_to_executable_physical(
    value: u64,
    segments: &[LoadSegment],
    alignment: u64,
) -> Option<u64> {
    segments.iter().find_map(|segment| {
        let offset = value.checked_sub(segment.virtual_address)?;
        let entry = segment.physical_address.checked_add(offset)?;
        (segment.flags & ELF_PF_X != 0
            && entry.is_multiple_of(alignment)
            && offset.checked_add(alignment)? <= segment.file_size)
            .then_some(entry)
    })
}

fn align_up(value: u64) -> Option<u64> {
    value
        .checked_add(EFI_PAGE_SIZE - 1)
        .map(|value| value & !(EFI_PAGE_SIZE - 1))
}

fn align_down(value: u64) -> u64 {
    value & !(EFI_PAGE_SIZE - 1)
}

fn read_u16(image: &[u8], offset: usize) -> Option<u16> {
    let bytes = image.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_u32(image: &[u8], offset: usize) -> Option<u32> {
    let bytes = image.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_u64(image: &[u8], offset: usize) -> Option<u64> {
    let bytes = image.get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;

    use super::{
        ELF_PF_X, ELF64_RELA_SIZE, ElfError, ElfImage, SHF_ALLOC, SHT_REL, SHT_RELA, SHT_RELR,
    };
    use crate::target::{LOONGARCH64_EFI, LOONGARCH64_UEFI, RISCV64_EFI, TargetSpec, X86_64};

    struct TestSegment {
        flags: u32,
        virtual_address: u64,
        physical_address: u64,
        memory_size: u64,
    }

    fn write_u16(image: &mut [u8], offset: usize, value: u16) {
        image[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn write_u32(image: &mut [u8], offset: usize, value: u32) {
        image[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn write_u64(image: &mut [u8], offset: usize, value: u64) {
        image[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn align_mut(image: &mut Vec<u8>, alignment: usize) -> usize {
        while image.len() % alignment != 0 {
            image.push(0);
        }
        image.len()
    }

    fn test_elf(spec: TargetSpec, segments: &[TestSegment]) -> Vec<u8> {
        let mut image = vec![0; 64 + segments.len() * 56];
        image[..4].copy_from_slice(b"\x7fELF");
        image[4] = 2;
        image[5] = 1;
        image[6] = 1;
        write_u16(&mut image, 16, 2);
        write_u16(&mut image, 18, spec.machine);
        write_u32(&mut image, 20, 1);
        write_u64(&mut image, 32, 64);
        write_u16(&mut image, 52, 64);
        write_u16(&mut image, 54, 56);
        write_u16(&mut image, 56, segments.len() as u16);
        write_u16(&mut image, 58, 64);
        write_u16(&mut image, 60, 3);

        let first_offset = image.len() as u64;
        for (index, segment) in segments.iter().enumerate() {
            let offset = 64 + index * 56;
            write_u32(&mut image, offset, 1);
            write_u32(&mut image, offset + 4, segment.flags);
            write_u64(&mut image, offset + 8, first_offset + (index as u64) * 16);
            write_u64(&mut image, offset + 16, segment.virtual_address);
            write_u64(&mut image, offset + 24, segment.physical_address);
            write_u64(&mut image, offset + 32, 16);
            write_u64(&mut image, offset + 40, segment.memory_size);
            write_u64(&mut image, offset + 48, 1);
        }
        for _ in 0..segments.len() {
            image.extend_from_slice(&[0x90; 16]);
        }

        let symbol_offset = align_mut(&mut image, 8);
        image.extend_from_slice(&[0; 24]);
        let mut strings = alloc::vec![0];
        for name in [spec.entry_symbol, "__rela_dyn_begin", "__rela_dyn_end"] {
            let mut symbol = [0; 24];
            symbol[0..4].copy_from_slice(&(strings.len() as u32).to_le_bytes());
            symbol[8..16].copy_from_slice(&segments[0].virtual_address.to_le_bytes());
            image.extend_from_slice(&symbol);
            strings.extend_from_slice(name.as_bytes());
            strings.push(0);
        }
        let string_offset = image.len();
        let string_size = strings.len() as u64;
        image.extend_from_slice(&strings);

        let section_offset = align_mut(&mut image, 8);
        image.resize(section_offset + 3 * 64, 0);
        write_u64(&mut image, 40, section_offset as u64);
        let symbol_section = section_offset + 64;
        write_u32(&mut image, symbol_section + 4, 2);
        write_u64(&mut image, symbol_section + 24, symbol_offset as u64);
        write_u64(&mut image, symbol_section + 32, 96);
        write_u32(&mut image, symbol_section + 40, 2);
        write_u32(&mut image, symbol_section + 44, 1);
        write_u64(&mut image, symbol_section + 56, 24);
        let string_section = section_offset + 128;
        write_u32(&mut image, string_section + 4, 3);
        write_u64(&mut image, string_section + 24, string_offset as u64);
        write_u64(&mut image, string_section + 32, string_size);
        image
    }

    fn parse(spec: TargetSpec, segments: &[TestSegment]) -> Result<ElfImage, ElfError> {
        let image = test_elf(spec, segments);
        ElfImage::parse(&image, spec)
    }

    fn executable_segment(spec: TargetSpec) -> TestSegment {
        let address = if spec.load_address.is_some() {
            spec.link_address.unwrap()
        } else {
            0x10_0128
        };
        TestSegment {
            flags: ELF_PF_X | 4,
            virtual_address: address,
            physical_address: address,
            memory_size: 0x2000,
        }
    }

    #[test]
    fn target_images_parse_link_time_layout() {
        for spec in [X86_64, RISCV64_EFI, LOONGARCH64_EFI, LOONGARCH64_UEFI] {
            let image = parse(spec, &[executable_segment(spec)]).unwrap();
            let expected_link = if spec.load_address.is_some() {
                spec.link_address.unwrap()
            } else {
                0x10_0000
            };
            let expected_entry = if spec.load_address.is_some() {
                spec.link_address.unwrap()
            } else {
                0x10_0128
            };
            let (expected_end, expected_pages) = if spec.load_address.is_some() {
                (expected_link + 0x2000, 2)
            } else {
                (expected_link + 0x3000, 3)
            };
            assert_eq!(image.entry_point(), expected_entry);
            assert_eq!(image.link_load_address(), expected_link);
            assert_eq!(image.load_end(), expected_end);
            assert_eq!(image.page_count(), expected_pages);
            assert_eq!(image.segments().len(), 1);
            assert!(image.segments()[0].flags & ELF_PF_X != 0);
        }
        for spec in [X86_64, LOONGARCH64_EFI] {
            let mut segment = executable_segment(spec);
            segment.physical_address += 0x1000;
            assert!(parse(spec, &[segment]).is_ok());
        }
    }

    #[test]
    fn wrong_machine_is_rejected_with_actual_and_expected_values() {
        let mut image = test_elf(X86_64, &[executable_segment(X86_64)]);
        write_u16(&mut image, 18, LOONGARCH64_EFI.machine);
        let error = ElfImage::parse(&image, X86_64).unwrap_err();
        assert_eq!(
            error,
            ElfError::UnsupportedMachine {
                actual: LOONGARCH64_EFI.machine,
                expected: X86_64.machine,
            }
        );
        assert!(error.to_string().contains("e_machine=258"));
        assert!(error.to_string().contains("expected e_machine=62"));
        assert_eq!(error.device_error().code, "elf_machine_mismatch");
    }

    #[test]
    fn entry_symbol_must_map_to_an_executable_load_segment() {
        let mut segment = executable_segment(X86_64);
        segment.flags = 4;
        let error = parse(X86_64, &[segment]).unwrap_err();
        assert_eq!(
            error,
            ElfError::EntryNotExecutable {
                symbol: X86_64.entry_symbol
            }
        );
        assert_eq!(error.device_error().code, "efi_entry_not_executable");

        let mut image = test_elf(X86_64, &[executable_segment(X86_64)]);
        let section_offset = read_test_u64(&image, 40) as usize;
        let symbol_section = section_offset + 64;
        write_u32(&mut image, symbol_section + 4, 1);
        let error = ElfImage::parse(&image, X86_64).unwrap_err();
        assert_eq!(
            error,
            ElfError::EntrySymbolMissing {
                symbol: X86_64.entry_symbol
            }
        );
        assert_eq!(error.device_error().code, "efi_entry_missing");

        let spec = RISCV64_EFI;
        let mut image = test_elf(spec, &[executable_segment(spec)]);
        let sections = read_test_u64(&image, 40) as usize;
        let symbols = read_test_u64(&image, sections + 64 + 24) as usize;
        let value = symbols + 24 + 8;
        let base = read_test_u64(&image, value);
        // A symbol can be inside PF_X but in its zero-filled tail, or
        // misaligned for the target instruction stream.
        for offset in [16, 1] {
            write_u64(&mut image, value, base + offset);
            assert_eq!(
                ElfImage::parse(&image, spec).unwrap_err(),
                ElfError::EntryNotExecutable {
                    symbol: spec.entry_symbol
                }
            );
        }
    }

    fn native_relocation_image(
        spec: TargetSpec,
        relocation_info: u64,
        target_segment_flags: u32,
        relocation_target: u64,
        target_physical_address: u64,
    ) -> Vec<u8> {
        let mut executable = executable_segment(spec);
        executable.virtual_address = 0x10_0120;
        executable.physical_address = executable.virtual_address;
        let executable_virtual_address = executable.virtual_address;
        let target = TestSegment {
            flags: target_segment_flags,
            virtual_address: 0x10_3000,
            physical_address: target_physical_address,
            memory_size: 32,
        };
        let mut image = test_elf(spec, &[executable, target]);
        let first_segment = 64;
        write_u64(&mut image, first_segment + 32, ELF64_RELA_SIZE as u64);
        let relocation_offset = 64 + 2 * 56;
        write_u64(&mut image, relocation_offset, relocation_target);
        write_u64(&mut image, relocation_offset + 8, relocation_info);
        write_u64(&mut image, relocation_offset + 16, 0x10_0000);

        let section_offset = read_test_u64(&image, 40) as usize;
        image.resize(section_offset + 4 * 64, 0);
        write_u16(&mut image, 60, 4);
        let relocation_section = section_offset + 3 * 64;
        write_u32(&mut image, relocation_section + 4, SHT_RELA);
        write_u64(&mut image, relocation_section + 8, SHF_ALLOC);
        write_u64(
            &mut image,
            relocation_section + 16,
            executable_virtual_address,
        );
        write_u64(
            &mut image,
            relocation_section + 24,
            relocation_offset as u64,
        );
        write_u64(&mut image, relocation_section + 32, ELF64_RELA_SIZE as u64);
        write_u64(&mut image, relocation_section + 56, ELF64_RELA_SIZE as u64);
        set_relocation_bounds(
            &mut image,
            executable_virtual_address,
            executable_virtual_address + ELF64_RELA_SIZE as u64,
        );
        image
    }

    fn set_relocation_bounds(image: &mut [u8], start: u64, end: u64) {
        let section_offset = read_test_u64(image, 40) as usize;
        let symbol_offset = read_test_u64(image, section_offset + 64 + 24) as usize;
        write_u64(image, symbol_offset + 2 * 24 + 8, start);
        write_u64(image, symbol_offset + 3 * 24 + 8, end);
    }

    fn relocation_section_header_offset(image: &[u8]) -> usize {
        read_test_u64(image, 40) as usize + 3 * 64
    }

    fn clear_relocation_section_alloc(image: &mut [u8]) {
        let relocation_section = relocation_section_header_offset(image);
        write_u64(image, relocation_section + 8, 0);
    }

    #[test]
    fn native_relocations_allow_only_relative_and_none_entries() {
        for spec in [LOONGARCH64_UEFI, RISCV64_EFI] {
            for (relocation_info, target_segment_flags, relocation_target, expected) in [
                (3, 6, 0x10_3018, Ok(())),
                (0, 4, u64::MAX, Ok(())),
                (4, 6, 0x10_3000, Err(ElfError::UnsupportedRelocation)),
                (
                    (1 << 32) | 3,
                    6,
                    0x10_3000,
                    Err(ElfError::UnsupportedRelocation),
                ),
            ] {
                let image = native_relocation_image(
                    spec,
                    relocation_info,
                    target_segment_flags,
                    relocation_target,
                    0x10_3000,
                );
                let result = ElfImage::parse(&image, spec).map(|_| ());
                assert_eq!(result, expected);
            }

            let mut image = native_relocation_image(spec, 3, 6, 0x10_3018, 0x10_3000);
            clear_relocation_section_alloc(&mut image);
            assert_eq!(ElfImage::parse(&image, spec).map(|_| ()), Ok(()));

            let mut image = native_relocation_image(spec, 0, 6, 0x10_3000, 0x10_3000);
            clear_relocation_section_alloc(&mut image);
            let relocation_section = relocation_section_header_offset(&image);
            let unloaded_relocation_offset = image.len() as u64;
            image.extend_from_slice(&[0; ELF64_RELA_SIZE]);
            write_u64(&mut image, unloaded_relocation_offset as usize, 0x10_3000);
            write_u64(&mut image, unloaded_relocation_offset as usize + 8, 4u64);
            write_u64(&mut image, relocation_section + 16, 0x20_0000);
            write_u64(
                &mut image,
                relocation_section + 24,
                unloaded_relocation_offset,
            );
            assert_eq!(ElfImage::parse(&image, spec).map(|_| ()), Ok(()));

            let mut image = native_relocation_image(spec, 3, 6, 0x10_3018, 0x10_3000);
            let relocation_section = relocation_section_header_offset(&image);
            clear_relocation_section_alloc(&mut image);
            for kind in [SHT_REL, SHT_RELR] {
                write_u32(&mut image, relocation_section + 4, kind);
                assert_eq!(
                    ElfImage::parse(&image, spec).map(|_| ()),
                    Err(ElfError::UnsupportedRelocation)
                );
            }
        }
    }

    #[test]
    fn native_relocations_reject_invalid_write_targets() {
        for spec in [LOONGARCH64_UEFI, RISCV64_EFI] {
            for (target_segment_flags, relocation_target) in [
                (4, 0x10_3000), // read-only segment
                (6, 0x10_3001), // unaligned write wholly inside the segment
                (6, 0x10_3019), // eight-byte write crosses the segment end
                (6, 0x10_4000), // target is outside every load segment
                (6, u64::MAX),  // checked end overflows
            ] {
                for section_type in [SHT_RELA, 1] {
                    let mut image = native_relocation_image(
                        spec,
                        3,
                        target_segment_flags,
                        relocation_target,
                        0x10_3000,
                    );
                    let section = relocation_section_header_offset(&image);
                    write_u32(&mut image, section + 4, section_type);
                    assert_eq!(
                        ElfImage::parse(&image, spec).map(|_| ()),
                        Err(ElfError::RelocationTargetRange),
                    );
                }
            }

            let mut image = native_relocation_image(spec, 3, 6, 0x10_4000, 0x10_3000);
            clear_relocation_section_alloc(&mut image);
            assert_eq!(
                ElfImage::parse(&image, spec).map(|_| ()),
                Err(ElfError::RelocationTargetRange),
            );

            // A writable RELA table must remain stable while the entry applies
            // it. The first write would replace the next record's target.
            let table_address = 0x10_0120;
            for split_tables in [false, true] {
                for (target, expected) in [
                    (
                        table_address + ELF64_RELA_SIZE as u64,
                        Err(ElfError::RelocationTargetRange),
                    ),
                    (table_address + 2 * ELF64_RELA_SIZE as u64, Ok(())),
                ] {
                    let mut image = native_relocation_image(spec, 3, 6, target, 0x10_3000);
                    let segment = 64;
                    write_u32(&mut image, segment + 4, 7);
                    write_u64(&mut image, segment + 16, table_address);
                    write_u64(&mut image, segment + 24, table_address);
                    write_u64(&mut image, segment + 32, 2 * ELF64_RELA_SIZE as u64);
                    let table_offset = read_test_u64(&image, segment + 8) as usize;
                    write_u64(&mut image, table_offset + 16, 0x10_0000_0000);
                    write_u64(&mut image, table_offset + ELF64_RELA_SIZE, 0x10_3018);
                    write_u64(&mut image, table_offset + ELF64_RELA_SIZE + 8, 3);
                    write_u64(&mut image, table_offset + ELF64_RELA_SIZE + 16, 0x10_0000);
                    let section = relocation_section_header_offset(&image);
                    write_u64(&mut image, section + 16, table_address);
                    write_u64(&mut image, section + 32, 2 * ELF64_RELA_SIZE as u64);
                    set_relocation_bounds(
                        &mut image,
                        table_address,
                        table_address + 2 * ELF64_RELA_SIZE as u64,
                    );
                    if split_tables {
                        write_u64(&mut image, section + 32, ELF64_RELA_SIZE as u64);
                        let next_section = image.len();
                        image.resize(next_section + 64, 0);
                        image.copy_within(section..section + 64, next_section);
                        write_u16(&mut image, 60, 5);
                        write_u64(
                            &mut image,
                            next_section + 16,
                            table_address + ELF64_RELA_SIZE as u64,
                        );
                        write_u64(
                            &mut image,
                            next_section + 24,
                            (table_offset + ELF64_RELA_SIZE) as u64,
                        );
                    }
                    assert_eq!(ElfImage::parse(&image, spec).map(|_| ()), expected);
                }
            }
        }
    }

    #[test]
    fn native_relocations_require_consistent_loaded_sections() {
        for spec in [LOONGARCH64_UEFI, RISCV64_EFI] {
            for (start, end) in [
                (0x10_0121, 0x10_0121), // even an empty table must be aligned
                (0x10_0120, 0x10_0118), // reversed linker bounds
                (0x10_0121, 0x10_0139), // unaligned RELA records
                (0x10_0120, 0x10_0137), // incomplete final record
                (0x10_0120, 0x10_0150), // table extends past copied bytes
                (0x20_0000, 0x20_0018), // no file-backed PT_LOAD
            ] {
                let mut image = native_relocation_image(spec, 3, 6, 0x10_3018, 0x10_3000);
                let section = relocation_section_header_offset(&image);
                write_u32(&mut image, section + 4, 1);
                set_relocation_bounds(&mut image, start, end);
                assert_eq!(
                    ElfImage::parse(&image, spec).map(|_| ()),
                    Err(ElfError::RelocationSectionRange),
                );
            }

            // The section is valid on its own, but the entry would never
            // visit it when the linker advertises an empty RELA table.
            let mut image = native_relocation_image(spec, 3, 6, 0x10_3018, 0x10_3000);
            set_relocation_bounds(&mut image, 0x10_0120, 0x10_0120);
            assert_eq!(
                ElfImage::parse(&image, spec).map(|_| ()),
                Err(ElfError::RelocationSectionRange),
            );

            let mut image = native_relocation_image(spec, 3, 6, 0x10_3018, 0x10_3000);
            clear_relocation_section_alloc(&mut image);
            let relocation_section = relocation_section_header_offset(&image);
            write_u64(&mut image, relocation_section + 24, 168);
            assert_eq!(
                ElfImage::parse(&image, spec).map(|_| ()),
                Err(ElfError::RelocationSectionRange),
            );

            let mut image = native_relocation_image(spec, 3, 6, 0x10_3018, 0x10_3000);
            clear_relocation_section_alloc(&mut image);
            let relocation_section = relocation_section_header_offset(&image);
            write_u64(&mut image, relocation_section + 24, u64::MAX);
            assert_eq!(
                ElfImage::parse(&image, spec).map(|_| ()),
                Err(ElfError::RelocationSectionRange),
            );

            for (address_offset, file_offset, target) in [
                (0, 32, 0x10_4000), // substitute zero bytes for the invalid RELA
                (8, 0, 0x10_3018),  // shift only the virtual address of valid RELA
            ] {
                let mut image = native_relocation_image(spec, 3, 6, target, 0x10_3000);
                let segment = 64;
                let loaded_file_offset = read_test_u64(&image, segment + 8);
                let loaded_address = read_test_u64(&image, segment + 16);
                // Extend the file-backed range to include the existing null
                // symbol entry, whose zero bytes resemble R_*_NONE. Both
                // section ranges fit, but refer to different loaded bytes.
                write_u64(&mut image, segment + 32, 56);
                let section = relocation_section_header_offset(&image);
                write_u64(&mut image, section + 16, loaded_address + address_offset);
                write_u64(&mut image, section + 24, loaded_file_offset + file_offset);
                assert_eq!(
                    ElfImage::parse(&image, spec).map(|_| ()),
                    Err(ElfError::RelocationSectionRange),
                );
            }
        }
    }

    #[test]
    fn native_relocations_reject_inconsistent_physical_layout() {
        for spec in [LOONGARCH64_UEFI, RISCV64_EFI] {
            for target_physical_address in [0x10_4000, 0x2_000] {
                let image = native_relocation_image(spec, 3, 6, 0x10_3018, target_physical_address);
                assert_eq!(
                    ElfImage::parse(&image, spec).map(|_| ()),
                    Err(ElfError::RelocationTargetRange),
                );
            }

            let mut executable = executable_segment(spec);
            executable.physical_address = 0x10_1000;
            let target = TestSegment {
                flags: 6,
                virtual_address: 0x10_3000,
                physical_address: 0x10_3000,
                memory_size: 32,
            };
            let image = test_elf(spec, &[executable, target]);
            assert_eq!(
                ElfImage::parse(&image, spec).map(|_| ()),
                Err(ElfError::RelocationTargetRange),
            );
        }
    }

    #[test]
    fn program_headers_and_segment_file_ranges_are_rejected() {
        let mut image = test_elf(X86_64, &[executable_segment(X86_64)]);
        image.truncate(63);
        assert_eq!(
            ElfImage::parse(&image, X86_64).unwrap_err(),
            ElfError::TooSmall
        );

        let mut image = test_elf(X86_64, &[executable_segment(X86_64)]);
        let length = image.len() as u64;
        write_u64(&mut image, 32, length);
        assert_eq!(
            ElfImage::parse(&image, X86_64).unwrap_err(),
            ElfError::ProgramHeaderRange
        );

        let mut image = test_elf(X86_64, &[executable_segment(X86_64)]);
        let length = image.len() as u64;
        write_u64(&mut image, 72, length);
        write_u64(&mut image, 80, length);
        assert_eq!(
            ElfImage::parse(&image, X86_64).unwrap_err(),
            ElfError::SegmentRange
        );
    }

    #[test]
    fn zero_overflowing_and_overlapping_segments_are_rejected() {
        let mut segment = executable_segment(X86_64);
        segment.memory_size = 0;
        assert_eq!(
            parse(X86_64, &[segment]).unwrap_err(),
            ElfError::SegmentRange
        );

        let mut segment = executable_segment(X86_64);
        segment.physical_address = u64::MAX - 4095;
        segment.virtual_address = u64::MAX - 4095;
        assert_eq!(
            parse(X86_64, &[segment]).unwrap_err(),
            ElfError::SegmentAddressOverflow
        );

        let first = executable_segment(X86_64);
        let mut second = executable_segment(X86_64);
        second.virtual_address += 0x1000;
        second.physical_address += 0x1000;
        assert_eq!(
            parse(X86_64, &[first, second]).unwrap_err(),
            ElfError::SegmentRange
        );
    }

    fn read_test_u64(image: &[u8], offset: usize) -> u64 {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(&image[offset..offset + 8]);
        u64::from_le_bytes(bytes)
    }
}

const ELF64_HEADER_SIZE: usize = 64;
const ELF64_PROGRAM_HEADER_SIZE: usize = 56;
const ELF64_SECTION_HEADER_SIZE: usize = 64;
const ELF64_SYMBOL_SIZE: u64 = 24;
