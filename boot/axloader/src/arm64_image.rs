//! Platform-neutral validation for uncompressed relocatable AArch64 Linux
//! `Image` binaries, handoff window bounds, and four-level identity geometry.
//!
//! Layout follows the Linux AArch64 booting specification (sections 2 and 4)
//! and `someboot`'s `head.rs` header definition.

extern crate alloc;

use alloc::vec::Vec;

/// Byte length of the architectural AArch64 Linux `Image` header.
pub const IMAGE_HEADER_SIZE: usize = 64;
/// Little-endian magic (`"ARM\x64"`) stored at header offset `0x38`.
pub const IMAGE_MAGIC: u32 = 0x644d_5241;
/// Required alignment of the base address from which `text_offset` is measured.
pub const IMAGE_ALIGNMENT: u64 = 2 * 1024 * 1024;
/// Base translation granule supported by this handoff implementation.
pub const PAGE_SIZE: u64 = 4096;
/// Required alignment of the 32 GiB window shared by Linux kernel and initrd.
pub const INITRD_WINDOW_ALIGN: u64 = 1024 * 1024 * 1024;
/// Maximum size of the 1 GiB-aligned window shared by Linux kernel and initrd.
pub const INITRD_WINDOW_SIZE: u64 = 32 * INITRD_WINDOW_ALIGN;
/// Devicetree specification default `#address-cells` for the root node.
pub const DEFAULT_ROOT_ADDRESS_CELLS: u8 = 2;
/// Devicetree specification default `#size-cells` for the root node.
pub const DEFAULT_ROOT_SIZE_CELLS: u8 = 1;
/// Maximum byte length allowed for the prepared output DTB.
pub const MAX_DTB_SIZE: usize = 2 * 1024 * 1024;
/// Maximum byte length accepted when reading the live firmware source DTB.
pub const MAX_SOURCE_DTB_SIZE: usize = 16 * 1024 * 1024;
/// Minimum physical alignment required for the handed-off DTB.
pub const DTB_ALIGNMENT: u64 = 8;
/// Maximum kernel command-line length matching `httpboot-protocol` and `someboot`.
pub const MAX_CMDLINE_BYTES: usize = 4095;
/// `MAIR_EL1` attribute byte for Normal Inner/Outer Write-Back RW-Allocate memory.
pub const NORMAL_WB_RW_ALLOC_MAIR_ATTR: u8 = 0xff;

/// Header flag bit 0: `1` indicates big-endian kernel image.
pub const FLAG_BE: u64 = 1 << 0;
/// Header flag bits [2:1]: page-size encoding shift.
pub const FLAG_PAGE_SIZE_SHIFT: u32 = 1;
/// Header flag bits [2:1]: page-size encoding mask.
pub const FLAG_PAGE_SIZE_MASK: u64 = 0b11 << FLAG_PAGE_SIZE_SHIFT;
/// Header flag page size value indicating unspecified page size.
pub const FLAG_PAGE_SIZE_UNSPECIFIED: u64 = 0;
/// Header flag page size value indicating 4 KiB pages.
pub const FLAG_PAGE_SIZE_4K: u64 = 1;
/// Header flag bit 3: `1` indicates the image may be loaded anywhere in RAM.
pub const FLAG_PHYS_PLACEMENT_ANY: u64 = 1 << 3;

const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// Parsed fields of an AArch64 Linux `Image` header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arm64ImageHeader {
    /// First instruction word (offset `0x00`), which may be a NOP or MZ stub word.
    pub code0: u32,
    /// Branch instruction to kernel entry (offset `0x04`).
    pub code1: u32,
    /// Load offset from a 2 MiB-aligned base address (offset `0x08`).
    pub text_offset: u64,
    /// Total in-memory image span including BSS and boot stack (offset `0x10`).
    pub image_size: u64,
    /// Image feature flags (offset `0x18`).
    pub flags: u64,
    /// Format magic (`IMAGE_MAGIC`, offset `0x38`).
    pub magic: u32,
    /// Optional PE/COFF header offset for EFI-capable builds (offset `0x3c`).
    pub res5: u32,
}

/// Validated metadata and allocation sizing for an AArch64 `Image`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValidatedArm64Image {
    /// Parsed little-endian `Image` header.
    pub header: Arm64ImageHeader,
    /// Number of initialized bytes present in the uploaded file.
    pub file_len: usize,
    /// Page-rounded allocation size covering `image_size` (including BSS/stack).
    pub allocation_bytes: usize,
}

/// Errors produced while validating an AArch64 `Image`, DTB bounds, or handoff layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Arm64ImageError {
    /// Uploaded image is shorter than the 64-byte header.
    #[error("AArch64 Image is shorter than the 64-byte header")]
    TruncatedHeader,
    /// Uploaded payload is an ELF executable instead of an uncompressed `Image`.
    #[error("expected uncompressed AArch64 Image, found ELF executable")]
    UnexpectedElf,
    /// Uploaded payload is gzip-compressed instead of an uncompressed `Image`.
    #[error("expected uncompressed AArch64 Image, found gzip-compressed payload")]
    CompressedImage,
    /// Header magic at offset `0x38` does not match `"ARM\\x64"`.
    #[error("invalid AArch64 Image magic")]
    InvalidMagic,
    /// Entry stub words `code0` and `code1` are both zero.
    #[error("AArch64 Image entry instructions are both zero")]
    EmptyEntryStub,
    /// Header flags request big-endian execution.
    #[error("big-endian AArch64 Image is not supported")]
    UnsupportedEndianness,
    /// Header flags request a page granule other than 4 KiB (or unspecified).
    #[error("AArch64 Image requires an unsupported page size")]
    UnsupportedPageSize,
    /// Header flags do not advertise `FLAG_PHYS_PLACEMENT_ANY`.
    #[error("AArch64 Image is not relocatable (FLAG_ANY_MEM is clear)")]
    NotRelocatable,
    /// Declared `image_size` is zero.
    #[error("AArch64 Image declares zero image_size")]
    ZeroImageSize,
    /// Declared `image_size` is smaller than the uploaded file length.
    #[error("AArch64 Image image_size is smaller than the uploaded payload")]
    ImageSizeSmallerThanFile,
    /// `text_offset` is not a multiple of 4 KiB or exceeds the 2 MiB base grid.
    #[error("AArch64 Image text_offset is unaligned or >= 2 MiB")]
    InvalidTextOffset,
    /// Address or size arithmetic overflowed.
    #[error("address or size arithmetic overflowed")]
    AddressOverflow,
    /// Command line exceeds length bounds or contains unsupported bytes.
    #[error("command line exceeds bounds or contains invalid characters")]
    InvalidCommandLine,
    /// DTB header, bounds, or size exceeds limits.
    #[error("device tree blob is malformed or exceeds size limits")]
    InvalidDtb,
    /// DTB physical address does not satisfy 8-byte alignment.
    #[error("device tree blob physical address is not 8-byte aligned")]
    MisalignedDtb,
    /// Two handoff or reserved physical ranges overlap.
    #[error("handoff physical memory ranges overlap")]
    OverlappingRanges,
    /// A handoff buffer does not fit inside the allowed physical window.
    #[error("handoff buffer lies outside the supported physical address window")]
    OutsideAddressWindow,
    /// A kernel load address does not satisfy the 2 MiB + `text_offset` rule.
    #[error("kernel load address violates 2 MiB + text_offset placement")]
    InvalidKernelPlacement,
    /// Virtual-address width, level layout, or alignment cannot form a 4-level identity table.
    #[error("unsupported virtual-address width or unaligned trampoline address")]
    InvalidIdentityTableAddress,
}

/// Parses and validates an uncompressed relocatable little-endian AArch64 `Image`.
pub fn parse_and_validate(image: &[u8]) -> Result<ValidatedArm64Image, Arm64ImageError> {
    if image.starts_with(&ELF_MAGIC) {
        return Err(Arm64ImageError::UnexpectedElf);
    }
    if image.starts_with(&GZIP_MAGIC) {
        return Err(Arm64ImageError::CompressedImage);
    }
    if image.len() < IMAGE_HEADER_SIZE {
        return Err(Arm64ImageError::TruncatedHeader);
    }

    let header = Arm64ImageHeader {
        code0: read_le_u32(image, 0x00)?,
        code1: read_le_u32(image, 0x04)?,
        text_offset: read_le_u64(image, 0x08)?,
        image_size: read_le_u64(image, 0x10)?,
        flags: read_le_u64(image, 0x18)?,
        magic: read_le_u32(image, 0x38)?,
        res5: read_le_u32(image, 0x3c)?,
    };

    if header.magic != IMAGE_MAGIC {
        return Err(Arm64ImageError::InvalidMagic);
    }
    if header.code0 == 0 && header.code1 == 0 {
        return Err(Arm64ImageError::EmptyEntryStub);
    }
    validate_flags(header.flags)?;
    validate_layout(header, image.len())
}

/// Returns the checked exclusive end address of a loaded image span.
pub fn effective_load_end(load_base: u64, image_size: u64) -> Result<u64, Arm64ImageError> {
    load_base
        .checked_add(image_size)
        .ok_or(Arm64ImageError::AddressOverflow)
}

/// Converts a validated byte allocation size to 4 KiB pages.
pub fn allocation_pages(allocation_bytes: usize) -> Result<usize, Arm64ImageError> {
    let page_size = usize::try_from(PAGE_SIZE).map_err(|_| Arm64ImageError::AddressOverflow)?;
    if allocation_bytes == 0 || !allocation_bytes.is_multiple_of(page_size) {
        return Err(Arm64ImageError::ZeroImageSize);
    }
    Ok(allocation_bytes / page_size)
}

/// Validates a kernel command line against the shared loader/protocol rules.
pub fn validate_cmdline(cmdline: &str) -> Result<(), Arm64ImageError> {
    if cmdline.len() > MAX_CMDLINE_BYTES
        || !cmdline
            .bytes()
            .all(|byte| byte == b' ' || byte.is_ascii_graphic())
    {
        return Err(Arm64ImageError::InvalidCommandLine);
    }
    Ok(())
}

/// Returns whether a `/chosen` property should be removed before building the
/// target kernel's DTB.
pub fn is_loader_chosen_property(name: &str) -> bool {
    matches!(
        name,
        "bootargs" | "linux,initrd-start" | "linux,initrd-end" | "rng-seed" | "kaslr-seed"
    ) || name.starts_with("axloader,")
        || name.starts_with("linux,uefi-")
}

/// Returns whether a property carries a node phandle that must not be blindly
/// copied across independent device trees.
pub fn is_phandle_property(name: &str) -> bool {
    matches!(name, "phandle" | "linux,phandle")
}

/// Validates a devicetree `#address-cells` or `#size-cells` count supported by
/// this loader (`1` or `2`).
pub fn validate_cell_count(cells: u32) -> Result<u8, Arm64ImageError> {
    match cells {
        1 => Ok(1),
        2 => Ok(2),
        _ => Err(Arm64ImageError::InvalidDtb),
    }
}

/// Encodes an integer into big-endian devicetree cell bytes without truncation.
pub fn encode_cells_be(value: u64, cells: u8) -> Result<Vec<u8>, Arm64ImageError> {
    match cells {
        1 => {
            let narrowed = u32::try_from(value).map_err(|_| Arm64ImageError::AddressOverflow)?;
            Ok(narrowed.to_be_bytes().to_vec())
        }
        2 => Ok(value.to_be_bytes().to_vec()),
        _ => Err(Arm64ImageError::InvalidDtb),
    }
}

/// Decodes a single big-endian devicetree value occupying `cells` 32-bit cells.
pub fn decode_cells_be(bytes: &[u8], cells: u8) -> Result<u64, Arm64ImageError> {
    match (cells, bytes.len()) {
        (1, 4) => {
            let raw: [u8; 4] = bytes.try_into().map_err(|_| Arm64ImageError::InvalidDtb)?;
            Ok(u64::from(u32::from_be_bytes(raw)))
        }
        (2, 8) => {
            let raw: [u8; 8] = bytes.try_into().map_err(|_| Arm64ImageError::InvalidDtb)?;
            Ok(u64::from_be_bytes(raw))
        }
        _ => Err(Arm64ImageError::InvalidDtb),
    }
}

/// Decodes `(address, size)` pairs from a devicetree `reg` property and checks
/// every tuple against `u64` overflow.
pub fn decode_reg_tuples(
    bytes: &[u8],
    address_cells: u8,
    size_cells: u8,
) -> Result<Vec<(u64, u64)>, Arm64ImageError> {
    let addr_len = cell_bytes(address_cells)?;
    let size_len = cell_bytes(size_cells)?;
    let tuple_len = addr_len
        .checked_add(size_len)
        .ok_or(Arm64ImageError::AddressOverflow)?;
    if bytes.is_empty() || !bytes.len().is_multiple_of(tuple_len) {
        return Err(Arm64ImageError::InvalidDtb);
    }

    let mut tuples = Vec::with_capacity(bytes.len() / tuple_len);
    for chunk in bytes.chunks_exact(tuple_len) {
        let (addr_bytes, size_bytes) = chunk.split_at(addr_len);
        let address = decode_cells_be(addr_bytes, address_cells)?;
        let size = decode_cells_be(size_bytes, size_cells)?;
        address
            .checked_add(size)
            .ok_or(Arm64ImageError::AddressOverflow)?;
        tuples.push((address, size));
    }
    Ok(tuples)
}

/// Encodes `(address, size)` pairs into a devicetree `reg` property using the
/// target node's cell widths, rejecting overflow or narrowing.
pub fn encode_reg_tuples(
    tuples: &[(u64, u64)],
    address_cells: u8,
    size_cells: u8,
) -> Result<Vec<u8>, Arm64ImageError> {
    let addr_len = cell_bytes(address_cells)?;
    let size_len = cell_bytes(size_cells)?;
    if tuples.is_empty() {
        return Err(Arm64ImageError::InvalidDtb);
    }

    let mut out = Vec::with_capacity(tuples.len() * (addr_len + size_len));
    for &(address, size) in tuples {
        address
            .checked_add(size)
            .ok_or(Arm64ImageError::AddressOverflow)?;
        out.extend_from_slice(&encode_cells_be(address, address_cells)?);
        out.extend_from_slice(&encode_cells_be(size, size_cells)?);
    }
    Ok(out)
}

/// Verifies that an explicit target DTB describes the same board as the live
/// firmware DTB by comparing their most-specific root `compatible` entries.
pub fn check_board_compatible(live: &[&str], target: &[&str]) -> Result<(), Arm64ImageError> {
    let (Some(&live_board), Some(&target_board)) = (live.first(), target.first()) else {
        return Err(Arm64ImageError::InvalidDtb);
    };
    if live.iter().any(|entry| entry.is_empty()) || target.iter().any(|entry| entry.is_empty()) {
        return Err(Arm64ImageError::InvalidDtb);
    }
    if live_board != target_board {
        return Err(Arm64ImageError::InvalidDtb);
    }
    Ok(())
}

/// Rejects overlapping `/reserved-memory` ranges that disagree on `no-map`.
pub fn check_reserved_memory_conflict(
    live_ranges: &[(u64, u64)],
    live_no_map: bool,
    target_ranges: &[(u64, u64)],
    target_no_map: bool,
) -> Result<(), Arm64ImageError> {
    if live_no_map == target_no_map {
        return Ok(());
    }
    for &(live_start, live_len) in live_ranges {
        for &(target_start, target_len) in target_ranges {
            if ranges_overlap(live_start, live_len, target_start, target_len)? {
                return Err(Arm64ImageError::OverlappingRanges);
            }
        }
    }
    Ok(())
}

/// Merges header `memreserve` entries from the target and live DTBs, dropping
/// zero-sized placeholders and duplicates while checking for overflow.
pub fn merge_memreserve_entries(
    target: &[(u64, u64)],
    live: &[(u64, u64)],
) -> Result<Vec<(u64, u64)>, Arm64ImageError> {
    let mut merged = Vec::with_capacity(target.len() + live.len());
    for &(address, size) in target.iter().chain(live.iter()) {
        if size == 0 {
            continue;
        }
        address
            .checked_add(size)
            .ok_or(Arm64ImageError::AddressOverflow)?;
        if !merged.contains(&(address, size)) {
            merged.push((address, size));
        }
    }
    Ok(merged)
}

/// Verifies that no owned range overlaps any range in `reserved`.
pub fn check_no_overlap_with_ranges(
    owned: &[(u64, u64)],
    reserved: &[(u64, u64)],
) -> Result<(), Arm64ImageError> {
    for &(owned_start, owned_len) in owned {
        for &(rsv_start, rsv_len) in reserved {
            if ranges_overlap(owned_start, owned_len, rsv_start, rsv_len)? {
                return Err(Arm64ImageError::OverlappingRanges);
            }
        }
    }
    Ok(())
}

/// Checks that both the kernel and initrd fit inside a single 1 GiB-aligned
/// window of at most 32 GiB, as required by the Linux AArch64 boot protocol.
pub fn check_kernel_initrd_window(
    kernel_start: u64,
    kernel_len: u64,
    initrd_start: u64,
    initrd_len: u64,
) -> Result<(), Arm64ImageError> {
    if kernel_len == 0 {
        return Err(Arm64ImageError::ZeroImageSize);
    }
    let kernel_end = effective_load_end(kernel_start, kernel_len)?;
    let initrd_end = effective_load_end(initrd_start, initrd_len)?;
    let (min_start, max_end) = if initrd_len == 0 {
        (kernel_start, kernel_end)
    } else {
        (kernel_start.min(initrd_start), kernel_end.max(initrd_end))
    };
    let window_base = min_start & !(INITRD_WINDOW_ALIGN - 1);
    let window_limit = window_base
        .checked_add(INITRD_WINDOW_SIZE)
        .ok_or(Arm64ImageError::AddressOverflow)?;
    if max_end > window_limit {
        return Err(Arm64ImageError::OutsideAddressWindow);
    }
    Ok(())
}

/// Inclusive physical start and exclusive limit of an allocation window.
pub type AllocationWindow = (u64, u64);

/// Returns up to two candidate `[start, end)` allocation windows for an initrd
/// such that any non-empty initrd allocated within either window shares a
/// 1 GiB-aligned 32 GiB window with the loaded kernel and stays below
/// `window_end`.
pub fn kernel_initrd_allocation_windows(
    kernel_start: u64,
    kernel_len: u64,
    window_end: u64,
) -> Result<(AllocationWindow, Option<AllocationWindow>), Arm64ImageError> {
    if kernel_len == 0 {
        return Err(Arm64ImageError::ZeroImageSize);
    }
    let kernel_end = effective_load_end(kernel_start, kernel_len)?;
    if kernel_end > window_end {
        return Err(Arm64ImageError::OutsideAddressWindow);
    }
    let primary_base = kernel_start & !(INITRD_WINDOW_ALIGN - 1);
    let primary_limit = primary_base
        .checked_add(INITRD_WINDOW_SIZE)
        .ok_or(Arm64ImageError::AddressOverflow)?;
    if kernel_end > primary_limit {
        return Err(Arm64ImageError::OutsideAddressWindow);
    }
    let primary = (primary_base, primary_limit.min(window_end));

    let aligned_end = kernel_end
        .checked_next_multiple_of(INITRD_WINDOW_ALIGN)
        .ok_or(Arm64ImageError::AddressOverflow)?;
    let min_base = aligned_end.saturating_sub(INITRD_WINDOW_SIZE);
    let fallback = if min_base < primary_base {
        let fallback_limit = min_base
            .checked_add(INITRD_WINDOW_SIZE)
            .ok_or(Arm64ImageError::AddressOverflow)?;
        Some((min_base, fallback_limit.min(window_end)))
    } else {
        None
    };
    Ok((primary, fallback))
}

/// Checks whether two half-open physical ranges `[start, start + len)` overlap.
///
/// Zero-length ranges never overlap. Overflowing ranges return
/// [`Arm64ImageError::AddressOverflow`].
pub fn ranges_overlap(
    a_start: u64,
    a_len: u64,
    b_start: u64,
    b_len: u64,
) -> Result<bool, Arm64ImageError> {
    let a_end = a_start
        .checked_add(a_len)
        .ok_or(Arm64ImageError::AddressOverflow)?;
    let b_end = b_start
        .checked_add(b_len)
        .ok_or(Arm64ImageError::AddressOverflow)?;
    if a_len == 0 || b_len == 0 {
        return Ok(false);
    }
    Ok(a_start < b_end && b_start < a_end)
}

/// Verifies that every pair of non-empty ranges is disjoint and non-overflowing.
pub fn check_disjoint_ranges(ranges: &[(u64, u64)]) -> Result<(), Arm64ImageError> {
    for (index, &(a_start, a_len)) in ranges.iter().enumerate() {
        a_start
            .checked_add(a_len)
            .ok_or(Arm64ImageError::AddressOverflow)?;
        for &(b_start, b_len) in &ranges[index + 1..] {
            if ranges_overlap(a_start, a_len, b_start, b_len)? {
                return Err(Arm64ImageError::OverlappingRanges);
            }
        }
    }
    Ok(())
}

/// Verifies placement, alignment, bounds, and pairwise disjointness of the
/// target kernel, optional initrd, and prepared DTB within `[0, window_end)`.
pub fn check_common_window(
    kernel_start: u64,
    kernel_len: u64,
    text_offset: u64,
    initrd: Option<(u64, u64)>,
    dtb_start: u64,
    dtb_len: u64,
    window_end: u64,
) -> Result<(), Arm64ImageError> {
    if kernel_len == 0 || dtb_len == 0 {
        return Err(Arm64ImageError::ZeroImageSize);
    }
    if text_offset >= IMAGE_ALIGNMENT || !text_offset.is_multiple_of(PAGE_SIZE) {
        return Err(Arm64ImageError::InvalidTextOffset);
    }
    if kernel_start % IMAGE_ALIGNMENT != text_offset {
        return Err(Arm64ImageError::InvalidKernelPlacement);
    }
    if !dtb_start.is_multiple_of(DTB_ALIGNMENT) {
        return Err(Arm64ImageError::MisalignedDtb);
    }
    if dtb_len > MAX_DTB_SIZE as u64 {
        return Err(Arm64ImageError::InvalidDtb);
    }

    check_in_window(kernel_start, kernel_len, window_end)?;
    check_in_window(dtb_start, dtb_len, window_end)?;

    if let Some((initrd_start, initrd_len)) = initrd {
        check_in_window(initrd_start, initrd_len, window_end)?;
        check_kernel_initrd_window(kernel_start, kernel_len, initrd_start, initrd_len)?;
        check_disjoint_ranges(&[
            (kernel_start, kernel_len),
            (initrd_start, initrd_len),
            (dtb_start, dtb_len),
        ])
    } else {
        check_disjoint_ranges(&[(kernel_start, kernel_len), (dtb_start, dtb_len)])
    }
}

/// Computes the four table indices `(L0, L1, L2, L3)` mapping a single 4 KiB
/// page at `paddr == vaddr` under the platform stage-1 `level_bits` geometry.
pub fn identity_pt_indices_for_levels(
    paddr: u64,
    va_bits: u32,
    level_bits: &[usize],
) -> Result<[usize; 4], Arm64ImageError> {
    let [b0, b1, b2, b3] = *level_bits else {
        return Err(Arm64ImageError::InvalidIdentityTableAddress);
    };
    if [b0, b1, b2, b3].iter().any(|&bits| bits == 0 || bits > 9) {
        return Err(Arm64ImageError::InvalidIdentityTableAddress);
    }
    let table_va_bits = (PAGE_SIZE.trailing_zeros() as usize)
        .checked_add(b0)
        .and_then(|value| value.checked_add(b1))
        .and_then(|value| value.checked_add(b2))
        .and_then(|value| value.checked_add(b3))
        .ok_or(Arm64ImageError::AddressOverflow)?;
    let table_va_bits =
        u32::try_from(table_va_bits).map_err(|_| Arm64ImageError::AddressOverflow)?;
    if !(40..=table_va_bits).contains(&va_bits) || !paddr.is_multiple_of(PAGE_SIZE) {
        return Err(Arm64ImageError::InvalidIdentityTableAddress);
    }
    let va_limit = 1u64 << va_bits;
    let end = paddr
        .checked_add(PAGE_SIZE)
        .ok_or(Arm64ImageError::AddressOverflow)?;
    if end > va_limit {
        return Err(Arm64ImageError::OutsideAddressWindow);
    }
    let shift3 = PAGE_SIZE.trailing_zeros();
    let shift2 = shift3 + b3 as u32;
    let shift1 = shift2 + b2 as u32;
    let shift0 = shift1 + b1 as u32;
    Ok([
        ((paddr >> shift0) & ((1u64 << b0) - 1)) as usize,
        ((paddr >> shift1) & ((1u64 << b1) - 1)) as usize,
        ((paddr >> shift2) & ((1u64 << b2) - 1)) as usize,
        ((paddr >> shift3) & ((1u64 << b3) - 1)) as usize,
    ])
}

/// Returns the attribute byte encoded in `MAIR_EL1` slot `slot` (`0..8`).
pub const fn mair_attr_at(mair: u64, slot: u8) -> Option<u8> {
    if slot >= 8 {
        return None;
    }
    Some(((mair >> (slot as u32 * 8)) & 0xff) as u8)
}

fn validate_flags(flags: u64) -> Result<(), Arm64ImageError> {
    if flags & FLAG_BE != 0 {
        return Err(Arm64ImageError::UnsupportedEndianness);
    }
    let page_size = (flags & FLAG_PAGE_SIZE_MASK) >> FLAG_PAGE_SIZE_SHIFT;
    if page_size != FLAG_PAGE_SIZE_UNSPECIFIED && page_size != FLAG_PAGE_SIZE_4K {
        return Err(Arm64ImageError::UnsupportedPageSize);
    }
    if flags & FLAG_PHYS_PLACEMENT_ANY == 0 {
        return Err(Arm64ImageError::NotRelocatable);
    }
    Ok(())
}

fn validate_layout(
    header: Arm64ImageHeader,
    file_len: usize,
) -> Result<ValidatedArm64Image, Arm64ImageError> {
    if header.image_size == 0 {
        return Err(Arm64ImageError::ZeroImageSize);
    }
    if header.image_size < file_len as u64 {
        return Err(Arm64ImageError::ImageSizeSmallerThanFile);
    }
    if header.text_offset >= IMAGE_ALIGNMENT || !header.text_offset.is_multiple_of(PAGE_SIZE) {
        return Err(Arm64ImageError::InvalidTextOffset);
    }
    header
        .text_offset
        .checked_add(header.image_size)
        .ok_or(Arm64ImageError::AddressOverflow)?;
    let allocation_u64 = header
        .image_size
        .checked_next_multiple_of(PAGE_SIZE)
        .ok_or(Arm64ImageError::AddressOverflow)?;
    let allocation_bytes =
        usize::try_from(allocation_u64).map_err(|_| Arm64ImageError::AddressOverflow)?;
    Ok(ValidatedArm64Image {
        header,
        file_len,
        allocation_bytes,
    })
}

fn cell_bytes(cells: u8) -> Result<usize, Arm64ImageError> {
    match cells {
        1 => Ok(4),
        2 => Ok(8),
        _ => Err(Arm64ImageError::InvalidDtb),
    }
}

fn check_in_window(start: u64, len: u64, window_end: u64) -> Result<(), Arm64ImageError> {
    let end = start
        .checked_add(len)
        .ok_or(Arm64ImageError::AddressOverflow)?;
    if end > window_end {
        return Err(Arm64ImageError::OutsideAddressWindow);
    }
    Ok(())
}

fn read_le_u32(bytes: &[u8], offset: usize) -> Result<u32, Arm64ImageError> {
    let end = offset
        .checked_add(4)
        .ok_or(Arm64ImageError::AddressOverflow)?;
    let slice = bytes
        .get(offset..end)
        .ok_or(Arm64ImageError::TruncatedHeader)?;
    let array: [u8; 4] = slice
        .try_into()
        .map_err(|_| Arm64ImageError::TruncatedHeader)?;
    Ok(u32::from_le_bytes(array))
}

fn read_le_u64(bytes: &[u8], offset: usize) -> Result<u64, Arm64ImageError> {
    let end = offset
        .checked_add(8)
        .ok_or(Arm64ImageError::AddressOverflow)?;
    let slice = bytes
        .get(offset..end)
        .ok_or(Arm64ImageError::TruncatedHeader)?;
    let array: [u8; 8] = slice
        .try_into()
        .map_err(|_| Arm64ImageError::TruncatedHeader)?;
    Ok(u64::from_le_bytes(array))
}

#[cfg(test)]
mod tests;
