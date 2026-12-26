fn main() {
    if cfg!(feature = "host-test") {
        // Test binaries own the final link. Keep CPU area layout in ax-percpu.
        let script = std::env::var("DEP_AX_PERCPU_HOST_SCRIPT")
            .expect("ax-percpu host tests require a linker script");
        println!("cargo::rustc-link-arg=-T{script}");
    }
}
