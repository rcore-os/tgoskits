//! Single supervisor APLIC domain, fixed to little-endian MSI delivery.
//! The owner serializes MMIO and wire changes with delivery. Only guest
//! hart indices and validated identities leave the model, never addresses.
#![no_std]

extern crate alloc;

mod device;
pub use device::AplicDevice;
mod files;
use alloc::{boxed::Box, vec};

pub use files::{GuestFile, GuestFiles};
pub use riscv_aia_driver::ImsicIdentity;

fn valid_limit(max_id: u32) -> bool {
    (63..=2047).contains(&max_id) && (max_id + 1).is_multiple_of(64)
}

const IE: u32 = 1 << 8;
const BUSY: u32 = 1 << 12;
const TARGET_MASK: u32 = 0xfffc_07ff;

#[derive(Clone, Copy, Default)]
struct Source {
    mode: u32,
    high: bool,
    enabled: bool,
    pending: bool,
    target: u32,
}

impl Source {
    fn rectified(&self) -> bool {
        self.mode >= 4 && (self.high ^ (self.mode & 1 != 0))
    }

    fn configure(&mut self, value: u32) {
        // This domain has no children. D=1 forces the entire register to zero.
        self.mode = match value & ((1 << 10) | 7) {
            mode @ (1 | 4..=7) => mode,
            _ => 0,
        };
        if self.mode == 0 {
            *self = Self {
                high: self.high,
                ..Self::default()
            };
        } else if self.mode >= 6 {
            self.pending = self.rectified();
        }
    }

    fn change(&mut self, bank: usize) {
        if self.mode == 0 {
            return;
        }
        match bank {
            0x1c00 => self.pending = self.mode < 6 || self.rectified(),
            0x1d00 => self.pending = false,
            0x1e00 => self.enabled = true,
            0x1f00 => self.enabled = false,
            _ => unreachable!(),
        }
    }
}

/// MSI destination in the guest topology. Guest index is always zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Msi {
    /// Index in the guest's IMSIC region.
    pub hart: usize,
    /// Nonzero identity supported by the target file.
    pub identity: ImsicIdentity,
}

/// Virtual APLIC state. Source zero is permanently inactive.
pub struct Aplic {
    sources: Box<[Source]>,
    harts: usize,
    max_id: u32,
    enabled: bool,
    genmsi: u32,
    candidates: [u64; 16],
}

impl Aplic {
    /// Create a disabled MSI domain. The identity limit is the capacity
    /// guaranteed for every guest file, independent of the source count.
    pub fn new(sources: usize, harts: usize, max_id: u32) -> Option<Self> {
        if !(1..=1023).contains(&sources) || !(1..=16384).contains(&harts) || !valid_limit(max_id) {
            return None;
        }
        Some(Self {
            sources: vec![Source::default(); sources + 1].into_boxed_slice(),
            harts,
            max_id,
            enabled: false,
            genmsi: 0,
            candidates: [0; 16],
        })
    }

    // Cache pending & enabled. An invalid target keeps its pending bit until
    // a later target write makes the source routable.
    fn refresh(&mut self, index: usize) {
        let source = &self.sources[index];
        let mask = 1u64 << (index % 64);
        let word = &mut self.candidates[index / 64];
        if source.pending && source.enabled {
            *word |= mask;
        } else {
            *word &= !mask;
        }
    }

    /// Drive the physical wire level. Repeating a level does not create an edge.
    pub fn set_input(&mut self, number: usize, high: bool) -> bool {
        let Some(source) = self.sources.get_mut(number).filter(|_| number != 0) else {
            return false;
        };
        let before = source.rectified();
        source.high = high;
        if !before && source.rectified() {
            source.pending = true;
        } else if source.mode >= 6 && !source.rectified() {
            source.pending = false;
        }
        self.refresh(number);
        true
    }

    /// Read a naturally aligned 32-bit register. Reserved registers read zero.
    pub fn read(&self, offset: usize) -> Option<u32> {
        if offset >= 0x4000 || offset & 3 != 0 {
            return None;
        }
        Some(match offset {
            0 => 0x8000_0004 | if self.enabled { IE } else { 0 },
            4..=0xffc => self.sources.get(offset / 4).map_or(0, |s| s.mode),
            0x1c00..=0x1f7c if offset & 0xff < 128 => {
                let start = (offset & 0xff) * 8;
                let mut word = 0;
                for (bit, s) in self.sources.iter().skip(start).take(32).enumerate() {
                    let set = match offset & 0xff00 {
                        0x1c00 => s.pending,
                        0x1d00 => s.rectified(),
                        0x1e00 => s.enabled,
                        _ => false, // CLRIE always reads as zero.
                    };
                    word |= u32::from(set) << bit;
                }
                word
            }
            0x3000 => self.genmsi,
            0x3004..=0x3ffc => self
                .sources
                .get((offset - 0x3000) / 4)
                .map_or(0, |s| s.target),
            _ => 0,
        })
    }

    /// Write a naturally aligned 32-bit register. Returns false for bad accesses.
    /// Call `deliver` before accepting another transaction.
    pub fn write(&mut self, offset: usize, value: u32) -> bool {
        if offset >= 0x4000 || offset & 3 != 0 {
            return false;
        }
        match offset {
            0 => self.enabled = value & IE != 0,
            4..=0xffc => {
                if let Some(s) = self.sources.get_mut(offset / 4) {
                    s.configure(value);
                    self.refresh(offset / 4);
                }
            }
            0x1c00..=0x1f7c if offset & 0xff < 128 => {
                let start = (offset & 0xff) * 8;
                let mut bits = value;
                while bits != 0 {
                    let index = start + bits.trailing_zeros() as usize;
                    if index >= self.sources.len() {
                        break;
                    }
                    self.sources[index].change(offset & 0xff00);
                    self.refresh(index);
                    bits &= bits - 1;
                }
            }
            0x1cdc | 0x1ddc | 0x1edc | 0x1fdc | 0x2000 | 0x2004 => {
                let number = if offset == 0x2004 {
                    value.swap_bytes()
                } else {
                    value
                };
                if let Some(s) = self.sources.get_mut(number as usize) {
                    s.change(if offset >= 0x2000 {
                        0x1c00
                    } else {
                        offset & 0xff00
                    });
                    self.refresh(number as usize);
                }
            }
            0x3000 if self.genmsi & BUSY == 0 => {
                self.genmsi = value & TARGET_MASK;
                if self.destination(value).is_some() {
                    self.genmsi |= BUSY;
                }
            }
            0x3004..=0x3ffc => {
                if let Some(s) = self.sources.get_mut((offset - 0x3000) / 4)
                    && s.mode != 0
                {
                    s.target = value & TARGET_MASK;
                }
            }
            _ => {}
        }
        true
    }

    fn destination(&self, target: u32) -> Option<Msi> {
        let hart = (target >> 18) as usize;
        let identity = ImsicIdentity::new(target & 0x7ff)?;
        (hart < self.harts && identity.get() <= self.max_id).then_some(Msi { hart, identity })
    }

    /// Commit eligible MSIs in order. A sink error means no write took place.
    /// Retry before changing state. Previously accepted messages are not replayed.
    pub fn deliver<E>(&mut self, mut send: impl FnMut(Msi) -> Result<(), E>) -> Result<(), E> {
        if self.enabled {
            for word in 0..self.candidates.len() {
                let mut bits = self.candidates[word];
                while bits != 0 {
                    let bit = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let index = word * 64 + bit;
                    if let Some(msi) = self.destination(self.sources[index].target) {
                        send(msi)?;
                        self.sources[index].pending = false;
                        self.candidates[word] &= !(1u64 << bit);
                    }
                }
            }
        }
        if self.genmsi & BUSY != 0
            && let Some(msi) = self.destination(self.genmsi)
        {
            send(msi)?;
            self.genmsi &= !BUSY;
        }
        Ok(())
    }
}
