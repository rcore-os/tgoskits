//! The fixed HDMI route has two mixers: Cluster0 and Esmart0. Put a
//! 64x64 ARGB cursor above the opaque primary without borrowing another VP.

use mmio_api::MmioRaw;

use super::Primary;
use crate::{Error, update, vop};

const VP0_DONE: u32 = (1 << 16) | (1 << 15) | 1;
const CLUSTER_PD: usize = 0x34;
const WIN: usize = 0x1000;
const MASTER: usize = WIN + 0x10;
const POSITION: usize = WIN + 0x28;
const CLUSTER: usize = 0x1100;
const EXTENT: u32 = (63 << 16) | 63;

pub(super) enum State {
    Unavailable,
    Hidden,
    Visible { base: u32, moving: bool },
}

impl State {
    pub(super) fn moving(&self) -> bool {
        matches!(self, Self::Visible { moving: true, .. })
    }

    pub(super) fn coalesce(&mut self) {
        if let Self::Visible { moving, .. } = self {
            *moving = false;
        }
    }
}

// VOP requires a fully visible window. Point it into the transparent border
// instead of repacking the image and waiting for a shape latch at every edge.
// Clamp before subtracting so even an extreme signed KMS coordinate is safe.
fn position(base: u32, x: i32, y: i32) -> (u32, u32) {
    fn axis(coord: i32, length: i32) -> (u32, u32) {
        let edge = Primary::CURSOR_EDGE as i32;
        let screen = coord.clamp(0, length - edge);
        let image = edge - (coord - screen).clamp(-edge, edge);
        (screen as u32, image as u32)
    }
    let (left, col) = axis(x, 1920);
    let (top, row) = axis(y, 1080);
    let address = base + (row * Primary::CURSOR_PITCH as u32 + col) * 4;
    (address, (top << 16) | left)
}

impl Primary {
    /// Side of a square ARGB8888 hardware cursor in pixels.
    pub const CURSOR_EDGE: usize = 64;

    /// Side of its square DMA allocation. The image occupies the center
    /// third of both axes. The surrounding pixels must be transparent.
    pub const CURSOR_PITCH: usize = 3 * Self::CURSOR_EDGE;

    /// Claim the dormant VP0 Cluster0 window. No address is published yet.
    ///
    /// # Safety
    /// The caller owns both VP0 layers, including the idle Cluster0 power
    /// domain. `pmu` must map RK3588 PMU registers including BISR status.
    /// The VOP and PMU must stay accessible for the lifetime of this owner.
    pub unsafe fn enable_cursor(&mut self, pmu: &MmioRaw) -> Result<(), Error> {
        if self.vp != 0
            || !matches!(self.cursor, State::Unavailable)
            || pmu.size() < 0x298
            || !pmu.as_ptr().cast::<u32>().is_aligned()
        {
            return Err(Error::InvalidMapping);
        }
        self.retire()?;
        let regs = &self.regs;
        let ports = regs.read::<u32>(0x608);
        let layers = regs.read::<u32>(0x604);
        let interfaces = regs.read::<u32>(0x28);
        // The layer selectors are shared across ports. Only swap the
        // bottom two within VP0. Reject active or unfamiliar assignments.
        if ports & 0x0303_000f != 1
            || layers & 0xff != 0x20
            || regs.read::<u32>(CLUSTER_PD) & 1 == 0
            || regs.read::<u32>(0x600) & 0xc000_0001 != 0
            || interfaces & 8 == 0
        {
            return Err(Error::RouteBusy {
                ports,
                layers,
                interfaces,
            });
        }
        let repair = pmu.read::<u32>(0x20c) & (1 << 9) != 0;
        let on = || {
            if repair {
                pmu.read::<u32>(0x294) & (1 << 9) != 0
            } else {
                regs.read::<u32>(0x60) & (1 << 8) == 0
            }
        };
        if on() {
            return Err(Error::RouteBusy {
                ports,
                layers,
                interfaces,
            });
        }
        update(regs, CLUSTER_PD, 1, 0);
        for _ in 0..500 {
            if on() {
                break;
            }
            (self.delay_us)(100);
        }
        if !on() {
            return Err(Error::NotLatched);
        }
        // Only touch the window after its RAM and register domain are on.
        // No scaling, AFBC, YUV conversion or rotation. AXI0 IDs 2 and 3.
        for (offset, value) in [
            (CLUSTER, 0u32),
            (WIN, 0),
            (WIN + 0x80, 0),
            (WIN + 4, 0),
            (WIN + 8, (3 << 5) | 2),
            (WIN + 0x18, Self::CURSOR_PITCH as u32),
            (WIN + 0x20, EXTENT),
            (WIN + 0x24, EXTENT),
            (WIN + 0x30, 0x1000_1000),
            // RK3588 uses half-block line buffering even for linear RGB.
            // Without it every other eight scan lines are transparent.
            (WIN + 0x6c, 1 << 7),
            // Cluster's single window is the bottom input. Pass through
            // its pixels and alpha, assigning zero weight to window 1.
            (0x610, 0x1a1),
            (0x614, 0xff0061),
            (0x618, 0x20),
            (0x61c, 0x74),
            // Mixer 0: premultiplied source plus (1 - As) * destination.
            (0x650, 0xff0124),
            (0x654, 0xff0060),
            (0x658, 0x24),
            (0x65c, 0x74),
        ] {
            regs.write(offset, value);
        }
        update(regs, 0x6f0, 0xffff, 0x0404);
        update(regs, 0x6f8, 0xff, 23);
        update(regs, 0x604, 0xff, 0x02);
        regs.write(0, VP0_DONE);
        self.cursor_latched()?;
        if regs.read::<u32>(0x604) != ((layers & !0xff) | 2) || regs.read::<u32>(0x608) != ports {
            return Err(Error::NotLatched);
        }
        self.cursor = State::Hidden;
        Ok(())
    }

    fn cursor_latched(&self) -> Result<(), Error> {
        vop::wait_frames(&self.regs, self.vp, self.delay_us)?;
        if self.regs.read::<u32>(0) & 1 != 0 {
            return Err(Error::NotLatched);
        }
        Ok(())
    }

    /// Replace the cursor shape. The previous slot is free after success.
    ///
    /// # Safety
    /// `base` must name a 64-byte aligned, contiguous CURSOR_PITCH square
    /// with premultiplied ARGB8888 pixels and a transparent border,
    /// synchronized for device reads. Pin this allocation
    /// until the next successful replacement or hide, even on timeout.
    pub unsafe fn show_cursor(&mut self, base: u32, x: i32, y: i32) -> Result<(), Error> {
        const BYTES: u32 = (Primary::CURSOR_PITCH * Primary::CURSOR_PITCH * 4) as u32;
        if matches!(self.cursor, State::Unavailable)
            || base & 63 != 0
            || base.checked_add(BYTES - 1).is_none()
        {
            return Err(Error::InvalidMapping);
        }
        self.retire()?;
        let (addr, pos) = position(base, x, y);
        self.cursor = State::Visible {
            base,
            moving: false,
        };
        self.regs.write(MASTER, addr);
        self.regs.write(POSITION, pos);
        self.regs.write(WIN, 1u32);
        self.regs.write(CLUSTER, 0x8000_0001u32);
        self.regs.write(0, VP0_DONE);
        self.cursor_latched()?;
        if self.regs.read::<u32>(MASTER) != addr || self.regs.read::<u32>(WIN) & 1 == 0 {
            return Err(Error::NotLatched);
        }
        Ok(())
    }

    /// Update the viewport and screen position together on the next VP0
    /// edge. All addresses refer to the same pinned shape, including any
    /// coalesced movement while a previous configuration is still pending.
    pub fn move_cursor(&mut self, x: i32, y: i32) -> Result<(), Error> {
        let State::Visible { base, moving } = &mut self.cursor else {
            return Err(Error::NotLatched);
        };
        let (addr, pos) = position(*base, x, y);
        self.regs.write(MASTER, addr);
        self.regs.write(POSITION, pos);
        self.regs.write(0, VP0_DONE);
        *moving = true;
        Ok(())
    }

    /// Disable both cluster fetch and mixing before releasing cursor pixels.
    pub fn hide_cursor(&mut self) -> Result<(), Error> {
        if matches!(self.cursor, State::Hidden | State::Unavailable) {
            return Ok(());
        }
        self.retire()?;
        self.regs.write(WIN, 0u32);
        self.regs.write(CLUSTER, 0u32);
        self.regs.write(0, VP0_DONE);
        self.cursor_latched()?;
        if self.regs.read::<u32>(WIN) & 1 != 0 || self.regs.read::<u32>(CLUSTER) & 1 != 0 {
            return Err(Error::NotLatched);
        }
        self.cursor = State::Hidden;
        Ok(())
    }
}
