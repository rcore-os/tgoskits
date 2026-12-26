//! Ownership of an outgoing post-EBS LoongArch handoff.

use alloc::{boxed::Box, format};
use core::alloc::Layout;

use ax_plat::boot::{ExecutionSnapshot, reclaimed_initramfs};
use ax_runtime::{emergency_console, handoff};
use axloader::boot_job::operation_error;
use axplat_dyn::boot_resources::{Allocation, allocate, snapshot};
use httpboot_protocol::DeviceOperationError;
use someboot::{
    boot_resources::{PAGE_SIZE, PhysicalRange, ResourceError},
    handoff::{
        self as platform, ApplicationMetadata, HandoffError, HandoffGuard, HandoffSpec,
        protocol::HandoffRecord,
    },
};

use super::ARCHIVE_RESOURCE;
use crate::handoff_lease::HandoffLease;

pub(super) struct PreparedHandoff {
    record: Box<HandoffRecord>,
    guard: HandoffGuard<(Option<Allocation>, HandoffLease)>,
}

impl PreparedHandoff {
    pub(super) fn new(
        initramfs: Option<&[u8]>,
        cmdline: Option<&str>,
        target_image: Option<(usize, usize)>,
    ) -> Result<Self, DeviceOperationError> {
        Self::with_metadata(initramfs, cmdline, target_image, None)
    }

    pub(super) fn with_metadata(
        initramfs: Option<&[u8]>,
        cmdline: Option<&str>,
        target_image: Option<(usize, usize)>,
        metadata: Option<ApplicationMetadata<'_>>,
    ) -> Result<Self, DeviceOperationError> {
        let image = target_image
            .and_then(|(start, end)| {
                end.checked_sub(start)
                    .map(|len| PhysicalRange::new(start as u64, len as u64))
            })
            .ok_or_else(|| {
                operation_error(
                    "handoff_prepare_failed",
                    "target image range is unavailable for EFI handoff",
                )
            })?;
        let initramfs = initramfs.filter(|bytes| !bytes.is_empty());
        let archive = initramfs
            .map(|bytes| {
                let capacity = (bytes.len() as u64)
                    .checked_next_multiple_of(PAGE_SIZE)
                    .ok_or_else(|| {
                        operation_error(
                            "handoff_prepare_failed",
                            "initramfs archive size overflows",
                        )
                    })?;
                allocate(ARCHIVE_RESOURCE, capacity, PAGE_SIZE).map_err(|error| {
                    operation_error(
                        "handoff_prepare_failed",
                        format!("initramfs archive reservation failed: {error:?}"),
                    )
                })
            })
            .transpose()?;
        Self::prepare(
            HandoffSpec {
                preserve: &[],
                image,
                cmdline,
                initramfs,
                metadata,
            },
            archive,
        )
        .map_err(|error| {
            operation_error(
                "handoff_prepare_failed",
                format!("EFI handoff preparation failed: {error}"),
            )
        })
    }

    fn prepare(spec: HandoffSpec<'_>, archive: Option<Allocation>) -> Result<Self, HandoffError> {
        let archive_range = archive.as_ref().map(Allocation::range);
        let guard = HandoffLease::acquire(archive)?;
        spec.validate()?;
        let current = platform::current_image().ok_or(HandoffError::Unavailable)?;
        if current.overlaps(spec.image) {
            return Err(HandoffError::InvalidTarget);
        }
        let record = build_record(spec, current, archive_range)?;
        Ok(Self {
            record: allocate_record(record)?,
            guard,
        })
    }
}

fn build_record(
    spec: HandoffSpec<'_>,
    current: PhysicalRange,
    archive: Option<PhysicalRange>,
) -> Result<HandoffRecord, HandoffError> {
    let mut record = HandoffRecord::empty();
    record.image = spec.image;
    record.caller_image = current;
    if let Some(cmdline) = spec.cmdline {
        record.set_cmdline(cmdline)?;
    }
    if let Some(metadata) = spec.metadata {
        record.set_metadata(metadata)?;
    }
    if let Some(bytes) = spec.initramfs {
        let range = archive.ok_or(HandoffError::Unavailable)?;
        if range.len < bytes.len() as u64 || range.overlaps(spec.image) {
            return Err(HandoffError::InvalidTarget);
        }
        let source = platform::physical_address(bytes.as_ptr() as usize)
            .ok_or(HandoffError::InvalidTarget)?;
        if range.overlaps(PhysicalRange::new(source as u64, bytes.len() as u64)) {
            return Err(HandoffError::InvalidTarget);
        }
        // SAFETY: the archive is an exclusive live allocation with sufficient
        // capacity and no physical overlap with the upload or the target image.
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                someboot::mem::phys_to_virt(range.start as usize),
                bytes.len(),
            );
        }
        record.archive = PhysicalRange::new(range.start, bytes.len() as u64);
    }
    let pool = snapshot();
    record.resources = pool.resources;
    record.resource_count = record.resources.iter().take_while(|r| r.id != 0).count() as u32;
    for range in core::iter::once(record.image)
        .chain((record.archive.len != 0).then_some(record.archive))
        .chain(spec.preserve.iter().copied())
    {
        let allocation = *pool
            .allocations
            .iter()
            .find(|a| a.resource_id != 0 && a.range.contains(range))
            .ok_or(HandoffError::InvalidTarget)?;
        if !record.allocations[..record.allocation_count as usize].contains(&allocation) {
            let index = record.allocation_count as usize;
            if index == record.allocations.len() {
                return Err(HandoffError::InvalidProtocol);
            }
            // The full allocation, including target alignment padding, stays live.
            record.allocations[index] = allocation;
            record.allocation_count += 1;
        }
    }
    Ok(record)
}

fn allocate_record(record: HandoffRecord) -> Result<Box<HandoffRecord>, HandoffError> {
    let layout = Layout::new::<HandoffRecord>();
    // SAFETY: the layout is nonzero and matches the eventual Box.
    let pointer = unsafe { alloc::alloc::alloc(layout) }.cast::<HandoffRecord>();
    if pointer.is_null() {
        return Err(ResourceError::Capacity.into());
    }
    // SAFETY: this allocation is exclusive, aligned and large enough for one record.
    unsafe {
        pointer.write(record);
        Ok(Box::from_raw(pointer))
    }
}

/// The consumed image owner stays live through the invocation and rollback.
///
/// # Safety
/// The caller must stop other application tasks and I/O, close sockets and
/// commit persistent writes. The image must own the validated EFI entry. A
/// returning target must preserve the caller's execution context.
pub(super) unsafe fn enter_prepared<I>(prepared: PreparedHandoff, entry: u64, image: I) -> ! {
    let reclaimed_archive =
        reclaimed_initramfs().map(|range| PhysicalRange::new(range.start, range.len));
    let enter = move |execution: ExecutionSnapshot| {
        let _image = image;
        let PreparedHandoff { mut record, guard } = prepared;
        let ranges = execution
            .ranges()
            .iter()
            .map(|range| PhysicalRange::new(range.start, range.len));
        // SAFETY: the runtime has quiesced its services, masked interrupts
        // and captured the execution backing. The guard owns the outgoing
        // archive. somehal reports only incoming pages already transferred
        // to the general allocator.
        let sealed = match unsafe {
            platform::SealedHandoff::publish(&mut record, ranges, reclaimed_archive, guard)
        } {
            Ok(sealed) => sealed,
            Err(error) => {
                emergency_console::write_fmt(format_args!("efi_handoff_seal_failed: {error}\n"));
                return;
            }
        };
        // SAFETY: the caller supplies live EFI ABI code. The sealed record and
        // archive remain live until the target takes over or returns intact.
        match unsafe { sealed.enter(entry) } {
            Ok(()) => {
                emergency_console::write_fmt(format_args!("efi_handoff_entry_returned: SUCCESS\n"));
            }
            Err(error) => {
                emergency_console::write_fmt(format_args!("efi_handoff_entry_failed: {error}\n"));
            }
        }
    };
    // SAFETY: the caller closed the application's producers and I/O. The
    // closure performs only terminal publication and entry using owned data.
    unsafe { handoff::enter(enter) }
}
