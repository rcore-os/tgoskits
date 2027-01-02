//! ESP32-S31 CoreBoard audio binding.

#![cfg(target_arch = "riscv32")]

use core::{
    sync::atomic::{Ordering, fence},
    time::Duration,
};

use esp32s31_audio::{
    AudioLayout, EngineHardware, Esp32s31AudioLease, MmioResource,
    engine::{self, Bus},
};
use rdrive::probe::OnProbeError;

use super::{PlatformDeviceAudio, locking::PlatformAudioLocks};
use crate::{BindingInfo, PlatformDevice};

/// Platform-owned mapped resources used by the finite first-stage engine.
pub struct MappedBus {
    pages: [usize; 7],
    dma_base: u32,
    layout: AudioLayout,
    lease: Esp32s31AudioLease,
}

impl MappedBus {
    fn new(mut lease: Esp32s31AudioLease) -> Result<Self, OnProbeError> {
        let resources = lease.take_resources().map_err(OnProbeError::other)?;
        let mut pages = [0usize; 7];
        for (slot, window) in pages.iter_mut().zip([
            resources.mux,
            resources.gpio,
            resources.clock,
            resources.pad,
            resources.i2s,
            resources.gdma,
            MmioResource {
                address: resources.dma.cpu_address,
                bytes: resources.dma.bytes,
            },
        ]) {
            *slot = crate::mmio::iomap(window.address, window.bytes)
                .map_err(|_| OnProbeError::other("ESP32-S31 audio MMIO mapping failed"))?
                .as_ptr() as usize;
        }
        Ok(Self {
            pages,
            dma_base: resources.dma.device_address,
            layout: resources.layout,
            lease,
        })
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
            engine::SRAM_BYTES
        } else {
            0x1000
        };
        assert!(offset.is_multiple_of(4) && offset + 4 <= limit);
        (self.pages[Self::page(reg)] + offset) as *mut u32
    }
}

impl Bus for MappedBus {
    fn rd(&self, reg: engine::Reg, offset: usize) -> u32 {
        // SAFETY: `new` maps each board-provided window, `ptr` checks alignment
        // and bounds, and the engine only reads device-owned register words.
        unsafe { self.ptr(reg, offset).read_volatile() }
    }

    fn wr(&self, reg: engine::Reg, offset: usize, value: u32) {
        // SAFETY: `new` maps each board-provided window, `ptr` checks alignment
        // and bounds, and the engine writes only documented device registers.
        unsafe { self.ptr(reg, offset).write_volatile(value) }
    }

    fn fence(&self) {
        fence(Ordering::SeqCst);
        // SAFETY: This orders CPU, MMIO and DMA-visible accesses on S31.
        unsafe { core::arch::asm!("fence iorw, iorw", options(nostack)) };
    }

    fn dma_base(&self) -> u32 {
        self.dma_base
    }

    fn layout(&self) -> AudioLayout {
        self.layout
    }

    fn quarantine(&mut self) {
        self.lease.quarantine();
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

/// Registers one audio device using a one-shot lease selected by CoreBoard.
///
/// # Ownership
///
/// The CoreBoard provider creates the lease after exclusive resource admission
/// and moves it into this function. The lease cannot be copied or consumed
/// twice. If DMA quiescence fails later, the mapped device quarantines the lease
/// and reports `ShutdownUnconfirmed`.
pub fn register_esp32s31_audio(
    platform_device: PlatformDevice,
    lease: Esp32s31AudioLease,
    binding: BindingInfo,
) -> Result<(), OnProbeError> {
    let bus = MappedBus::new(lease)?;
    let hardware = EngineHardware::new(bus);
    let audio = esp32s31_audio::rdif::S31AudioDevice::<PlatformAudioLocks, _>::new(hardware);
    platform_device.register_audio(audio, binding);
    log::info!("registered ESP32-S31 ES8311 audio through rdif-audio");
    Ok(())
}
