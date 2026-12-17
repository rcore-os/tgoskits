//! Fixed per-CPU trace for AArch64 real-time measurements.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ax_sync::{Mutex, RawSpinLock};

const CAPACITY: usize = 2048;
const POST_TRIGGER_RECORDS: usize = 128;

static ENABLED: AtomicBool = AtomicBool::new(false);
static THRESHOLD: AtomicU64 = AtomicU64::new(0);
static CONTROL: Mutex<()> = Mutex::new(());
static RINGS: [RawSpinLock<Ring>; crate::CPU_CAPACITY] =
    [const { RawSpinLock::new(Ring::new()) }; crate::CPU_CAPACITY];

/// Compact event codes used by the exported trace.
#[derive(Clone, Copy, Debug)]
#[repr(u8)]
pub enum Event {
    /// Architectural timer armed, with its counter deadline.
    TimerArm,
    /// Architectural timer completed, with its counter deadline.
    TimerComplete,
    /// Acknowledged physical interrupt, with its architectural INTID.
    HostIrq,
    /// Callback entered in the deferred IRQ worker.
    ThreadedIrq,
    /// vCPU entry transaction about to load the VGIC.
    EntryBegin,
    /// vCPU entry transaction completed or failed.
    EntryEnd,
    /// Mode and reason for returning from the guest.
    VmExit,
    /// A vCPU delivery lock was acquired and released.
    VcpuLock,
    /// A shared SPI or LPI record was acquired and released.
    SharedIrqLock,
    /// The resident and selected LR counts for one refill.
    Refill,
    /// A vCPU's task entered its WFI wait.
    WfiPark,
    /// A vCPU received an external kick.
    VcpuKick,
    /// The owner running a new vCPU activation and its placement.
    VcpuPlacement,
    /// A running vCPU task is about to attempt guest entry.
    VcpuRun,
    /// A running vCPU task changed CPU since its previous entry attempt.
    VcpuMigration,
    /// A virtual UART published register work.
    UartMmio,
    /// The console worker accepted a UART output batch.
    UartBatch,
}

/// One record timestamped in architectural-counter ticks.
#[derive(Clone, Copy, Debug)]
pub struct Record {
    /// Counter value.
    pub counter: u64,
    /// Event.
    pub event: Event,
    /// First event parameter.
    pub a: u64,
    /// Second event parameter.
    pub b: u64,
    /// Elapsed counter ticks, or zero for a point event.
    pub elapsed: u64,
}

struct Ring {
    write: usize,
    overwritten: u64,
    suppressed: u64,
    post_trigger: Option<usize>,
    records: [Record; CAPACITY],
}

impl Ring {
    const fn new() -> Self {
        Self {
            write: 0,
            overwritten: 0,
            suppressed: 0,
            post_trigger: None,
            records: [Record {
                counter: 0,
                event: Event::EntryBegin,
                a: 0,
                b: 0,
                elapsed: 0,
            }; CAPACITY],
        }
    }

    fn push(&mut self, record: Record, trigger: bool) {
        if let Some(remaining) = &mut self.post_trigger {
            if *remaining == 0 {
                self.suppressed = self.suppressed.saturating_add(1);
                return;
            }
            *remaining -= 1;
        } else if trigger {
            self.post_trigger = Some(POST_TRIGGER_RECORDS);
        }
        if self.write >= CAPACITY {
            self.overwritten = self.overwritten.saturating_add(1);
        }
        self.records[self.write % CAPACITY] = record;
        self.write = self.write.saturating_add(1);
    }

    fn clear(&mut self) {
        self.write = 0;
        self.overwritten = 0;
        self.suppressed = 0;
        self.post_trigger = None;
    }
}

/// Returns the architected physical counter.
#[inline]
pub fn counter() -> u64 {
    let ticks: u64;
    // SAFETY: the AArch64 runtime reads CNT PCT at kernel privilege. The
    // instruction does not access memory or modify architectural state.
    unsafe {
        core::arch::asm!("mrs {ticks}, cntpct_el0", ticks = out(reg) ticks, options(nostack, nomem, preserves_flags))
    };
    ticks
}

/// The counter frequency in Hz, stored once with each capture.
pub fn frequency() -> u64 {
    let hz: u64;
    // SAFETY: CNTFRQ_EL0 is a readable architectural system register at the
    // kernel privilege levels supported by this runtime.
    unsafe {
        core::arch::asm!("mrs {hz}, cntfrq_el0", hz = out(reg) hz, options(nostack, nomem, preserves_flags))
    };
    hz
}

/// Emits an event. Neither this path nor the trigger allocates or logs.
#[inline]
pub fn record(event: Event, a: u64, b: u64) {
    record_span(event, a, b, 0);
}

/// Emits an event and freezes its CPU's ring after a bounded post-trigger span.
pub fn record_span(event: Event, a: u64, b: u64, elapsed: u64) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let _guard = crate::task::sync::PreemptIrqSaveGuard::new();
    let cpu = ax_hal::percpu::this_cpu_id();
    let Some(ring) = RINGS.get(cpu) else {
        return;
    };
    let mut ring = ring.lock_irqsave();
    if ENABLED.load(Ordering::Acquire) {
        let threshold = THRESHOLD.load(Ordering::Relaxed);
        ring.push(
            Record {
                counter: counter(),
                event,
                a,
                b,
                elapsed,
            },
            threshold != 0 && elapsed >= threshold,
        );
    }
}

/// Starts a new capture. A zero threshold leaves every ring circular.
pub fn start(threshold_ticks: u64) {
    let _guard = CONTROL.lock();
    ENABLED.store(false, Ordering::Release);
    for ring in &RINGS {
        ring.lock_irqsave().clear();
    }
    THRESHOLD.store(threshold_ticks, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Release);
}

/// Data exported for one CPU after tracing has stopped.
pub struct CpuCapture {
    /// Logical CPU.
    pub cpu: usize,
    /// Events discarded from the rolling pre-trigger window.
    pub overwritten: u64,
    /// Events suppressed after the trigger and its trailing window.
    pub suppressed: u64,
    /// Retained records, oldest first.
    pub records: Vec<Record>,
}

/// Stops publishing and then copies the rings. The capture can be formatted
/// or written out after dropping every per-CPU guard.
pub fn stop() -> Vec<CpuCapture> {
    let _guard = CONTROL.lock();
    ENABLED.store(false, Ordering::Release);
    (0..ax_hal::cpu_num().min(RINGS.len()))
        .map(|cpu| {
            let mut records = Vec::with_capacity(CAPACITY);
            let ring = RINGS[cpu].lock_irqsave();
            let count = ring.write.min(CAPACITY);
            let first = ring.write.saturating_sub(count);
            for index in first..ring.write {
                records.push(ring.records[index % CAPACITY]);
            }
            CpuCapture {
                cpu,
                overwritten: ring.overwritten,
                suppressed: ring.suppressed,
                records,
            }
        })
        .collect()
}
