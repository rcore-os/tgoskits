//! Versioned StarryOS kexec handoff record and hot-entry declarations.
//!
//! The record is a pointer-free, little-endian wire format copied into a fixed
//! two-page window owned by the outgoing kernel. It is the only authority for a
//! hot boot's memory map, command line and optional initrd; firmware tables are
//! still used for platform discovery, but their `/chosen` payload properties are
//! deliberately ignored by the hot path.
//!
//! Layout (`version` 1):
//!
//! ```text
//! 0   magic: u64
//! 8   version: u32
//! 12  size: u32             total encoded bytes, including map/reclaim/cmdline
//! 16  abi: u32              KexecBootInfo ABI version
//! 20  cmdline_len: u32
//! 24  image_start: u64
//! 32  image_len: u64        complete physical span covered by the image
//! 40  entry: u64            final physical hot entry
//! 48  rela_start: u64
//! 56  rela_len: u64
//! 64  fdt_start: u64
//! 72  fdt_len: u64
//! 80  initrd_start: u64
//! 88  initrd_len: u64
//! 96  map_len: u32
//! 100 reclaim_len: u32
//! 104 map_len * { start: u64, len: u64, kind: u32, reserved: u32 }
//!     reclaim_len * { start: u64, len: u64 }
//!     cmdline_len bytes of printable ASCII
//! ```

mod memory;

use core::mem::size_of;

/// Completes the handoff by retiring validated ranges into the allocator.
pub use memory::complete_boot_takeover;

use crate::{
    boot_cell::BootCell,
    boot_resources::PhysicalRange,
    mem::{MemoryDescriptor, MemoryType},
};

/// Size of the validated handoff window.
pub const WINDOW_SIZE: usize = 8192;
/// Required alignment of the handoff window.
pub const WINDOW_ALIGN: usize = 4096;

/// Magic identifying a StarryOS kexec handoff record.
pub const RECORD_MAGIC: u64 = 0x5342_4B45_5845_4331; // "SBKEXEC1"
/// Version of the handoff record wire format.
pub const RECORD_VERSION: u32 = 1;
/// Version of the [`KexecBootInfo`] handoff ABI.
pub const RECORD_ABI: u32 = 1;

const HEADER_SIZE: usize = 104;
const MAP_ENTRY_SIZE: usize = 24;
const RECLAIM_ENTRY_SIZE: usize = 16;

/// Maximum number of memory descriptors in one record.
pub const MAX_MAP_ENTRIES: usize = 128;
/// Maximum number of ranges inherited from the outgoing execution context.
pub const MAX_RECLAIM_RANGES: usize = 32;
/// Maximum command-line length, excluding the terminating NUL accepted by the
/// syscall.
pub const MAX_CMDLINE: usize = 4095;

/// Wire values shared with ELF note consumers.
pub const NOTE_NAME: &[u8] = b"StarryOS\0";
/// The link-time load base; hot relocations convert `r_offset` with it.
pub const VM_LOAD_ADDRESS: usize = crate::consts::VM_LOAD_ADDRESS;
/// ELF note type for the StarryOS hot-entry declaration.
pub const NOTE_TYPE: u32 = 0x5354_4B58;
/// Version encoded in the StarryOS hot-entry ELF note.
pub const NOTE_VERSION: u16 = 1;
/// Size of the payload in the StarryOS hot-entry ELF note.
pub const NOTE_DESC_SIZE: u16 = 24;
/// Magic value in the StarryOS hot-entry ELF note payload.
pub const NOTE_MAGIC: u32 = 0x4B45_5843;
/// Flag marking a hot-entry declaration in the StarryOS ELF note.
pub const NOTE_FLAG_HOT_ENTRY: u16 = 1;
/// ELF machine identifier for AArch64.
pub const MACHINE_AARCH64: u16 = 183;
/// ELF machine identifier for RISC-V64.
pub const MACHINE_RISCV64: u16 = 243;

/// Memory descriptor kinds in [`KexecBootInfo::map`].
pub mod map_kind {
    /// Unused or free physical memory.
    pub const FREE: u32 = 0;
    /// General-purpose RAM.
    pub const RAM: u32 = 1;
    /// Range covered by the running kernel image.
    pub const KIMAGE: u32 = 2;
    /// Firmware-reserved or unavailable memory.
    pub const RESERVED: u32 = 3;
    /// Memory-mapped device registers.
    pub const MMIO: u32 = 4;
    /// Per-CPU runtime data.
    pub const PER_CPU: u32 = 5;
    /// Boot data that must stay pinned until handoff completes.
    pub const BOOT_DATA: u32 = 6;
    /// Boot memory that can be reclaimed after handoff.
    pub const RECLAIMABLE: u32 = 7;
}

/// Reasons a hot record is rejected before any state is published.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum KexecError {
    /// The handoff window is not aligned to [`WINDOW_ALIGN`].
    #[error("kexec handoff window is not aligned")]
    UnalignedWindow,
    /// The record magic does not match [`RECORD_MAGIC`].
    #[error("kexec handoff record magic is invalid")]
    InvalidMagic,
    /// The record wire version does not match [`RECORD_VERSION`].
    #[error("kexec handoff record version is unsupported")]
    UnsupportedVersion,
    /// The record ABI version does not match [`RECORD_ABI`].
    #[error("kexec handoff ABI is unsupported")]
    UnsupportedAbi,
    /// The record is shorter than its header.
    #[error("kexec handoff record is truncated")]
    Truncated,
    /// The encoded size is inconsistent with the fixed window layout.
    #[error("kexec handoff record size is invalid")]
    InvalidSize,
    /// A record field is outside its accepted range.
    #[error("kexec handoff field is out of range")]
    InvalidField,
    /// The command line bytes are invalid.
    #[error("kexec handoff command line is invalid")]
    InvalidCommandLine,
    /// The memory map or reclaim list exceeds its fixed capacity.
    #[error("kexec handoff memory map capacity is exceeded")]
    Capacity,
}

/// One physical memory range and its [`map_kind`] classification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MapEntry {
    /// Physical start address of the range.
    pub start: u64,
    /// Length of the range in bytes.
    pub len: u64,
    /// One of the [`map_kind`] constants.
    pub kind: u32,
    /// Reserved for future use; must be zero.
    pub reserved: u32,
}

impl MapEntry {
    fn range(&self) -> PhysicalRange {
        PhysicalRange::new(self.start, self.len)
    }

    const EMPTY: Self = Self {
        start: 0,
        len: 0,
        kind: map_kind::FREE,
        reserved: 0,
    };
}

/// A physical range owned by the outgoing kernel that the receiver may retire.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReclaimRange {
    /// Physical start address of the range.
    pub start: u64,
    /// Length of the range in bytes.
    pub len: u64,
}

impl ReclaimRange {
    const EMPTY: Self = Self { start: 0, len: 0 };
}

/// Decoded, validated hot-handoff record.
#[derive(Clone, Debug)]
pub struct KexecBootInfo {
    /// Physical range of the loaded target image.
    pub image: PhysicalRange,
    /// Physical address of the hot entry point.
    pub entry: u64,
    /// Physical range of the relative relocation table.
    pub rela: PhysicalRange,
    /// Physical range of the saved FDT.
    pub fdt: PhysicalRange,
    /// Physical range of the optional initramfs archive.
    pub initrd: PhysicalRange,
    /// Number of valid command-line bytes in [`Self::cmdline`].
    pub cmdline_len: u32,
    /// Number of valid entries in [`Self::map`].
    pub map_len: u32,
    /// Number of valid entries in [`Self::reclaim`].
    pub reclaim_len: u32,
    /// NUL-padded command-line bytes.
    pub cmdline: [u8; MAX_CMDLINE],
    /// Memory map entries that describe the receiver's boot memory.
    pub map: [MapEntry; MAX_MAP_ENTRIES],
    /// Ranges the outgoing kernel is retiring for later reclamation.
    pub reclaim: [ReclaimRange; MAX_RECLAIM_RANGES],
}

impl KexecBootInfo {
    /// Returns an empty record with zeroed lengths and ranges.
    pub const fn empty() -> Self {
        Self {
            image: PhysicalRange::new(0, 0),
            entry: 0,
            rela: PhysicalRange::new(0, 0),
            fdt: PhysicalRange::new(0, 0),
            initrd: PhysicalRange::new(0, 0),
            cmdline_len: 0,
            map_len: 0,
            reclaim_len: 0,
            cmdline: [0; MAX_CMDLINE],
            map: [MapEntry::EMPTY; MAX_MAP_ENTRIES],
            reclaim: [ReclaimRange::EMPTY; MAX_RECLAIM_RANGES],
        }
    }

    /// Replaces the record's command line after validating printable bytes.
    pub fn set_cmdline(&mut self, cmdline: &[u8]) -> Result<(), KexecError> {
        if cmdline.len() > MAX_CMDLINE || cmdline.iter().any(|byte| !valid_cmdline_byte(*byte)) {
            return Err(KexecError::InvalidCommandLine);
        }
        self.cmdline[..cmdline.len()].copy_from_slice(cmdline);
        for byte in &mut self.cmdline[cmdline.len()..] {
            *byte = 0;
        }
        self.cmdline_len = cmdline.len() as u32;
        Ok(())
    }

    /// Returns the validated command line as UTF-8 text.
    pub fn cmdline(&self) -> Result<&str, KexecError> {
        let bytes = self
            .cmdline
            .get(..self.cmdline_len as usize)
            .ok_or(KexecError::InvalidField)?;
        core::str::from_utf8(bytes).map_err(|_| KexecError::InvalidCommandLine)
    }

    /// Appends a memory-map entry if the record has capacity.
    pub fn push_map(&mut self, entry: MapEntry) -> Result<(), KexecError> {
        if entry.len == 0 || entry.start.checked_add(entry.len).is_none() {
            return Err(KexecError::InvalidField);
        }
        if self.map_len as usize == MAX_MAP_ENTRIES {
            return Err(KexecError::Capacity);
        }
        self.map[self.map_len as usize] = entry;
        self.map_len += 1;
        Ok(())
    }

    /// Appends a reclaim range if the record has capacity.
    pub fn push_reclaim(&mut self, range: PhysicalRange) -> Result<(), KexecError> {
        if range.len == 0 || range.start.checked_add(range.len).is_none() {
            return Err(KexecError::InvalidField);
        }
        if self.reclaim_len as usize == MAX_RECLAIM_RANGES {
            return Err(KexecError::Capacity);
        }
        self.reclaim[self.reclaim_len as usize] = ReclaimRange {
            start: range.start,
            len: range.len,
        };
        self.reclaim_len += 1;
        Ok(())
    }

    /// Returns the encoded record size in bytes, including its header and payload.
    pub fn encoded_len(&self) -> Result<usize, KexecError> {
        if self.map_len as usize > MAX_MAP_ENTRIES
            || self.reclaim_len as usize > MAX_RECLAIM_RANGES
            || self.cmdline_len as usize > MAX_CMDLINE
        {
            return Err(KexecError::InvalidSize);
        }
        let size = HEADER_SIZE
            .checked_add(self.map_len as usize * MAP_ENTRY_SIZE)
            .and_then(|size| size.checked_add(self.reclaim_len as usize * RECLAIM_ENTRY_SIZE))
            .and_then(|size| size.checked_add(self.cmdline_len as usize))
            .ok_or(KexecError::InvalidSize)?;
        if size > WINDOW_SIZE {
            return Err(KexecError::InvalidSize);
        }
        Ok(size)
    }

    /// Encodes the record into the start of `window`.
    pub fn encode(&self, window: &mut [u8]) -> Result<usize, KexecError> {
        if window.len() < WINDOW_SIZE {
            return Err(KexecError::InvalidSize);
        }
        let size = self.encoded_len()?;
        self.validate()?;
        window[..WINDOW_SIZE].fill(0);
        put_u64(window, 0, RECORD_MAGIC);
        put_u32(window, 8, RECORD_VERSION);
        put_u32(window, 12, size as u32);
        put_u32(window, 16, RECORD_ABI);
        put_u32(window, 20, self.cmdline_len);
        put_u64(window, 24, self.image.start);
        put_u64(window, 32, self.image.len);
        put_u64(window, 40, self.entry);
        put_u64(window, 48, self.rela.start);
        put_u64(window, 56, self.rela.len);
        put_u64(window, 64, self.fdt.start);
        put_u64(window, 72, self.fdt.len);
        put_u64(window, 80, self.initrd.start);
        put_u64(window, 88, self.initrd.len);
        put_u32(window, 96, self.map_len);
        put_u32(window, 100, self.reclaim_len);

        let mut offset = HEADER_SIZE;
        for entry in &self.map[..self.map_len as usize] {
            put_u64(window, offset, entry.start);
            put_u64(window, offset + 8, entry.len);
            put_u32(window, offset + 16, entry.kind);
            put_u32(window, offset + 20, entry.reserved);
            offset += MAP_ENTRY_SIZE;
        }
        for range in &self.reclaim[..self.reclaim_len as usize] {
            put_u64(window, offset, range.start);
            put_u64(window, offset + 8, range.len);
            offset += RECLAIM_ENTRY_SIZE;
        }
        window[offset..offset + self.cmdline_len as usize]
            .copy_from_slice(&self.cmdline[..self.cmdline_len as usize]);
        Ok(size)
    }

    /// Decodes and validates a record from a readable window.
    pub fn decode(window: &[u8]) -> Result<Self, KexecError> {
        if window.len() < HEADER_SIZE {
            return Err(KexecError::Truncated);
        }
        if get_u64(window, 0) != RECORD_MAGIC {
            return Err(KexecError::InvalidMagic);
        }
        if get_u32(window, 8) != RECORD_VERSION {
            return Err(KexecError::UnsupportedVersion);
        }
        if get_u32(window, 16) != RECORD_ABI {
            return Err(KexecError::UnsupportedAbi);
        }
        let size = get_u32(window, 12) as usize;
        if !(HEADER_SIZE..=WINDOW_SIZE).contains(&size) || size > window.len() {
            return Err(KexecError::InvalidSize);
        }
        let cmdline_len = get_u32(window, 20) as usize;
        let map_len = get_u32(window, 96) as usize;
        let reclaim_len = get_u32(window, 100) as usize;
        if cmdline_len > MAX_CMDLINE
            || map_len > MAX_MAP_ENTRIES
            || reclaim_len > MAX_RECLAIM_RANGES
        {
            return Err(KexecError::InvalidField);
        }
        let payload = HEADER_SIZE
            .checked_add(map_len * MAP_ENTRY_SIZE)
            .and_then(|value| value.checked_add(reclaim_len * RECLAIM_ENTRY_SIZE))
            .and_then(|value| value.checked_add(cmdline_len))
            .ok_or(KexecError::InvalidSize)?;
        if payload != size {
            return Err(KexecError::InvalidSize);
        }

        let mut record = Self::empty();
        record.image = PhysicalRange::new(get_u64(window, 24), get_u64(window, 32));
        record.entry = get_u64(window, 40);
        record.rela = PhysicalRange::new(get_u64(window, 48), get_u64(window, 56));
        record.fdt = PhysicalRange::new(get_u64(window, 64), get_u64(window, 72));
        record.initrd = PhysicalRange::new(get_u64(window, 80), get_u64(window, 88));
        record.map_len = map_len as u32;
        record.reclaim_len = reclaim_len as u32;

        let mut offset = HEADER_SIZE;
        for slot in &mut record.map[..map_len] {
            *slot = MapEntry {
                start: get_u64(window, offset),
                len: get_u64(window, offset + 8),
                kind: get_u32(window, offset + 16),
                reserved: get_u32(window, offset + 20),
            };
            offset += MAP_ENTRY_SIZE;
        }
        for slot in &mut record.reclaim[..reclaim_len] {
            *slot = ReclaimRange {
                start: get_u64(window, offset),
                len: get_u64(window, offset + 8),
            };
            offset += RECLAIM_ENTRY_SIZE;
        }
        record.cmdline[..cmdline_len].copy_from_slice(&window[offset..offset + cmdline_len]);
        record.cmdline_len = cmdline_len as u32;
        record.validate()?;
        Ok(record)
    }

    fn validate(&self) -> Result<(), KexecError> {
        if !range_valid(self.image.start, self.image.len) || self.entry < self.image.start {
            return Err(KexecError::InvalidField);
        }
        if self.entry >= self.image.start + self.image.len {
            return Err(KexecError::InvalidField);
        }
        if !range_valid(self.rela.start, self.rela.len)
            || !range_valid(self.fdt.start, self.fdt.len)
        {
            return Err(KexecError::InvalidField);
        }
        if self.rela.len != 0 && (self.rela.len % 24 != 0 || !self.rela.start.is_multiple_of(8)) {
            return Err(KexecError::InvalidField);
        }
        if self.rela.len != 0
            && (self.rela.start < self.image.start
                || self.rela.start + self.rela.len > self.image.start + self.image.len)
        {
            return Err(KexecError::InvalidField);
        }
        if self.initrd.len != 0 && !range_valid(self.initrd.start, self.initrd.len) {
            return Err(KexecError::InvalidField);
        }
        self.validate_memory_map()?;
        if !self.cmdline[..self.cmdline_len as usize]
            .iter()
            .all(|byte| valid_cmdline_byte(*byte))
        {
            return Err(KexecError::InvalidCommandLine);
        }
        self.cmdline().map_err(|_| KexecError::InvalidCommandLine)?;
        Ok(())
    }
}

fn range_valid(start: u64, len: u64) -> bool {
    len == 0 || start.checked_add(len).is_some()
}

fn valid_cmdline_byte(byte: u8) -> bool {
    byte == b' ' || (0x21..=0x7e).contains(&byte)
}

fn put_u32(window: &mut [u8], offset: usize, value: u32) {
    window[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(window: &mut [u8], offset: usize, value: u64) {
    window[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn get_u32(window: &[u8], offset: usize) -> u32 {
    // The caller bounds the header and payload before every access.
    let bytes = &window[offset..offset + 4];
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn get_u64(window: &[u8], offset: usize) -> u64 {
    let bytes = &window[offset..offset + 8];
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

const _: () = assert!(
    HEADER_SIZE
        + MAX_MAP_ENTRIES * MAP_ENTRY_SIZE
        + MAX_RECLAIM_RANGES * RECLAIM_ENTRY_SIZE
        + MAX_CMDLINE
        <= WINDOW_SIZE
);
const _: () = assert!(size_of::<MapEntry>() == MAP_ENTRY_SIZE);
const _: () = assert!(size_of::<ReclaimRange>() == RECLAIM_ENTRY_SIZE);

static HOT_RECORD: BootCell<Option<KexecBootInfo>> = BootCell::new(None);

/// Prechecks the handoff header and returns the validated RELA physical start
/// without reading any global or GOT-backed value. Zero means rejection; a
/// valid zero-length table returns the sentinel `1`.
///
/// The caller runs before relocations with translation disabled. Only the
/// fixed header fields and the image/RELA bounds are read from the immutable
/// window; full record validation still happens in [`receive`] after the
/// returned range has been applied.
///
/// # Safety
/// `window_paddr` must be a readable, aligned two-page window owned by the
/// outgoing kernel.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn precheck_hot_relocations(window_paddr: usize) -> u64 {
    const INVALID: u64 = 0;

    if window_paddr == 0 || !window_paddr.is_multiple_of(WINDOW_ALIGN) {
        return INVALID;
    }

    macro_rules! read_u64 {
        ($offset:expr) => {
            unsafe { core::ptr::read_unaligned((window_paddr + $offset) as *const u64) }
        };
    }
    macro_rules! read_u32 {
        ($offset:expr) => {
            unsafe { core::ptr::read_unaligned((window_paddr + $offset) as *const u32) }
        };
    }

    if read_u64!(0) != RECORD_MAGIC || read_u32!(8) != RECORD_VERSION || read_u32!(16) != RECORD_ABI
    {
        return INVALID;
    }
    let size = read_u32!(12) as usize;
    if !(HEADER_SIZE..=WINDOW_SIZE).contains(&size) {
        return INVALID;
    }
    let cmdline_len = read_u32!(20) as usize;
    let map_len = read_u32!(96) as usize;
    let reclaim_len = read_u32!(100) as usize;
    if cmdline_len > MAX_CMDLINE || map_len > MAX_MAP_ENTRIES || reclaim_len > MAX_RECLAIM_RANGES {
        return INVALID;
    }
    if size
        != HEADER_SIZE + map_len * MAP_ENTRY_SIZE + reclaim_len * RECLAIM_ENTRY_SIZE + cmdline_len
    {
        return INVALID;
    }

    let image_start = read_u64!(24);
    let image_len = read_u64!(32);
    let entry = read_u64!(40);
    let rela_start = read_u64!(48);
    let rela_len = read_u64!(56);
    let Some(image_end) = image_start.checked_add(image_len) else {
        return INVALID;
    };
    if image_start == 0 || image_len == 0 || entry < image_start || entry >= image_end {
        return INVALID;
    }
    if rela_len != 0 {
        let Some(rela_end) = rela_start.checked_add(rela_len) else {
            return INVALID;
        };
        if rela_len % 24 != 0
            || rela_start % 8 != 0
            || rela_start < image_start
            || rela_end > image_end
        {
            return INVALID;
        }
    }

    if rela_len == 0 {
        // A zero-length table still passes the precheck; `apply_hot` checks
        // the length before using this sentinel.
        return 1;
    }
    rela_start
}

/// Validates and publishes a record supplied by the outgoing kernel.
///
/// # Safety
/// `window_paddr` must name a two-page caller-owned window that stays readable
/// and unmodified until the receiver finishes its early takeover. The caller
/// must run on the boot CPU with local IRQs masked and must not have taken any
/// borrow of the current memory map. Both the window and the referenced
/// immutable FDT must be readable by physical address with the MMU off.
pub unsafe fn receive(window_paddr: usize) -> Result<(), KexecError> {
    if window_paddr == 0 || !window_paddr.is_multiple_of(WINDOW_ALIGN) {
        return Err(KexecError::UnalignedWindow);
    }
    // SAFETY: the hot-entry calling convention guarantees the window is mapped
    // identity in the current address space and owned by the outgoing kernel.
    let window = unsafe { core::slice::from_raw_parts(window_paddr as *const u8, WINDOW_SIZE) };
    let record = KexecBootInfo::decode(window)?;
    record.validate_window(PhysicalRange::new(window_paddr as u64, WINDOW_SIZE as u64))?;
    // SAFETY: the decoded map proved FDT ownership, and the handoff contract
    // guarantees immutable access to every byte of that reserved blob.
    if !unsafe { crate::fdt::install_hot_fdt(record.fdt) } {
        return Err(KexecError::InvalidField);
    }
    // SAFETY: the boot CPU publishes the decoded record before any consumer.
    unsafe {
        HOT_RECORD.update(|slot| *slot = Some(record));
    }
    Ok(())
}

/// Whether this boot received a valid hot-handoff record.
pub fn active() -> bool {
    HOT_RECORD.is_some()
}

/// The validated hot-handoff record, if this is a hot boot.
pub fn record() -> Option<&'static KexecBootInfo> {
    HOT_RECORD.as_ref()
}

/// Command line supplied by the record. A hot record always defines it; an
/// empty command line is a real value, not a request to inherit `/chosen`.
pub fn cmdline() -> Option<&'static str> {
    record().and_then(|record| record.cmdline().ok())
}

/// Returns the physical range of the initramfs inherited from the previous kernel.
pub fn initrd() -> PhysicalRange {
    record().map_or(PhysicalRange::new(0, 0), |record| record.initrd)
}

/// Returns the physical range of the FDT saved for this kernel.
pub fn fdt() -> PhysicalRange {
    record().map_or(PhysicalRange::new(0, 0), |record| record.fdt)
}

/// Physical range of the currently running image (including BSS).
pub fn current_image_range() -> core::ops::Range<usize> {
    record().map_or_else(crate::mem::kimage_range, |record| {
        record.image.start as usize..record.image.end().expect("validated image range") as usize
    })
}

/// Range of the saved FDT used by this kernel, including all blob bytes.
pub fn current_fdt_range() -> Option<PhysicalRange> {
    let start = crate::fdt_addr_phys()? as u64;
    let len = crate::fdt::fdt_base()?.header().totalsize as u64;
    Some(PhysicalRange::new(start, len))
}

/// Checks the direct-boot facts visible to a guest, not the emulator's identity.
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub fn direct_virt_profile() -> bool {
    let efi = crate::firmware_system_table().is_some();
    let single_cpu = crate::fdt::has_single_boot_cpu();
    let Some(tree) = crate::fdt::fdt_base() else {
        return false;
    };
    let Some(root) = tree.find_by_path("/") else {
        return false;
    };
    // QEMU virt advertises root `compatible = "riscv-virtio"` and keeps the
    // `riscv-virtio,qemu` spelling in `model` (the banner/platform name).
    // Accept both so the check follows the compatible property, not the model.
    let machines: &[&str] = cfg_select! {
        target_arch = "aarch64" => &["linux,dummy-virt"],
        target_arch = "riscv64" => &["riscv-virtio,qemu", "riscv-virtio"],
    };
    let gic_supported = !cfg!(target_arch = "aarch64")
        || (crate::fdt::has_compatible("arm,cortex-a15-gic")
            && !crate::fdt::has_compatible("arm,gic-v3"));
    !efi && single_cpu && gic_supported && root.compatibles().any(|kind| machines.contains(&kind))
}

/// Returns each virtio-mmio resource, including invalid declarations as `None`.
pub fn virtio_mmio_registers() -> Option<impl Iterator<Item = Option<(usize, usize)>>> {
    let tree = crate::fdt::fdt_base()?;
    Some(tree.all_nodes().filter_map(|node| {
        node.compatibles()
            .any(|name| name == "virtio,mmio")
            .then(|| {
                let mut regs = node.reg()?;
                let reg = regs.next()?;
                if regs.next().is_some() {
                    return None;
                }
                Some((
                    usize::try_from(reg.address).ok()?,
                    usize::try_from(reg.size?).ok()?,
                ))
            })
    }))
}

fn memory_type(kind: u32) -> MemoryType {
    match kind {
        map_kind::FREE => MemoryType::Free,
        map_kind::RAM => MemoryType::Ram,
        map_kind::KIMAGE => MemoryType::KImage,
        map_kind::RESERVED => MemoryType::Reserved,
        map_kind::MMIO => MemoryType::Mmio,
        map_kind::PER_CPU => MemoryType::PerCpuData,
        map_kind::BOOT_DATA => MemoryType::BootData,
        _ => MemoryType::BootReclaimable,
    }
}

fn memory_kind(memory_type: MemoryType) -> u32 {
    match memory_type {
        MemoryType::Free => map_kind::FREE,
        MemoryType::Ram => map_kind::RAM,
        MemoryType::KImage => map_kind::KIMAGE,
        MemoryType::Reserved | MemoryType::FirmwareRuntime => map_kind::RESERVED,
        MemoryType::Mmio => map_kind::MMIO,
        MemoryType::PerCpuData => map_kind::PER_CPU,
        MemoryType::BootData | MemoryType::ReclaimableInitramfs => map_kind::BOOT_DATA,
        MemoryType::BootReclaimable => map_kind::RECLAIMABLE,
    }
}

/// Seeds the receiver's boot memory map from the validated hot record.
///
/// Runs once on the boot CPU before the boot allocator starts. A malformed map
/// is a terminal boot failure, not a recoverable syscall error.
pub(crate) fn init_memory_map(record: &KexecBootInfo) {
    for entry in record.entries() {
        crate::mem::add_memory_descriptor(MemoryDescriptor::new_with_range(
            entry.start as usize..(entry.start + entry.len) as usize,
            memory_type(entry.kind),
        ))
        .unwrap_or_else(|error| {
            crate::entry::abort_boot(format_args!(
                "kexec memory map conflict at {:#x}+{:#x}: {error:?}",
                entry.start, entry.len
            ))
        });
    }

    if let Some(pages) = memory::page_cover(record.initrd) {
        crate::boot_payload::stage_inherited(
            record.initrd.start as usize,
            record.initrd.end().expect("validated initrd range") as usize,
            pages,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(align(4096))]
    struct AlignedWindow([u8; WINDOW_SIZE]);

    fn sample() -> KexecBootInfo {
        let mut record = KexecBootInfo::empty();
        record.image = PhysicalRange::new(0x4000_0000, 0x20_0000);
        record.entry = 0x4000_1000;
        record.rela = PhysicalRange::new(0x4010_0000, 48);
        record.fdt = PhysicalRange::new(0x4f00_0000, 0x1000);
        record.initrd = PhysicalRange::new(0x4100_0000, 0x2000);
        record
            .set_cmdline(b"console=ttyS0 root=/dev/nvme0n1")
            .unwrap();
        for (range, kind) in [
            (record.image, map_kind::KIMAGE),
            (record.initrd, map_kind::BOOT_DATA),
            (record.fdt, map_kind::RESERVED),
            (
                PhysicalRange::new(0x8020_0000, 0x40_0000),
                map_kind::RECLAIMABLE,
            ),
        ] {
            record
                .push_map(MapEntry {
                    start: range.start,
                    len: range.len,
                    kind,
                    reserved: 0,
                })
                .unwrap();
        }
        record
            .push_reclaim(PhysicalRange::new(0x8020_0000, 0x40_0000))
            .unwrap();
        record
    }

    #[test]
    fn hot_precheck_returns_the_validated_relocation_range() {
        let record = sample();
        let mut window = AlignedWindow([0u8; WINDOW_SIZE]);
        record.encode(&mut window.0).unwrap();
        let result = unsafe { precheck_hot_relocations(window.0.as_ptr() as usize) };
        assert_eq!(result, record.rela.start);
    }

    #[test]
    fn hot_precheck_rejects_bad_header_and_outside_image_rela() {
        let record = sample();
        let mut window = AlignedWindow([0u8; WINDOW_SIZE]);
        record.encode(&mut window.0).unwrap();
        let call =
            |window: &mut [u8]| unsafe { precheck_hot_relocations(window.as_mut_ptr() as usize) };

        window.0[0] ^= 0xff;
        assert_eq!(call(&mut window.0), 0);

        record.encode(&mut window.0).unwrap();
        put_u64(&mut window.0, 48, record.image.start - 1);
        assert_eq!(call(&mut window.0), 0);

        record.encode(&mut window.0).unwrap();
        put_u64(&mut window.0, 48, record.rela.start + 1);
        assert_eq!(call(&mut window.0), 0);
        assert_eq!(
            KexecBootInfo::decode(&window.0).unwrap_err(),
            KexecError::InvalidField
        );

        record.encode(&mut window.0).unwrap();
        put_u32(&mut window.0, 96, MAX_MAP_ENTRIES as u32 + 1);
        assert_eq!(call(&mut window.0), 0);
    }

    #[test]
    fn round_trip_preserves_every_field() {
        let record = sample();
        let mut window = [0xa5u8; WINDOW_SIZE];
        let size = record.encode(&mut window).unwrap();
        assert!(size <= WINDOW_SIZE);
        assert!(window[size..].iter().all(|byte| *byte == 0));

        let decoded = KexecBootInfo::decode(&window).unwrap();
        assert_eq!(decoded.image, record.image);
        assert_eq!(decoded.entry, record.entry);
        assert_eq!(decoded.rela, record.rela);
        assert_eq!(decoded.fdt, record.fdt);
        assert_eq!(decoded.initrd, record.initrd);
        assert_eq!(decoded.cmdline().unwrap(), record.cmdline().unwrap());
        assert_eq!(decoded.map[..1], record.map[..1]);
        assert_eq!(decoded.reclaim[..1], record.reclaim[..1]);
    }

    #[test]
    fn rejects_bad_magic_version_and_size() {
        let record = sample();
        let mut window = [0u8; WINDOW_SIZE];
        record.encode(&mut window).unwrap();
        window[0] ^= 0xff;
        assert_eq!(
            KexecBootInfo::decode(&window).unwrap_err(),
            KexecError::InvalidMagic
        );

        let mut window = [0u8; WINDOW_SIZE];
        record.encode(&mut window).unwrap();
        window[8] = 2;
        assert_eq!(
            KexecBootInfo::decode(&window).unwrap_err(),
            KexecError::UnsupportedVersion
        );

        let mut window = [0u8; WINDOW_SIZE];
        record.encode(&mut window).unwrap();
        put_u32(&mut window, 12, WINDOW_SIZE as u32 + 1);
        assert_eq!(
            KexecBootInfo::decode(&window).unwrap_err(),
            KexecError::InvalidSize
        );
    }

    #[test]
    fn rejects_out_of_bounds_fields_without_reading_payload() {
        let record = sample();
        let mut window = [0u8; WINDOW_SIZE];
        record.encode(&mut window).unwrap();
        put_u32(&mut window, 96, MAX_MAP_ENTRIES as u32 + 1);
        assert_eq!(
            KexecBootInfo::decode(&window).unwrap_err(),
            KexecError::InvalidField
        );

        let mut window = [0u8; WINDOW_SIZE];
        record.encode(&mut window).unwrap();
        put_u32(&mut window, 20, MAX_CMDLINE as u32 + 1);
        assert_eq!(
            KexecBootInfo::decode(&window).unwrap_err(),
            KexecError::InvalidField
        );
    }

    #[test]
    fn accepts_full_capacity_within_the_fixed_window() {
        let mut record = KexecBootInfo::empty();
        record.image = PhysicalRange::new(0x4000_0000, 0x1000);
        record.entry = 0x4000_0000;
        record.fdt = PhysicalRange::new(0x4000_1000, 0x1000);
        record.set_cmdline(&[b'x'; MAX_CMDLINE]).unwrap();
        for index in 0..MAX_MAP_ENTRIES {
            let kind = match index {
                0 => map_kind::KIMAGE,
                1 => map_kind::RESERVED,
                i if i < 2 + MAX_RECLAIM_RANGES => map_kind::RECLAIMABLE,
                _ => map_kind::FREE,
            };
            record
                .push_map(MapEntry {
                    start: 0x4000_0000 + index as u64 * 0x1000,
                    len: 0x1000,
                    kind,
                    reserved: 0,
                })
                .unwrap();
        }
        for index in 0..MAX_RECLAIM_RANGES {
            record
                .push_reclaim(PhysicalRange::new(
                    0x4000_2000 + index as u64 * 0x1000,
                    0x1000,
                ))
                .unwrap();
        }
        let mut window = [0u8; WINDOW_SIZE];
        assert!(record.encode(&mut window).is_ok());
        assert!(KexecBootInfo::decode(&window).is_ok());
    }

    #[test]
    fn rejects_non_printable_cmdline() {
        let mut record = KexecBootInfo::empty();
        assert_eq!(
            record.set_cmdline(b"bad\nline"),
            Err(KexecError::InvalidCommandLine)
        );
        assert_eq!(
            record.set_cmdline(&[b'x'; MAX_CMDLINE + 1]),
            Err(KexecError::InvalidCommandLine)
        );
        assert!(record.set_cmdline(&[b'x'; MAX_CMDLINE]).is_ok());
    }
}
