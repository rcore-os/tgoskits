//! Separate VP0 ARGB scanout. VOP never reads a client's writable pages.
//! The two slots alternate only on shape changes.

use dma_api::{ContiguousArray, DmaDirection};
use rdif_display::transaction::{DisplayError, Size};
use rk3588_hdmi::Primary;
use simple_display::CursorUpdate;

const EDGE: usize = Primary::CURSOR_EDGE;
const PITCH: usize = Primary::CURSOR_PITCH;
const PIXELS: usize = PITCH * PITCH;
pub(super) const SIZE: Size = Size {
    width: EDGE as u32,
    height: EDGE as u32,
};

pub(super) struct Cursor {
    slots: [ContiguousArray<u32>; 2],
    front: Option<usize>,
    reported_visible: bool,
    moves: u64,
    uploads: u64,
}

impl Cursor {
    /// # Safety
    /// The exclusive, native HDMI0 handoff validated the PMU and both
    /// VP0 layers. VOP2 and the GPU use the same 32-bit physical bus.
    pub(super) unsafe fn bind(plane: &mut Primary) -> Option<Self> {
        let pmu = axklib::mmio::ioremap_raw(0xfd8d_8000usize.into(), 0x400).ok()?;
        let dma = super::super::dma()?;
        let allocate = || {
            let array = dma
                .contiguous_array_zero_with_align::<u32>(PIXELS, 4096, DmaDirection::ToDevice)
                .ok()?;
            let addr = u32::try_from(array.dma_addr().as_u64()).ok()?;
            addr.checked_add(array.bytes_len() as u32 - 1)?;
            (addr & 63 == 0).then_some(array)
        };
        let slots = [allocate()?, allocate()?];
        // SAFETY: The board adapter checked the permanent mapping and
        // owns VP0, its idle cluster and the power domain at this point.
        unsafe { plane.enable_cursor(&pmu) }
            .map_err(|e| log::warn!("SE3588 VOP2 cursor unavailable: {e:?}"))
            .ok()?;
        log::info!("SE3588 VOP2 cursor ready 64x64 ARGB8888");
        Some(Self {
            slots,
            front: None,
            reported_visible: false,
            moves: 0,
            uploads: 0,
        })
    }

    fn retire(&mut self) {
        if let Some(index) = self.front.take() {
            let slot = &self.slots[index];
            slot.complete_for_cpu(0..slot.bytes_len());
        }
    }

    fn hide(&mut self, plane: &mut Primary) -> Result<(), rk3588_hdmi::Error> {
        plane.hide_cursor()?;
        self.retire();
        Ok(())
    }

    pub(super) fn shutdown(mut self, plane: &mut Primary) {
        if let Err(e) = self.hide(plane) {
            // Either slot may still be live after a failed shape latch.
            core::mem::forget(self.slots);
            log::warn!("SE3588 cursor still pinned: {e:?}");
        }
    }

    pub(super) fn update(
        &mut self,
        plane: &mut Primary,
        update: CursorUpdate<'_>,
    ) -> Result<(), DisplayError> {
        self.apply(plane, update).map_err(|e| {
            log::warn!("SE3588 VOP2 cursor failed: {e:?}");
            DisplayError::DeviceLost
        })
    }

    fn apply(
        &mut self,
        plane: &mut Primary,
        update: CursorUpdate<'_>,
    ) -> Result<(), rk3588_hdmi::Error> {
        let (view, point) = match update {
            CursorUpdate::Hide => return self.hide(plane),
            CursorUpdate::Move(point) => {
                plane.move_cursor(point.x, point.y)?;
                self.moves = self.moves.saturating_add(1);
                if self.moves.is_power_of_two() {
                    log::info!(
                        "SE3588 VOP2 cursor moves={} uploads={}",
                        self.moves,
                        self.uploads
                    );
                }
                return Ok(());
            }
            CursorUpdate::Set(view, point) => (view, point),
        };
        let next = self.front.map_or(0, |i| i ^ 1);
        let slot = &mut self.slots[next];
        // The zeroed outer border is immutable throughout the slot's life.
        let visible = slot.write_for_device(PIXELS, |output| {
            let mut visible = false;
            for y in 0..EDGE {
                let start = (y + EDGE) * PITCH + EDGE;
                let row = &mut output[start..start + EDGE];
                view.image.read_pixels(view.offset + y * view.pitch, row);
                visible |= row.iter().any(|pixel| pixel >> 24 != 0);
            }
            visible
        });
        let addr = slot.dma_addr().as_u64() as u32;
        // SAFETY: bind checked the aligned 32-bit extent, the entire slot
        // was just synchronized and both slots remain owned up to a proven
        // replacement or hide. On failure the owner stops accepting updates.
        unsafe { plane.show_cursor(addr, point.x, point.y) }?;
        self.retire();
        self.front = Some(next);
        if visible && !self.reported_visible {
            self.reported_visible = true;
            log::info!("SE3588 VOP2 cursor visible");
        }
        self.uploads = self.uploads.saturating_add(1);
        Ok(())
    }
}
