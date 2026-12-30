//! Linear scanout inherited from firmware. No graphics protocol survives EBS.
use core::ops::Range;

use rdif_image_core::{FourCc, Scanout};

use crate::{
    boot_cell::BootCell,
    handoff::protocol::FirmwareDisplay,
    mem::{self, MemoryDescriptor, MemoryMap, MemoryType, NoMapError, NoMapRegions},
};

/// Stop offering the firmware scanout before a native driver can reset it.
/// The reserved pages remain protected even when the output is no longer valid.
///
/// # Safety
/// Only the primary CPU may revoke the output before publishing boot data
/// to other CPUs. All early writers must already have returned.
pub unsafe fn take_early_display() -> Option<FirmwareScanout> {
    // SAFETY: boot ownership excludes all readers and other takers.
    let display = unsafe { ACTIVE.update(Option::take) }?;
    let range = pages(display).ok()?;
    let device = mem::covers_range(mem::memory_map(), &range, MemoryType::Mmio);
    if !device && !cfg!(any(not(target_arch = "riscv64"), feature = "thead-mae")) {
        return None;
    }
    Some(FirmwareScanout {
        physical: usize::try_from(display.base).ok()?,
        layout: display.layout()?,
        device,
    })
}

/// Reserved physical resource. The early virtual address is never exported.
pub struct FirmwareScanout {
    /// Physical start of the visible image.
    pub physical: usize,
    /// Fixed geometry verified during memory planning.
    pub layout: Scanout,
    /// Device memory requires I/O attributes instead of a RAM alias.
    pub device: bool,
}

/// Discard the boot framebuffer permanently.
///
/// # Safety
/// Only the primary CPU may revoke it, after the early writer has returned.
pub unsafe fn retire_early_display() {
    // SAFETY: the caller holds exclusive primary boot ownership.
    unsafe { ACTIVE.update(|slot| *slot = None) };
}

static SOURCE: BootCell<Option<FirmwareDisplay>> = BootCell::new(None);
static ACTIVE: BootCell<Option<FirmwareDisplay>> = BootCell::new(None);

#[cfg(efi)]
pub(crate) fn capture(boot: &efi_boot::FirmwareBootContext) {
    use uefi::proto::console::gop::{GraphicsOutput, PixelFormat};
    let read = |handle| {
        let mut output = boot
            .open_protocol_exclusive::<GraphicsOutput>(handle)
            .ok()?;
        let mode = output.current_mode_info();
        let format = match mode.pixel_format() {
            PixelFormat::Rgb => FourCc::XBGR8888,
            PixelFormat::Bgr => FourCc::XRGB8888,
            PixelFormat::Bitmask => FourCc(0),
            PixelFormat::BltOnly => return None,
        };
        let (width, height) = mode.resolution();
        let mut fb = output.frame_buffer();
        Some(FirmwareDisplay {
            base: fb.as_mut_ptr() as u64,
            length: fb.size() as u64,
            width: width.try_into().ok()?,
            height: height.try_into().ok()?,
            stride: mode.stride().checked_mul(4)?.try_into().ok()?,
            fourcc: format.0,
        })
    };
    // A console splitter and its device may both expose the same scanout.
    // Accept aliases, never choose between distinct linear framebuffers.
    let mut source = None;
    let mut ambiguous = false;
    let result = boot.visit_protocol_handles::<GraphicsOutput>(|handle| {
        if let Some(display) = read(handle) {
            ambiguous |= source.is_some_and(|prev| prev != display);
            source = Some(display);
        }
    });
    let source = source.filter(|_| !ambiguous && result.is_ok());
    #[cfg(not(target_arch = "riscv64"))]
    if let Some(mode) = source {
        println!(
            "GOP scanout: {}x{}, stride {}",
            mode.width, mode.height, mode.stride
        );
    } else {
        println!("No unambiguous linear GOP scanout");
    }
    // SAFETY: single firmware entry, before boot planning or CPU publication.
    unsafe {
        SOURCE.update(|slot| *slot = source);
    }
}

#[cfg(all(efi, target_arch = "loongarch64"))]
pub(crate) fn inherit(display: FirmwareDisplay) {
    // SAFETY: the validated inherited entry replaces native firmware discovery.
    unsafe {
        SOURCE.update(|slot| *slot = (display != FirmwareDisplay::default()).then_some(display));
    }
}

#[cfg(all(feature = "efi-handoff", target_arch = "loongarch64"))]
pub(crate) fn export() -> FirmwareDisplay {
    ACTIVE.unwrap_or_default()
}

pub(crate) fn prepare(
    map: &mut MemoryMap,
    excluded: &NoMapRegions,
    fdt: Option<&fdt_raw::Fdt<'_>>,
) -> Result<Option<FirmwareDisplay>, NoMapError> {
    if !cfg!(feature = "boot-display") && SOURCE.is_none() {
        return Ok(None);
    }
    let mut chosen = None;
    let mut ambiguous = false;
    let mut consider = |display: FirmwareDisplay, gop| {
        let Ok(range) = pages(display) else {
            return Ok(());
        };
        let safe = excluded.ensure_mappable(range.clone()).is_ok();
        let owned = reserve(map, range, gop)?;
        if let Some(first) = chosen {
            ambiguous |= first != display || !gop && SOURCE.is_none();
        } else {
            chosen = Some(display);
            ambiguous = !safe || !owned || display.layout().is_none();
        }
        Ok::<_, NoMapError>(())
    };
    if let Some(source) = *SOURCE {
        consider(source, true)?;
    }
    if let Some(tree) = fdt {
        crate::fdt::visit_framebuffers(tree, |d| consider(d, false))?;
    }
    let host = !cfg!(feature = "hv") || cfg!(feature = "host-firmware");
    Ok(chosen.filter(|_| !ambiguous && host))
}

fn pages(display: FirmwareDisplay) -> Result<Range<usize>, NoMapError> {
    let start = usize::try_from(display.base).map_err(|_| NoMapError::InvalidRange)?;
    let length = usize::try_from(display.length).map_err(|_| NoMapError::InvalidRange)?;
    let end = start.checked_add(length).ok_or(NoMapError::InvalidRange)?;
    mem::no_map::page_range(start..end)
}

fn reserve(map: &mut MemoryMap, pages: Range<usize>, gop: bool) -> Result<bool, NoMapError> {
    if pages.start == 0 || (pages.end as u64) > (1u64 << 48) {
        return Ok(false);
    }
    if mem::covers_range(map, &pages, MemoryType::Free) {
        mem::insert_memory_descriptor(
            map,
            MemoryDescriptor::new_with_range(pages, MemoryType::Reserved),
        )
        .map_err(|_| NoMapError::ReservationConflict)?;
        return Ok(true);
    }
    if gop
        && !map.iter().any(|d| {
            mem::overlaps(
                &(d.physical_start..d.physical_start + d.size_in_bytes),
                &pages,
            )
        })
    {
        mem::insert_memory_descriptor(
            map,
            MemoryDescriptor::new_with_range(pages, MemoryType::Mmio),
        )
        .map_err(|_| NoMapError::ReservationConflict)?;
        return Ok(true);
    }
    if map.iter().any(|d| {
        d.memory_type == MemoryType::Free
            && mem::overlaps(
                &(d.physical_start..d.physical_start + d.size_in_bytes),
                &pages,
            )
    }) {
        return Err(NoMapError::ReservationConflict);
    }
    // An arbitrary reservation is not proof of display ownership. Only
    // firmware with an explicit GOP interval can authorize existing regions.
    Ok(gop
        && (mem::covers_range(map, &pages, MemoryType::Mmio)
            || mem::covers_range(map, &pages, MemoryType::Reserved)))
}

/// Check the actual mapping plan, not just membership in the firmware map.
pub(crate) fn mapped(
    display: FirmwareDisplay,
    map: &MemoryMap,
    _mappings: &mem::mmu::MappingPlan,
) -> bool {
    let Ok(range) = pages(display) else {
        return false;
    };
    let device = mem::covers_range(map, &range, MemoryType::Mmio);
    let (address, policy) = if device {
        (
            mem::__io(range.start) as usize,
            MemoryType::Mmio.default_mapping(),
        )
    } else if mem::covers_range(map, &range, MemoryType::Reserved) {
        (
            mem::__va(range.start) as usize,
            MemoryType::Reserved.default_mapping(),
        )
    } else {
        return false;
    };
    #[cfg(not(target_arch = "loongarch64"))]
    {
        _mappings.maps_range(address, range, policy)
    }
    #[cfg(all(target_arch = "loongarch64", efi))]
    {
        crate::arch::efi::dmw_maps_range(address, range, policy)
    }
    #[cfg(all(target_arch = "loongarch64", not(efi)))]
    {
        let _ = (address, policy);
        false
    }
}

pub(crate) fn activate(display: Option<FirmwareDisplay>) {
    // SAFETY: only the accepted primary memory plan reaches activation.
    unsafe {
        ACTIVE.update(|slot| *slot = display);
    }
}

/// Borrow the boot mapping only until the initial page tables are retired.
///
/// # Safety
/// The primary CPU must still own the original page tables and the display.
/// Call once, before any driver probe, guest access or concurrent CPU writer.
pub unsafe fn draw_early_display(draw: impl FnOnce(Scanout, &mut dyn FnMut(usize, &[u8]))) -> bool {
    let Some(display) = *ACTIVE else { return false };
    let Some(layout) = display.layout() else {
        return false;
    };
    let Ok(pages) = pages(display) else {
        return false;
    };
    let map = mem::memory_map();
    let device = mem::covers_range(map, &pages, MemoryType::Mmio);
    let Ok(base) = usize::try_from(display.base) else {
        return false;
    };
    let ptr = if device {
        mem::__io(base)
    } else if mem::covers_range(map, &pages, MemoryType::Reserved)
        && cfg!(any(not(target_arch = "riscv64"), feature = "thead-mae"))
    {
        mem::__va(base)
    } else {
        return false;
    };
    if ptr.is_null() || !(ptr as usize).is_multiple_of(4) {
        return false;
    }
    let width = if layout.format() == FourCc::RGB565 {
        2
    } else {
        4
    };
    draw(layout, &mut |offset, bytes| {
        if bytes.len() != width
            || !offset.is_multiple_of(width)
            || offset > layout.len_bytes() - width
        {
            return;
        }
        // SAFETY: retained mapped interval, aligned and bounded above. Stores
        // are volatile because scanout reads the same bytes asynchronously.
        unsafe {
            match bytes {
                [a, b] => ptr
                    .add(offset)
                    .cast::<u16>()
                    .write_volatile(u16::from_ne_bytes([*a, *b])),
                [a, b, c, d] => ptr
                    .add(offset)
                    .cast::<u32>()
                    .write_volatile(u32::from_ne_bytes([*a, *b, *c, *d])),
                _ => {}
            }
        }
    });
    if !device {
        mem::dcache_range(crate::DCacheOp::Clean, ptr, layout.len_bytes());
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_reservation_splits_only_free_pages_and_rejects_unknown_owners() {
        let mut map = MemoryMap::new();
        map.push(MemoryDescriptor::new_with_range(
            0x1000..0x9000,
            MemoryType::Free,
        ))
        .unwrap();
        let range = 0x3000..0x5000;
        for first in [true, false] {
            assert_eq!(reserve(&mut map, range.clone(), false).unwrap(), first);
            assert!(mem::covers_range(&map, &range, MemoryType::Reserved));
            assert!(mem::covers_range(&map, &(0x1000..0x3000), MemoryType::Free));
            assert!(mem::covers_range(&map, &(0x5000..0x9000), MemoryType::Free));
        }
        assert!(reserve(&mut map, 0x4000..0x6000, false).is_err());
    }
}
