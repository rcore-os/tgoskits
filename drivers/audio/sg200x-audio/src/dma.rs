// SPDX-License-Identifier: GPL-2.0-or-later
use dma_api::{CoherentArray, DeviceDma, DmaError};

use crate::{Config, DmaRoute, Error, Mmio};

pub(super) const BLOCK_FRAMES: u32 = 64;
const BLOCK_BYTES: usize = BLOCK_FRAMES as usize * 2;
const FIFO_OFFSET: usize = 0x80;
const CONFIG: usize = 0x10;
const CHANNEL_ENABLE: usize = 0x18;
const GLOBAL_CONFIG_MASK: u64 = 3;
const STATUS_ENABLE: usize = 0x80;
const STATUS: usize = 0x88;
const SIGNAL_ENABLE: usize = 0x90;
const CLEAR: usize = 0x98;
// Channel error status, excluding transfer completion and suspend.
const ERRORS: u64 = 0x0001_7fe0 | (1 << 31);

pub(super) struct Channel {
    mmio: Mmio,
    route: DmaRoute,
}

impl Channel {
    pub fn new(mmio: Mmio, route: DmaRoute) -> Result<Self, Error> {
        let channel = Self { mmio, route };
        let enabled = channel.mmio.read::<u64>(CHANNEL_ENABLE);
        if enabled == u64::MAX {
            return Err(Error::Device);
        }
        if enabled & channel.bit() != 0 {
            return Err(Error::Busy);
        }
        Ok(channel)
    }

    /// Called under the platform's probe-time exclusion for the shared DMAC.
    pub fn initialize(&self) -> Result<(), Error> {
        let config = self.mmio.read::<u64>(CONFIG);
        if config & !GLOBAL_CONFIG_MASK != 0 {
            return Err(Error::Device);
        }
        self.mask_irq();
        // Enable the shared controller and its IRQ gate at probe time. Runtime
        // operations affect only the reserved channel and keep both bits set.
        if config != GLOBAL_CONFIG_MASK {
            self.mmio.write(CONFIG, config | GLOBAL_CONFIG_MASK);
        }
        if self.mmio.read::<u64>(CONFIG) != GLOBAL_CONFIG_MASK {
            return Err(Error::Device);
        }
        Ok(())
    }

    pub fn mask_irq(&self) {
        self.mmio.write(self.reg(SIGNAL_ENABLE), 0u64);
    }

    pub fn unmask_irq(&self) {
        self.mmio.write(self.reg(SIGNAL_ENABLE), ERRORS);
    }

    pub fn clear_status(&self) {
        self.mmio.write(self.reg(CLEAR), ERRORS);
    }

    pub fn ack_irq(&self) -> Result<bool, Error> {
        let status = self.mmio.read::<u64>(self.reg(STATUS));
        if status == u64::MAX {
            return Err(Error::Device);
        }
        let faults = status & ERRORS;
        if faults != 0 {
            self.mmio.write(self.reg(CLEAR), faults);
        }
        Ok(faults != 0)
    }

    pub fn start(&self, ring: &Ring) {
        let config = 3
            | (3 << 2)
            | (2 << 32)
            | (u64::from(self.route.request) << 39)
            | (15 << 55)
            | (15 << 59);
        self.mmio.write(self.reg(0x20), config);
        self.mmio
            .write(self.reg(0x28), ring.descriptors.dma_addr().as_u64());
        self.mmio
            .write(self.reg(0x08), ring.samples.dma_addr().as_u64());
        // Latch errors before unmasking this channel's signal.
        self.mmio.write(self.reg(STATUS_ENABLE), ERRORS);
        mbarrier::mb();
        self.mmio
            .write(CHANNEL_ENABLE, self.bit() | (self.bit() << 8));
    }

    pub fn check_started(&self) -> Result<(), Error> {
        let enabled = self.mmio.read::<u64>(CHANNEL_ENABLE);
        if !self.controller_enabled() || enabled == u64::MAX || enabled & self.bit() == 0 {
            return Err(Error::Device);
        }
        Ok(())
    }

    pub fn request_stop(&self) {
        // The write-enable bits select only this channel. Do not RMW CH_EN.
        let bit = self.bit();
        self.mmio
            .write(CHANNEL_ENABLE, (bit << 8) | (bit << 32) | (bit << 40));
    }

    pub fn poll_stop(&self) -> Result<bool, Error> {
        // CH_EN clears after outstanding AXI transfers finish. A disabled or
        // unreadable controller cannot attest that those transfers completed.
        let enabled = self.mmio.read::<u64>(CHANNEL_ENABLE);
        if !self.controller_enabled() || enabled == u64::MAX {
            return Err(Error::ShutdownUnconfirmed);
        }
        let stopped = enabled & self.bit() == 0;
        if stopped {
            mbarrier::mb();
        }
        Ok(stopped)
    }

    pub fn position(&self, ring: &Ring) -> Result<u32, Error> {
        let address = self.mmio.read::<u64>(self.reg(0x08));
        let offset = address
            .checked_sub(ring.samples.dma_addr().as_u64())
            .ok_or(Error::Xrun)?;
        let bytes = ring.config.buffer_bytes().ok_or(Error::Xrun)?;
        if offset > bytes as u64 || !offset.is_multiple_of(size_of::<u32>() as u64) {
            return Err(Error::Xrun);
        }
        mbarrier::mb();
        // Exclude the current block, including its outstanding AXI writes.
        Ok(((offset as usize / BLOCK_BYTES * BLOCK_BYTES) % bytes / 2) as u32)
    }

    fn controller_enabled(&self) -> bool {
        matches!(self.mmio.read::<u64>(CONFIG), 1 | 3)
    }

    fn bit(&self) -> u64 {
        1 << self.route.channel
    }

    fn reg(&self, offset: usize) -> usize {
        0x100 * (usize::from(self.route.channel) + 1) + offset
    }
}

#[derive(Clone, Copy, Default)]
#[repr(C, align(64))]
struct Descriptor {
    source: u64,
    destination: u64,
    block_ts: u64,
    next: u64,
    control: u64,
    source_status: u32,
    destination_status: u32,
    writeback: u64,
    reserved: u64,
}

pub(super) struct Ring {
    pub config: Config,
    samples: CoherentArray<u32>,
    descriptors: CoherentArray<Descriptor>,
}

impl Ring {
    pub fn new(
        allocator: &DeviceDma,
        route: DmaRoute,
        fifo: u64,
        config: Config,
    ) -> Result<Self, Error> {
        // Only advertised configurations reach here. Every DMA block is whole
        // and the PCM storage and transfer widths are both 32 bits.
        let bytes = config.buffer_bytes().ok_or(Error::Invalid)?;
        let count = bytes / BLOCK_BYTES;
        let samples = allocator
            .coherent_array_zero_with_align::<u32>(bytes / size_of::<u32>(), 64)
            .map_err(allocation_error)?;
        let mut descriptors = allocator
            .coherent_array_zero::<Descriptor>(count)
            .map_err(allocation_error)?;
        let control = u64::from(route.peripheral_master)
            | (u64::from(route.memory_master) << 2)
            | (1 << 4)
            | (2 << 8)
            | (2 << 11)
            | (1 << 14)
            | (1 << 18)
            | (1 << 38)
            | (1 << 47)
            | (7 << 48)
            | (1 << 63);
        for i in 0..count {
            descriptors.set_cpu(
                i,
                Descriptor {
                    source: fifo,
                    destination: samples.dma_addr().as_u64() + (i * BLOCK_BYTES) as u64,
                    block_ts: (BLOCK_BYTES / size_of::<u32>() - 1) as u64,
                    next: descriptors.dma_addr().as_u64()
                        + (((i + 1) % count) * size_of::<Descriptor>()) as u64,
                    control,
                    ..Default::default()
                },
            );
        }
        Ok(Self {
            config,
            samples,
            descriptors,
        })
    }

    pub fn copy(&self, from_frame: u64, output: &mut [u8]) {
        let frames = u64::from(buffer_frames(self.config));
        let first = (from_frame % frames) as usize;
        let samples = self.samples.as_ptr();
        for (offset, output) in output.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let index = (first + offset) % frames as usize;
            // SAFETY: The coherent u32 buffer stays live and covers every
            // frame in the validated ring. Read raw bytes without borrowing
            // device-owned memory. The caller revalidates progress after copy.
            let word = unsafe { samples.add(index / 2).read_volatile() }.to_ne_bytes();
            let start = (index % 2) * 2;
            output.copy_from_slice(&word[start..start + 2]);
        }
        mbarrier::mb();
    }
}

pub(super) fn fifo_address(i2s: &Mmio) -> Result<u64, Error> {
    let base = i2s.phys_addr().as_usize() as u64;
    let fifo = base.checked_add(FIFO_OFFSET as u64).ok_or(Error::Invalid)?;
    if !fifo.is_multiple_of(size_of::<u32>() as u64) || fifo > u64::from(u32::MAX) {
        return Err(Error::Invalid);
    }
    Ok(fifo)
}

fn allocation_error(error: DmaError) -> Error {
    match error {
        DmaError::NoMemory | DmaError::NoIova => Error::NoMemory,
        _ => Error::Device,
    }
}

pub(super) fn buffer_frames(config: Config) -> u32 {
    config.period_frames * u32::from(config.periods)
}

pub(super) fn safe_frames(config: Config) -> u32 {
    buffer_frames(config) - BLOCK_FRAMES
}

#[derive(Default)]
pub(super) struct Cursor {
    pub frames: u64,
    pub last_ns: u64,
    position: u32,
}

impl Cursor {
    pub fn advance(
        &mut self,
        position: u32,
        before_ns: u64,
        after_ns: u64,
        config: Config,
    ) -> Result<(), Error> {
        // Bound the full interval between MMIO samples, including any
        // preemption around a read. A single timestamp could hide a lap.
        let elapsed = after_ns.checked_sub(self.last_ns).ok_or(Error::Xrun)?;
        if before_ns < self.last_ns || after_ns < before_ns {
            return Err(Error::Xrun);
        }
        // Reserve one block for unobserved work at the previous observation.
        let safe_gap = u64::from(safe_frames(config)) * 1_000_000_000 / u64::from(config.rate_hz);
        let frames = buffer_frames(config);
        if elapsed >= safe_gap {
            return Err(Error::Xrun);
        }
        let delta = u64::from((position + frames - self.position) % frames);
        self.frames = self.frames.checked_add(delta).ok_or(Error::Xrun)?;
        self.position = position;
        self.last_ns = before_ns;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rdif_audio::Format;

    use super::*;
    use crate::{SERVICE_INTERVAL, configurations};

    #[test]
    fn cursor_accumulates_coalesced_progress_and_rejects_ambiguous_laps() {
        let config = Config {
            format: Format::S16Le,
            channels: 1,
            rate_hz: 16_000,
            period_frames: 128,
            periods: 8,
        };
        let mut cursor = Cursor::default();
        cursor.advance(768, 48_000_000, 48_000_000, config).unwrap();
        cursor.advance(128, 72_000_000, 72_000_000, config).unwrap();
        assert_eq!(cursor.frames, 1152);
        assert_eq!(
            cursor.advance(128, 72_000_001, 132_000_000, config),
            Err(Error::Xrun)
        );
        assert_eq!(cursor.frames, 1152);

        for config in configurations() {
            let mut cursor = Cursor::default();
            let service_ns = SERVICE_INTERVAL.as_nanos() as u64;
            // An unchanged hardware position at the requested service interval
            // must be distinguishable from a missed lap for every geometry.
            cursor.advance(0, service_ns, service_ns, config).unwrap();
            assert_eq!(cursor.frames, 0);
        }
    }
}
