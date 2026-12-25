#![no_std]
#![no_main]

extern crate alloc;
extern crate ax_std as std;

#[cfg(feature = "sched-proof")]
mod sched_proof;
#[cfg(feature = "sched-proof")]
#[unsafe(no_mangle)]
fn main() {
    sched_proof::run();
    std::println!("ARCEOS_RV32_SCHED_PROOF_APP_EXIT");
    std::process::exit(0);
}

#[cfg(not(feature = "sched-proof"))]
#[unsafe(no_mangle)]
fn main() {
    std::println!("ARCEOS_RV32_MMODE_APP_OK");
    std::process::exit(0);
}
