//! Kernel symbol lookup and the /proc/kallsyms view.

use alloc::{string::String, vec::Vec};
use core::fmt::Write;

use ax_lazyinit::LazyInit;

/// Kernel symbol provider backed by the validated AXBT map copied from
/// initramfs.  Keeping this adapter here preserves Linux-facing kallsyms,
/// kprobe and kmod APIs without embedding a second ELF-derived table.
pub struct KernelSymbols {
    by_name: Vec<KernelEntry>,
    by_address: Vec<usize>,
}

struct KernelEntry {
    address: u64,
    name: String,
    kind: char,
}

impl KernelSymbols {
    pub fn lookup_name(&self, name: &str) -> Option<u64> {
        self.by_name
            .binary_search_by(|entry| entry.name.as_str().cmp(name))
            .ok()
            .map(|index| self.by_name[index].address)
    }

    pub fn dump_all_symbols(&self) -> String {
        let mut output = String::new();
        for &index in &self.by_address {
            let entry = &self.by_name[index];
            let _ = writeln!(
                output,
                "{:016x} {} {}",
                entry.address, entry.kind, entry.name
            );
        }
        output
    }
}

pub static KALLSYMS: LazyInit<KernelSymbols> = LazyInit::new();
pub(super) fn read_kallsyms() -> KernelSymbols {
    let mut entries = Vec::new();
    if let Some(map) = axbacktrace::kernel_symbol_map() {
        info!("Read target AXKS map, symbols={}", map.len());
        for index in 0..map.len() {
            if let Some(symbol) = map.symbol_at(index) {
                entries.push(KernelEntry {
                    address: symbol.address as u64,
                    name: symbol.name.into(),
                    kind: symbol.kind.as_char(),
                });
            }
        }
    } else if let Some(map) = axbacktrace::symbol_map() {
        // Keep a useful text-only fallback for older bundles.  New bundles
        // carry AXKS so data/BSS/rodata symbols retain their Linux type.
        warn!("Target AXKS map is not installed; /proc/kallsyms is text-only");
        info!(
            "Read target AXBT map as kallsyms fallback, functions={}",
            map.len()
        );
        for index in 0..map.len() {
            if let Some((start, _, symbol)) = map.symbol_at(index) {
                entries.push(KernelEntry {
                    address: start as u64,
                    name: symbol.name.into(),
                    kind: 'T',
                });
            }
        }
    } else {
        warn!("Target AXBT/AXKS map is not installed; /proc/kallsyms is empty");
    }
    entries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    let mut by_address = (0..entries.len()).collect::<Vec<_>>();
    by_address.sort_unstable_by_key(|&index| entries[index].address);
    KernelSymbols {
        by_name: entries,
        by_address,
    }
}
