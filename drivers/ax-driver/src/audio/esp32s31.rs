//! Static ESP32-S31 CoreBoard-1 audio resource binding.

#![cfg(target_arch = "riscv32")]

use core::{
    sync::atomic::{Ordering, fence},
    time::Duration,
};

use esp32s31_audio::{
    EngineHardware,
    engine::{self, Bus},
};
use rdrive::{
    probe::OnProbeError,
    register::{ProbeKind, ProbeLevel, ProbePriority},
};

use super::{PlatformDeviceAudio, locking::PlatformAudioLocks};
use crate::{BindingInfo, PlatformDevice};

const MUX: usize = 0x2058_2000;
const GPIO: usize = 0x2058_3000;
const CLOCK: usize = 0x2058_7000;
const PAD: usize = 0x2058_9000;
const I2S: usize = 0x2038_7000;
const GDMA: usize = 0x2034_3000;
const SRAM: usize = 0x2f04_0000;
const SRAM_BYTES: usize = 0xe000;

/// Platform-owned mapped resources used by the finite first-stage engine.
pub struct MappedBus {
    pages: [usize; 7],
}

impl MappedBus {
    fn new() -> Result<Self, OnProbeError> {
        let mut pages = [0usize; 7];
        for (slot, (address, size)) in pages.iter_mut().zip([
            (MUX, 0x1000),
            (GPIO, 0x1000),
            (CLOCK, 0x1000),
            (PAD, 0x1000),
            (I2S, 0x1000),
            (GDMA, 0x1000),
            (SRAM, SRAM_BYTES),
        ]) {
            *slot = crate::mmio::iomap(address, size)
                .map_err(|_| OnProbeError::other("ESP32-S31 audio MMIO mapping failed"))?
                .as_ptr() as usize;
        }
        Ok(Self { pages })
    }

    fn page(reg: engine::Reg) -> usize {
        match reg {
            engine::Reg::Mux => 0,
            engine::Reg::Gpio => 1,
            engine::Reg::Clock => 2,
            engine::Reg::Pad => 3,
            engine::Reg::I2s => 4,
            engine::Reg::Dma => 5,
            engine::Reg::Sram => 6,
        }
    }

    fn ptr(&self, reg: engine::Reg, offset: usize) -> *mut u32 {
        let limit = if matches!(reg, engine::Reg::Sram) {
            SRAM_BYTES
        } else {
            0x1000
        };
        assert!(offset.is_multiple_of(4) && offset + 4 <= limit);
        (self.pages[Self::page(reg)] + offset) as *mut u32
    }
}

impl Bus for MappedBus {
    fn rd(&self, reg: engine::Reg, offset: usize) -> u32 {
        // SAFETY: `new` maps each fixed board window, `ptr` checks alignment
        // and bounds, and the engine only reads device-owned register words.
        unsafe { self.ptr(reg, offset).read_volatile() }
    }

    fn wr(&self, reg: engine::Reg, offset: usize, value: u32) {
        // SAFETY: `new` maps each fixed board window, `ptr` checks alignment
        // and bounds, and the engine writes only documented device registers.
        unsafe { self.ptr(reg, offset).write_volatile(value) }
    }

    fn fence(&self) {
        fence(Ordering::SeqCst);
        // SAFETY: This orders CPU, MMIO and DMA-visible accesses on S31.
        unsafe { core::arch::asm!("fence iorw, iorw", options(nostack)) };
    }

    fn dma_base(&self) -> u32 {
        SRAM as u32
    }

    fn now_us(&self) -> u32 {
        (axklib::time::monotonic_nanos() / 1_000) as u32
    }

    fn delay(&self, us: u32) {
        axklib::time::busy_wait(Duration::from_micros(us.into()));
    }

    fn pcm(&mut self, _playback: bool, _block: usize, _data: &mut [i16; engine::FRAMES]) -> bool {
        false
    }
}

fn probe(platform_device: PlatformDevice) -> Result<(), OnProbeError> {
    let bus = MappedBus::new()?;
    let hardware = EngineHardware::new(bus);
    let audio = esp32s31_audio::rdif::S31AudioDevice::<PlatformAudioLocks, _>::new(hardware);
    platform_device.register_audio(audio, BindingInfo::empty());
    log::info!("registered ESP32-S31 ES8311 audio through rdif-audio");
    Ok(())
}

crate::model_register!(
    name: "ESP32-S31 ES8311 audio",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Static { on_probe: probe }],
);
