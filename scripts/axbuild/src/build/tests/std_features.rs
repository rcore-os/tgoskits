use super::*;

#[test]
fn std_build_nested_features_are_passed_through_not_enabled_on_app() {
    let mut info = CommonConfig {
        features: vec![
            "ax-driver/nvme".into(),
            "ax-driver/virtio-net".into(),
            "dns".into(),
        ],
        max_cpu_num: Some(4),
        ..Default::default()
    };
    let app_features = ["dns".to_string()];
    let axstd_features = [
        "dns".into(),
        "nvme".into(),
        "virtio-net".into(),
        "smp".into(),
    ];
    let features = resolved_std_build_features(&info, &app_features, &axstd_features).unwrap();
    assert!(features.contains(&"ax-std/smp".to_string()));
    info.max_cpu_num = Some(1);
    assert!(
        !resolved_std_build_features(&info, &app_features, &axstd_features)
            .unwrap()
            .contains(&"ax-std/smp".to_string())
    );
    info.max_cpu_num = Some(0);
    assert!(resolved_std_build_features(&info, &app_features, &axstd_features).is_err());

    assert!(features.contains(&"ax-std/dns".to_string()));
    assert!(features.contains(&"ax-std/nvme".to_string()));
    assert!(features.contains(&"ax-std/virtio-net".to_string()));
    assert!(features.contains(&"dns".to_string()));
}

#[test]
fn riscv32_std_build_selects_rv32_musl_toolchain_and_target_spec() {
    let resolved = std_build_target_for("riscv32imac-unknown-none-elf").unwrap();
    assert_eq!(resolved.target_name, "riscv32gc-unknown-linux-musl");
    assert_eq!(
        resolved.target,
        "scripts/targets/std/pie/riscv32gc-unknown-linux-musl.json"
    );
    let target_env = "riscv32gc_unknown_linux_musl";
    assert_eq!(
        resolved
            .env
            .get(&format!("CC_{target_env}"))
            .map(String::as_str),
        Some("riscv32-linux-musl-cc")
    );
    assert_eq!(
        resolved
            .env
            .get(&format!("AR_{target_env}"))
            .map(String::as_str),
        Some("riscv32-linux-musl-ar")
    );
    assert_eq!(
        resolved
            .env
            .get(&format!("CFLAGS_{target_env}"))
            .map(String::as_str),
        Some("-march=rv32imac -mabi=ilp32 -mcmodel=medany -fno-stack-protector")
    );
    assert_eq!(
        std_c_target_flags("riscv32gc-unknown-linux-musl"),
        ["-march=rv32imac", "-mabi=ilp32", "-mcmodel=medany"]
    );
    assert_eq!(
        lld_machine_for_std_target("riscv32gc-unknown-linux-musl").unwrap(),
        "elf32lriscv"
    );
    let check = std_check_target_for("riscv32gc-unknown-linux-musl").unwrap();
    assert!(
        check
            .cargo_args
            .windows(2)
            .any(|pair| pair[0] == "-Z" && pair[1] == "build-std=std,panic_abort")
    );
    assert!(std_check_target_for("riscv32imac-unknown-none-elf").is_none());
}
