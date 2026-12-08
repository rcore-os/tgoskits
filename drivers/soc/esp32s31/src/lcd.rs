//! One immutable RGB565 boot log, scanned out from internal HP SRAM.

use core::fmt;

use font8x8::{BASIC_FONTS, UnicodeFonts};
use mmio_api::MmioRaw;

use super::Peripherals;

/// RGB565 native IOMUX configuration supplied by the board description.
pub struct PanelTiming {
    pub pins: [usize; 20],
    pub pixel_clock_hz: u32,
    pub hsync_len: u32,
    pub hback_porch: u32,
    pub hfront_porch: u32,
    pub vsync_len: u32,
    pub vback_porch: u32,
    pub vfront_porch: u32,
    pub hsync_high: bool,
    pub vsync_high: bool,
    pub de_high: bool,
    pub falling_pixel_clock: bool,
}

const TEXT_LINES: usize = 4;
const GLYPH_SIZE: usize = 8;
const TEXT_HEIGHT: usize = TEXT_LINES * GLYPH_SIZE;

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Descriptor {
    control: u32,
    pixels: u32,
    next: u32,
}

// Each row holds a whole number of 64-byte DMA bursts.
#[repr(C, align(128))]
pub struct BootDisplay<const WIDTH: usize, const HEIGHT: usize> {
    pixels: [[u16; WIDTH]; TEXT_HEIGHT],
    blank: [u16; WIDTH],
    descriptors: [Descriptor; HEIGHT],
    column: usize,
    line: usize,
    escape: bool,
}

impl<const WIDTH: usize, const HEIGHT: usize> BootDisplay<WIDTH, HEIGHT> {
    /// Constructs the pixel rows and descriptor storage before scanout.
    pub const fn new() -> Self {
        assert!(WIDTH >= 32 && WIDTH.is_multiple_of(32) && WIDTH * 2 <= 4095);
        assert!(HEIGHT > 0 && HEIGHT <= u16::MAX as usize);
        Self {
            pixels: [[0; WIDTH]; TEXT_HEIGHT],
            blank: [0; WIDTH],
            descriptors: [Descriptor {
                control: 0,
                pixels: 0,
                next: 0,
            }; HEIGHT],
            column: 0,
            line: 0,
            escape: false,
        }
    }

    /// Starts continuous scanout and transfers the storage to AXI-GDMA TX0 until reset.
    ///
    /// # Safety
    /// The caller owns LCD_CAM, the pinmux and DMA channel, with exclusive access
    /// to the APM region registers. The display must reside in internal HP SRAM.
    pub unsafe fn show(
        &'static mut self,
        hw: &Peripherals,
        panel: &PanelTiming,
    ) -> Result<(), &'static str> {
        let config = ScanoutConfig::new::<WIDTH, HEIGHT>(panel)?;
        let ring = self.descriptors.as_ptr();
        let row_bytes = (WIDTH * 2) as u32;
        for (y, desc) in self.descriptors.iter_mut().enumerate() {
            // Double each text row vertically. All unused lines share one blank row.
            let row = (y / 2).checked_sub(4).and_then(|y| self.pixels.get(y));
            *desc = Descriptor {
                control: (1 << 31)
                    | (u32::from(y + 1 == HEIGHT) << 30)
                    | row_bytes << 12
                    | row_bytes,
                pixels: row.unwrap_or(&self.blank).as_ptr() as u32,
                next: ring.wrapping_add((y + 1) % HEIGHT) as u32,
            };
        }
        self.blank.fill(0x000a);
        let start = self as *mut Self as u32;
        let end = start + size_of::<Self>() as u32 - 1;
        let apm = (hw.registers)(0x2050_4800, 0x200);
        grant_scanout_reads(&apm, start, end)?;
        route_panel_pins(hw, &panel.pins);
        let result = start_scanout(hw, ring as u32, &config);
        if result.is_err() {
            // The channel is held in reset. Restore the original SRAM region
            // before retiring the two display-specific entries.
            apm.write(8, SRAM_END);
            apm.write(0, 1u32);
        }
        result
    }
}

impl<const W: usize, const H: usize> Default for BootDisplay<W, H> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const WIDTH: usize, const HEIGHT: usize> fmt::Write for BootDisplay<WIDTH, HEIGHT> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for ch in text.chars() {
            // ax-log emits SGR sequences around structured records.
            if ch == '\x1b' {
                self.escape = true;
                continue;
            }
            if self.escape {
                if ch == 'm' {
                    self.escape = false;
                }
                continue;
            }
            if ch == '\r' {
                continue;
            }
            if ch == '\n' {
                self.line += 1;
                self.column = 0;
                continue;
            }
            if self.column == WIDTH / (2 * GLYPH_SIZE) - 1 {
                self.line += 1;
                self.column = 0;
            }
            if self.line >= TEXT_LINES {
                self.pixels.copy_within(GLYPH_SIZE.., 0);
                self.pixels[TEXT_HEIGHT - GLYPH_SIZE..].fill([0; WIDTH]);
                self.line = TEXT_LINES - 1;
            }
            let glyph = BASIC_FONTS.get(ch).unwrap_or([0; GLYPH_SIZE]);
            for (y, bits) in glyph.into_iter().enumerate() {
                for x in 0..GLYPH_SIZE {
                    if bits & (1 << x) != 0 {
                        let left = GLYPH_SIZE + 2 * (self.column * GLYPH_SIZE + x);
                        self.pixels[self.line * GLYPH_SIZE + y][left..left + 2].fill(0xffff);
                    }
                }
            }
            self.column += 1;
        }
        Ok(())
    }
}

fn route_panel_pins(hw: &Peripherals, pins: &[usize; 20]) {
    let usb = (hw.registers)(0x2039_1000, 0x100);
    // Release USB Serial/JTAG's PHY pads for LCD data bits 12 and 13.
    usb.write(0x18, usb.read::<u32>(0x18) & !(1 << 14));
    let iomux = (hw.registers)(0x2058_2000, 0x100);
    // Function 3 selects the native LCD_CAM signals on these pads.
    for &pin in pins {
        let offset = pin * 4;
        iomux.write(offset, (iomux.read::<u32>(offset) & !(7 << 12)) | (3 << 12));
    }
}

const SRAM_START: u32 = 0x2f00_0000;
const SRAM_END: u32 = 0x2f07_ffff;

fn grant_scanout_reads(apm: &MmioRaw, start: u32, end: u32) -> Result<(), &'static str> {
    const CPU_ONLY: u32 = 0x7000;
    const DISPLAY_READ: u32 = CPU_ONLY | (1 << 10);
    if apm.read::<u32>(0) != 1
        || apm.read::<u32>(4) != SRAM_START
        || apm.read::<u32>(8) != SRAM_END
        || apm.read::<u32>(12) != CPU_ONLY
    {
        return Err("unexpected ROM SRAM protection layout");
    }
    // APM permissions apply to disjoint 128-byte blocks. Split the ROM's
    // default region into prefix, display DMA storage, and suffix. Only the
    // display blocks gain REE2 read access. Keep the full range protected
    // while enabling the new entries, then shrink the original prefix.
    for (offset, value) in [
        (0x10, start),
        (0x14, end),
        (0x18, DISPLAY_READ),
        (0x1c, end + 1),
        (0x20, SRAM_END),
        (0x24, CPU_ONLY),
    ] {
        apm.write(offset, value);
        if apm.read::<u32>(offset) != value {
            return Err("SRAM display region configuration rejected");
        }
    }
    apm.write(0, 7u32);
    if apm.read::<u32>(0) != 7 {
        apm.write(0, 1u32);
        return Err("SRAM display regions unavailable");
    }
    apm.write(8, start - 1);
    if apm.read::<u32>(8) != start - 1 {
        apm.write(8, SRAM_END);
        apm.write(0, 1u32);
        return Err("SRAM display region split rejected");
    }
    Ok(())
}

mod clock {
    pub(super) const LCDCAM_CORE_CLOCK: usize = 0x154;
    pub(super) const LCDCAM_BUS_CLOCK: usize = 0x14c;
    pub(super) const LCD_PIXEL_CLOCK: usize = 0x150;
    pub(super) const DMA_BUS_CLOCK: usize = 0x78;
}

mod lcd_cam {
    pub(super) const CLOCK: usize = 0x00;
    pub(super) const RGB_YUV: usize = 0x10;
    pub(super) const USER: usize = 0x14;
    pub(super) const MISC: usize = 0x18;
    pub(super) const RGB_VERTICAL: usize = 0x1c;
    pub(super) const RGB_HORIZONTAL: usize = 0x20;
    pub(super) const RGB_BLANK: usize = 0x24;
    pub(super) const RGB_CTRL: usize = 0x28;
    pub(super) const TRANS_BUFFER: usize = 0x3c;
    pub(super) const INT_RAW: usize = 0x68;
    pub(super) const INT_CLEAR: usize = 0x70;
}

mod dma {
    pub(super) const INTERNAL_START: usize = 0x27c;
    pub(super) const INTERNAL_END: usize = 0x280;
    pub(super) const EXTERNAL_START: usize = 0x284;
    pub(super) const EXTERNAL_END: usize = 0x288;
    pub(super) const TX_CONFIG: usize = 0x148;
    pub(super) const PERIPHERAL: usize = 0x17c;
    pub(super) const LINK_ADDR: usize = 0x15c;
    pub(super) const LINK_CONTROL: usize = 0x158;
    pub(super) const INT_RAW: usize = 0x138;
    pub(super) const INT_CLEAR: usize = 0x144;
}

struct ScanoutConfig {
    divider: u32,
    edge: u32,
    vertical: u32,
    horizontal: u32,
    blank: u32,
    sync: u32,
}

impl ScanoutConfig {
    fn new<const W: usize, const H: usize>(p: &PanelTiming) -> Result<Self, &'static str> {
        // S31 native function 3 supports exactly these 16 data and four control pads.
        const RGB565_PADS: [usize; 20] = [
            8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 33, 34, 35, 36, 40, 43, 44, 45,
        ];
        if p.pins != RGB565_PADS {
            return Err("unsupported native LCD pin mapping");
        }
        let hz = p.pixel_clock_hz;
        const XTAL: u32 = 40_000_000;
        if hz == 0 || hz > XTAL {
            return Err("invalid LCD clock");
        }
        let (mut a, mut b) = (XTAL, hz);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        let integer = XTAL / hz;
        let numerator = (XTAL % hz) / a;
        let denominator = if numerator == 0 { 0 } else { hz / a };
        if integer > 256 || denominator > 255 {
            return Err("unrepresentable LCD clock divider");
        }
        if !(1..=128).contains(&p.hsync_len) || !(1..=1024).contains(&p.vsync_len) {
            return Err("invalid LCD sync width");
        }
        let hblank = u64::from(p.hsync_len) + u64::from(p.hback_porch);
        let vblank = u64::from(p.vsync_len) + u64::from(p.vback_porch);
        let htotal = W as u64 + hblank + u64::from(p.hfront_porch);
        let vtotal = H as u64 + vblank + u64::from(p.vfront_porch);
        if htotal > 65536 || vtotal > 65536 {
            return Err("invalid LCD raster size");
        }
        Ok(Self {
            divider: (1 << 2) | ((integer - 1) << 3) | (numerator << 11) | (denominator << 19),
            edge: (1 << 6) | (u32::from(p.falling_pixel_clock) << 8) | 1,
            vertical: (H as u32 - 1) | ((vtotal as u32 - 1) << 16),
            horizontal: (W as u32 - 1) | ((htotal as u32 - 1) << 16),
            blank: (hblank as u32 - 1) | ((vblank as u32 - 1) << 16),
            sync: (p.vsync_len - 1)
                | (u32::from(!p.vsync_high) << 10)
                | (u32::from(!p.de_high) << 11)
                | (1 << 12)
                | ((p.hsync_len - 1) << 16)
                | (u32::from(!p.hsync_high) << 23),
        })
    }
}

fn start_scanout(
    hw: &Peripherals,
    first_descriptor: u32,
    config: &ScanoutConfig,
) -> Result<(), &'static str> {
    let clock = (hw.registers)(0x2058_7000, 0x400);
    let lcd = (hw.registers)(0x2039_6000, 0x100);
    let dma = (hw.registers)(0x2034_8000, 0x300);
    // Both LCD clock domains use the crystal clock.
    clock.write(clock::LCDCAM_CORE_CLOCK, 1u32 << 2);
    clock.write(clock::LCDCAM_BUS_CLOCK, 0xfu32);
    clock.write(clock::LCDCAM_BUS_CLOCK, 5u32);
    clock.write(clock::LCD_PIXEL_CLOCK, config.divider);
    clock.write(clock::DMA_BUS_CLOCK, 3u32);
    clock.write(clock::DMA_BUS_CLOCK, 1u32);

    lcd.write(lcd_cam::CLOCK, config.edge);
    lcd.write(lcd_cam::RGB_YUV, 1u32 << 16);
    const USER: u32 = (1 << 13) | (1 << 19) | (1 << 24);
    const MISC: u32 = (1 << 3) | (1 << 4) | (1 << 25) | (1 << 26);
    lcd.write(lcd_cam::USER, USER | (1 << 28));
    lcd.write(lcd_cam::MISC, MISC | (1 << 27));
    lcd.write(lcd_cam::RGB_VERTICAL, config.vertical);
    lcd.write(lcd_cam::RGB_HORIZONTAL, config.horizontal);
    lcd.write(lcd_cam::RGB_BLANK, config.blank);
    lcd.write(lcd_cam::RGB_CTRL, config.sync);
    // Allow the PMU to power the LCD transfer SRAM in active mode.
    // A gated SRAM can still report EOF and VSYNC with constant pixel data.
    (hw.registers)(0x2058_6000, 0x300).write(0x264, 2u32);
    lcd.write(lcd_cam::TRANS_BUFFER, 1u32);

    // AXI-GDMA TX0 reads descriptors and pixels from uncached HP SRAM.
    // Auto-writeback stays off so the last descriptor can link to the first.
    dma.write(dma::INTERNAL_START, 0x2f000000u32);
    dma.write(dma::INTERNAL_END, 0x2f07ffffu32);
    dma.write(dma::EXTERNAL_START, 0x40000000u32);
    dma.write(dma::EXTERNAL_END, 0x53ffffffu32);
    dma.write(dma::TX_CONFIG, 1u32);
    dma.write(dma::TX_CONFIG, 3u32 << 5);
    dma.write(dma::PERIPHERAL, 0u32);
    dma.write(dma::LINK_ADDR, first_descriptor);
    // SAFETY: Publish all CPU stores before the device fetches the ring.
    unsafe { core::arch::asm!("fence iorw, iorw", options(nostack)) };
    dma.write(dma::LINK_CONTROL, 2u32);
    lcd.write(lcd_cam::USER, USER | (1 << 21));
    lcd.write(lcd_cam::USER, USER | (1 << 27));

    let result = verify_frames(&lcd, &dma);
    if result.is_err() {
        lcd.write(lcd_cam::USER, USER);
        clock.write(clock::DMA_BUS_CLOCK, 3u32);
    }
    result
}

fn verify_frames(lcd: &MmioRaw, dma: &MmioRaw) -> Result<(), &'static str> {
    const VSYNC: u32 = 1;
    const UNDERRUN: u32 = 1 << 4;
    const TX_EOF: u32 = 1 << 1;
    const DESC_ERROR: u32 = 1 << 2;
    let mut completed = 0;
    for _ in 0..2_000_000 {
        let status = lcd.read::<u32>(lcd_cam::INT_RAW);
        let tx = dma.read::<u32>(dma::INT_RAW);
        if status & UNDERRUN != 0 {
            return Err("LCD FIFO underrun");
        }
        if tx & DESC_ERROR != 0 {
            return Err("LCD DMA descriptor error");
        }
        if status & VSYNC != 0 && tx & TX_EOF != 0 {
            completed += 1;
            if completed == 3 {
                return Ok(());
            }
            lcd.write(lcd_cam::INT_CLEAR, VSYNC);
            dma.write(dma::INT_CLEAR, TX_EOF);
        }
    }
    Err("LCD frame timeout")
}
