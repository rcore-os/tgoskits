fn main() {
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("riscv32") {
        for (feature, capability) in [
            ("CARGO_FEATURE_USPACE", "uspace"),
            ("CARGO_FEATURE_VIRTUALIZATION", "virtualization"),
            ("CARGO_FEATURE_FP_SIMD", "fp-simd"),
            ("CARGO_FEATURE_EXCEPTION_TABLE", "exception-table"),
        ] {
            assert!(
                std::env::var_os(feature).is_none(),
                "ax-cpu: the RV32 machine-mode backend does not implement {capability}"
            );
        }
    }
    let kernel_tls = std::env::var_os("CARGO_FEATURE_TLS").is_some()
        && std::env::var_os("CARGO_FEATURE_USPACE").is_none();
    println!("cargo::rustc-check-cfg=cfg(kernel_tls)");
    if kernel_tls {
        println!("cargo::rustc-cfg=kernel_tls");
    }
}
