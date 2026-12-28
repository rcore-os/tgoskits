//! Decode position-independent kernels with a versioned hot-entry ELF note.
//!
//! Keep the source stable from [`probe_layout`] through copying. After the
//! probe, other inputs can be checked before [`Probe::prepare`] finalizes the
//! layout, fills caller-owned storage and validates the copy. Keep its owner
//! and bytes unchanged through transfer. This checks structure, not authenticity,
//! and neither applies relocations nor publishes the destination image.
//! `Architecture::X86_64` is always available. Validating an x86_64 image
//! requires `x86_64-elf`, regardless of the loader's target architecture.

use alloc::vec::Vec;

mod probe;
mod rela;

#[cfg(feature = "x86_64-elf")]
pub use probe::probe_x86_acpi;
pub use probe::{Probe, probe_layout};

/// Link base of a high-half receiver, not the loader.
/// A low-linked loader must not accept a relocated identity-mapped target.
pub const LINK_BASE: u64 = 0xffff_ffff_8000_0000;

/// Boot record ABI required by the hot-entry descriptor.
pub const RECORD_ABI: u32 = 1;
/// Vendor name including the terminating NUL, without alignment padding.
pub const NOTE_NAME: &[u8] = b"Someboot\0";
/// Length of [`NOTE_NAME`] in bytes, including the terminating NUL.
pub const NOTE_NAME_LEN: u32 = NOTE_NAME.len() as u32;
/// ELF note type identifying the hot-entry descriptor.
pub const NOTE_TYPE: u32 = 0x5354_4b58;
/// Hot-entry descriptor format version.
pub const NOTE_VERSION: u16 = 1;
/// Exact descriptor size in bytes.
pub const NOTE_DESC_SIZE: u16 = 24;
/// Little-endian signature at the start of the descriptor.
pub const NOTE_MAGIC: u32 = 0x4b45_5843;
/// The only flag supported and required by version 1.
pub const NOTE_FLAG_HOT_ENTRY: u16 = 1;
/// ELF machine identifier for AArch64.
pub const MACHINE_AARCH64: u16 = 183;
/// ELF machine identifier for RISC-V64.
pub const MACHINE_RISCV64: u16 = 243;
/// ELF machine identifier for x86_64.
pub const MACHINE_X86_64: u16 = 62;
/// The hot-entry note assembles its vendor string as a literal. Keep that
/// spelling identical to [`NOTE_NAME`] when either copy changes.
const _: () = {
    let expected = b"Someboot";
    assert!(NOTE_NAME.len() == expected.len() + 1);
    assert!(NOTE_NAME[expected.len()] == 0);
    let mut index = 0;
    while index < expected.len() {
        assert!(NOTE_NAME[index] == expected[index]);
        index += 1;
    }
};

/// Expected image architecture, selected by the loader, never inferred from input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Architecture {
    /// Four-byte instructions and `R_AARCH64_RELATIVE`.
    Aarch64,
    /// RV64GC with compressed instructions and `R_RISCV_RELATIVE`.
    Riscv64,
    /// x86_64 with variable-length instructions of at most 15 bytes and
    /// `R_X86_64_RELATIVE`.
    X86_64,
}

impl Architecture {
    fn machine(self) -> u16 {
        match self {
            Self::Aarch64 => MACHINE_AARCH64,
            Self::Riscv64 => MACHINE_RISCV64,
            Self::X86_64 => MACHINE_X86_64,
        }
    }

    fn entry_alignment(self) -> u64 {
        match self {
            Self::Aarch64 => 4,
            Self::Riscv64 => 2,
            Self::X86_64 => 1,
        }
    }

    fn relative_relocation(self) -> u32 {
        match self {
            Self::Aarch64 => 1027,
            Self::Riscv64 => 3,
            Self::X86_64 => 8,
        }
    }

    fn instruction_len(self, prefix: &[u8]) -> Result<usize, InvalidImage> {
        match self {
            Self::Aarch64 => Ok(4),
            Self::Riscv64 if prefix[0] & 3 != 3 => Ok(2),
            Self::Riscv64 if prefix[0] & 0x1f != 0x1f => Ok(4),
            Self::Riscv64 => Err(InvalidImage::Entry),
            #[cfg(not(feature = "x86_64-elf"))]
            Self::X86_64 => Err(InvalidImage::UnsupportedArchitecture),
            #[cfg(feature = "x86_64-elf")]
            Self::X86_64 => {
                use yaxpeax_arch::LengthedInstruction;
                yaxpeax_x86::amd64::InstDecoder::default()
                    .decode_slice(prefix)
                    .map(|inst| inst.len().to_const() as usize)
                    .map_err(|_| InvalidImage::Entry)
            }
        }
    }
}

/// Decoding preserves the source's own failures separately from format errors.
#[derive(Debug, thiserror::Error)]
pub enum ImageError<E> {
    /// Source reader failed while reading the kernel image.
    #[error("kernel image read failed: {0}")]
    Read(E),
    /// Failed to allocate metadata buffers while decoding the image.
    #[error("cannot allocate kernel image metadata")]
    NoMemory,
    /// The image failed ELF, hot-entry, relocation, or placement validation.
    #[error(transparent)]
    Invalid(#[from] InvalidImage),
}

/// Structural rejection during probing, finalization or placement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidImage {
    /// The image or one of its referenced tables ended before its declared length.
    #[error("truncated image")]
    Truncated,
    /// The ELF header or program header table is unsupported or malformed.
    #[error("unsupported ELF header or program header table")]
    Header,
    /// The requested image architecture is not supported by this build.
    #[error("unsupported image architecture")]
    UnsupportedArchitecture,
    /// One or more `PT_LOAD` segments have an invalid layout, alignment, or range.
    #[error("invalid kernel segment layout")]
    Segment,
    /// The hot-entry ELF note is missing, duplicated, or malformed.
    #[error("missing, duplicate or malformed hot-entry note")]
    Note,
    /// The hot-entry address, alignment, or first instruction is invalid.
    #[error("invalid hot-entry instruction or address")]
    Entry,
    /// The dynamic section or its RELA table metadata is invalid.
    #[error("invalid dynamic relocation table")]
    Dynamic,
    /// Relocation symbols are missing, ambiguous, or inconsistent with the RELA range.
    #[error("missing, ambiguous or inconsistent relocation symbols")]
    Symbols,
    /// A relocation entry has an unsupported type, invalid symbol, or out-of-range target.
    #[error("invalid relocation type, symbol or write range")]
    Relocation,
    /// The target physical placement range or alignment is invalid.
    #[error("invalid physical image range or alignment")]
    Placement,
}

/// Stable, random-access source. Reads may block according to the implementation.
pub trait ImageReader {
    /// The source-specific error propagated by [`ImageError::Read`].
    type Error;

    /// Length of the complete source in bytes.
    fn file_size(&self) -> u64;

    /// Fill the entire destination starting at a file byte offset or return an error.
    fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> Result<(), Self::Error>;
}

impl ImageReader for &[u8] {
    type Error = InvalidImage;

    fn file_size(&self) -> u64 {
        self.len() as u64
    }

    fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> Result<(), Self::Error> {
        let start = usize::try_from(offset).map_err(|_| InvalidImage::Truncated)?;
        let src = self.get(start..).and_then(|tail| tail.get(..dst.len()));
        dst.copy_from_slice(src.ok_or(InvalidImage::Truncated)?);
        Ok(())
    }
}

/// One nonempty `PT_LOAD`. The part after `filesz` is zero-filled by the loader.
#[derive(Clone, Copy, Debug)]
pub struct Segment {
    /// Destination byte offset relative to the start of the reserved image.
    pub image_offset: u64,
    /// Complete in-memory size in bytes.
    pub memsz: u64,
    /// Source byte offset.
    pub file_offset: u64,
    /// Number of bytes to copy.
    pub filesz: u64,
    /// ELF `p_flags`.
    pub flags: u32,
}

impl Segment {
    fn contains_file(&self, offset: u64, len: u64) -> bool {
        self.image_offset <= offset
            && offset
                .checked_add(len)
                .is_some_and(|end| end <= self.image_offset + self.filesz)
    }
}

/// Copy plan with a file-backed entry and a single agreed linker/dynamic RELA range.
#[derive(Debug)]
pub struct Layout {
    arch: Architecture,
    segments: Vec<Segment>,
    span: u64,
    load_alignment: u64,
    entry_offset: u64,
    instruction_len: usize,
    rela_offset: u64,
    rela_len: u64,
}

/// Handoff addresses checked against one particular placement and copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    /// Physical address of the hot entry, not the ELF cold entry.
    pub entry: u64,
    /// Physical address of the immutable RELA table.
    pub rela_start: u64,
    /// Table size in bytes.
    pub rela_len: u64,
}

impl Layout {
    /// Required contiguous byte length, including gaps and zero-fill.
    pub fn span(&self) -> u64 {
        self.span
    }

    /// Disjoint segments in ascending destination order.
    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }

    /// Check the physical range, first instruction and every pending relocation
    /// write. `image` starts at `image_base` and may include extra page padding.
    /// The caller retains responsibility for exclusive ownership and any platform
    /// alignment stricter than the instruction and relocation formats require.
    pub fn validate_image_bytes(
        &self,
        image: &[u8],
        image_base: u64,
    ) -> Result<Placement, InvalidImage> {
        if (image.len() as u64) < self.span {
            return Err(InvalidImage::Truncated);
        }
        // All offsets below are contained in the proven span and fit usize.
        image_base
            .checked_add(self.span)
            .ok_or(InvalidImage::Placement)?;
        let entry = image_base + self.entry_offset;
        let start = self.entry_offset as usize;
        let instruction = &image[start..start + self.instruction_len];
        if !entry.is_multiple_of(self.arch.entry_alignment())
            || self.arch.instruction_len(instruction)? != self.instruction_len
        {
            return Err(InvalidImage::Entry);
        }
        let rela_start = image_base + self.rela_offset;
        // All nontrivial PT_LOAD alignments are powers of two, so preserving
        // the largest congruence preserves every segment's alignment.
        if image_base % self.load_alignment != LINK_BASE % self.load_alignment
            || !rela_start.is_multiple_of(8)
        {
            return Err(InvalidImage::Placement);
        }
        self.validate_relocations(image, image_base)?;
        Ok(Placement {
            entry,
            rela_start,
            rela_len: self.rela_len,
        })
    }
}

// Callers bound each allocation by the corresponding ELF table limit.
fn buffer<E>(len: usize) -> Result<Vec<u8>, ImageError<E>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| ImageError::NoMemory)?;
    bytes.resize(len, 0);
    Ok(bytes)
}

fn read_table<R: ImageReader>(
    reader: &R,
    offset: u64,
    len: u64,
) -> Result<Vec<u8>, ImageError<R::Error>> {
    if offset
        .checked_add(len)
        .is_none_or(|end| end > reader.file_size())
    {
        return Err(InvalidImage::Truncated.into());
    }
    let mut bytes = buffer(len as usize)?;
    reader
        .read_exact_at(offset, &mut bytes)
        .map_err(ImageError::Read)?;
    Ok(bytes)
}
