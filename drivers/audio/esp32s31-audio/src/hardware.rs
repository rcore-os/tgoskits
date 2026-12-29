//! Synchronous first-stage hardware backend over the S31 register engine.

extern crate alloc;

use rdif_audio::{Config, Direction, Error as AudioError, Finish, Progress, Run};

use crate::{engine, rdif::Hardware};

/// A board engine backend that performs one bounded DMA transaction per data
/// call. It is suitable for bring-up and deterministic validation. Interrupt
/// driven queue service is a subsequent platform slice.
pub struct EngineHardware<B> {
    bus: B,
    configured: bool,
    playback_frames: u64,
    capture_frames: u64,
    dma_armed: bool,
}

impl<B> EngineHardware<B> {
    /// Wraps a platform bus that owns the S31 MMIO and SRAM mappings.
    pub const fn new(bus: B) -> Self {
        Self {
            bus,
            configured: false,
            playback_frames: 0,
            capture_frames: 0,
            dma_armed: false,
        }
    }

    /// Returns the platform bus after the backend is no longer used.
    pub fn into_inner(self) -> B {
        self.bus
    }
}

struct SlicePcm<'a> {
    bytes: &'a mut [u8],
}

impl engine::Pcm for SlicePcm<'_> {
    fn copy(&mut self, playback: bool, block: usize, data: &mut [i16; engine::FRAMES]) -> bool {
        let start = match block.checked_mul(engine::FRAMES * 2) {
            Some(start) if start + engine::FRAMES * 2 <= self.bytes.len() => start,
            _ => return false,
        };
        let slice = &mut self.bytes[start..start + engine::FRAMES * 2];
        if playback {
            let (words, _) = slice.as_chunks::<2>();
            for (sample, word) in data.iter_mut().zip(words) {
                *sample = i16::from_le_bytes(*word);
            }
        } else {
            let (words, _) = slice.as_chunks_mut::<2>();
            for (word, sample) in words.iter_mut().zip(data.iter()) {
                word.copy_from_slice(&sample.to_le_bytes());
            }
        }
        true
    }
}

struct CallbackBus<'a, B, P> {
    bus: &'a mut B,
    pcm: &'a mut P,
}

impl<B: engine::Bus, P: engine::Pcm> engine::Bus for CallbackBus<'_, B, P> {
    fn rd(&self, reg: engine::Reg, off: usize) -> u32 {
        self.bus.rd(reg, off)
    }
    fn wr(&self, reg: engine::Reg, off: usize, val: u32) {
        self.bus.wr(reg, off, val)
    }
    fn fence(&self) {
        self.bus.fence()
    }
    fn dma_base(&self) -> u32 {
        self.bus.dma_base()
    }
    fn layout(&self) -> crate::AudioLayout {
        self.bus.layout()
    }
    fn now_us(&self) -> u32 {
        self.bus.now_us()
    }
    fn delay(&self, us: u32) {
        self.bus.delay(us)
    }
    fn pcm(&mut self, playback: bool, block: usize, data: &mut [i16; engine::FRAMES]) -> bool {
        self.pcm.copy(playback, block, data)
    }
}

impl<B: engine::Bus + Send + 'static> Hardware for EngineHardware<B> {
    fn configure(&mut self, _direction: Direction, config: Config) -> Result<(), AudioError> {
        if self.configured {
            return Err(AudioError::Busy);
        }
        if config.format != rdif_audio::Format::S16Le
            || config.rate_hz != 16_000
            || config.channels != 1
            || config.period_frames != engine::FRAMES as u32
        {
            return Err(AudioError::Unsupported);
        }
        let mut out = [0u32; 16];
        engine::run(&mut self.bus, engine::Mode::Probe, 1, &mut out);
        if out[3] != 0 {
            return Err(AudioError::Device);
        }
        self.configured = true;
        Ok(())
    }

    fn start(&mut self, _direction: Direction, _run: Run) -> Result<(), AudioError> {
        if self.configured {
            Ok(())
        } else {
            Err(AudioError::BadState)
        }
    }

    fn finish(&mut self, _direction: Direction, _run: Run, _how: Finish) -> Result<(), AudioError> {
        self.finish_dma()?;
        self.configured = false;
        Ok(())
    }

    fn write(&mut self, _run: Run, pcm: &[u8]) -> Result<u32, AudioError> {
        if !self.configured || pcm.is_empty() || !pcm.len().is_multiple_of(engine::FRAMES * 2) {
            return Err(AudioError::Invalid);
        }
        let blocks = pcm.len() / (engine::FRAMES * 2);
        let mut owned = alloc::vec::Vec::from(pcm);
        let mut callback = SlicePcm { bytes: &mut owned };
        let mut callback_bus = CallbackBus {
            bus: &mut self.bus,
            pcm: &mut callback,
        };
        let mut out = [0u32; 16];
        self.dma_armed = true;
        engine::run(&mut callback_bus, engine::Mode::Playback, blocks, &mut out);
        let quiesced = self.finish_dma();
        if out[3] != 0 {
            let _ = quiesced;
            return Err(AudioError::Device);
        }
        quiesced?;
        self.playback_frames = self
            .playback_frames
            .saturating_add((blocks * engine::FRAMES) as u64);
        Ok((blocks * engine::FRAMES) as u32)
    }

    fn read(&mut self, _run: Run, pcm: &mut [u8]) -> Result<u32, AudioError> {
        if !self.configured || pcm.is_empty() || !pcm.len().is_multiple_of(engine::FRAMES * 2) {
            return Err(AudioError::Invalid);
        }
        let blocks = pcm.len() / (engine::FRAMES * 2);
        let mut callback = SlicePcm { bytes: pcm };
        let mut callback_bus = CallbackBus {
            bus: &mut self.bus,
            pcm: &mut callback,
        };
        let mut out = [0u32; 16];
        self.dma_armed = true;
        engine::run(&mut callback_bus, engine::Mode::Capture, blocks, &mut out);
        let quiesced = self.finish_dma();
        if out[3] != 0 {
            let _ = quiesced;
            return Err(AudioError::Device);
        }
        quiesced?;
        self.capture_frames = self
            .capture_frames
            .saturating_add((blocks * engine::FRAMES) as u64);
        Ok((blocks * engine::FRAMES) as u32)
    }

    fn progress(&mut self, run: Run) -> Result<Progress, AudioError> {
        let frames = match run.stream() {
            rdif_audio::StreamId(0) => self.playback_frames,
            rdif_audio::StreamId(1) => self.capture_frames,
            _ => return Err(AudioError::Invalid),
        };
        Ok(Progress {
            hw_frames: frames,
            available_frames: 0,
        })
    }

    fn service(&mut self) -> Result<bool, AudioError> {
        Ok(false)
    }

    fn quiesce_irqs(&mut self) -> Result<(), AudioError> {
        self.finish_dma()
    }

    fn shutdown(&mut self) -> Result<(), AudioError> {
        self.finish_dma()?;
        self.configured = false;
        Ok(())
    }
}

impl<B: engine::Bus> EngineHardware<B> {
    fn finish_dma(&mut self) -> Result<(), AudioError> {
        if !self.dma_armed {
            return Ok(());
        }
        if engine::quiesce(&mut self.bus) {
            self.dma_armed = false;
            Ok(())
        } else {
            self.bus.quarantine();
            Err(AudioError::ShutdownUnconfirmed)
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use core::cell::Cell;

    use super::*;
    use crate::{AudioLayout, GdmaChannelResource, GpioPins};

    struct QuiesceBus {
        now: Cell<u32>,
        descriptors: [u32; 10],
        quarantined: bool,
    }

    impl QuiesceBus {
        fn new() -> Self {
            Self {
                now: Cell::new(0),
                descriptors: [1 << 31; 10],
                quarantined: false,
            }
        }
    }

    impl engine::Bus for QuiesceBus {
        fn rd(&self, reg: engine::Reg, byte: usize) -> u32 {
            if matches!(reg, engine::Reg::Sram) {
                self.descriptors[byte / 16]
            } else {
                0
            }
        }

        fn wr(&self, _reg: engine::Reg, _byte: usize, _value: u32) {}
        fn fence(&self) {}
        fn dma_base(&self) -> u32 {
            0x1000_0000
        }
        fn layout(&self) -> AudioLayout {
            AudioLayout {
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
            }
        }
        fn quarantine(&mut self) {
            self.quarantined = true;
        }
        fn now_us(&self) -> u32 {
            self.now.get()
        }
        fn delay(&self, us: u32) {
            self.now.set(self.now.get().saturating_add(us));
        }
        fn pcm(
            &mut self,
            _playback: bool,
            _block: usize,
            _data: &mut [i16; engine::FRAMES],
        ) -> bool {
            false
        }
    }

    #[test]
    fn dma_quiesce_failure_is_reported_as_unconfirmed_shutdown() {
        let mut hardware = EngineHardware::new(QuiesceBus::new());
        hardware.dma_armed = true;
        assert_eq!(hardware.finish_dma(), Err(AudioError::ShutdownUnconfirmed));
        assert!(hardware.bus.quarantined);
    }
}
