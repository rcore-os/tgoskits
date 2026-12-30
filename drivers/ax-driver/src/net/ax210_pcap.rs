//! Boot-scoped, bounded PCAP for verified AX210 receive frames.

use alloc::{collections::TryReserveError, vec::Vec};
use core::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use ax_lazyinit::OnceLock;
use ax_sync::RawSpinLock;

type FrameObserver = fn(&[u8], &[u8], u8, Option<i8>);
type Monitor = fn(&[u8], &[u8]);

const CAPACITY: usize = 128 * 1024;
const SNAPLEN: u32 = 4096;
const LINKTYPE_IEEE802_11: u32 = 105;
const LINKTYPE_IEEE802_11_RADIOTAP: u32 = 127;
const RADIO_MAX: usize = 13;

const FILE_HEADER: usize = 24;

/// One preallocated capture shared by all open snapshots.
pub struct Capture {
    clock: fn() -> Duration,
    radiotap: bool,
    state: RawSpinLock<Storage>,
    // Contention is counted without taking the lock or publishing any data.
    busy: AtomicUsize,
}

struct Storage {
    bytes: Vec<u8>,
    readers: usize,
    paused: bool,
    records: usize,
    full: usize,
    oversized: usize,
}

/// Committed storage and lifetime drop counters for the current boot.
pub struct Status {
    /// Whether appending has been paused by the owner.
    pub paused: bool,
    /// Bytes including the PCAP file header.
    pub bytes: usize,
    /// Number of complete records currently stored.
    pub records: usize,
    /// Live file descriptions retaining a prefix.
    pub readers: usize,
    /// Frames skipped due to insufficient remaining capacity.
    pub full: usize,
    /// Frames exceeding the maximum raw length.
    pub oversized: usize,
    /// Frames skipped because another operation held the lock.
    pub busy: usize,
}

/// An immutable record prefix. Dropping the last reader permits clearing.
pub struct Snapshot<'a> {
    capture: &'a Capture,
    limit: usize,
}

static MONITOR: OnceLock<Monitor> = OnceLock::new();

/// Install the boot-time receive-only link sink independently of PCAP storage.
pub fn install_monitor(sink: Monitor) {
    MONITOR.call_once(|| sink);
}

/// Access storage only when explicitly enabled at boot.
pub fn current() -> Option<&'static Capture> {
    CAPTURE.get()
}

static CAPTURE: OnceLock<Capture> = OnceLock::new();

/// Reserve all storage before RX starts. The clock must be nonblocking.
pub fn enable(clock: fn() -> Duration, radiotap: bool) -> Result<(), TryReserveError> {
    CAPTURE
        .get_or_try_init(|| Capture::new(clock, radiotap))
        .map(|_| ())
}

impl Capture {
    fn new(clock: fn() -> Duration, radiotap: bool) -> Result<Self, TryReserveError> {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(CAPACITY)?;
        bytes.extend_from_slice(&0xa1b2c3d4u32.to_le_bytes());
        bytes.extend_from_slice(&[2, 0, 4, 0]);
        bytes.extend_from_slice(&[0; 8]);
        let (limit, link) = if radiotap {
            (SNAPLEN + RADIO_MAX as u32, LINKTYPE_IEEE802_11_RADIOTAP)
        } else {
            (SNAPLEN, LINKTYPE_IEEE802_11)
        };
        bytes.extend_from_slice(&limit.to_le_bytes());
        bytes.extend_from_slice(&link.to_le_bytes());
        Ok(Capture {
            clock,
            radiotap,
            state: RawSpinLock::new_initialized(Storage {
                bytes,
                readers: 0,
                paused: false,
                records: 0,
                full: 0,
                oversized: 0,
            }),
            busy: AtomicUsize::new(0),
        })
    }

    /// Pin the last complete record until this file description is dropped.
    pub fn snapshot(&self) -> Snapshot<'_> {
        let mut state = self.state.lock();
        state.readers += 1;
        Snapshot {
            capture: self,
            limit: state.bytes.len(),
        }
    }

    /// Stop appending after any in-progress write, or resume without clearing.
    pub fn set_paused(&self, paused: bool) {
        self.state.lock().paused = paused;
    }

    /// Clear only while paused with no outstanding snapshots. Drop counters
    /// remain cumulative across clears.
    pub fn try_clear(&self) -> bool {
        let mut state = self.state.lock();
        if !state.paused || state.readers != 0 {
            return false;
        }
        state.bytes[FILE_HEADER..].fill(0);
        state.bytes.truncate(FILE_HEADER);
        state.records = 0;
        true
    }

    /// Sample storage under the writer lock and contention independently.
    pub fn status(&self) -> Status {
        let state = self.state.lock();
        Status {
            paused: state.paused,
            bytes: state.bytes.len(),
            readers: state.readers,
            records: state.records,
            full: state.full,
            oversized: state.oversized,
            busy: self.busy.load(Ordering::Relaxed),
        }
    }
}

/// Return the RX callback only when explicitly enabled.
pub fn observer() -> Option<FrameObserver> {
    (current().is_some() || MONITOR.get().is_some()).then_some(record)
}

// Radiotap v0, only fields reported by the current Gen3 RX descriptor.
// Channel is naturally aligned at byte 8. Never infer an unreported PHY rate.
fn radio_header(buf: &mut [u8; RADIO_MAX], channel: u8, dbm: Option<i8>) -> &[u8] {
    let mut len = 8;
    if let Some(frequency) = super::ax210_frequency_mhz(channel) {
        let flags = if frequency < 3000 {
            0x0080u16
        } else {
            0x0100u16
        };
        buf[4] |= 1 << 3;
        buf[8..10].copy_from_slice(&frequency.to_le_bytes());
        buf[10..12].copy_from_slice(&flags.to_le_bytes());
        len += 4;
    }
    if let Some(signal) = dbm {
        buf[4] |= 1 << 5;
        buf[len] = signal as u8;
        len += 1;
    }
    buf[2] = len as u8;
    &buf[..len]
}

fn record(first: &[u8], second: &[u8], channel: u8, dbm: Option<i8>) {
    if let Some(sink) = MONITOR.get() {
        sink(first, second);
    }
    if let Some(capture) = current() {
        capture.append(first, second, channel, dbm);
    }
}

impl Capture {
    fn append(&self, first: &[u8], second: &[u8], channel: u8, dbm: Option<i8>) {
        let now = (self.clock)();
        let Some(mut state) = self.state.try_lock() else {
            self.busy.fetch_add(1, Ordering::Relaxed);
            return;
        };
        if state.paused {
            return;
        }
        let len = first.len().saturating_add(second.len());
        if len > SNAPLEN as usize {
            state.oversized = state.oversized.saturating_add(1);
            return;
        }
        let mut header = [0; RADIO_MAX];
        let radio = if self.radiotap {
            radio_header(&mut header, channel, dbm)
        } else {
            &[]
        };
        let len = len + radio.len();
        if CAPACITY - state.bytes.len() < 16 + len {
            state.full = state.full.saturating_add(1);
            return;
        }
        state.records += 1;
        let bytes = &mut state.bytes;
        for field in [
            now.as_secs() as u32,
            now.subsec_micros(),
            len as u32,
            len as u32,
        ] {
            bytes.extend_from_slice(&field.to_le_bytes());
        }
        bytes.extend_from_slice(radio);
        bytes.extend_from_slice(first);
        bytes.extend_from_slice(second);
    }
}

impl Snapshot<'_> {
    /// Read a portion of the original prefix, even after subsequent appends.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> usize {
        let Ok(start) = usize::try_from(offset) else {
            return 0;
        };
        let count = self.limit.saturating_sub(start).min(buf.len());
        if count != 0 {
            let state = self.capture.state.lock();
            buf[..count].copy_from_slice(&state.bytes[start..start + count]);
        }
        count
    }
}

impl Drop for Snapshot<'_> {
    fn drop(&mut self) {
        self.capture.state.lock().readers -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_survive_append_and_exclude_clear_until_last_close() {
        let capture = Capture::new(|| Duration::from_secs(2), true).unwrap();
        capture.append(&[1], &[2], 36, Some(-40));
        let first = capture.snapshot();
        capture.append(&[3], &[], 1, None);
        let second = capture.snapshot();
        let mut bytes = [0; 100];
        assert_eq!(first.read_at(0, &mut bytes), FILE_HEADER + 16 + 13 + 2);
        assert_eq!(&bytes[53..55], &[1, 2]);
        assert_eq!(first.read_at(55, &mut bytes), 0);
        assert_eq!(second.read_at(55, &mut bytes), 16 + 12 + 1);
        assert_eq!(capture.status().readers, 2);
        capture.set_paused(true);
        capture.append(&[4], &[], 1, None);
        assert_eq!(capture.status().records, 2);
        drop(second);
        assert!(!capture.try_clear());
        drop(first);
        assert!(capture.try_clear());
        assert_eq!(capture.status().bytes, FILE_HEADER);
        assert!(capture.status().paused);
        capture.set_paused(false);
        capture.append(&[5], &[], 165, None);
        assert!(!capture.try_clear());
        let latest = capture.snapshot();
        assert_eq!(latest.read_at(0, &mut bytes), FILE_HEADER + 16 + 12 + 1);
        assert_eq!(&bytes[48..50], &5825u16.to_le_bytes());
        assert_eq!(&bytes[50..52], &0x0100u16.to_le_bytes());
        assert_eq!(bytes[52], 5);
        assert_eq!(bytes[20], LINKTYPE_IEEE802_11_RADIOTAP as u8);
    }

    #[test]
    fn rejected_records_leave_the_last_complete_boundary_readable() {
        let capture = Capture::new(|| Duration::ZERO, false).unwrap();
        let frame = [0x42; SNAPLEN as usize];
        capture.append(&frame, &[1], 6, None);
        let guard = capture.state.lock();
        capture.append(&frame, &[], 6, None);
        drop(guard);
        let fits = (CAPACITY - FILE_HEADER) / (frame.len() + 16);
        for _ in 0..=fits {
            capture.append(&frame, &[], 6, None);
        }
        let status = capture.status();
        assert_eq!((status.oversized, status.busy, status.full), (1, 1, 1));
        assert_eq!(status.records, fits);
        assert_eq!(status.bytes, FILE_HEADER + fits * (frame.len() + 16));
        let mut tail = [0; 2];
        assert_eq!(
            capture
                .snapshot()
                .read_at(status.bytes as u64 - 1, &mut tail),
            1
        );
        assert_eq!(tail, [0x42, 0]);
    }
}
