//! ArceOS component-call latency benchmark.

use std::{hint::black_box, time::Instant};

use arceos_component_bench::{inline_operation, run_operation};
#[cfg(feature = "arceos")]
use ax_std as _;

const ROUNDS: usize = 31;
const ITERATIONS: u64 = 100_000;
const WARMUP_ITERATIONS: u64 = 10_000;
const INITIAL_SEED: u64 = 0x0123_4567_89ab_cdef;

#[derive(Clone, Copy)]
enum Variant {
    Inline,
    Direct,
    Component,
}

impl Variant {
    fn index(self) -> usize {
        match self {
            Self::Inline => 0,
            Self::Direct => 1,
            Self::Component => 2,
        }
    }
}

struct BatchResult {
    elapsed_ns: u128,
    output: u64,
}

#[inline(always)]
fn component_operation(value: u64) -> u64 {
    ax_crate_interface::call_interface!(arceos_component_bench::ComponentOperation::run, value)
}

#[inline]
fn measure_batch(
    value: u64,
    iterations: u64,
    mut operation: impl FnMut(u64) -> u64,
) -> BatchResult {
    // The opaque per-iteration value blocks loop folding on every path; the
    // same barrier is measured by all three variants and cancels in deltas.
    let mut value = black_box(value);
    let iterations = black_box(iterations);
    let started = Instant::now();
    for _ in 0..iterations {
        value = black_box(operation(value));
    }
    BatchResult {
        elapsed_ns: started.elapsed().as_nanos(),
        output: value,
    }
}

fn run_variant(variant: Variant, seed: u64, iterations: u64) -> BatchResult {
    match variant {
        Variant::Inline => measure_batch(seed, iterations, inline_operation),
        Variant::Direct => measure_batch(seed, iterations, run_operation),
        Variant::Component => measure_batch(seed, iterations, component_operation),
    }
}

fn round_order(round: usize) -> [Variant; 3] {
    match round % 3 {
        0 => [Variant::Inline, Variant::Direct, Variant::Component],
        1 => [Variant::Direct, Variant::Component, Variant::Inline],
        _ => [Variant::Component, Variant::Inline, Variant::Direct],
    }
}

fn scaled_delta_ns(left_ns: u128, right_ns: u128, iterations: u64) -> i128 {
    let left_ns = i128::try_from(left_ns).expect("batch duration exceeds i128 nanoseconds");
    let right_ns = i128::try_from(right_ns).expect("batch duration exceeds i128 nanoseconds");
    (left_ns - right_ns) * 1000 / i128::from(iterations)
}

fn print_scaled_ns(label: &str, thousandths_ns: i128) {
    let sign = if thousandths_ns < 0 { "-" } else { "" };
    let magnitude = thousandths_ns.unsigned_abs();
    let whole = magnitude / 1000;
    let fraction = magnitude % 1000;
    println!("{label}={sign}{whole}.{fraction:03}");
}

fn main() {
    let warmup_seed = black_box(INITIAL_SEED);
    let warmup_inline = run_variant(Variant::Inline, warmup_seed, WARMUP_ITERATIONS);
    let warmup_direct = run_variant(Variant::Direct, warmup_seed, WARMUP_ITERATIONS);
    let warmup_component = run_variant(Variant::Component, warmup_seed, WARMUP_ITERATIONS);
    assert_eq!(
        warmup_inline.output, warmup_direct.output,
        "warmup direct result mismatch"
    );
    assert_eq!(
        warmup_inline.output, warmup_component.output,
        "warmup component result mismatch"
    );

    let mut component_minus_inline = [0_i128; ROUNDS];
    let mut direct_minus_inline = [0_i128; ROUNDS];
    let mut extra_abstraction = [0_i128; ROUNDS];

    for round in 0..ROUNDS {
        let round_number = round + 1;
        let seed = INITIAL_SEED.wrapping_add(round as u64);
        let mut elapsed_ns = [0_u128; 3];
        let mut outputs = [0_u64; 3];

        for variant in round_order(round) {
            let result = run_variant(variant, seed, ITERATIONS);
            let index = variant.index();
            elapsed_ns[index] = result.elapsed_ns;
            outputs[index] = result.output;
        }

        let [inline_ns, direct_ns, component_ns] = elapsed_ns;
        let [inline_out, direct_out, component_out] = outputs;
        assert_eq!(
            inline_out, direct_out,
            "round {round_number} direct result mismatch"
        );
        assert_eq!(
            inline_out, component_out,
            "round {round_number} component result mismatch"
        );
        assert!(
            inline_ns != 0 && direct_ns != 0 && component_ns != 0,
            "zero-duration batch in round {round_number}: inline={inline_ns}ns \
             direct={direct_ns}ns component={component_ns}ns"
        );

        component_minus_inline[round] = scaled_delta_ns(component_ns, inline_ns, ITERATIONS);
        direct_minus_inline[round] = scaled_delta_ns(direct_ns, inline_ns, ITERATIONS);
        extra_abstraction[round] = scaled_delta_ns(component_ns, direct_ns, ITERATIONS);
    }

    component_minus_inline.sort_unstable();
    direct_minus_inline.sort_unstable();
    extra_abstraction.sort_unstable();
    let component_minus_inline_median = component_minus_inline[ROUNDS / 2];
    let direct_minus_inline_median = direct_minus_inline[ROUNDS / 2];
    let extra_abstraction_median = extra_abstraction[ROUNDS / 2];

    println!(
        "component_bench rounds={ROUNDS} iterations_per_round={ITERATIONS} \
         metric=median_paired_batch_mean_per_call_ns"
    );
    print_scaled_ns(
        "component_minus_inline_median_ns_per_call",
        component_minus_inline_median,
    );
    print_scaled_ns(
        "direct_minus_inline_median_ns_per_call",
        direct_minus_inline_median,
    );
    print_scaled_ns(
        "extra_abstraction_median_ns_per_call",
        extra_abstraction_median,
    );
    println!("COMPONENT_BENCH_OK");
}
