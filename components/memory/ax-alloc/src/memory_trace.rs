//! Bounded, opt-in allocator tracing for one workload.
//! Reserve storage before opening the window. Hooks only append to that
//! storage under an IRQ-safe lock. No allocation, formatting or I/O in hooks.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use ax_sync::RawSpinLock;

use crate::UsageKind;

const CAPACITY: usize = 1_048_576;

// Odd epochs record events. Comparing again under the lock prevents a delayed
// writer from publishing into the next window.
static EPOCH: AtomicU64 = AtomicU64::new(0);
static BUFFER: RawSpinLock<Trace> = RawSpinLock::new(Trace {
    events: Vec::new(),
    lost: 0,
});

/// Allocation source, encoded in bits 1 and 2 of the MT event code.
#[repr(u8)]
#[derive(Clone, Copy)]
pub(crate) enum TracePath {
    Heap,
    /// Ordinary page allocations and all page releases, including DMA32.
    Pages,
    /// Allocation constrained to the 32-bit physical address window.
    Dma32Pages,
}

/// A single event, in publication order.
pub struct Event {
    /// Bit 0 means free, bits 1..2 identify the path, upper bits the usage.
    pub code: u8,
    /// Address returned by the allocator.
    pub address: usize,
    /// Requested heap bytes or the actual size of a page block.
    pub size: usize,
}

/// Owned by the caller after tracing stops.
#[derive(Default)]
pub struct Trace {
    /// Ordered events, with the vector index as their sequence number.
    pub events: Vec<Event>,
    /// Events dropped when the preallocated buffer was full.
    pub lost: usize,
}

/// Start a global trace. A second start leaves the active trace intact.
pub fn start() -> Result<(), &'static str> {
    if EPOCH.load(Ordering::Acquire) & 1 != 0 {
        return Err("memory trace already active");
    }
    let mut trace = Trace::default();
    trace
        .events
        .try_reserve_exact(CAPACITY)
        .map_err(|_| "cannot reserve trace buffer")?;
    {
        let mut buffer = BUFFER.lock_irqsave();
        if EPOCH.load(Ordering::Relaxed) & 1 != 0 {
            return Err("memory trace already active");
        }
        *buffer = trace;
        EPOCH.fetch_add(1, Ordering::Release);
    }
    Ok(())
}

/// Close the active window and return its buffer to exactly one caller.
pub fn stop() -> Option<Trace> {
    let mut buffer = BUFFER.lock_irqsave();
    if EPOCH.load(Ordering::Relaxed) & 1 == 0 {
        return None;
    }
    EPOCH.fetch_add(1, Ordering::Release);
    Some(core::mem::take(&mut *buffer))
}

fn record(free: bool, path: TracePath, usage: UsageKind, address: usize, size: usize) {
    let epoch = EPOCH.load(Ordering::Acquire);
    if epoch & 1 == 0 {
        return;
    }
    let mut buffer = BUFFER.lock_irqsave();
    if EPOCH.load(Ordering::Relaxed) != epoch {
        return;
    }
    append(&mut buffer, free, path, usage, address, size);
}

fn append(
    buffer: &mut Trace,
    free: bool,
    path: TracePath,
    usage: UsageKind,
    address: usize,
    size: usize,
) {
    if buffer.events.len() == CAPACITY {
        buffer.lost += 1;
        return;
    }
    // MT 6 uses 6 for global pages, including non-cacheable pool backing.
    // Keep the wire format independent of the new Global discriminant.
    let usage = match usage {
        UsageKind::NonCacheable | UsageKind::Global => 6,
        other => other as u8,
    };
    buffer.events.push(Event {
        code: u8::from(free) | ((path as u8) << 1) | (usage << 3),
        address,
        size,
    });
}

pub(crate) fn record_alloc(path: TracePath, usage: UsageKind, address: usize, size: usize) {
    record(false, path, usage, address, size);
}

pub(crate) fn record_dealloc(path: TracePath, usage: UsageKind, address: usize, size: usize) {
    record(true, path, usage, address, size);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mt6_encodes_the_allocation_source_and_release_path() {
        use TracePath::*;
        use UsageKind::*;
        let mut trace = Trace::default();
        for (free, path, usage, code) in [
            (false, Heap, RustHeap, 0),
            (true, Heap, RustHeap, 1),
            (false, Pages, PageTable, 26),
            (false, Dma32Pages, Dma, 44),
            (true, Pages, Dma, 43),
            (false, Pages, NonCacheable, 50),
            (true, Pages, Global, 51),
        ] {
            append(&mut trace, free, path, usage, 0x1000, 4096);
            assert_eq!(trace.events.last().unwrap().code, code);
        }
    }

    #[test]
    fn full_buffer_keeps_the_first_events_and_counts_every_loss() {
        let mut trace = Trace::default();
        trace.events.reserve_exact(CAPACITY);
        for i in 0..CAPACITY + 2 {
            append(
                &mut trace,
                false,
                TracePath::Heap,
                UsageKind::RustHeap,
                i,
                1,
            );
        }
        assert_eq!(trace.events.len(), CAPACITY);
        assert_eq!(trace.events[0].address, 0);
        assert_eq!(trace.events[CAPACITY - 1].address, CAPACITY - 1);
        assert_eq!(trace.lost, 2);
    }
}
