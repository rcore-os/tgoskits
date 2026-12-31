//! Serialize flips of an active Esmart primary and VP0 cursor updates.
//! The board display owner retains both buffers across any failed latch.

mod cursor;

use mmio_api::MmioRaw;

use super::{
    Error, masked,
    vop::{FRAME_START, UNDERRUN},
};

/// One live primary with its original scanout pinned for fallback.
pub struct Primary {
    regs: MmioRaw,
    vp: usize,
    base: usize,
    original: u32,
    current: u32,
    pending: Option<u32>,
    cursor: cursor::State,
    bytes: u32,
    delay_us: fn(u32),
}

impl Primary {
    /// Claim either the existing VP3 panel or the VP0 HDMI0 primary.
    ///
    /// # Safety
    /// The caller exclusively owns the enabled VOP and the framebuffers'
    /// lifetimes. The supplied Device mapping must be permanent, powered and
    /// CPU-independent. The original scanout stays pinned through shutdown.
    pub unsafe fn claim(
        regs: MmioRaw,
        width: u32,
        height: u32,
        original: u32,
        delay_us: fn(u32),
    ) -> Result<Self, Error> {
        let vp = match (width, height) {
            (1920, 1080) => 0,
            (1200, 1920) => 3,
            _ => return Err(Error::UnsupportedMode),
        };
        let base = 0x1810 + vp * 0x200;
        let extent = (height - 1) << 16 | (width - 1);
        if regs.size() < 0x2000 || !regs.as_ptr().cast::<u32>().is_aligned() {
            return Err(Error::InvalidMapping);
        }
        if regs.read::<u32>(base) != 1
            || regs.read::<u32>(base + 4) != original
            || regs.read::<u32>(base + 12) != width
            || regs.read::<u32>(base + 16) != extent
            || regs.read::<u32>(base + 20) != extent
            || regs.read::<u32>(base + 24) != 0
            || regs.read::<u32>(0xc00 + vp * 0x100) & (1 << 31) != 0
            || regs.read::<u32>(0) & (1 << vp) != 0
        {
            return Err(Error::NotLatched);
        }
        super::vop::wait_frames(&regs, vp, delay_us)?;
        Ok(Self {
            regs,
            vp,
            base: base + 4,
            original,
            current: original,
            pending: None,
            cursor: cursor::State::Unavailable,
            bytes: width * height * 4,
            delay_us,
        })
    }

    fn queue(&mut self, addr: u32) -> Result<(), Error> {
        let bit = 1u32 << self.vp;
        let irq = 0xa0 + self.vp * 16;
        let mask = FRAME_START | UNDERRUN;
        if self.pending.is_some()
            || self.regs.read::<u32>(irq) & mask != 0
            || (self.regs.read::<u32>(0) & bit != 0 && !self.cursor.moving())
        {
            return Err(Error::NotLatched);
        }
        masked(&self.regs, irq + 4, mask, mask);
        self.pending = Some(addr);
        self.cursor.coalesce();
        self.regs.write(self.base, addr);
        self.regs.write(0, (bit << 16) | (1 << 15) | bit);
        Ok(())
    }

    /// Observe both a frame start and the port's completed configuration
    /// before allowing the producer to reuse the formerly visible image.
    pub fn retire(&mut self) -> Result<(), Error> {
        let Some(addr) = self.pending else {
            return Ok(());
        };
        let bit = 1u32 << self.vp;
        let status = 0xa0 + self.vp * 16 + 12;
        for _ in 0..500 {
            let raw = self.regs.read::<u32>(status);
            if raw & FRAME_START != 0
                && self.regs.read::<u32>(0) & bit == 0
                && self.regs.read::<u32>(self.base) == addr
            {
                self.current = addr;
                self.pending = None;
                return if raw & UNDERRUN == 0 {
                    Ok(())
                } else {
                    Err(Error::Frame(raw))
                };
            }
            (self.delay_us)(100);
        }
        Err(Error::NotLatched)
    }

    /// Queue a completed back buffer for the next refresh without waiting
    /// for a second vblank in the same desktop update.
    ///
    /// # Safety
    /// The bus address must refer to a fully initialized, contiguous, linear
    /// XRGB8888 buffer covering the whole active mode. It must remain pinned
    /// even on timeout until the VOP has stopped fetching from this address.
    pub unsafe fn present(&mut self, addr: u32) -> Result<(), Error> {
        if addr == self.current || addr & 63 != 0 || addr.checked_add(self.bytes - 1).is_none() {
            return Err(Error::InvalidMapping);
        }
        self.queue(addr)
    }

    /// Return the port to its original reserved physical aperture.
    pub fn restore(&mut self) -> Result<(), Error> {
        self.retire()?;
        self.queue(self.original)?;
        self.retire()?;
        super::vop::wait_frames(&self.regs, self.vp, self.delay_us)
    }
}
