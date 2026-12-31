// Copyright 2025 The Axvisor Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Shell entry points for bounded allocator tracing.

use std::{
    collections::BTreeSet,
    fs::File,
    io::{BufWriter, Write as _},
};

use ax_alloc::memory_trace;

use super::CommandHistory;

const FNV_OFFSET: u32 = 0x811c_9dc5;
const FNV_PRIME: u32 = 0x0100_0193;

pub(super) fn handle(tokens: Vec<String>, history: Option<&CommandHistory>) {
    let result = match tokens.as_slice() {
        [_, op] if op == "start" => {
            drop(tokens);
            start()
        }
        [_, op] if op == "stop" => {
            drop(tokens);
            stop(history)
        }
        _ => return println!("Usage: memory-trace start|stop"),
    };
    if let Err(error) = result {
        println!("MEMORY_TRACE_ERROR {error:#}");
    }
}

fn start() -> anyhow::Result<()> {
    sync_trace_fs(".")?;
    memory_trace::start().map_err(anyhow::Error::msg)?;
    println!("Memory tracing started.");
    Ok(())
}

fn stop(history: Option<&CommandHistory>) -> anyhow::Result<()> {
    let mut trace =
        memory_trace::stop().ok_or_else(|| anyhow::anyhow!("memory trace not active"))?;
    // Only mark the final allocation at an address still owned by history.
    // Keep all events (including earlier uses of that address) in the checksum.
    if let Some(history) = history {
        let mut owners: BTreeSet<_> = history.allocations().collect();
        for event in trace.events.iter_mut().rev() {
            if owners.remove(&event.address) && event.code == 0 {
                event.code |= 0x80;
            }
        }
    }
    let run_id = ax_time::monotonic_time_nanos();
    let path = format!("mt-{run_id:x}.log");
    println!(
        "Memory tracing stopped. events={} lost={}",
        trace.events.len(),
        trace.lost
    );
    let checksum = emit_trace(&trace, run_id, &path)?;
    sync_trace_fs(&path)?;
    println!("Saved {path}");
    println!("MEMORY_TRACE_SAVED id={run_id:x} checksum={checksum:x}");
    Ok(())
}

fn sync_trace_fs(path: &str) -> anyhow::Result<()> {
    // libc fsync does not flush this backend.
    let location = ax_fs_ng::current_fs_context().lock().resolve(path)?;
    ax_fs_ng::file::sync_filesystem_cached_files(location.mountpoint().filesystem_id())?;
    location.filesystem().flush()?;
    Ok(())
}

fn emit_trace(trace: &memory_trace::Trace, run_id: u64, path: &str) -> anyhow::Result<u32> {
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
