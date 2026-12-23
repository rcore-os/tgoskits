//! Half-duplex PCM on the ESP32-S31 Function CoreBoard-1.
mod engine;
use core::time::Duration;

use ax_sync::Mutex;
use engine::{Bus, Reg, SRAM_BYTES};
pub use engine::{FRAMES, Mode};

use crate::{mmio::iomap, s31_dma};

struct Mapping {
    pages: [usize; 7],
    dma: u32,
}

impl Mapping {
    fn new() -> Option<Self> {
        let mut pages = [0; 7];
        for (slot, pa) in pages.iter_mut().zip([
            0x20582000, 0x20583000, 0x20587000, 0x20589000, 0x20387000, 0x20343000,
        ]) {
            *slot = iomap(pa, 4096).ok()?.as_ptr() as usize;
        }
        let mem = s31_dma::alloc_coherent(SRAM_BYTES, 64)?;
        pages[Reg::Sram as usize] = mem.vaddr;
        Some(Self {
            pages,
            dma: mem.paddr as u32,
        })
    }

    fn ptr(&self, reg: Reg, off: usize) -> *mut u32 {
        let len = match reg {
            Reg::Sram => SRAM_BYTES,
            _ => 4096,
        };
        assert!(off <= len - 4 && off.is_multiple_of(4));
        (self.pages[reg as usize] + off) as *mut u32
    }
}

/// OS-side copies run in process context. A false return aborts and resets DMA.
pub trait Pcm {
    /// Copy one 25 ms period between the client and the bounce buffer.
    fn copy(&mut self, playback: bool, block: usize, data: &mut [i16; FRAMES]) -> bool;
    /// Allow other tasks to run while DMA advances.
    fn sleep(&self, duration: Duration);
}

struct Session<'a, P> {
    map: &'a Mapping,
    client: &'a mut P,
}

impl<P: Pcm> Bus for Session<'_, P> {
    fn rd(&self, reg: Reg, off: usize) -> u32 {
        let ptr = self.map.ptr(reg, off);
        // SAFETY: The permanent uncached mapping covers this aligned word.
        // Only the current session reads status or completed DMA slots.
        unsafe { ptr.read_volatile() }
    }
    fn wr(&self, reg: Reg, off: usize, val: u32) {
        let ptr = self.map.ptr(reg, off);
        // SAFETY: Same mapping and alignment as rd. The session owns the
        // device and writes only CPU-owned descriptors and buffers.
        unsafe { ptr.write_volatile(val) }
    }
    fn fence(&self) {
        s31_dma::dma_fence();
    }
    fn dma_base(&self) -> u32 {
        self.map.dma
    }
    fn now_us(&self) -> u32 {
        (axklib::time::monotonic_nanos() / 1000) as u32
    }
    fn delay(&self, us: u32) {
        let duration = Duration::from_micros(us.into());
        if us >= 1000 {
            self.client.sleep(duration);
        } else {
            axklib::time::busy_wait(duration);
        }
    }
    fn pcm(&mut self, playback: bool, block: usize, data: &mut [i16; FRAMES]) -> bool {
        self.client.copy(playback, block, data)
    }
}

/// Run one request. No open file can retain ownership after returning.
/// False indicates a busy controller or failed resource admission.
pub fn transfer(client: &mut impl Pcm, mode: Mode, blocks: usize, out: &mut [u32; 16]) -> bool {
    static OWNER: Mutex<Option<Mapping>> = Mutex::new(None);
    if !(1..=400).contains(&blocks) {
        return false;
    }
    let Some(mut guard) = OWNER.try_lock() else {
        return false;
    };
    if guard.is_none() {
        *guard = Mapping::new();
    }
    let Some(map) = guard.as_ref() else {
        return false;
    };
    engine::run(&mut Session { map, client }, mode, blocks, out);
    true
}
