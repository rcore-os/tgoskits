//! Resident synthetic workload shared by the ArceOS and Linux targets.
//!
//! The same source builds as an ArceOS application through ax-std and as a
//! static Linux init binary through `rustc --target aarch64-unknown-linux-musl`.
//! It keeps a fixed working set resident, processes sequence-numbered requests
//! from stdin and writes checksummed responses to stdout for the host harness.

use std::{
    hint::black_box,
    io::{Read, Write},
};

#[cfg(feature = "arceos")]
use ax_std as _;

const PROTOCOL_VERSION: u32 = 1;
const WORK_BYTES: usize = 2 * 1024 * 1024;
const PASSES: u64 = 1;
const MAX_LINE_LEN: usize = 64;

/// Deterministic byte pattern for one request sequence number and byte index.
fn pattern_byte(seq: u64, index: usize) -> u8 {
    let mixed = (index as u8).wrapping_mul(31).wrapping_add(seq as u8);
    mixed ^ ((seq >> 8) as u8)
}

struct Workload {
    buffer: Vec<u8>,
}

impl Workload {
    fn new(work_bytes: usize) -> Self {
        let mut buffer = vec![0u8; work_bytes];
        for (index, byte) in buffer.iter_mut().enumerate() {
            *byte = (index as u8).wrapping_mul(31);
        }
        Self { buffer }
    }

    /// Run one batch over the whole working set and return both byte sums.
    fn run_batch(&mut self, seq: u64) -> (u64, u64) {
        let mut total = 0u64;
        let mut total_flipped = 0u64;
        let buffer = black_box(self.buffer.as_mut_slice());
        for _ in 0..PASSES {
            for (index, byte) in buffer.iter_mut().enumerate() {
                *byte = pattern_byte(seq, index);
            }
            let filled = black_box(&*buffer);
            let sum = weighted_sum(filled);
            for byte in buffer.iter_mut() {
                *byte ^= 0xA5;
            }
            let flipped = black_box(&*buffer);
            let sum_flipped = weighted_sum(flipped);
            total = total.wrapping_add(sum);
            total_flipped = total_flipped.wrapping_add(sum_flipped);
        }
        (total, total_flipped)
    }
}

/// Position-weighted byte sum so adjacent request sequences differ.
fn weighted_sum(bytes: &[u8]) -> u64 {
    let mut sum = 0u64;
    for (index, &byte) in bytes.iter().enumerate() {
        let weight = (index % 256) as u64 + 1;
        sum = sum.wrapping_add((byte as u64).wrapping_mul(weight));
    }
    sum
}

fn parse_ascii_u64(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0u64;
    for &byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add((byte - b'0') as u64)?;
    }
    Some(value)
}

struct CommandReader {
    input: std::io::Stdin,
    buffer: [u8; MAX_LINE_LEN],
    len: usize,
}

struct Line {
    bytes: [u8; MAX_LINE_LEN],
    len: usize,
}

enum ReadOutcome {
    Line(Line),
    Eof,
    Error(std::io::Error),
}

impl Line {
    fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl CommandReader {
    fn new() -> Self {
        Self {
            input: std::io::stdin(),
            buffer: [0u8; MAX_LINE_LEN],
            len: 0,
        }
    }

    /// Wait for one newline-terminated command line.
    fn next_line(&mut self) -> ReadOutcome {
        loop {
            let mut byte = [0u8; 1];
            match self.input.read(&mut byte) {
                Ok(0) => return ReadOutcome::Eof,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return ReadOutcome::Error(error),
            }
            match byte[0] {
                b'\n' => {
                    let mut bytes = [0u8; MAX_LINE_LEN];
                    bytes[..self.len].copy_from_slice(&self.buffer[..self.len]);
                    let len = self.len;
                    self.len = 0;
                    return ReadOutcome::Line(Line { bytes, len });
                }
                b'\r' => {}
                value if self.len < MAX_LINE_LEN => {
                    self.buffer[self.len] = value;
                    self.len += 1;
                }
                _ => {}
            }
        }
    }
}

fn write_line(output: &mut impl Write, args: std::fmt::Arguments<'_>) {
    let _ = output.write_fmt(args);
    let _ = output.flush();
}

/// Keep the guest resident until the host terminates QEMU without busy-waiting.
fn wait_for_host_cleanup() -> ! {
    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

fn main() {
    let mut workload = Workload::new(WORK_BYTES);
    let mut reader = CommandReader::new();
    let mut output = std::io::stdout();
    write_line(
        &mut output,
        format_args!(
            "RMEM READY {} {} {}\n",
            PROTOCOL_VERSION, WORK_BYTES, PASSES
        ),
    );

    let mut completed = 0u64;
    let request_prefix: &[u8] = b"REQ ";
    let quit_command: &[u8] = b"QUIT";
    loop {
        let line = match reader.next_line() {
            ReadOutcome::Line(line) => line,
            ReadOutcome::Eof => {
                write_line(&mut output, format_args!("RMEM INPUT_EOF\n"));
                wait_for_host_cleanup();
            }
            ReadOutcome::Error(error) => {
                write_line(&mut output, format_args!("RMEM INPUT_ERROR {}\n", error));
                wait_for_host_cleanup();
            }
        };
        let command = line.as_slice();
        if command == quit_command {
            write_line(&mut output, format_args!("RMEM BYE {}\n", completed));
            wait_for_host_cleanup();
        }
        if let Some(rest) = command.strip_prefix(request_prefix)
            && let Some(seq) = parse_ascii_u64(rest)
        {
            let (sum, sum_flipped) = workload.run_batch(seq);
            completed = completed.wrapping_add(1);
            write_line(
                &mut output,
                format_args!("RMEM ACK {} {} {}\n", seq, sum, sum_flipped),
            );
        }
    }
}

#[cfg(feature = "arceos")]
axplat_dyn::default_platform!(Machine);

#[cfg(feature = "arceos")]
#[axplat_dyn::primary_cpu]
fn start_primary(boot: arceos::platform::boot::PrimaryBoot) -> ! {
    arceos::Kernel::<Machine>::new(boot).run_rust_main()
}

#[cfg(feature = "arceos")]
#[axplat_dyn::secondary_cpu]
fn start_secondary(boot: arceos::platform::boot::SecondaryBoot) -> ! {
    arceos::Kernel::<Machine>::start_secondary(boot)
}
