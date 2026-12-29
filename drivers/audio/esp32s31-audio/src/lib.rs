#![no_std]

extern crate alloc;

use alloc::vec::Vec;

pub mod engine;
mod hardware;
pub use hardware::EngineHardware;

/// `rdif-audio` control/data adapter for the existing StarryOS `/dev/snd` path.
pub mod rdif;

/// Size of each CoreBoard register aperture consumed by the first-stage engine.
pub const REGISTER_BYTES: usize = 0x1000;

/// One MMIO aperture supplied by the matched CoreBoard resource owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MmioResource {
    /// CPU physical address of the aperture.
    pub address: usize,
    /// Number of bytes owned by the board resource.
    pub bytes: usize,
}

/// DMA-visible SRAM supplied by the matched CoreBoard resource owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DmaResource {
    /// CPU physical address used to map the backing SRAM.
    pub cpu_address: usize,
    /// Address written into S31 GDMA descriptors.
    pub device_address: u32,
    /// Number of bytes owned by this audio engine.
    pub bytes: usize,
}

/// GPIO and pin-matrix assignments selected by the CoreBoard provider.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GpioPins {
    pub i2c_scl: u8,
    pub i2c_sda: u8,
    pub codec_pa: u8,
    pub i2s_mclk: u8,
    pub i2s_bclk: u8,
    pub i2s_ws: u8,
    pub i2s_din: u8,
    pub i2s_dout: u8,
}

/// GDMA channel register offsets selected by the platform resource owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GdmaChannelResource {
    pub control: usize,
    pub descriptor_base: usize,
    pub descriptor: usize,
    pub status: usize,
    pub irq_clear: usize,
    pub irq_mask: usize,
}

/// Runtime layout consumed by the register engine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioLayout {
    pub pins: GpioPins,
    pub rx: GdmaChannelResource,
    pub tx: GdmaChannelResource,
    pub gdma_arbiter_mask: u32,
    pub gdma_clock_mask: u32,
    pub gdma_clock_value: u32,
}

impl AudioLayout {
    /// Validates pin ranges and channel register boundaries before probing.
    pub const fn validate(self) -> Result<(), &'static str> {
        let pins = [
            self.pins.i2c_scl,
            self.pins.i2c_sda,
            self.pins.codec_pa,
            self.pins.i2s_mclk,
            self.pins.i2s_bclk,
            self.pins.i2s_ws,
            self.pins.i2s_din,
            self.pins.i2s_dout,
        ];
        let mut index = 0;
        while index < pins.len() {
            if pins[index] < 32 || pins[index] >= 64 {
                return Err("ESP32-S31 audio GPIO resource is outside the GPIO32-63 bank");
            }
            index += 1;
        }
        if self.rx.control == self.tx.control
            || self.rx.status == self.tx.status
            || self.rx.descriptor == self.tx.descriptor
        {
            return Err("ESP32-S31 audio RX and TX GDMA resources overlap");
        }
        if self.gdma_arbiter_mask == 0 || self.gdma_clock_mask == 0 {
            return Err("ESP32-S31 audio GDMA shared configuration is empty");
        }
        let channels = [self.rx, self.tx];
        let mut channel = 0;
        while channel < channels.len() {
            let resource = channels[channel];
            if !resource.control.is_multiple_of(4)
                || !resource.descriptor_base.is_multiple_of(4)
                || !resource.descriptor.is_multiple_of(4)
                || !resource.status.is_multiple_of(4)
                || !resource.irq_clear.is_multiple_of(4)
                || !resource.irq_mask.is_multiple_of(4)
                || resource.control.checked_add(0x3c).is_none()
                || resource.control + 0x3c > REGISTER_BYTES
                || resource.descriptor_base + 4 > REGISTER_BYTES
                || resource.descriptor + 4 > REGISTER_BYTES
                || resource.status + 4 > REGISTER_BYTES
                || resource.irq_clear + 4 > REGISTER_BYTES
                || resource.irq_mask + 4 > REGISTER_BYTES
            {
                return Err("ESP32-S31 audio GDMA resource is unaligned or outside its aperture");
            }
            channel += 1;
        }
        Ok(())
    }
}

/// Complete resource set for one ESP32-S31 CoreBoard audio instance.
#[derive(Debug, Eq, PartialEq)]
pub struct Esp32s31AudioResources {
    pub mux: MmioResource,
    pub gpio: MmioResource,
    pub clock: MmioResource,
    pub pad: MmioResource,
    pub i2s: MmioResource,
    pub gdma: MmioResource,
    pub dma: DmaResource,
    pub layout: AudioLayout,
}

impl Esp32s31AudioResources {
    /// Validates the resource contract before any MMIO mapping occurs.
    pub fn validate(&self) -> Result<(), &'static str> {
        self.layout.validate()?;
        let windows = [
            self.mux, self.gpio, self.clock, self.pad, self.i2s, self.gdma,
        ];
        let mut index = 0;
        while index < windows.len() {
            let window = windows[index];
            if window.bytes < REGISTER_BYTES || !window.address.is_multiple_of(4) {
                return Err("ESP32-S31 audio register resource is too small or unaligned");
            }
            index += 1;
        }
        if self.dma.bytes != engine::SRAM_BYTES
            || !self.dma.cpu_address.is_multiple_of(4)
            || !self.dma.device_address.is_multiple_of(16)
        {
            return Err("ESP32-S31 audio DMA resource must be an aligned 16 KiB window");
        }
        let device_end = (self.dma.device_address as u64).checked_add(self.dma.bytes as u64);
        if self.dma.cpu_address.checked_add(self.dma.bytes).is_none()
            || device_end.is_none()
            || device_end.unwrap() > (u32::MAX as u64) + 1
        {
            return Err("ESP32-S31 audio DMA resource overflows its address space");
        }
        Ok(())
    }
}

/// Lifecycle state of a CoreBoard audio resource lease.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioLeaseState {
    /// The lease may be consumed exactly once by the audio binding.
    Active,
    /// DMA quiescence was not confirmed. Resources must not be reused.
    Quarantined,
}

/// One-shot CoreBoard resource lease consumed by the platform audio binding.
///
/// The lease is intentionally non-`Clone` and non-`Copy`. A CoreBoard provider
/// creates one lease for one device claimant and moves it into registration.
/// If DMA shutdown cannot be confirmed, the lease becomes quarantined and no
/// resource descriptor can be taken from it again.
pub struct Esp32s31AudioLease {
    resources: Option<Esp32s31AudioResources>,
    state: AudioLeaseState,
}

impl Esp32s31AudioLease {
    /// Validates and creates an active one-shot lease.
    pub fn new(resources: Esp32s31AudioResources) -> Result<Self, &'static str> {
        resources.validate()?;
        Ok(Self {
            resources: Some(resources),
            state: AudioLeaseState::Active,
        })
    }

    /// Returns the current lease state.
    pub const fn state(&self) -> AudioLeaseState {
        self.state
    }

    /// Consumes the descriptor exactly once for platform mapping.
    pub fn take_resources(&mut self) -> Result<Esp32s31AudioResources, &'static str> {
        if self.state != AudioLeaseState::Active {
            return Err("ESP32-S31 audio resource lease is quarantined");
        }
        self.resources
            .take()
            .ok_or("ESP32-S31 audio resource lease was already consumed")
    }

    /// Permanently quarantines this lease after an unconfirmed DMA stop.
    pub fn quarantine(&mut self) {
        self.resources = None;
        self.state = AudioLeaseState::Quarantined;
    }
}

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

    fn test_resources() -> Esp32s31AudioResources {
        let mmio = MmioResource {
            address: 0x2000_0000,
            bytes: REGISTER_BYTES,
        };
        Esp32s31AudioResources {
            mux: mmio,
            gpio: MmioResource {
                address: 0x2000_1000,
                ..mmio
            },
            clock: MmioResource {
                address: 0x2000_2000,
                ..mmio
            },
            pad: MmioResource {
                address: 0x2000_3000,
                ..mmio
            },
            i2s: MmioResource {
                address: 0x2000_4000,
                ..mmio
            },
            gdma: MmioResource {
                address: 0x2000_5000,
                ..mmio
            },
            dma: DmaResource {
                cpu_address: 0x5000_0000,
                device_address: 0x1000_0000,
                bytes: engine::SRAM_BYTES,
            },
            layout: AudioLayout {
                pins: GpioPins {
                    i2c_scl: 50,
                    i2c_sda: 51,
                    codec_pa: 57,
                    i2s_mclk: 52,
                    i2s_bclk: 53,
                    i2s_ws: 55,
                    i2s_din: 54,
                    i2s_dout: 56,
                },
                rx: GdmaChannelResource {
                    control: 0x100,
                    descriptor_base: 0x114,
                    descriptor: 0x110,
                    status: 0,
                    irq_clear: 8,
                    irq_mask: 0xc,
                },
                tx: GdmaChannelResource {
                    control: 0x180,
                    descriptor_base: 0x194,
                    descriptor: 0x190,
                    status: 0x50,
                    irq_clear: 0x58,
                    irq_mask: 0x5c,
                },
                gdma_arbiter_mask: 8,
                gdma_clock_mask: 0x1810_8421,
                gdma_clock_value: 0x1810_8421,
            },
        }
    }

    #[test]
    fn audio_resources_require_the_platform_owned_16k_window() {
        assert_eq!(test_resources().validate(), Ok(()));
        let mut oversized = test_resources();
        oversized.dma.bytes = engine::SRAM_BYTES + 1;
        assert!(oversized.validate().is_err());
    }

    #[test]
    fn audio_resource_lease_is_one_shot_and_quarantinable() {
        let mut lease = Esp32s31AudioLease::new(test_resources()).unwrap();
        assert_eq!(lease.state(), AudioLeaseState::Active);
        let _resources = lease.take_resources().unwrap();
        assert!(lease.take_resources().is_err());
        lease.quarantine();
        assert_eq!(lease.state(), AudioLeaseState::Quarantined);
        assert!(lease.take_resources().is_err());
    }

    #[test]
    fn audio_resources_keep_cpu_and_device_dma_addresses_separate() {
        let mut unaligned = test_resources();
        unaligned.dma.device_address += 4;
        assert!(unaligned.validate().is_err());
        let mut overflow = test_resources();
        overflow.dma.device_address = u32::MAX - 0x0fff;
        assert!(overflow.validate().is_err());
        let mut bad_channel = test_resources();
        bad_channel.layout.rx.control = REGISTER_BYTES;
        assert!(bad_channel.validate().is_err());
        let mut bad_pin = test_resources();
        bad_pin.layout.pins.i2c_scl = 31;
        assert!(bad_pin.validate().is_err());
    }
}
