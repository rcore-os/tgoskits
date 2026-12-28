//! ESP32-S31 CoreBoard-1, ES8311, Philips I2S0, AHB GDMA pair 0.
//! Fixed format: signed 16-bit LE, 16 kHz, mono. Both wire slots are 16 bits.
//! The caller serializes entire transactions, including shutdown.

use Reg::*;

pub const FRAMES: usize = 400;
pub const SRAM_BYTES: usize = 16 * 1024;
const DEPTH: usize = 5;
const BYTES: usize = FRAMES * 4;
const OWNER: u32 = 1 << 31;
const EOF: u32 = 1 << 30;
const _: () = assert!(256 + 2 * DEPTH * BYTES <= SRAM_BYTES && BYTES < 4096);

#[derive(Clone, Copy)]
pub enum Reg {
    Mux,
    Gpio,
    Clock,
    Pad,
    I2s,
    Dma,
    Sram,
}

/// Only the host adapter knows the CPU mapping and the user address space.
/// Process-context PCM callback used by the finite bring-up transaction.
pub trait Pcm {
    /// Copy one period between the callback-owned PCM slice and the DMA buffer.
    fn copy(&mut self, playback: bool, block: usize, data: &mut [i16; FRAMES]) -> bool;
}

pub trait Bus {
    fn rd(&self, reg: Reg, byte: usize) -> u32;
    fn wr(&self, reg: Reg, byte: usize, val: u32);
    fn fence(&self);
    fn dma_base(&self) -> u32;
    fn now_us(&self) -> u32;
    fn delay(&self, us: u32);
    fn pcm(&mut self, playback: bool, block: usize, data: &mut [i16; FRAMES]) -> bool;
}

/// The wire loop mode samples the physical DOUT pad via the GPIO matrix.
#[derive(PartialEq, Clone, Copy)]
pub enum Mode {
    Probe,
    Capture,
    Playback,
    Wire,
}

struct Port<'a, B>(&'a mut B);
const SCL: u32 = 1 << (50 - 32);
const SDA: u32 = 1 << (51 - 32);
const PA: u32 = 1 << (57 - 32);

impl<B: Bus> Port<'_, B> {
    fn set(&self, reg: Reg, addr: usize, mask: u32, value: u32) {
        self.0
            .wr(reg, addr, (self.0.rd(reg, addr) & !mask) | (value & mask));
    }

    fn pin(&self, pin: usize, signal: u32, output: bool, od: bool) {
        let bit = 1 << (pin - 32);
        self.0.wr(Gpio, 0x48, bit);
        self.set(Mux, pin * 4, 0x7f80, 0x1a00 | if od { 0x100 } else { 0 });
        self.set(Gpio, 0xf4 + 4 * pin, 4, if od { 4 } else { 0 });
        self.0.wr(Gpio, 0xaf4 + 4 * pin, signal);
        if output {
            self.0.wr(Gpio, 0x44, bit);
        }
    }

    fn line(&self, mask: u32, release: bool) {
        self.0.wr(Gpio, if release { 0x14 } else { 0x18 }, mask);
        self.0.delay(5);
    }

    fn lines(&self) -> u32 {
        self.0.rd(Gpio, 0x68)
    }

    fn high(&self) -> Result<(), u32> {
        self.line(SCL, true);
        let start = self.0.now_us();
        while self.lines() & SCL == 0 {
            if self.0.now_us().wrapping_sub(start) > 1000 {
                return Err(2);
            }
        }
        Ok(())
    }

    fn begin(&self) -> Result<(), u32> {
        self.line(SDA, true);
        self.high()?;
        if self.lines() & SDA == 0 {
            return Err(3);
        }
        self.line(SDA, false);
        self.line(SCL, false);
        Ok(())
    }

    fn byte(&self, val: u8) -> Result<(), u32> {
        for shift in (0..8).rev() {
            self.line(SDA, val & (1 << shift) != 0);
            self.high()?;
            self.line(SCL, false);
        }
        self.line(SDA, true);
        self.high()?;
        let nack = self.lines() & SDA != 0;
        self.line(SCL, false);
        if nack { Err(4) } else { Ok(()) }
    }

    fn register(&self, address: u8, data: Option<u8>) -> Result<u8, u32> {
        let result = (|| {
            self.begin()?;
            self.byte(0x18 << 1)?;
            self.byte(address)?;
            if let Some(value) = data {
                self.byte(value)?;
                return Ok(value);
            }
            self.begin()?;
            self.byte((0x18 << 1) | 1)?;
            let mut value = 0u8;
            for _ in 0..8 {
                self.high()?;
                value = (value << 1) | u8::from(self.lines() & SDA != 0);
                self.line(SCL, false);
            }
            self.high()?; // NACK the last byte.
            self.line(SCL, false);
            Ok(value)
        })();
        self.line(SDA, false);
        self.line(SCL, true);
        self.line(SDA, true);
        result.map_err(|code: u32| code | (u32::from(address) << 8))
    }

    fn init_pins(&self) {
        self.line(PA, false);
        self.pin(57, 256, true, false);
        self.line(SCL | SDA, true);
        self.pin(50, 256, true, true);
        self.pin(51, 256, true, true);
    }

    fn clocks(&self, mode: Mode) {
        let tx = mode != Mode::Capture;
        let bus = &*self.0;
        self.set(Clock, 0xe4, 3, 3);
        self.set(Clock, 0xe4, 3, 1);
        self.set(Pad, 8, 1 << 31, 1 << 31);
        // XTAL 40 MHz / (9 + 49/64) = 4.096 MHz. Complement 15/64
        // encodes X=3, Y=4, Z=15, YN1=1. MCLK/BCLK=8, BCLK/FS=32.
        for offset in [0xe8, 0xf0] {
            bus.wr(Clock, offset, 2 << 3);
            bus.wr(Clock, offset + 4, 1 << 9);
            bus.wr(Clock, offset + 4, 3 | (4 << 9) | (15 << 18) | (1 << 27));
            bus.wr(Clock, offset, (9 << 3) | 1);
        }
        self.set(Clock, 0xe8, 1 << 11, u32::from(tx) << 11);
        self.pin(52, 26, true, false);
        self.pin(53, if tx { 25 } else { 29 }, true, false);
        self.pin(55, if tx { 27 } else { 30 }, true, false);
        self.pin(54, 256, false, false);
        self.pin(56, 28, true, false);
        for (signal, pin) in [
            (29, 53),
            (30, 55),
            (28, if mode == Mode::Wire { 56 } else { 54 }),
        ] {
            bus.wr(Gpio, 0x2f4 + 4 * signal, 0x200 | pin);
        }
        bus.delay(500);
    }

    fn codec(&self, playback: bool) -> Result<(), u32> {
        // ES8311 slave, MCLK from pad, analog microphone, 16-bit I2S.
        // Keep the speaker muted until the TX path has been primed.
        for (reg, val) in [
            (0x44, 8),
            (0x44, 8),
            (0x01, 0x30),
            (0x02, 0),
            (0x03, 0x10),
            (0x04, 0x20),
            (0x05, 0),
            (0x06, 3),
            (0x07, 0),
            (0x08, 0xff),
            (0x0b, 0),
            (0x0c, 0),
            (0x10, 0x1f),
            (0x11, 0x7f),
            (0x00, 0x80),
            (0x01, 0x3f),
            (0x09, 0x0c),
            (0x0a, 0x0c),
            (0x13, 0x10),
            (0x1b, 0x0a),
            (0x1c, 0x6a),
            (0x17, 0xbf),
            (0x0e, 2),
            (0x12, 0),
            (0x14, 0x1a),
            (0x0d, 1),
            (0x15, 0x40),
            (0x16, 0x24),
            (0x37, 8),
            (0x45, 0),
            (0x32, 0x9f),
            (0x31, if playback { 0 } else { 0x60 }),
        ] {
            self.register(reg, Some(val))?;
        }
        for (reg, val) in [(9, 0x0c), (10, 0x0c), (0x17, 0xbf), (0x32, 0x9f)] {
            if self.register(reg, None)? != val {
                return Err(5 | (u32::from(reg) << 8));
            }
        }
        self.0.delay(15000);
        Ok(())
    }

    fn prepare(&self, mode: Mode) -> Result<(), u32> {
        let b = &*self.0;
        self.set(Clock, 0x74, 1, 1);
        self.set(Clock, 0x7c, 3, 1);
        self.set(Dma, 0xa4, 8, 8);
        // Only channel pair zero, shared clock and SRAM arbiter. Preserve
        // all other channel clocks. The MAC has its own DMA controller.
        let clk = 0x18108421;
        self.set(Dma, 0x618, clk, clk);
        b.wr(Dma, 0x600, 0x2f000000);
        b.wr(Dma, 0x604, 0x53ffffff);
        self.stop();
        b.wr(I2s, 0xf4, 0);
        for (tx, base, conf) in [(false, 0x100, 0x20), (true, 0x180, 0x24)] {
            b.wr(Dma, base, if tx { 0x1c } else { 4 });
            b.wr(Dma, base + 4, 1 << 12);
            b.wr(Dma, base + 0x38, 1);
            b.wr(Dma, if tx { 0x5c } else { 12 }, 0xff);
            let format = (7 << 21)
                | (1 << 19)
                | (1 << 13)
                | (1 << 12)
                | if tx {
                    16
                } else if mode == Mode::Wire {
                    8
                } else {
                    0
                };
            b.wr(I2s, conf, format | 3);
            b.wr(I2s, conf, format);
            b.wr(I2s, conf + 8, 15 | (15 << 14) | (15 << 19) | (15 << 27));
            b.wr(I2s, conf + 0x30, 0x10003);
            if !tx {
                b.wr(I2s, 0x64, BYTES as u32);
            }
            b.wr(I2s, conf, format | 0x100);
            let start = b.now_us();
            while b.rd(I2s, conf) & 0x100 != 0 {
                if b.now_us().wrapping_sub(start) > 5000 {
                    return Err(6 + u32::from(tx));
                }
            }
        }
        b.wr(I2s, 0x18, 0x1f);
        Ok(())
    }

    fn stop(&self) {
        let b = &*self.0;
        self.line(PA, false);
        self.set(I2s, 0x24, 4, 0);
        self.set(I2s, 0x20, 4, 0);
        for (base, stop, int) in [(0x100, 2, 0), (0x180, 1, 0x50)] {
            b.wr(Dma, int + 8, 0);
            b.wr(Dma, base + 0x10, stop);
            b.fence();
            b.wr(Dma, base, 1);
            b.fence();
            b.wr(Dma, base, 0);
        }
        b.fence();
    }

    fn post(
        &mut self,
        slot: usize,
        tx: bool,
        number: usize,
        total: usize,
        wire: bool,
    ) -> Result<(), u32> {
        let idx = slot + if tx { DEPTH } else { 0 };
        let data = 256 + idx * BYTES;
        let desc = idx * 16;
        let mut flags = OWNER | BYTES as u32;
        if tx {
            let mut block = [0i16; FRAMES];
            if wire {
                for (i, v) in block.iter_mut().enumerate() {
                    *v = (((number * FRAMES + i) * 37 + 103) % 8192) as i16 - 4096;
                }
            } else if !self.0.pcm(true, number, &mut block) {
                return Err(8);
            }
            for (i, &v) in block.iter().enumerate() {
                self.0.wr(Sram, data + 4 * i, u32::from(v as u16) * 0x10001);
            }
            flags |= EOF | ((BYTES as u32) << 12);
        }
        let b = &*self.0;
        let next = if tx && number + 1 == total {
            0
        } else {
            b.dma_base() + ((idx - slot + (slot + 1) % DEPTH) * 16) as u32
        };
        b.wr(Sram, desc + 4, b.dma_base() + data as u32);
        b.wr(Sram, desc + 8, next);
        b.fence();
        b.wr(Sram, desc, flags);
        b.fence();
        Ok(())
    }

    fn capture(
        &mut self,
        slot: usize,
        number: usize,
        skip: usize,
        out: &mut [u32; 16],
    ) -> Result<(), u32> {
        let len = (self.0.rd(Sram, slot * 16) >> 12) & 4095;
        if len != BYTES as u32 {
            return Err(9 | (len << 8));
        }
        if number >= skip {
            let mut block = [0i16; FRAMES];
            for (i, sample) in block.iter_mut().enumerate() {
                let word = self.0.rd(Sram, 256 + slot * BYTES + 4 * i);
                *sample = word as i16;
                out[14] = out[14].max(u32::from(sample.unsigned_abs()));
                out[15] = out[15].max(u32::from(((word >> 16) as i16).unsigned_abs()));
            }
            if !self.0.pcm(false, number - skip, &mut block) {
                return Err(8);
            }
        }
        Ok(())
    }

    fn stream(&mut self, mode: Mode, n: usize, out: &mut [u32; 16]) -> Result<(), u32> {
        self.prepare(mode)?;
        let wire = mode == Mode::Wire;
        let skip = if mode == Mode::Capture { 8 } else { 0 };
        let nr = if mode == Mode::Playback { 0 } else { n + skip };
        let nt = if mode == Mode::Capture {
            0
        } else {
            n + usize::from(wire)
        };
        for i in 0..DEPTH {
            if nr != 0 {
                self.post(i, false, i, nr, wire)?;
            }
            if i < nt {
                self.post(i, true, i, nt, wire)?;
            }
        }
        if nr != 0 {
            self.0.wr(Dma, 0x114, self.0.dma_base());
            self.0.wr(Dma, 0x110, 4);
        }
        if nt != 0 {
            self.0
                .wr(Dma, 0x194, self.0.dma_base() + (16 * DEPTH) as u32);
            self.0.wr(Dma, 0x190, 2);
        }
        let start = self.0.now_us();
        if nr != 0 {
            self.set(I2s, 0x20, 4, 4);
        }
        if nt != 0 {
            self.set(I2s, 0x24, 4, 4);
            if !wire {
                self.line(PA, true);
            }
        }
        let (mut rx, mut tx) = (0, 0);
        let mut last = start;
        loop {
            let now = self.0.now_us();
            out[7] = now.wrapping_sub(start);
            if now.wrapping_sub(last) > 300000 {
                return Err(10);
            }
            if nr != 0 && self.0.rd(Dma, 0) & 0xfc != 0 {
                return Err(11);
            }
            if nt != 0 && self.0.rd(Dma, 0x50) & 0x74 != 0 {
                return Err(12);
            }
            let mut progressed = false;
            if rx < nr && self.0.rd(Sram, (rx % DEPTH) * 16) & OWNER == 0 {
                self.0.fence();
                self.capture(rx % DEPTH, rx, skip, out)?;
                // RX prefetches past the current period. Keep every consumed slot
                // live until the last requested completion, then stop the channel.
                if rx + 1 < nr {
                    self.post(rx % DEPTH, false, rx + DEPTH, nr, wire)?;
                }
                rx += 1;
                out[5] = rx.saturating_sub(skip) as u32;
                if rx == nr {
                    self.set(I2s, 0x20, 4, 0);
                    self.0.wr(Dma, 0x110, 2);
                }
                progressed = true;
            }
            if tx < nt && self.0.rd(Sram, (DEPTH + tx % DEPTH) * 16) & OWNER == 0 {
                self.0.fence();
                if tx + DEPTH < nt {
                    self.post(tx % DEPTH, true, tx + DEPTH, nt, wire)?;
                }
                tx += 1;
                out[6] = tx as u32;
                progressed = true;
            }
            if rx == nr
                && tx == nt
                && (nt == 0 || (self.0.rd(Dma, 0x50) & 8 != 0 && self.0.rd(I2s, 0x6c) & 1 != 0))
            {
                break;
            }
            if progressed {
                last = now;
            } else {
                self.0.delay(1000);
            }
        }
        Ok(())
    }
}

/// Run a finite transfer. The two leading request fields are handled by
/// the host. The remaining fields include counts and raw fault snapshots.
pub fn run(bus: &mut impl Bus, mode: Mode, blocks: usize, out: &mut [u32; 16]) {
    out[3..].fill(0);
    let mut p = Port(bus);
    p.init_pins();
    p.clocks(mode);
    let result = (|| {
        let id = (u32::from(p.register(0xfd, None)?) << 8) | u32::from(p.register(0xfe, None)?);
        out[4] = id;
        if id != 0x8311 {
            return Err(1);
        }
        p.codec(mode == Mode::Playback)?;
        if mode != Mode::Probe {
            let transfer = p.stream(mode, blocks, out);
            out[8] = p.0.rd(Dma, 0);
            out[9] = p.0.rd(Dma, 0x50);
            out[10] = p.0.rd(I2s, 12);
            out[11] = p.0.rd(Sram, 0);
            out[12] = p.0.rd(Sram, DEPTH * 16);
            out[13] = p.0.rd(I2s, 0x6c);
            p.stop();
            transfer?;
        }
        Ok(())
    })();
    p.line(PA, false);
    let mute = p.register(0x31, Some(0x60));
    let standby = p.register(0x0e, Some(0xff));
    p.set(Clock, 0xe8, 1, 0);
    p.set(Clock, 0xf0, 1, 0);
    p.set(Pad, 8, 1 << 31, 0);
    out[3] = result.and(mute).and(standby).err().unwrap_or(0);
}
