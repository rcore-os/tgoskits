//! Reserved image memory and executable image loading.
use alloc::string::ToString;
use core::ptr::NonNull;

use ax_std::os::arceos::api::modules::ax_hal::boot::boot_resources::{Allocation, allocate};
use axloader::{boot_job::operation_error, efi_image, elf::ElfImage};
use httpboot_protocol::DeviceOperationError;
use someboot::boot_resources::ResourceId;

use super::{
    IMAGE_RESOURCE, SLOT_RESOURCE,
    handoff::{PreparedHandoff, enter_prepared},
};

#[derive(Debug)]
pub(super) struct LoadedElf {
    pub(super) entry_point: u64,
    pub(super) load_addr: u64,
    pub(super) load_end: u64,
    _allocation: Allocation,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ElfError {
    #[error(transparent)]
    Elf(axloader::elf::ElfError),
    #[error("ELF image conflicts with reserved memory")]
    AddressConflict,
    #[error("ELF load memory is unavailable")]
    Allocation,
    #[error("ELF load address overflows")]
    SegmentAddressOverflow,
    #[error("ELF physical load segment is not page-aligned")]
    SegmentNotPageAligned,
    #[error("ELF link address does not match the fixed image plan")]
    LinkAddressMismatch,
}

impl LoadedElf {
    pub(super) fn load(image: &[u8], spec: axloader::target::TargetSpec) -> Result<Self, ElfError> {
        let parsed = ElfImage::parse(image, spec).map_err(ElfError::Elf)?;
        let link_addr = parsed.link_load_address();
        let entry = parsed.entry_point();
        let page_count = parsed.page_count();
        if parsed
            .segments()
            .iter()
            .any(|segment| segment.physical_address % 4096 != 0)
        {
            return Err(ElfError::SegmentNotPageAligned);
        }
        if spec
            .link_address
            .is_some_and(|expected| expected != link_addr)
        {
            return Err(ElfError::LinkAddressMismatch);
        }
        let allocation =
            reserve_image(IMAGE_RESOURCE, page_count).map_err(|_| ElfError::AddressConflict)?;
        let target_phys = allocation.range().start as usize;
        let image_span = page_count
            .checked_mul(4096)
            .ok_or(ElfError::SegmentAddressOverflow)?;
        let target_end = target_phys
            .checked_add(image_span)
            .ok_or(ElfError::AddressConflict)?;
        let (loader_start, loader_end) = match someboot::handoff::current_image() {
            Some(range) => (range.start as usize, range.end().unwrap() as usize),
            None => {
                return Err(ElfError::AddressConflict);
            }
        };
        if target_phys < loader_end && loader_start < target_end {
            return Err(ElfError::AddressConflict);
        }
        if spec
            .load_address
            .is_some_and(|expected| expected != target_phys as u64)
        {
            return Err(ElfError::AddressConflict);
        }
        let target = match NonNull::new(someboot::mem::phys_to_virt(target_phys)) {
            Some(target) => target,
            None => {
                return Err(ElfError::Allocation);
            }
        };
        let allocation_bytes = usize::try_from(allocation.range().len)
            .map_err(|_| ElfError::SegmentAddressOverflow)?;
        // The fixed image pool may be reused after a failed handoff. Clear the
        // complete allocation so alignment gaps between PT_LOAD segments never
        // expose bytes left by an earlier image.
        // SAFETY: `target` is the non-null virtual alias returned for the
        // contiguous `allocation_bytes` image allocation, and the validated
        // page count keeps the write within that allocation.
        unsafe { core::ptr::write_bytes(target.as_ptr(), 0, allocation_bytes) };
        copy_segments(image, parsed.segments(), link_addr, target)
            .map_err(|_| ElfError::SegmentAddressOverflow)?;
        someboot::handoff::flush_instruction_cache();
        Ok(Self {
            entry_point: someboot::mem::phys_to_virt(
                target_phys
                    + usize::try_from(entry - link_addr)
                        .map_err(|_| ElfError::SegmentAddressOverflow)?,
            ) as u64,
            load_addr: target_phys as u64,
            load_end: target_end as u64,
            _allocation: allocation,
        })
    }
}

impl ElfError {
    pub(super) fn device_error(&self) -> DeviceOperationError {
        match self {
            Self::Elf(error) => (*error).device_error(),
            error => operation_error("image_load_failed", error.to_string()),
        }
    }
}

#[derive(Debug)]
pub(super) struct LoadedPe {
    pub(super) entry_point: u64,
    pub(super) load_addr: usize,
    pub(super) load_end: usize,
    _allocation: Allocation,
}

impl LoadedPe {
    pub(super) fn validate(image: &[u8]) -> Result<(), &'static str> {
        let layout = efi_image::layout(image)?;
        layout.validate(image.len())
    }

    pub(super) fn load(image: &[u8]) -> Result<Self, &'static str> {
        let layout = efi_image::layout(image)?;
        layout.validate(image.len())?;
        let page_count = layout.image_size.div_ceil(4096);
        let allocation = reserve_image(SLOT_RESOURCE, page_count)?;
        let load_addr = allocation.range().start as usize;
        let target = someboot::mem::phys_to_virt(load_addr);
        // SAFETY: the slot pool is reserved by someboot and `image_size` stays
        // inside the fixed allocation returned above.
        unsafe {
            core::ptr::write_bytes(target, 0, page_count * 4096);
            core::ptr::copy_nonoverlapping(image.as_ptr(), target, layout.headers);
        }
        for section in layout.sections {
            // SAFETY: `efi_image::Layout::validate` checked each section's virtual range against
            // `image_size`, and `target` points to the allocation of
            // `page_count * 4096` bytes covering that complete image.
            let destination = unsafe { target.add(section.virtual_address) };
            if section.raw_size != 0 {
                // SAFETY: `efi_image::Layout::validate` checked the raw range and the destination
                // section range against the allocated image.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        image.as_ptr().add(section.raw_offset),
                        destination,
                        section.raw_size,
                    );
                }
            }
        }
        someboot::handoff::flush_instruction_cache();
        Ok(Self {
            entry_point: someboot::mem::phys_to_virt(load_addr + layout.entry) as u64,
            load_addr,
            load_end: load_addr + page_count * 4096,
            _allocation: allocation,
        })
    }
}

fn copy_segments(
    image: &[u8],
    segments: &[axloader::elf::LoadSegment],
    load_addr: u64,
    target: NonNull<u8>,
) -> Result<(), ElfError> {
    for segment in segments {
        let offset = usize::try_from(
            segment
                .physical_address
                .checked_sub(load_addr)
                .ok_or(ElfError::SegmentAddressOverflow)?,
        )
        .map_err(|_| ElfError::SegmentAddressOverflow)?;
        // SAFETY: `ElfImage::parse` proved this offset lies in the validated
        // PT_LOAD span, and the fixed image allocation covers that span.
        let destination = unsafe { target.as_ptr().add(offset) };
        let source =
            usize::try_from(segment.file_offset).map_err(|_| ElfError::SegmentAddressOverflow)?;
        let filesz =
            usize::try_from(segment.file_size).map_err(|_| ElfError::SegmentAddressOverflow)?;
        if filesz != 0 {
            // SAFETY: the source range was validated against the uploaded
            // image, while the destination remains inside the unique image
            // allocation.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    image
                        .get(
                            source
                                ..source
                                    .checked_add(filesz)
                                    .ok_or(ElfError::SegmentAddressOverflow)?,
                        )
                        .ok_or(ElfError::SegmentAddressOverflow)?
                        .as_ptr(),
                    destination,
                    filesz,
                );
            }
        }
    }
    Ok(())
}

fn reserve_image(id: ResourceId, pages: usize) -> Result<Allocation, &'static str> {
    let bytes = pages
        .checked_mul(4096)
        .and_then(|bytes| bytes.checked_add(0x1f_ffff))
        .map(|bytes| bytes & !0x1f_ffff)
        .ok_or("image reservation overflows")?;
    allocate(id, bytes as u64, 0x20_0000).map_err(|_| "image resource unavailable")
}

pub(super) struct BootExecution {
    pub(super) elf: LoadedElf,
    pub(super) payload: PreparedHandoff,
}
impl BootExecution {
    /// # Safety
    /// The application must stop producers and requests, close its network
    /// handles and complete persistent writes before handing off execution.
    pub(super) unsafe fn handoff(self) -> ! {
        // SAFETY: the caller stops application I/O. The loaded ELF owns its
        // validated EFI entry and any returning target must keep this frame.
        unsafe { enter_prepared(self.payload, self.elf.entry_point, self.elf) }
    }
}
