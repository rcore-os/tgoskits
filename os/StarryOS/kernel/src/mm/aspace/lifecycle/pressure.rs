//! Reclaim watermarks for small physical pools shared with network services.
//!
//! A proportional reserve can exceed the memory left after the kernel, DMA,
//! thread stacks and two listeners have started. On RV32 keep an absolute
//! working reserve instead. Keep background, foreground and stop thresholds
//! separate so a fault does not immediately evict the page it just restored.

use ax_memory_addr::PAGE_SIZE_4K as PAGE;

pub(super) struct Budget {
    direct: usize,
    low: usize,
    stop: usize,
    small: bool,
}

impl Budget {
    pub(super) fn current() -> Self {
        Self::new(
            ax_runtime::hal::mem::total_ram_size(),
            cfg!(target_arch = "riscv32"),
        )
    }

    fn new(total: usize, rv32: bool) -> Self {
        let small = rv32 && total <= 16 * 1024 * 1024;
        if small {
            // Leave room for a 16-page user trap stack and an allocation
            // of the same order while the reclaim worker is being scheduled.
            Self {
                direct: (total / 8).min(16 * PAGE),
                low: (total / 4).min(40 * PAGE),
                stop: (total / 3).min(64 * PAGE),
                small,
            }
        } else {
            Self {
                direct: total / 8,
                low: total / 4,
                stop: total / 3,
                small,
            }
        }
    }

    pub(super) fn direct_scan(&self, available: usize) -> Option<usize> {
        (available < self.direct).then_some(if self.small { 8 } else { 128 })
    }

    pub(super) fn under_pressure(&self, available: usize, was_low: bool) -> bool {
        available < if was_low { self.stop } else { self.low }
    }

    pub(super) fn clean_target(&self, available: usize) -> usize {
        if self.small {
            self.stop.saturating_sub(available).div_ceil(PAGE).min(16)
        } else {
            256
        }
    }

    pub(super) fn swap_scan(&self, clean: usize, available: usize) -> usize {
        if !self.small {
            return 128;
        }
        // Recheck after clean reclaim. Reclaiming a single unmapped page is
        // preferable to repeatedly taking a batch from the active processes.
        if available >= self.low || clean != 0 {
            return 0;
        }
        self.low.saturating_sub(available).div_ceil(PAGE).min(8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_server_reserve_does_not_evict_the_active_working_set() {
        let budget = Budget::new(5728 * 1024, true);
        // Trace from the SSH workload, including recovery from a brief dip.
        let mut pressure = false;
        for (pages, expected) in [
            (183, false),
            (72, false),
            (40, false),
            (39, true),
            (52, true),
            (64, false),
        ] {
            pressure = budget.under_pressure(pages * PAGE, pressure);
            assert_eq!(pressure, expected);
            assert_eq!(budget.direct_scan(pages * PAGE), None);
        }
        assert_eq!(budget.swap_scan(3, 30 * PAGE), 0);
        assert_eq!(budget.swap_scan(0, 40 * PAGE), 0);
        assert_eq!(budget.swap_scan(0, 39 * PAGE), 1);
        assert_eq!(budget.swap_scan(0, 10 * PAGE), 8);
        assert_eq!(budget.clean_target(63 * PAGE), 1);
        assert_eq!(budget.direct_scan(0), Some(8));
        let regular = Budget::new(5728 * 1024, false);
        assert!(regular.under_pressure(183 * PAGE, false));
        assert_eq!(regular.direct_scan(72 * PAGE), Some(128));
        assert_eq!(regular.swap_scan(3, 30 * PAGE), 128);
    }
}
