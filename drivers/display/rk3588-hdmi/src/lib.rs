//! Fixed-mode HDMI0 on RK3588. The caller owns the power domains, pinmux
//! and permanent scanout reservation. VP3 and all other heads are preserved.
#![no_std]

mod phy;
mod plane;
pub use plane::Primary;
mod transmitter;
mod vop;

use mmio_api::MmioRaw;

/// A failed start leaves the framebuffer reserved, even on latch failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidMapping,
    RouteBusy {
        ports: u32,
        layers: u32,
        interfaces: u32,
    },
    Disconnected,
    DdcNack,
    DdcTimeout,
    InvalidEdid,
    UnsupportedMode,
    PhyTimeout {
        expected: u32,
        status: u32,
    },
    MissingClock(u32),
    Frame(u32),
    NotLatched,
}

/// Downstream status, separate from the local transmitter's PLL lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Receiver {
    /// No SCDC support was advertised in the checked EDID blocks.
    Unreported,
    /// A receiver advertised SCDC but did not answer the status read.
    ReadFailed,
    /// SCDC STATUS_FLAGS_0 bits 3:0 at the acquisition deadline.
    Unlocked(u8),
    /// The receiver detected the TMDS clock and locked all three lanes.
    Locked,
}

/// Measurements from the transmitter and receiver after two frame starts.
#[derive(Clone, Copy, Debug)]
pub struct Link {
    pub phy: u32,
    pub clocks: [u32; 3],
    pub receiver: Receiver,
}

/// Register views borrowed for the duration of one modeset.
pub struct Port<'a> {
    pub cru: &'a MmioRaw,
    pub pmu_cru: &'a MmioRaw,
    pub sys: &'a MmioRaw,
    pub vo1: &'a MmioRaw,
    pub vop_grf: &'a MmioRaw,
    pub vop: &'a MmioRaw,
    pub phy_grf: &'a MmioRaw,
    pub phy: &'a MmioRaw,
    pub tx: &'a MmioRaw,
    pub delay_us: fn(u32),
}

fn masked(regs: &MmioRaw, offset: usize, mask: u32, value: u32) {
    regs.write(offset, (mask << 16) | (value & mask));
}

fn update(regs: &MmioRaw, offset: usize, mask: u32, value: u32) {
    regs.write(offset, (regs.read::<u32>(offset) & !mask) | (value & mask));
}

impl Port<'_> {
    /// Set up a 1920x1080p60 XRGB8888 stream with a 7680-byte pitch.
    ///
    /// # Safety
    /// Supply live, aligned Device mappings of the corresponding RK3588
    /// register blocks with clocks and power enabled. The caller must own
    /// HDMI0, HDPTX0, VP0 and Esmart0 exclusively and serialize access to
    /// shared VOP registers. The delay callback must not reenter the driver.
    /// The VOP bus address must cover a permanent, initialized, contiguous
    /// 8294400-byte scanout reservation, including on timeout or failure.
    pub unsafe fn start(&mut self, bus: u32) -> Result<Link, Error> {
        if bus & 63 != 0
            || bus.checked_add(1920 * 1080 * 4 - 1).is_none()
            || [
                (self.cru, 0xb24),
                (self.pmu_cru, 0xa10),
                (self.sys, 0x388),
                (self.vo1, 0x28),
                (self.vop_grf, 0xc),
                (self.vop, 0x1838),
                (self.phy_grf, 0x84),
                (self.phy, 0x1884),
                (self.tx, 0x302c),
            ]
            .iter()
            .any(|(r, min)| r.size() < *min || !r.as_ptr().cast::<u32>().is_aligned())
        {
            return Err(Error::InvalidMapping);
        }
        self.idle_vp()?;
        let scdc = self.sink()?;
        if let Err(error) = self.clock() {
            self.hold_phy();
            return Err(error);
        }
        self.source(bus);
        self.rgb();
        if let Err(error) = self
            .lanes()
            .and_then(|()| self.unmute())
            .and_then(|()| self.check_frames(bus))
        {
            self.stop();
            self.hold_phy();
            return Err(error);
        }
        let receiver = self.receiver(scdc);
        if !self.connected() {
            self.stop();
            self.hold_phy();
            return Err(Error::Disconnected);
        }
        Ok(Link {
            phy: self.phy_status(),
            clocks: [0xb4, 0xb8, 0xbc].map(|reg| self.tx.read(reg)),
            receiver,
        })
    }
}
