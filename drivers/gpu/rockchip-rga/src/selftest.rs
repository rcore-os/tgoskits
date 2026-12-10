//! OS-independent RGA bring-up selftest helpers. The OS glue supplies a powered `RgaCore`, a delay
//! function, and DMA buffers; this module runs fill/copy, polls to completion, and CRC-checks output.
use alloc::sync::Arc;

use crate::{
    LegacyImageOwners, RgaCore,
    backend::{RgaDiag, RgaStatus},
    buffer::RgaDmaBuffer,
    error::RgaError,
    legacy::LegacyPoll,
    operation::{Blit, CscStandard, ImageDesc, PixelFormat, Rect, RgaOperation},
};

/// IEEE 802.3 CRC-32 (poly 0xEDB88320), used to fingerprint destination buffers.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Solid color the smoke fill writes. Packed ABGR/RGBA byte order [0xff,0x33,0x22,0x11].
pub const SMOKE_FILL_COLOR: u32 = 0x1122_33ff;
/// Sentinel the smoke fill writes into the destination BEFORE the fill, so a board run can tell
/// "engine wrote nothing" (readback == this) apart from "wrote zeros" / "wrote the wrong color".
pub const SMOKE_FILL_POISON: u32 = 0xDEAD_BEEF;

pub struct SelftestReport {
    pub fill_ok: bool,
    pub copy_ok: bool,
    pub crc: u32,
    /// Engine state captured the instant the fill op reported Done, BEFORE finish() W1C-cleared
    /// INT. Lets the OS glue print whether af (INT bit2) actually latched on a wrong-output fill.
    pub fill_diag: RgaDiag,
    /// Same, captured at the copy op's completion.
    pub copy_diag: RgaDiag,
    /// Destination samples [px0, px1, pxmid, pxlast] read back AFTER the fill (the dst was poisoned
    /// with `SMOKE_FILL_POISON` before it). The OS glue classifies these: all==color → fill works;
    /// all==poison → engine wrote nothing; all==0 → wrote zeros; uniform-other → wrong channel/format.
    pub fill_px: [u32; 4],
}

/// A packed plane in an external DMA allocation used by the diagnostics.
///
/// `owner` must be the real storage and mapping retainer. An address and a
/// length alone do not keep the memory alive.
pub struct ImportedDiagnosticPlane {
    pub dma_addr: u64,
    pub len: usize,
    pub owner: Arc<dyn Send + Sync>,
}

/// Run a fill then a copy on a powered RGA2 core, using owned scratch buffers.
/// On failure the core retains any buffers that may still be in use.
/// `delay_us` is an OS-supplied delay in microseconds.
///
/// # Safety
///
/// The buffers must be DMA-accessible to this core in MMU-off mode, and their
/// cache policies and DMA directions must support the transfers: source reads
/// and bidirectional destination access. No external alias may access the
/// scratch storage during these operations, including after an unproven stop.
pub unsafe fn run_rga2_smoke(
    core: &mut RgaCore,
    mut src: RgaDmaBuffer,
    mut dst: RgaDmaBuffer,
    width: u32,
    height: u32,
    mut delay_us: impl FnMut(u32),
) -> core::result::Result<SelftestReport, (RgaError, RgaDiag)> {
    let fmt = PixelFormat::Rgba8888;
    let (src_img, plane_len) =
        checked_packed_image((width, height), fmt, src.phys_addr(), src.len())
            .map_err(|e| (e, core.diag()))?;
    let (dst_img, _) = checked_packed_image((width, height), fmt, dst.phys_addr(), dst.len())
        .map_err(|e| (e, core.diag()))?;

    // Poison the destination first so a missing hardware write differs from
    // a write of zeros or the wrong color.
    // SAFETY: dst is owned and has not been submitted; the caller excludes
    // access through any external alias.
    let dbytes = unsafe { dst.cpu_bytes_mut() };
    for px in dbytes[..plane_len].as_chunks_mut::<4>().0 {
        *px = SMOKE_FILL_POISON.to_le_bytes();
    }
    let dst = Arc::new(dst);
    dst.prepare_for_device();
    let color = SMOKE_FILL_COLOR;
    // SAFETY: dst_img is bounded by this prepared scratch allocation. Its Arc
    // is retained by the core, and device reachability is the caller's contract.
    let fill_diag = unsafe {
        submit_and_poll(
            core,
            RgaOperation::Fill {
                dst: dst_img,
                color,
            },
            [None, None, Some(dst.clone()), None],
            &mut delay_us,
        )?
    };
    dst.complete_for_cpu();
    let filled = &dst.cpu_bytes()[..plane_len];
    let fill_ok = filled
        .as_chunks::<4>()
        .0
        .iter()
        .all(|px| u32::from_le_bytes(*px) == color);
    let fill_px = {
        let n = filled.len() / 4;
        let px = |i: usize| {
            u32::from_le_bytes([
                filled[i * 4],
                filled[i * 4 + 1],
                filled[i * 4 + 2],
                filled[i * 4 + 3],
            ])
        };
        [px(0), px(1), px(n / 2), px(n - 1)]
    };

    // SAFETY: src is owned and has not been submitted; the caller excludes
    // access through any external alias.
    let src_bytes = &mut unsafe { src.cpu_bytes_mut() }[..plane_len];
    for (i, b) in src_bytes.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(31).wrapping_add(7);
    }
    let src_crc = crc32(src_bytes);
    src.prepare_for_device();
    dst.prepare_for_device();

    // SAFETY: both image ranges are checked and synchronized above. The core
    // owns both backing references until DMA has stopped, including on failure.
    let copy_diag = unsafe {
        submit_and_poll(
            core,
            RgaOperation::Copy {
                src: src_img,
                dst: dst_img,
            },
            [Some(Arc::new(src)), None, Some(dst.clone()), None],
            &mut delay_us,
        )?
    };
    dst.complete_for_cpu();
    let crc = crc32(&dst.cpu_bytes()[..plane_len]);

    Ok(SelftestReport {
        fill_ok,
        copy_ok: crc == src_crc,
        crc,
        fill_diag,
        copy_diag,
        fill_px,
    })
}

/// Fill an imported packed RGBA8888 plane; the caller verifies the result.
///
/// # Safety
///
/// `dst` must describe real writable storage retained by its owner, valid for
/// this core's MMU-off DMA. The caller must synchronize the destination for
/// DMA and prevent incompatible alias access until DMA ends. An error or
/// timeout is not permission to access, unmap or reclaim the plane.
pub unsafe fn run_rga2_fill_imported(
    core: &mut RgaCore,
    dst: ImportedDiagnosticPlane,
    width: u32,
    height: u32,
    color: u32,
    mut delay_us: impl FnMut(u32),
) -> core::result::Result<RgaDiag, (RgaError, RgaDiag)> {
    let (dst_img, _) = checked_packed_image(
        (width, height),
        PixelFormat::Rgba8888,
        dst.dma_addr,
        dst.len,
    )
    .map_err(|e| (e, core.diag()))?;
    // SAFETY: the bounds were checked and the caller guarantees the imported
    // plane's provenance and synchronization. Its real owner moves to the core.
    unsafe {
        submit_and_poll(
            core,
            RgaOperation::Fill {
                dst: dst_img,
                color,
            },
            [None, None, Some(dst.owner), None],
            &mut delay_us,
        )
    }
}

/// Resize between imported packed RGBA8888 planes; dimensions are in pixels.
///
/// # Safety
///
/// Each plane must name storage retained by its owner, valid for this core's
/// MMU-off DMA (readable source, writable destination). The caller must
/// synchronize both planes for DMA and prevent incompatible alias access
/// until DMA ends, including after an error or timeout.
pub unsafe fn run_rga2_blit_resize(
    core: &mut RgaCore,
    src: ImportedDiagnosticPlane,
    src_dims: (u32, u32),
    dst: ImportedDiagnosticPlane,
    dst_dims: (u32, u32),
    mut delay_us: impl FnMut(u32),
) -> core::result::Result<RgaDiag, (RgaError, RgaDiag)> {
    let fmt = PixelFormat::Rgba8888;
    let (src_img, _) =
        checked_packed_image(src_dims, fmt, src.dma_addr, src.len).map_err(|e| (e, core.diag()))?;
    let (dst_img, _) =
        checked_packed_image(dst_dims, fmt, dst.dma_addr, dst.len).map_err(|e| (e, core.diag()))?;
    // SAFETY: both checked ranges are in the real imported backing transferred
    // below, with device reachability and synchronization provided by the caller.
    unsafe {
        submit_and_poll(
            core,
            RgaOperation::Blit(Blit::resize(src_img, dst_img)),
            [Some(src.owner), None, Some(dst.owner), None],
            &mut delay_us,
        )
    }
}

/// Convert imported, same-size packed YUYV422 to RGB888 (BT.601 limited).
///
/// # Safety
///
/// Each plane must name storage retained by its owner, valid for this core's
/// MMU-off DMA (readable source, writable destination). The caller must
/// synchronize both planes for DMA and prevent incompatible alias access
/// until DMA ends, including after an error or timeout.
pub unsafe fn run_rga2_csc_yuyv(
    core: &mut RgaCore,
    src: ImportedDiagnosticPlane,
    dst: ImportedDiagnosticPlane,
    w: u32,
    h: u32,
    mut delay_us: impl FnMut(u32),
) -> core::result::Result<RgaDiag, (RgaError, RgaDiag)> {
    let (src_img, _) = checked_packed_image((w, h), PixelFormat::Yuyv422, src.dma_addr, src.len)
        .map_err(|e| (e, core.diag()))?;
    let (dst_img, _) = checked_packed_image((w, h), PixelFormat::Rgb888, dst.dma_addr, dst.len)
        .map_err(|e| (e, core.diag()))?;
    let full = Rect {
        x: 0,
        y: 0,
        width: w,
        height: h,
    };
    // SAFETY: both checked ranges are in the real imported backing transferred
    // below, with device reachability and synchronization provided by the caller.
    unsafe {
        submit_and_poll(
            core,
            RgaOperation::Blit(Blit::new(
                src_img,
                dst_img,
                full,
                full,
                Some(CscStandard::Bt601Limited),
            )),
            [Some(src.owner), None, Some(dst.owner), None],
            &mut delay_us,
        )
    }
}

/// Fill an imported RGBA8888 destination using a blit from owned scratch.
///
/// # Safety
///
/// `src` must be readable by this core in MMU-off mode with a cache policy
/// and DMA direction suitable for CPU writes and device reads. `dst` must
/// describe writable device-accessible storage retained by its owner and
/// already synchronized for DMA. The caller must prevent incompatible
/// alias access to either plane until DMA ends, even on error or timeout.
pub unsafe fn run_rga2_fill_via_blit(
    core: &mut RgaCore,
    mut src: RgaDmaBuffer,
    dst: ImportedDiagnosticPlane,
    width: u32,
    height: u32,
    color: u32,
    mut delay_us: impl FnMut(u32),
) -> core::result::Result<RgaDiag, (RgaError, RgaDiag)> {
    let fmt = PixelFormat::Rgba8888;
    let (src_img, plane_len) =
        checked_packed_image((width, height), fmt, src.phys_addr(), src.len())
            .map_err(|e| (e, core.diag()))?;
    let (dst_img, _) = checked_packed_image((width, height), fmt, dst.dma_addr, dst.len)
        .map_err(|e| (e, core.diag()))?;
    // SAFETY: the owned source has not been submitted and the caller excludes
    // access from external aliases.
    let bytes = unsafe { src.cpu_bytes_mut() };
    for px in bytes[..plane_len].as_chunks_mut::<4>().0 {
        *px = color.to_le_bytes();
    }
    src.prepare_for_device();
    // SAFETY: the checked source was synchronized above. The caller provides
    // the destination's provenance and DMA synchronization. Both real owners
    // are transferred to the core rather than freed when this helper returns.
    unsafe {
        submit_and_poll(
            core,
            RgaOperation::Blit(Blit::resize(src_img, dst_img)),
            [Some(Arc::new(src)), None, Some(dst.owner), None],
            &mut delay_us,
        )
    }
}

fn checked_packed_image(
    (width, height): (u32, u32),
    format: PixelFormat,
    dma_addr: u64,
    len: usize,
) -> crate::error::Result<(ImageDesc, usize)> {
    let stride = width
        .checked_mul(format.bytes_per_pixel())
        .ok_or(RgaError::Overflow)?;
    let image = ImageDesc::rgb(width, height, stride, format, dma_addr);
    image.validate()?;
    let extent = usize::try_from(image.plane_extents()?.y).map_err(|_| RgaError::Overflow)?;
    if extent > len {
        return Err(RgaError::Invalid);
    }
    Ok((image, extent))
}

/// # Safety
///
/// The caller must meet `RgaCore::start_legacy_with_owners`'s contract.
unsafe fn submit_and_poll(
    core: &mut RgaCore,
    op: RgaOperation,
    owners: LegacyImageOwners,
    delay_us: &mut impl FnMut(u32),
) -> core::result::Result<RgaDiag, (RgaError, RgaDiag)> {
    core.reap_timed_out_legacy();
    // SAFETY: this helper's caller provides the checked, DMA-ready backing;
    // the core takes ownership and only releases it on a proven stop.
    unsafe { core.start_legacy_with_owners(&op, owners) }.map_err(|e| (e, core.diag()))?;
    poll_done(core, delay_us)
}

/// The deadline gets one last hardware sample: a clean completion wins over
/// the deadline, an error wins over completion, and Busy leaves DMA quarantined.
fn poll_done(
    core: &mut RgaCore,
    delay_us: &mut impl FnMut(u32),
) -> core::result::Result<RgaDiag, (RgaError, RgaDiag)> {
    let mut waits = 0;
    loop {
        let phase = if waits == 500 {
            LegacyPoll::Deadline
        } else {
            LegacyPoll::Waiting
        };
        let (status, diag) = core
            .poll_legacy_with_diag(phase)
            .ok_or_else(|| (RgaError::Hardware, core.diag()))?;
        match status {
            RgaStatus::Done => return Ok(diag),
            RgaStatus::Error => return Err((RgaError::Hardware, diag)),
            RgaStatus::Busy if phase == LegacyPoll::Deadline => {
                return Err((RgaError::Timeout, diag));
            }
            RgaStatus::Busy => {
                waits += 1;
                delay_us(100);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crc32_known_vector() {
        // CRC-32/ISO-HDLC of "123456789" == 0xCBF43926
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
    #[test]
    fn crc32_empty_is_zero() {
        assert_eq!(crc32(&[]), 0);
    }
}
