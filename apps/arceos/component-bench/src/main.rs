//! ArceOS component load or call latency benchmark.

#[cfg(feature = "arceos")]
use ax_std as _;

#[cfg(any(
    feature = "call-only",
    all(feature = "arceos", target_arch = "aarch64")
))]
const ROUNDS: usize = 31;

#[cfg(feature = "call-only")]
mod call;

#[cfg(feature = "call-only")]
fn main() {
    call::run();
}

#[cfg(not(feature = "call-only"))]
#[cfg(not(all(feature = "arceos", target_arch = "aarch64")))]
fn main() {
    panic!("dynamic benchmark requires AArch64 ArceOS");
}

#[cfg(not(feature = "call-only"))]
#[cfg(all(feature = "arceos", target_arch = "aarch64"))]
fn main() {
    use std::{hint::black_box, time::Instant};

    use arceos_component_bench::{
        benchmark::{METRICS, MODULES, Micros, medians, module_order, phases},
        dynamic,
    };

    for module in MODULES {
        println!(
            "component_dynamic_load module={} format=elf64-aarch64 bytes={} rounds={ROUNDS}",
            module.name,
            module.bytes()
        );
    }
    let mut samples = [[[Micros::default(); 3]; ROUNDS]; MODULES.len()];
    for (index, round) in (1..=ROUNDS).enumerate() {
        let first = black_box(round as u32);
        let second = black_box(first + ROUNDS as u32);
        for i in module_order(index) {
            let module = MODULES[i];
            let started = Instant::now();
            let interface = dynamic::load(module).expect("module load failed");
            let available = Instant::now();
            let ready = interface
                .initialize(first, second)
                .expect("module probe failed");
            let verified = Instant::now();

            let (base, entry, relocations) = ready.details();
            drop(ready); // shutdown, unmap, statistics and serial I/O are outside timing
            let sample = phases(
                available.duration_since(started).as_nanos(),
                verified.duration_since(started).as_nanos(),
            )
            .expect("zero-duration load or non-monotonic clock");
            samples[i][index] = sample;
            let [load, init, total] = sample;
            println!(
                "component_dynamic_sample module={} round={round} load_us={load} init_us={init} \
                 us={total} unit=μs base={base:#x} entry={entry:#x} relocations={relocations} \
                 ready=1",
                module.name
            );
        }
    }
    for (module, rows) in MODULES.into_iter().zip(&samples) {
        for (metric, median) in METRICS.into_iter().zip(medians(rows)) {
            println!("{}_dynamic_{metric}_median_us={median} μs", module.prefix);
        }
    }
    println!("COMPONENT_DYNAMIC_LOAD_OK");
}
