//! Instruction visibility for user mappings on the dual-hart ESP32-S31.
//!
//! The SBI cache engine writes back the shared data cache but invalidates
//! only the calling hart's I-cache. Track pending work by physical PSRAM
//! page so that repeated publications coalesce without a lossy queue.

use core::sync::atomic::{AtomicBool, Ordering};

use ax_sync::RawSpinLock;

const RAM_BASE: usize = 0x5000_0000;
const RAM_SIZE: usize = 16 * 1024 * 1024;
const PAGE: usize = 4096;
const BITS: usize = usize::BITS as usize;
const WORDS: usize = RAM_SIZE / PAGE / BITS;
const HARTS: usize = 2;

static PENDING: RawSpinLock<[[usize; WORDS]; HARTS]> = RawSpinLock::new([[0; WORDS]; HARTS]);
static DIRTY: [AtomicBool; HARTS] = [const { AtomicBool::new(false) }; HARTS];

fn sync_page(page: usize) {
    let error: isize;
    // SAFETY: the caller holds PENDING with IRQs off, serializing the
    // firmware engine. This operation only cleans data and invalidates
    // instructions for an aligned PSRAM page. It never discards dirty data.
    unsafe {
        core::arch::asm!(
            "ecall",
            in("a7") 0x0900_0612usize,
            in("a6") 4usize,
            inlateout("a0") RAM_BASE + page * PAGE => error,
            inlateout("a1") PAGE => _,
            options(nostack),
        );
    }
    assert_eq!(error, 0, "ESP32-S31 SBI instruction cache sync failed");
}

/// Publish a fully populated, page-aligned range before granting execute access.
pub fn publish(paddr: usize, size: usize) {
    assert!(paddr >= RAM_BASE && paddr < RAM_BASE + RAM_SIZE);
    assert!(size <= RAM_BASE + RAM_SIZE - paddr);
    assert_eq!((paddr | size) & (PAGE - 1), 0);
    let start = (paddr - RAM_BASE) / PAGE;
    for page in start..start + size / PAGE {
        let mut pending = PENDING.lock_irqsave();
        let cpu = crate::cpu::current_cpu_idx().expect("publishing CPU must be bound");
        sync_page(page);
        let peer = cpu ^ 1;
        pending[peer][page / BITS] |= 1 << (page % BITS);
        DIRTY[peer].store(true, Ordering::Release);
    }
}

/// Consume remote publications after the last scheduling point before user entry.
pub fn drain() {
    debug_assert!(!ax_cpu::interrupt::irqs_enabled());
    let cpu = crate::cpu::current_cpu_idx().expect("returning CPU must be bound");
    if !DIRTY[cpu].load(Ordering::Acquire) {
        return;
    }
    // Snapshot the bitmap under the publisher lock. New publications set
    // DIRTY again. Release the engine between pages so the peer can progress.
    let pages = {
        let mut pending = PENDING.lock_irqsave();
        DIRTY[cpu].store(false, Ordering::Relaxed);
        core::mem::replace(&mut pending[cpu], [0; WORDS])
    };
    for (index, mut word) in pages.into_iter().enumerate() {
        while word != 0 {
            let _engine = PENDING.lock_irqsave();
            sync_page(index * BITS + word.trailing_zeros() as usize);
            word &= word - 1;
        }
    }
}
