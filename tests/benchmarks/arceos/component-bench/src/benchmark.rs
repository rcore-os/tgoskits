//! Immutable built-in modules and the dynamic benchmark's serial contract.

use core::fmt;

#[derive(Clone, Copy)]
pub struct Module {
    pub name: &'static str,
    pub prefix: &'static str,
    pub(crate) abi: &'static [u8; 8],
    pub(crate) elf: &'static [u8],
}

impl Module {
    pub fn bytes(self) -> usize {
        self.elf.len()
    }
}

pub const MODULES: [Module; 5] = [
    Module {
        name: "ax-sched-rr",
        prefix: "ax_sched_rr",
        abi: b"AXRR0001",
        elf: include_bytes!(concat!(env!("MODULE_DIR"), "/ax-sched-rr")),
    },
    Module {
        name: "ax-timer-list",
        prefix: "ax_timer_list",
        abi: b"AXTL0001",
        elf: include_bytes!(concat!(env!("MODULE_DIR"), "/ax-timer-list")),
    },
    Module {
        name: "ax-memory-set",
        prefix: "ax_memory_set",
        abi: b"AXMS0001",
        elf: include_bytes!(concat!(env!("MODULE_DIR"), "/ax-memory-set")),
    },
    Module {
        name: "ax-io",
        prefix: "ax_io",
        abi: b"AXIO0001",
        elf: include_bytes!(concat!(env!("MODULE_DIR"), "/ax-io")),
    },
    Module {
        name: "ax-cpumask",
        prefix: "ax_cpumask",
        abi: b"AXCM0001",
        elf: include_bytes!(concat!(env!("MODULE_DIR"), "/ax-cpumask")),
    },
];

pub fn module_order(round_index: usize) -> [usize; MODULES.len()] {
    core::array::from_fn(|i| (round_index + i) % MODULES.len())
}

/// An integer nanosecond count displayed in microseconds without rounding.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct Micros(u128);

impl fmt::Display for Micros {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:03}", self.0 / 1000, self.0 % 1000)
    }
}

pub const METRICS: [&str; 3] = ["load", "init", "load_to_ready"];

/// Both timestamps must be differences from the same start instant.
pub fn phases(load_ns: u128, total_ns: u128) -> Option<[Micros; 3]> {
    let init_ns = total_ns.checked_sub(load_ns)?;
    (load_ns > 0).then_some([Micros(load_ns), Micros(init_ns), Micros(total_ns)])
}

pub fn medians<const N: usize>(samples: &[[Micros; 3]; N]) -> [Micros; 3] {
    core::array::from_fn(|i| {
        let mut column: [Micros; N] = core::array::from_fn(|row| samples[row][i]);
        column.sort_unstable();
        column[N / 2]
    })
}

#[cfg(test)]
mod tests {
    extern crate alloc;

    use self::alloc::string::ToString;
    use crate::benchmark::{MODULES, Micros, medians, module_order, phases};

    #[test]
    fn five_headers_then_cyclic_module_order() {
        assert_eq!(
            MODULES.map(|m| m.name),
            [
                "ax-sched-rr",
                "ax-timer-list",
                "ax-memory-set",
                "ax-io",
                "ax-cpumask"
            ]
        );
        for module in MODULES {
            assert_eq!(module.prefix, module.name.replace('-', "_"));
            assert!(module.bytes() > 0);
        }
        for (index, module) in MODULES.iter().enumerate() {
            for other in &MODULES[index + 1..] {
                assert_ne!(module.name, other.name);
                assert_ne!(module.abi, other.abi);
                assert_ne!(module.elf, other.elf);
            }
        }
        for round in 0..31 {
            let cycle = [
                [0, 1, 2, 3, 4],
                [1, 2, 3, 4, 0],
                [2, 3, 4, 0, 1],
                [3, 4, 0, 1, 2],
                [4, 0, 1, 2, 3],
            ];
            assert_eq!(module_order(round), cycle[round % 5]);
            assert_eq!(module_order(round)[0], round % 5);
        }
    }

    #[test]
    fn allow_zero_init_but_not_clock_regression_or_zero_load() {
        assert_eq!(phases(0, 1), None);
        assert_eq!(phases(2, 1), None);
        assert_eq!(phases(1, 1).unwrap()[1].to_string(), "0.000");
        let sample = phases(123456, 123457).unwrap();
        assert_eq!(
            sample.map(|s| s.to_string()),
            ["123.456", "0.001", "123.457"]
        );
    }

    #[test]
    fn total_median_is_not_sum_of_medians() {
        let samples = [(1, 11), (5, 5), (9, 10)].map(|(a, b)| phases(a, b).unwrap());
        assert_eq!(medians(&samples), [Micros(5), Micros(1), Micros(10)]);
    }
}
