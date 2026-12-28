#![no_std]

extern crate alloc;

use alloc::vec::Vec;

pub mod engine;
mod hardware;
pub use hardware::EngineHardware;

/// `rdif-audio` control/data adapter for the existing StarryOS `/dev/snd` path.
pub mod rdif;

/// Errors returned by the board-level audio primitives.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A parameter cannot be represented by the hardware.
    #[error("invalid ESP32-S31 audio parameter")]
    Invalid,
    /// The I2C clock or a hardware-ready condition exceeded its bounded wait.
    #[error("ESP32-S31 audio hardware timed out")]
    TimedOut,
    /// The codec did not acknowledge an I2C byte.
    #[error("ES8311 did not acknowledge register transaction")]
    Nack,
}

/// Minimal I2C line capability. The platform owns GPIO and pin-matrix MMIO.
pub trait I2cLines {
    /// Release or drive SDA low through the board's open-drain adapter.
    fn sda_release(&mut self, release: bool);
    /// Release or drive SCL low through the board's open-drain adapter.
    fn scl_release(&mut self, release: bool);
    /// Sample SDA.
    fn sample_sda(&mut self) -> bool;
    /// Sample SCL after releasing it for clock stretching.
    fn sample_scl(&mut self) -> bool;
    /// Monotonic microsecond clock.
    fn now_us(&mut self) -> u32;
    /// Short line-settle delay.
    fn delay_us(&mut self, delay: u32);
}

/// Bounded bit-bang I2C master for the ES8311's seven-bit address.
pub struct I2cMaster<L> {
    lines: L,
    address: u8,
    timeout_us: u32,
}

impl<L: I2cLines> I2cMaster<L> {
    /// Creates a master. `address` must be a seven-bit address.
    pub fn new(lines: L, address: u8) -> Result<Self, Error> {
        if address > 0x7f {
            return Err(Error::Invalid);
        }
        Ok(Self {
            lines,
            address,
            timeout_us: 1_000,
        })
    }

    /// Changes the bounded clock-stretch timeout.
    pub fn with_timeout_us(mut self, timeout_us: u32) -> Result<Self, Error> {
        if timeout_us == 0 {
            return Err(Error::Invalid);
        }
        self.timeout_us = timeout_us;
        Ok(self)
    }

    /// Returns the adapter after a transaction has completed.
    pub fn into_inner(self) -> L {
        self.lines
    }

    fn high(&mut self) -> Result<(), Error> {
        self.lines.scl_release(true);
        let start = self.lines.now_us();
        while !self.lines.sample_scl() {
            if self.lines.now_us().wrapping_sub(start) > self.timeout_us {
                return Err(Error::TimedOut);
            }
        }
        Ok(())
    }

    fn low(&mut self) {
        self.lines.scl_release(false);
        self.lines.delay_us(1);
    }

    fn start(&mut self) -> Result<(), Error> {
        self.lines.sda_release(true);
        self.high()?;
        if !self.lines.sample_sda() {
            return Err(Error::TimedOut);
        }
        self.lines.sda_release(false);
        self.low();
        Ok(())
    }

    fn stop(&mut self) -> Result<(), Error> {
        self.lines.sda_release(false);
        self.high()?;
        self.lines.sda_release(true);
        self.lines.delay_us(1);
        Ok(())
    }

    fn write_byte(&mut self, value: u8) -> Result<(), Error> {
        for shift in (0..8).rev() {
            self.lines.sda_release(value & (1 << shift) != 0);
            self.high()?;
            self.low();
        }
        self.lines.sda_release(true);
        self.high()?;
        let ack = !self.lines.sample_sda();
        self.low();
        if ack { Ok(()) } else { Err(Error::Nack) }
    }

    fn read_byte(&mut self, ack: bool) -> Result<u8, Error> {
        let mut value = 0;
        self.lines.sda_release(true);
        for _ in 0..8 {
            self.high()?;
            value = (value << 1) | u8::from(self.lines.sample_sda());
            self.low();
        }
        self.lines.sda_release(!ack);
        self.high()?;
        self.low();
        self.lines.sda_release(true);
        Ok(value)
    }

    /// Writes one ES8311 register and releases both lines.
    pub fn write_register(&mut self, register: u8, value: u8) -> Result<(), Error> {
        let result = (|| {
            self.start()?;
            self.write_byte(self.address << 1)?;
            self.write_byte(register)?;
            self.write_byte(value)
        })();
        let stop = self.stop();
        result.and(stop)
    }

    /// Reads one ES8311 register using a repeated start.
    pub fn read_register(&mut self, register: u8) -> Result<u8, Error> {
        let result = (|| {
            self.start()?;
            self.write_byte(self.address << 1)?;
            self.write_byte(register)?;
            self.start()?;
            self.write_byte((self.address << 1) | 1)?;
            self.read_byte(false)
        })();
        let stop = self.stop();
        match (result, stop) {
            (Ok(value), Ok(())) => Ok(value),
            (Err(error), _) | (_, Err(error)) => Err(error),
        }
    }
}

/// Fixed S31 PCM clock geometry used by the ES8311 core.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct I2sConfig {
    /// Master clock in hertz.
    pub mclk_hz: u32,
    /// Sample rate in hertz.
    pub rate_hz: u32,
    /// Bits in one serial slot.
    pub slot_bits: u8,
    /// Number of interleaved channels.
    pub channels: u8,
}

impl I2sConfig {
    /// The fixed Stage 4 geometry.
    pub const FIXED: Self = Self {
        mclk_hz: 4_096_000,
        rate_hz: 16_000,
        slot_bits: 16,
        channels: 1,
    };

    /// Validates the fixed PCM contract before touching hardware.
    pub const fn validate(self) -> Result<(), Error> {
        if self.mclk_hz == 0 || self.rate_hz != 16_000 || self.slot_bits != 16 || self.channels != 1
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    /// BCLK for the two 16-bit wire slots used by the controller.
    pub const fn bclk_hz(self) -> Option<u32> {
        self.rate_hz.checked_mul(self.slot_bits as u32 * 2)
    }
}

/// One AHB GDMA descriptor in the S31 SRAM window.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct GdmaDescriptor {
    /// Descriptor control and ownership bits.
    pub control: u32,
    /// DMA-visible sample buffer address.
    pub buffer: u32,
    /// Next descriptor address, or zero for a terminal TX descriptor.
    pub next: u32,
}

/// Descriptor owner bit used by the S31 AHB GDMA engine.
pub const GDMA_OWNER: u32 = 1 << 31;
/// End-of-frame bit used by TX descriptors.
pub const GDMA_EOF: u32 = 1 << 30;

/// Builds a checked cyclic descriptor ring.
pub fn build_gdma_ring(
    descriptor_base: u32,
    buffer_base: u32,
    blocks: usize,
    block_bytes: usize,
) -> Result<Vec<GdmaDescriptor>, Error> {
    if !(1..=32).contains(&blocks)
        || block_bytes == 0
        || block_bytes > 4095
        || !block_bytes.is_multiple_of(4)
        || !descriptor_base.is_multiple_of(16)
        || !buffer_base.is_multiple_of(4)
    {
        return Err(Error::Invalid);
    }
    let mut ring = Vec::with_capacity(blocks);
    for index in 0..blocks {
        let buffer_offset = index.checked_mul(block_bytes).ok_or(Error::Invalid)?;
        let descriptor_offset = index.checked_mul(16).ok_or(Error::Invalid)?;
        let buffer = buffer_base
            .checked_add(u32::try_from(buffer_offset).map_err(|_| Error::Invalid)?)
            .ok_or(Error::Invalid)?;
        let next = if index + 1 == blocks {
            descriptor_base
        } else {
            descriptor_base
                .checked_add(u32::try_from(descriptor_offset + 16).map_err(|_| Error::Invalid)?)
                .ok_or(Error::Invalid)?
        };
        ring.push(GdmaDescriptor {
            control: GDMA_OWNER | u32::try_from(block_bytes).map_err(|_| Error::Invalid)?,
            buffer,
            next,
        });
    }
    Ok(ring)
}

/// Returns whether a descriptor is still owned by the device.
pub const fn device_owns(descriptor: GdmaDescriptor) -> bool {
    descriptor.control & GDMA_OWNER != 0
}

/// Returns a descriptor to the device after its buffer has been prepared.
pub const fn publish(mut descriptor: GdmaDescriptor, eof: bool) -> GdmaDescriptor {
    descriptor.control |= GDMA_OWNER;
    if eof {
        descriptor.control |= GDMA_EOF;
    }
    descriptor
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::vec::Vec as StdVec;

    use super::*;

    #[derive(Default)]
    struct FakeLines {
        events: StdVec<&'static str>,
        reads: StdVec<bool>,
    }

    impl I2cLines for FakeLines {
        fn sda_release(&mut self, release: bool) {
            self.events.push(if release { "sda=1" } else { "sda=0" });
        }
        fn scl_release(&mut self, release: bool) {
            self.events.push(if release { "scl=1" } else { "scl=0" });
        }
        fn sample_sda(&mut self) -> bool {
            self.reads.pop().unwrap_or(true)
        }
        fn sample_scl(&mut self) -> bool {
            true
        }
        fn now_us(&mut self) -> u32 {
            0
        }
        fn delay_us(&mut self, _delay: u32) {}
    }

    #[test]
    fn i2c_write_emits_start_data_and_stop() {
        let lines = FakeLines {
            reads: std::vec![false, false, false, true],
            ..Default::default()
        };
        let mut master = I2cMaster::new(lines, 0x18).unwrap();
        master.write_register(0x31, 0x60).unwrap();
        let lines = master.into_inner();
        assert!(lines.events.contains(&"sda=0"));
        assert!(lines.events.contains(&"scl=1"));
    }

    #[test]
    fn i2s_geometry_rejects_unrelated_pcm() {
        assert_eq!(I2sConfig::FIXED.validate(), Ok(()));
        assert_eq!(
            I2sConfig {
                rate_hz: 48_000,
                ..I2sConfig::FIXED
            }
            .validate(),
            Err(Error::Invalid)
        );
        assert_eq!(I2sConfig::FIXED.bclk_hz(), Some(512_000));
    }

    #[test]
    fn gdma_ring_wraps_and_keeps_device_ownership() {
        let ring = build_gdma_ring(0x1000, 0x2000, 3, 1600).unwrap();
        assert_eq!(ring.len(), 3);
        assert_eq!(ring[0].buffer, 0x2000);
        assert_eq!(ring[1].buffer, 0x2640);
        assert_eq!(ring[2].next, 0x1000);
        assert!(ring.iter().all(|descriptor| device_owns(*descriptor)));
        assert!(publish(ring[0], true).control & GDMA_EOF != 0);
    }

    #[test]
    fn gdma_ring_rejects_unaligned_or_oversized_blocks() {
        assert_eq!(
            build_gdma_ring(0x1004, 0x2000, 2, 1600),
            Err(Error::Invalid)
        );
        assert_eq!(
            build_gdma_ring(0x1000, 0x2000, 2, 4096),
            Err(Error::Invalid)
        );
        assert_eq!(
            build_gdma_ring(0x1000, 0x2000, 0, 1600),
            Err(Error::Invalid)
        );
    }
}
