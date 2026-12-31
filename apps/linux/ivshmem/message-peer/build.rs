use std::{
    env,
    path::{Path, PathBuf},
};

const STARRY_CONTRACT_SYMBOLS: &[(&str, &str)] = &[
    ("ivshmem_list_peers", "starry_contract_list_peers"),
    ("ivshmem_open", "starry_contract_open"),
    ("ivshmem_open_peer", "starry_contract_open_peer"),
    ("ivshmem_write_shared", "starry_contract_write_shared"),
    ("ivshmem_read_shared", "starry_contract_read_shared"),
    ("starry_ivshmem_payload_get", "starry_contract_payload_get"),
    ("ivshmem_close", "starry_contract_close"),
    ("ivshmem_set_notify", "starry_contract_set_notify"),
    ("ivshmem_send", "starry_contract_send"),
    ("ivshmem_recv", "starry_contract_recv"),
    ("starry_now_us", "starry_contract_now_us"),
    ("starry_error_name", "starry_contract_error_name"),
];

fn main() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    compile_adapter(&manifest_dir.join("../lib"));
    compile_host_abi_contracts(&manifest_dir);
}

fn compile_adapter(adapter_dir: &Path) {
    let sources = [
        adapter_dir.join("discovery.c"),
        adapter_dir.join("backend_polling.c"),
        adapter_dir.join("errors.c"),
    ];

    println!("cargo:rerun-if-changed=build.rs");
    for source in &sources {
        println!("cargo:rerun-if-changed={}", source.display());
    }
    for header in ["ivshmem_pci.h", "ivshmem_internal.h"] {
        println!(
            "cargo:rerun-if-changed={}",
            adapter_dir.join(header).display()
        );
    }

    cc::Build::new()
        .include(adapter_dir)
        .std("c11")
        .warnings(true)
        .flag_if_supported("-Werror=implicit-function-declaration")
        .files(sources)
        .compile("ivshmem_adapter");
}

fn compile_host_abi_contracts(manifest_dir: &Path) {
    println!("cargo:rustc-check-cfg=cfg(host_ivshmem_abi_contract)");

    let (Ok(host), Ok(target)) = (env::var("HOST"), env::var("TARGET")) else {
        return;
    };
    if env::var("CARGO_CFG_TARGET_OS").ok().as_deref() != Some("linux") || host != target {
        return;
    }

    let common_include = manifest_dir.join("../../../common/ivshmem/include");
    compile_linux_abi_contract(manifest_dir, &common_include);
    compile_starry_notify_contract(manifest_dir, &common_include);
    println!("cargo:rustc-cfg=host_ivshmem_abi_contract");
}

fn compile_linux_abi_contract(manifest_dir: &Path, common_include: &Path) {
    let source = manifest_dir.join("tests/ivshmem_abi_contract.c");
    println!("cargo:rerun-if-changed={}", source.display());

    let objects = cc::Build::new()
        .include(common_include)
        .std("c11")
        .pic(true)
        .warnings(true)
        .flag_if_supported("-Werror=implicit-function-declaration")
        .define("main", Some("ivshmem_abi_contract_main"))
        .file(&source)
        .compile_intermediates();
    link_test_objects(objects);
}

fn compile_starry_notify_contract(manifest_dir: &Path, common_include: &Path) {
    let starry_dir = manifest_dir.join("../../../starry/ivshmem");
    let starry_source = starry_dir.join("src/starry_ivshmem.c");
    let contract_source = starry_dir.join("tests/notify_contract.c");

    for path in [
        common_include.join("ivshmem.h"),
        common_include.join("ivshmem_lane_internal.h"),
        common_include.join("tgos_ivshmem_app.h"),
        starry_dir.join("src/starry_ivshmem.h"),
        starry_dir.join("src/starry_ivshmem_uapi.h"),
        starry_source.clone(),
        contract_source.clone(),
    ] {
        println!("cargo:rerun-if-changed={}", path.display());
    }

    let mut build = cc::Build::new();
    build
        .include(starry_dir.join("src"))
        .include(common_include)
        .std("c11")
        .pic(true)
        .warnings(true)
        .flag_if_supported("-Werror=implicit-function-declaration")
        .define("_POSIX_C_SOURCE", Some("200809L"))
        .define("main", Some("starry_ivshmem_notify_contract_main"))
        .define("TGOS_STARRY_IVSHMEM_MANAGER", Some("\"/dev/null\""))
        .define("TGOS_STARRY_IVSHMEM_DEVICE", Some("\"/dev/null\""))
        .file(&starry_source)
        .file(&contract_source);

    for &(symbol, renamed) in STARRY_CONTRACT_SYMBOLS {
        build.define(symbol, Some(renamed));
    }

    link_test_objects(build.compile_intermediates());
}

fn link_test_objects(objects: Vec<PathBuf>) {
    for object in objects {
        println!("cargo:rustc-link-arg-tests={}", object.display());
    }
}
