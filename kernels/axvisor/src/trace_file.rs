//! Export a stopped allocator trace in MT 6 format.

use std::{
    fs::File,
    io::{BufWriter, Write as _},
};

use ax_alloc::memory_trace;

const FNV_OFFSET: u32 = 0x811c_9dc5;
const FNV_PRIME: u32 = 0x0100_0193;

pub(crate) fn emit_trace(
    trace: &memory_trace::Trace,
    run_id: u64,
    path: &str,
) -> anyhow::Result<u32> {
    let mut file = BufWriter::with_capacity(64 * 1024, File::create_new(path)?);
    writeln!(file, "MT B 6 {run_id:x}")?;
    let mut checksum = 0u32;
    for (index, event) in trace.events.iter().enumerate() {
        let seq = index as u64;
        let code = event.code;
        let address = event.address as u64;
        let size = event.size as u64;
        checksum = checksum.wrapping_add(checksum_event(FNV_OFFSET, seq, code, address, size));
        writeln!(file, "MT E 6 {seq:x} {code:x} {address:x} {size:x}")?;
    }
    writeln!(
        file,
        "MT Z 6 {:x} {:x} {checksum:x}",
        trace.events.len(),
        trace.lost
    )?;
    file.flush()?;
    Ok(checksum)
}

fn checksum_event(mut hash: u32, sequence: u64, code: u8, address: u64, size: u64) -> u32 {
    for value in [sequence, u64::from(code), address, size] {
        for byte in value.to_le_bytes() {
            hash ^= u32::from(byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    }
    hash
}

#[cfg(all(axtest, feature = "axtest"))]
#[axtest::axtest]
fn trace_records_allocator_events_and_exports_a_consistent_file() {
    use std::{alloc::Layout, fs};

    use axtest::{ax_assert, ax_assert_eq};

    ax_assert!(memory_trace::stop().is_none());
    let alloc = ax_alloc::global_allocator();
    let layout = Layout::new::<[u8; 123]>();
    memory_trace::start().unwrap();
    let ptr = alloc.alloc(layout).unwrap();
    let duplicate = memory_trace::start();
    alloc.dealloc(ptr, layout);
    let trace = memory_trace::stop().unwrap();
    ax_assert!(duplicate.is_err());
    ax_assert_eq!(trace.lost, 0);
    let ours =
        |e: &memory_trace::Event| e.address == ptr.as_ptr().addr() && e.size == layout.size();
    let codes: Vec<_> = trace
        .events
        .iter()
        .filter(|e| ours(e))
        .map(|e| e.code)
        .collect();
    ax_assert_eq!(codes, [0, 1]);

    memory_trace::start().unwrap();
    let next = memory_trace::stop().unwrap();
    // Other kernel tasks may allocate in either window. Only this pair is ours.
    ax_assert!(!next.events.iter().any(ours));
    ax_assert_eq!(next.lost, 0);

    let id = ax_time::monotonic_time_nanos();
    let path = format!("/tmp/mt-{id:x}.log");
    let saved = emit_trace(&trace, id, &path).unwrap();
    let data = fs::read_to_string(&path);
    fs::remove_file(&path).unwrap();
    let data = data.unwrap();
    let mut lines = data.lines();
    ax_assert_eq!(lines.next().unwrap(), format!("MT B 6 {id:x}"));
    // Compare every record and recompute the checksum independently of the writer.
    let mut sum = 0u32;
    for (i, event) in trace.events.iter().enumerate() {
        let values = [
            i as u64,
            u64::from(event.code),
            event.address as u64,
            event.size as u64,
        ];
        let [seq, code, address, size] = values;
        ax_assert_eq!(
            lines.next().unwrap(),
            format!("MT E 6 {seq:x} {code:x} {address:x} {size:x}")
        );
        let hash = values
            .into_iter()
            .flat_map(u64::to_le_bytes)
            .fold(2166136261u32, |h, b| {
                (h ^ u32::from(b)).wrapping_mul(16777619)
            });
        sum = sum.wrapping_add(hash);
    }
    ax_assert_eq!(sum, saved);
    ax_assert_eq!(
        lines.next().unwrap(),
        format!("MT Z 6 {:x} 0 {sum:x}", trace.events.len())
    );
    ax_assert!(lines.next().is_none());
}
