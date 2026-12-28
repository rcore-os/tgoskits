//! Version 5, pointer-free EFI configuration-table wire format.
//! Producers and consumers must be rebuilt together. Earlier versions are rejected.
use core::mem::size_of;

use super::{ApplicationMetadata, HandoffError, MAX_CMDLINE, MAX_METADATA, validate_cmdline};
use crate::boot_resources::{
    AllocationSnapshot, MAX_ALLOCATIONS, MAX_RESOURCES, PhysicalRange, ResourceSnapshot,
};

#[cfg(any(
    all(target_os = "uefi", feature = "efi-handoff"),
    all(not(target_os = "uefi"), efi),
    all(
        test,
        any(
            target_arch = "aarch64",
            target_arch = "loongarch64",
            target_arch = "x86_64"
        )
    )
))]
pub(crate) const HANDOFF_GUID: uefi::Guid = uefi::guid!("7b9fa931-a25b-d043-b13c-63435428c473");
const MAGIC: u64 = 0x5342_4841_4e44_4f46;
const VERSION: u32 = 5;
/// Maximum number of memory-map regions carried by one handoff record.
pub const MAX_REGIONS: usize = 128;

/// Stable wire discriminants; shared by validation and platform conversion.
pub(crate) mod memory_kind {
    pub const FREE: u32 = 0;
    pub const RAM: u32 = 1;
    pub const KIMAGE: u32 = 2;
    pub const RESERVED: u32 = 3;
    pub const MMIO: u32 = 4;
    pub const PER_CPU: u32 = 5;
    pub const BOOT_DATA: u32 = 6;
    pub const RECLAIMABLE: u32 = 7;
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
/// One page-aligned memory-map entry in the EFI handoff wire format.
pub struct MemoryRegion {
    /// Page-aligned physical extent represented by this entry.
    pub range: PhysicalRange,
    /// 0: Free, 1: Ram, 2: KImage, 3: Reserved, 4: MMIO, 5: PerCpuData,
    /// 6: BootData (current stage), 7: BootReclaimable (pending target takeover).
    /// The wire values are defined once in `memory_kind`.
    pub kind: u32,
    /// Reserved for future wire-format extensions and must be zero.
    pub reserved: u32,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Header {
    magic: u64,
    version: u32,
    size: u32,
}

/// Linear boot scanout descriptor. All zeroes mean no inherited output.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FirmwareDisplay {
    pub(crate) base: u64,
    pub(crate) length: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) stride: u32,
    pub(crate) fourcc: u32,
}
impl FirmwareDisplay {
    pub(crate) fn layout(self) -> Option<rdif_image_core::Scanout> {
        use rdif_image_core::{FourCc, Scanout, Size};
        if self.base == 0
            || !self.base.is_multiple_of(4)
            || self.base.checked_add(self.length).is_none()
        {
            return None;
        }
        Scanout::new(
            Size {
                width: self.width,
                height: self.height,
            },
            self.stride as usize,
            FourCc(self.fourcc),
            usize::try_from(self.length).ok()?,
        )
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
/// Pointer-free version 5 handoff record stored in an EFI configuration table.
pub struct HandoffRecord {
    header: Header,
    pub(crate) display: FirmwareDisplay,
    // 0: firmware services are active; 1: inherited post-EBS reservations.
    boot_services_exited: u64,
    /// Page-aligned physical range of the target image.
    pub image: PhysicalRange,
    /// Caller image retired only after the receiver installs its own context.
    pub caller_image: PhysicalRange,
    /// Physical range of the initramfs archive, or a zero range when absent.
    pub archive: PhysicalRange,
    /// Number of valid bytes in `cmdline_bytes`.
    pub cmdline_len: u32,
    /// Command-line bytes followed by zero padding.
    pub cmdline_bytes: [u8; MAX_CMDLINE + 1],
    /// Number of valid entries at the start of `resources`.
    pub resource_count: u32,
    /// Boot resource reservations available to the target.
    pub resources: [ResourceSnapshot; MAX_RESOURCES],
    /// Number of valid entries at the start of `allocations`.
    pub allocation_count: u32,
    /// Live allocations that must survive the handoff.
    pub allocations: [AllocationSnapshot; MAX_ALLOCATIONS],
    /// Sixteen-byte application identifier; all zeros means no metadata.
    pub metadata_id: [u8; 16],
    /// Application metadata format version; zero means no metadata.
    pub metadata_version: u32,
    /// Number of valid bytes in `metadata_bytes`.
    pub metadata_len: u32,
    /// Application metadata payload followed by zero padding.
    pub metadata_bytes: [u8; MAX_METADATA],
    /// Number of valid entries at the start of `memory_map`.
    pub memory_map_len: u32,
    /// Memory-map entries describing the target's physical address space.
    pub memory_map: [MemoryRegion; MAX_REGIONS],
}
impl Default for HandoffRecord {
    fn default() -> Self {
        Self::empty()
    }
}
impl HandoffRecord {
    /// Creates an empty post-Boot-Services record with version and size fields
    /// initialized for this build.
    pub const fn empty() -> Self {
        Self {
            header: Header {
                magic: MAGIC,
                version: VERSION,
                size: size_of::<Self>() as u32,
            },
            display: FirmwareDisplay {
                base: 0,
                length: 0,
                width: 0,
                height: 0,
                stride: 0,
                fourcc: 0,
            },
            boot_services_exited: 1,
            image: PhysicalRange::new(0, 0),
            caller_image: PhysicalRange::new(0, 0),
            archive: PhysicalRange::new(0, 0),
            cmdline_len: 0,
            cmdline_bytes: [0; MAX_CMDLINE + 1],
            resource_count: 0,
            resources: [ResourceSnapshot {
                id: 0,
                range: PhysicalRange::new(0, 0),
                initialized: 0,
            }; MAX_RESOURCES],
            allocation_count: 0,
            allocations: [AllocationSnapshot {
                resource_id: 0,
                range: PhysicalRange::new(0, 0),
            }; MAX_ALLOCATIONS],
            metadata_id: [0; 16],
            metadata_version: 0,
            metadata_len: 0,
            metadata_bytes: [0; MAX_METADATA],
            memory_map_len: 0,
            memory_map: [MemoryRegion {
                range: PhysicalRange::new(0, 0),
                kind: memory_kind::FREE,
                reserved: 0,
            }; MAX_REGIONS],
        }
    }
    /// Describes a firmware-owned invocation. Resources are still managed by
    /// Boot Services; this record does not replace the firmware memory map.
    pub fn for_firmware(spec: super::HandoffSpec<'_>) -> Result<Self, HandoffError> {
        spec.validate()?;
        if !spec.preserve.is_empty() {
            return Err(HandoffError::InvalidTarget);
        }
        let mut record = Self::empty();
        record.boot_services_exited = 0;
        record.image = spec.image;
        if let Some(cmdline) = spec.cmdline {
            record.set_cmdline(cmdline)?;
        }
        if let Some(metadata) = spec.metadata {
            record.set_metadata(metadata)?;
        }
        record.validate()?;
        Ok(record)
    }
    /// Reports whether firmware Boot Services have already exited.
    ///
    /// A `false` result identifies a firmware-owned invocation whose resources
    /// are still managed by Boot Services.
    pub fn boot_services_exited(&self) -> bool {
        self.boot_services_exited == 1
    }

    /// Validates and stores a command line in this record.
    ///
    /// Returns [`HandoffError::InvalidCommandLine`] if the command line
    /// exceeds [`MAX_CMDLINE`] or contains bytes other than ASCII graphics and
    /// spaces.
    pub fn set_cmdline(&mut self, cmdline: &str) -> Result<(), HandoffError> {
        validate_cmdline(cmdline)?;
        self.cmdline_bytes.fill(0);
        self.cmdline_bytes[..cmdline.len()].copy_from_slice(cmdline.as_bytes());
        self.cmdline_len = cmdline.len() as u32;
        Ok(())
    }
    /// Returns the stored command line after checking its length, UTF-8
    /// encoding, and allowed character set.
    ///
    /// Returns [`HandoffError::InvalidCommandLine`] if validation fails.
    pub fn cmdline(&self) -> Result<&str, HandoffError> {
        let bytes = self
            .cmdline_bytes
            .get(..self.cmdline_len as usize)
            .ok_or(HandoffError::InvalidCommandLine)?;
        let cmdline = core::str::from_utf8(bytes).map_err(|_| HandoffError::InvalidCommandLine)?;
        validate_cmdline(cmdline)?;
        Ok(cmdline)
    }
    /// Validates and copies application metadata into this record.
    ///
    /// Returns [`HandoffError::InvalidMetadata`] if the metadata is invalid.
    pub fn set_metadata(&mut self, metadata: ApplicationMetadata<'_>) -> Result<(), HandoffError> {
        metadata.validate()?;
        self.metadata_id = metadata.id;
        self.metadata_version = metadata.version;
        self.metadata_bytes.fill(0);
        self.metadata_bytes[..metadata.bytes.len()].copy_from_slice(metadata.bytes);
        self.metadata_len = metadata.bytes.len() as u32;
        Ok(())
    }
    /// Returns a borrowed view of the stored application metadata.
    ///
    /// Returns `None` when no metadata identifier is present or the stored
    /// length exceeds the payload buffer.
    pub fn metadata(&self) -> Option<ApplicationMetadata<'_>> {
        if self.metadata_id == [0; 16] {
            return None;
        }
        Some(ApplicationMetadata {
            id: self.metadata_id,
            version: self.metadata_version,
            bytes: self.metadata_bytes.get(..self.metadata_len as usize)?,
        })
    }
    /// Returns the valid resource snapshot entries.
    ///
    /// Returns [`HandoffError::InvalidProtocol`] if `resource_count` exceeds
    /// the record's capacity.
    pub fn resource_slice(&self) -> Result<&[ResourceSnapshot], HandoffError> {
        self.resources
            .get(..self.resource_count as usize)
            .ok_or(HandoffError::InvalidProtocol)
    }
    /// Returns the valid live-allocation entries.
    ///
    /// Returns [`HandoffError::InvalidProtocol`] if `allocation_count` exceeds
    /// the record's capacity.
    pub fn allocation_slice(&self) -> Result<&[AllocationSnapshot], HandoffError> {
        self.allocations
            .get(..self.allocation_count as usize)
            .ok_or(HandoffError::InvalidProtocol)
    }
    /// Validates the header, payload bounds, image and caller ranges, resource
    /// and allocation accounting, and memory-map ownership constraints.
    ///
    /// Returns [`HandoffError::UnsupportedVersion`] for an unknown protocol
    /// version and the corresponding handoff error for malformed data.
    pub fn validate(&self) -> Result<(), HandoffError> {
        self.validate_with_map().map(|_| ())
    }

    fn validate_with_map(&self) -> Result<(&str, Option<super::memory::BootMap>), HandoffError> {
        validate_header(self.header)?;
        let cmdline = self.cmdline()?;
        if !self.image.valid()
            || !self.image.start.is_multiple_of(4096)
            || !self.image.len.is_multiple_of(4096)
        {
            return Err(HandoffError::InvalidTarget);
        }
        if self.metadata_id == [0; 16] {
            if self.metadata_len != 0 || self.metadata_version != 0 {
                return Err(HandoffError::InvalidMetadata);
            }
        } else {
            self.metadata()
                .ok_or(HandoffError::InvalidMetadata)?
                .validate()?;
        }
        if self.boot_services_exited == 0 {
            return if self.display == FirmwareDisplay::default()
                && self.resource_count == 0
                && self.allocation_count == 0
                && self.memory_map_len == 0
                && self.archive == PhysicalRange::default()
            {
                Ok((cmdline, None))
            } else {
                Err(HandoffError::InvalidProtocol)
            };
        }
        if self.boot_services_exited != 1 {
            return Err(HandoffError::InvalidProtocol);
        }
        if !self.caller_image.valid() || self.caller_image.overlaps(self.image) {
            return Err(HandoffError::InvalidTarget);
        }
        let resources = self.resource_slice()?;
        for (i, r) in resources.iter().enumerate() {
            r.validate()?;
            if resources[..i]
                .iter()
                .any(|v| v.id == r.id || v.range.overlaps(r.range))
            {
                return Err(HandoffError::InvalidProtocol);
            }
        }
        let allocations = self.allocation_slice()?;
        for (i, allocation) in allocations.iter().enumerate() {
            if !allocation.valid_for(resources)
                || allocation.range.overlaps(self.caller_image)
                || allocations[..i]
                    .iter()
                    .any(|a| a.range.overlaps(allocation.range))
            {
                return Err(HandoffError::InvalidProtocol);
            }
        }
        let allocated = |range: PhysicalRange| allocations.iter().any(|a| a.range.contains(range));
        if !allocated(self.image) {
            return Err(HandoffError::InvalidTarget);
        }
        if self.archive != PhysicalRange::default()
            && (!allocated(self.archive)
                || allocations
                    .iter()
                    .any(|a| a.range.contains(self.archive) && a.range.overlaps(self.image)))
        {
            return Err(HandoffError::InvalidProtocol);
        }
        let regions = self
            .memory_map
            .get(..self.memory_map_len as usize)
            .ok_or(HandoffError::InvalidProtocol)?;
        if regions.is_empty() {
            return Err(HandoffError::InvalidProtocol);
        }
        // BootMap checks the source intervals before projecting any ownership
        // changes. Check coverage against the original kinds, not the projection.
        let receiver = self.receiver_map(&[])?;
        if self.display != FirmwareDisplay::default() {
            let range = PhysicalRange::new(self.display.base, self.display.length);
            if self.display.layout().is_none()
                || !regions.iter().any(|r| {
                    matches!(r.kind, memory_kind::RESERVED | memory_kind::MMIO)
                        && r.range.contains(range)
                })
            {
                return Err(HandoffError::InvalidProtocol);
            }
        }
        // The caller can execute inside an arena, but only BootData may back
        // a transferred allocation, including padding reclaimed with an archive.
        for (range, live) in resources
            .iter()
            .map(|r| (r.range, false))
            .chain(allocations.iter().map(|a| (a.range, true)))
        {
            let mut cursor = range.start;
            let end = range.end().unwrap();
            while cursor < end {
                let region = regions
                    .iter()
                    .find(|r| r.range.start <= cursor && cursor < r.range.end().unwrap())
                    .ok_or(HandoffError::InvalidProtocol)?;
                match region.kind {
                    memory_kind::BOOT_DATA => {}
                    memory_kind::KIMAGE | memory_kind::RECLAIMABLE if !live => {}
                    _ => return Err(HandoffError::InvalidProtocol),
                }
                cursor = end.min(region.range.end().unwrap());
            }
        }
        if !regions
            .iter()
            .any(|r| r.range.start <= self.image.start && r.range.end() >= self.image.end())
        {
            return Err(HandoffError::InvalidTarget);
        }
        // Every receiver plan is a set of prefixes of these capacities. Each
        // prefix introduces at most two boundaries. Reserve that space before
        // publishing so a valid target plan cannot overflow during restoration.
        if receiver.len + 2 * resources.len() > MAX_REGIONS {
            return Err(HandoffError::InvalidProtocol);
        }
        Ok((cmdline, Some(receiver)))
    }

    pub(crate) fn receiver_map(
        &self,
        retained: &[ResourceSnapshot],
    ) -> Result<super::memory::BootMap, HandoffError> {
        use memory_kind::{BOOT_DATA, KIMAGE, PER_CPU, RECLAIMABLE};

        use super::memory::BootMap;
        let mut map = BootMap::from_regions(
            self.memory_map
                .get(..self.memory_map_len as usize)
                .ok_or(HandoffError::InvalidProtocol)?,
        )?;
        for region in &mut map.regions[..map.len] {
            if matches!(region.kind, KIMAGE | PER_CPU | BOOT_DATA) {
                region.kind = RECLAIMABLE;
            }
        }
        map.coalesce();
        for resource in retained.iter().filter(|r| r.id != 0) {
            map.assign(resource.range, BOOT_DATA)?;
        }
        for allocation in self.allocation_slice()? {
            map.assign(allocation.range, BOOT_DATA)?;
        }
        Ok(map)
    }

    /// Checks the fixed-size header before borrowing the complete record.
    ///
    /// # Safety
    /// `pointer` must reference at least a readable Header in a trusted EFI
    /// allocation. After a valid header, its reported allocation must contain
    /// `size_of::<Self>()` readable, aligned bytes and stay immutable for `'a`.
    pub unsafe fn from_ptr<'a>(pointer: *const Self) -> Result<&'a Self, HandoffError> {
        // SAFETY: the same allocation and lifetime requirements apply.
        unsafe { Self::from_ptr_with_map(pointer) }.map(|(record, ..)| record)
    }

    /// Returns the validated command line and, for post-EBS records, the receiver map.
    ///
    /// # Safety
    /// The pointer must satisfy the contract of `Self::from_ptr`.
    pub(crate) unsafe fn from_ptr_with_map<'a>(
        pointer: *const Self,
    ) -> Result<(&'a Self, &'a str, Option<super::memory::BootMap>), HandoffError> {
        if pointer.is_null() || !(pointer as usize).is_multiple_of(core::mem::align_of::<Self>()) {
            return Err(HandoffError::InvalidProtocol);
        }
        // SAFETY: only the fixed header is read before checking its ABI and size.
        let header = unsafe { pointer.cast::<Header>().read() };
        validate_header(header)?;
        // SAFETY: the caller guarantees the full allocation after header validation.
        let record = unsafe { &*pointer };
        let (cmdline, map) = record.validate_with_map()?;
        Ok((record, cmdline, map))
    }
}
fn validate_header(header: Header) -> Result<(), HandoffError> {
    if header.version != VERSION {
        return Err(HandoffError::UnsupportedVersion);
    }
    if header.magic != MAGIC || header.size as usize != size_of::<HandoffRecord>() {
        return Err(HandoffError::InvalidProtocol);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn record() -> HandoffRecord {
        let mut r = HandoffRecord::empty();
        r.image = PhysicalRange::new(0x200000, 4096);
        r.caller_image = PhysicalRange::new(0x300000, 4096);
        r.resource_count = 1;
        r.resources[0] = ResourceSnapshot {
            id: 42,
            range: PhysicalRange::new(0x200000, 8192),
            initialized: 0,
        };
        r.allocation_count = 1;
        r.allocations[0] = AllocationSnapshot {
            resource_id: 42,
            range: r.image,
        };
        r.memory_map_len = 1;
        r.memory_map[0] = MemoryRegion {
            range: PhysicalRange::new(0x200000, 8192),
            kind: 6,
            reserved: 0,
        };
        r
    }
    #[test]
    fn inherited_scanout_requires_reserved_storage_and_valid_pitch() {
        let mut r = record();
        r.display = FirmwareDisplay {
            base: 0x400000,
            length: 4096,
            width: 32,
            height: 32,
            stride: 128,
            fourcc: rdif_image_core::FourCc::XRGB8888.0,
        };
        assert_eq!(r.validate(), Err(HandoffError::InvalidProtocol));
        r.memory_map_len = 2;
        r.memory_map[1] = MemoryRegion {
            range: PhysicalRange::new(0x400000, 4096),
            kind: memory_kind::FREE,
            reserved: 0,
        };
        assert_eq!(r.validate(), Err(HandoffError::InvalidProtocol));
        r.memory_map[1].kind = memory_kind::MMIO;
        r.validate().unwrap();
        r.display.stride = 124;
        assert_eq!(r.validate(), Err(HandoffError::InvalidProtocol));
    }

    #[test]
    fn validates_protocol_and_rejects_unknown_versions_and_unowned_bytes() {
        let mut r = record();
        assert!(r.validate().is_ok());
        r.memory_map[0].kind = 3;
        assert_eq!(r.validate(), Err(HandoffError::InvalidProtocol));
        r.memory_map[0].kind = 0;
        assert_eq!(r.validate(), Err(HandoffError::InvalidProtocol));
        r.memory_map[0].kind = 6;
        r.memory_map[0].range.len = 4096;
        assert_eq!(r.validate(), Err(HandoffError::InvalidProtocol));
        r.memory_map[0].range.len = 8192;
        r.header.version = 4;
        assert_eq!(r.validate(), Err(HandoffError::UnsupportedVersion));
        r.header.version = VERSION;
        r.image.len = 8192;
        assert_eq!(r.validate(), Err(HandoffError::InvalidTarget));
        r.image.len = 4096;
        let owner = r.allocations[0].resource_id;
        r.allocations[0].resource_id = owner + 1;
        assert_eq!(r.validate(), Err(HandoffError::InvalidProtocol));
        r.allocations[0].resource_id = owner;
        r.resources[0].initialized = 4096;
        assert_eq!(r.validate(), Err(HandoffError::InvalidProtocol));
        r.image.start += 4096;
        r.allocations[0].range.start = r.image.start;
        assert!(r.validate().is_ok());
        r.resource_count = 9;
        assert_eq!(r.validate(), Err(HandoffError::InvalidProtocol));

        let mut firmware = HandoffRecord::for_firmware(super::super::HandoffSpec {
            preserve: &[],
            image: PhysicalRange::new(0x200000, 4096),
            cmdline: Some("boot=firmware"),
            initramfs: None,
            metadata: Some(ApplicationMetadata {
                id: [1; 16],
                version: 1,
                bytes: b"application",
            }),
        })
        .unwrap();
        assert!(!firmware.boot_services_exited());
        assert!(firmware.validate().is_ok());
        firmware.resource_count = 1;
        assert_eq!(firmware.validate(), Err(HandoffError::InvalidProtocol));
        firmware.resource_count = 0;
        firmware.boot_services_exited = 2;
        assert_eq!(firmware.validate(), Err(HandoffError::InvalidProtocol));
    }
    #[test]
    fn archive_allocation_cannot_claim_caller_execution_pages() {
        let mut r = record();
        r.resources[0].range.len += 4096;
        r.archive = PhysicalRange::new(0x201000, 100);
        r.allocation_count = 2;
        r.allocations[1] = AllocationSnapshot {
            resource_id: r.resources[0].id,
            range: PhysicalRange::new(r.archive.start, 4096),
        };
        r.caller_image = PhysicalRange::new(0x202000, 4096);
        r.memory_map_len = 2;
        r.memory_map[1] = MemoryRegion {
            range: r.caller_image,
            kind: memory_kind::KIMAGE,
            reserved: 0,
        };
        // The caller can occupy unused capacity next to the archive.
        assert_eq!(r.validate(), Ok(()));

        // Only the allocation's padding overlaps, not the archive bytes.
        r.allocations[1].range.len += 4096;
        r.memory_map[1].kind = memory_kind::BOOT_DATA;
        assert_eq!(r.validate(), Err(HandoffError::InvalidProtocol));
        r.caller_image.start = 0x300000;
        for kind in [memory_kind::KIMAGE, memory_kind::RECLAIMABLE] {
            r.memory_map[1].kind = kind;
            assert_eq!(r.validate(), Err(HandoffError::InvalidProtocol));
        }
    }
    #[test]
    fn metadata_and_command_line_are_bounded() {
        let mut r = record();
        r.set_cmdline("hello=world").unwrap();
        assert_eq!(r.cmdline().unwrap(), "hello=world");
        assert_eq!(
            r.set_cmdline("bad\0args"),
            Err(HandoffError::InvalidCommandLine)
        );
        let data = [7; MAX_METADATA];
        r.set_metadata(ApplicationMetadata {
            id: [1; 16],
            version: 1,
            bytes: &data,
        })
        .unwrap();
        assert_eq!(r.metadata().unwrap().bytes, &data);
        assert!(r.validate().is_ok());
        r.metadata_len += 1;
        assert_eq!(r.validate(), Err(HandoffError::InvalidMetadata));
    }
}
