use std::{collections::BTreeMap, fs, path::PathBuf};

use tempfile::tempdir;

use super::*;
use crate::{
    context::{ResolvedStarryRequest, STARRY_PACKAGE, WorkspaceContext},
    starry::build::LogLevel,
};

fn workspace() -> WorkspaceContext {
    WorkspaceContext::discover(None).unwrap()
}

fn request(path: PathBuf, arch: &str, target: &str) -> ResolvedStarryRequest {
    crate::starry::test_request(&path, arch, target)
}

#[test]
fn patch_starry_cargo_config_sets_environment() {
    let request = request(
        PathBuf::from("/tmp/.build.toml"),
        "aarch64",
        "aarch64-unknown-none-softfloat",
    );
    let build_info = CommonConfig {
        env: BTreeMap::from([(String::from("CUSTOM"), String::from("1"))]),
        rustflags: Vec::new(),
        features: vec!["net".to_string()],
        log: LogLevel::Info,
        max_cpu_num: None,
        ..CommonConfig::default()
    };
    let mut cargo = crate::build::into_base_cargo_config(
        build_info,
        STARRY_PACKAGE.to_string(),
        request.target.clone(),
        vec![],
        request.runtime,
    );
    let metadata = crate::build::workspace_metadata().unwrap();
    patch_starry_cargo_config(&mut cargo, &request, &metadata).unwrap();

    assert_eq!(cargo.package, STARRY_PACKAGE);
    assert_eq!(cargo.target, "aarch64-unknown-none-softfloat");
    assert!(cargo.features.iter().any(|feature| feature == "net"));
    assert_eq!(
        cargo.env.get("AX_ARCH").map(String::as_str),
        Some("aarch64")
    );
    assert_eq!(
        cargo.env.get("AX_TARGET").map(String::as_str),
        Some("aarch64-unknown-none-softfloat")
    );
    assert_eq!(cargo.env.get("AX_PLATFORM").map(String::as_str), None);
    assert_eq!(cargo.env.get("AX_LOG").map(String::as_str), Some("info"));
    assert_eq!(cargo.env.get("CUSTOM").map(String::as_str), Some("1"));
    assert!(!cargo.to_bin);
    assert!(cargo.post_build_cmds.is_empty());
}

#[test]
fn symbolization_keeps_source_locations_and_respects_debug_requests() {
    let workspace = workspace();
    let mut request = request(
        PathBuf::from("/tmp/.build.toml"),
        "x86_64",
        "x86_64-unknown-none",
    );
    for (debug, dwarf, expected) in [
        (false, false, "-Cdebuginfo=line-tables-only"),
        (true, false, "-Cdebuginfo=2"),
        (false, true, "-Cdebuginfo=2"),
    ] {
        request.debug = debug;
        if dwarf {
            request.config.common.env.insert("DWARF".into(), "y".into());
        }
        let cargo = load_cargo_config(&request, &workspace).unwrap();
        let flags = cargo
            .env
            .get("CARGO_ENCODED_RUSTFLAGS")
            .cloned()
            .unwrap_or_else(|| cargo.args.join(" "));
        assert!(flags.contains(expected), "{flags}");
        assert_eq!(flags.matches("-Cdebuginfo=").count(), 1, "{flags}");
        assert!(flags.contains("-Cstrip=none"), "{flags}");
        assert!(flags.contains("-Cforce-frame-pointers=yes"), "{flags}");
    }
}

#[test]
fn load_cargo_config_rejects_removed_dynamic_platform_feature() {
    let mut request = request(
        PathBuf::from("/tmp/.build.toml"),
        "aarch64",
        "aarch64-unknown-none-softfloat",
    );
    request.config.common = CommonConfig {
        env: BTreeMap::new(),
        rustflags: Vec::new(),
        features: vec![
            "common".to_string(),
            "plat-dyn".to_string(),
            "ax-driver/rockchip-soc".to_string(),
            "ax-driver/rockchip-sdhci".to_string(),
        ],
        log: LogLevel::Info,
        max_cpu_num: Some(8),
        ..CommonConfig::default()
    };
    request.config.common.target = Some(request.target.clone());
    request.runtime = ax_config::resolve_runtime(
        request.config.common.max_cpu_num,
        request.config.common.runtime,
        &request.runtime_env,
    )
    .unwrap();

    let err = load_cargo_config(&request, &workspace()).unwrap_err();

    assert!(
        err.to_string()
            .contains("feature `plat-dyn` is no longer supported"),
        "{err:#}"
    );
}

#[test]
fn uimage_generation_plan_follows_final_file_resource_selection() {
    let root = tempdir().unwrap();
    let config = root.path().join("board/foo.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, "target = \"riscv64gc-unknown-none-elf\"\n").unwrap();
    fs::write(
        root.path().join("board/foo.its"),
        "kernel = \"${kernel_bin}\";\n",
    )
    .unwrap();
    let elf = root.path().join("target/kernel.elf");
    let its = root.path().join("board/foo.its");

    let error = crate::build::load_build_config::<StarryConfig>(&config).unwrap_err();
    assert!(
        format!("{error:#}").contains("ambiguous companion ITS"),
        "{error:#}"
    );
    fs::write(
        &config,
        "target = 'riscv64gc-unknown-none-elf'\nfit_its = 'board/foo.its'\n",
    )
    .unwrap();
    let loaded: StarryConfig = crate::build::load_build_config(&config).unwrap();
    loaded.validate().unwrap();
    let plan = uimage_generation_plan(&loaded, root.path(), &elf)
        .unwrap()
        .expect("explicit ITS should request uImage generation");

    assert_eq!(plan.source_its, root.path().join("board/foo.its"));
    assert_eq!(
        plan.rendered_its.parent(),
        Some(root.path().join("target").as_path())
    );
    let rendered_name = plan.rendered_its.file_name().unwrap().to_string_lossy();
    assert!(rendered_name.starts_with(".kernel.elf.uimage.its."));
    assert!(rendered_name.ends_with(".tmp"));
    assert_eq!(plan.kernel_bin, root.path().join("target/kernel.bin"));
    assert_eq!(plan.output_uimg, root.path().join("target/kernel.uimg"));
    assert_eq!(
        mkimage_args_for_its(&plan.rendered_its, &plan.output_uimg),
        vec![
            "-f".to_string(),
            plan.rendered_its.display().to_string(),
            plan.output_uimg.display().to_string(),
        ]
    );

    let replacement = root.path().join("resources/replacement.its");
    fs::create_dir_all(replacement.parent().unwrap()).unwrap();
    fs::write(&replacement, "replacement template").unwrap();
    fs::write(
        &config,
        "target = 'riscv64gc-unknown-none-elf'\nfit_its = 'resources/replacement.its'\n",
    )
    .unwrap();
    let overridden: StarryConfig = crate::build::load_build_config(&config).unwrap();
    let plan = uimage_generation_plan(&overridden, root.path(), &elf)
        .unwrap()
        .unwrap();
    assert_eq!(plan.source_its, replacement);
    fs::remove_file(&replacement).unwrap();
    assert!(uimage_generation_plan(&overridden, root.path(), &elf).is_err());

    fs::write(
        &config,
        "target = 'riscv64gc-unknown-none-elf'\nunset = ['fit_its']\n",
    )
    .unwrap();
    let cleared: StarryConfig = crate::build::load_build_config(&config).unwrap();
    cleared.validate().unwrap();
    assert!(its.exists(), "the old template remains available");
    assert!(
        uimage_generation_plan(&cleared, root.path(), &elf)
            .unwrap()
            .is_none()
    );
}

#[test]
fn render_uimage_its_template_replaces_build_placeholders() {
    let root = tempdir().unwrap();
    let template = root.path().join("foo.its");
    let rendered = root.path().join("rendered.its");
    let kernel_elf = root.path().join("target/kernel.elf");
    let kernel_bin = root.path().join("target/kernel.bin");
    fs::write(
        &template,
        "bin=${kernel_bin}\nelf=${kernel_elf}\narch=${arch}\ntarget=${target}\n",
    )
    .unwrap();

    render_uimage_its_template(
        &template,
        &rendered,
        &kernel_elf,
        &kernel_bin,
        "riscv64",
        "riscv64gc-unknown-none-elf",
    )
    .unwrap();

    let output = fs::read_to_string(rendered).unwrap();
    assert!(output.contains(&format!("bin={}", kernel_bin.display())));
    assert!(output.contains(&format!("elf={}", kernel_elf.display())));
    assert!(output.contains("arch=riscv64"));
    assert!(output.contains("target=riscv64gc-unknown-none-elf"));
    assert!(!output.contains("${"));
}

#[test]
fn load_cargo_config_rejects_std_compat_for_freestanding_kernel() {
    for feature in ["std-compat", "ax-std/std-compat"] {
        let target = "x86_64-unknown-none";
        let mut request = request(PathBuf::from("/tmp/.build.toml"), "x86_64", target);
        request.config.common = CommonConfig {
            features: vec![feature.to_string()],
            ..CommonConfig::default()
        };
        request.config.common.target = Some(request.target.clone());
        request.runtime = ax_config::resolve_runtime(
            request.config.common.max_cpu_num,
            request.config.common.runtime,
            &request.runtime_env,
        )
        .unwrap();

        let err = load_cargo_config(&request, &workspace()).unwrap_err();
        assert!(err.to_string().contains("freestanding no_std build"));
    }
}

#[test]
fn riscv_image_header_accepts_compact_entry_and_bss_sized_image() {
    let head_addr = 0xffff_ffff_8000_0000_u64;
    let load_end_addr = head_addr + 0x40_0000;
    let code_end_addr = head_addr + 0x48_0000;
    let image = riscv_image_fixture(0x0032_2297, 0x4982_8067, code_end_addr - head_addr);

    validate_riscv_image_header(
        &image,
        head_addr,
        load_end_addr,
        code_end_addr,
        Some(0x40_0000),
    )
    .unwrap();

    let load_only = riscv_image_fixture(0x0032_2297, 0x4982_8067, load_end_addr - head_addr);
    let err = validate_riscv_image_header(
        &load_only,
        head_addr,
        load_end_addr,
        code_end_addr,
        Some(0x40_0000),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("__kernel_code_end - _head"),
        "{err:#}"
    );

    let err = validate_riscv_image_header(
        &image,
        head_addr,
        load_end_addr,
        code_end_addr,
        Some(code_end_addr - head_addr),
    )
    .unwrap_err();
    assert!(err.to_string().contains("must exceed"), "{err:#}");
}

#[test]
fn riscv_image_header_rejects_legacy_sixteen_byte_entry() {
    let head_addr = 0xffff_ffff_8000_0000_u64;
    let load_end_addr = head_addr + 0x40_0000;
    let code_end_addr = head_addr + 0x48_0000;
    let mut image = vec![0_u8; 0x80];
    let image_size = code_end_addr - head_addr;
    put_u32(&mut image, 0x00, 0x0032_2297);
    put_u32(&mut image, 0x04, 0x0002_8293); // addi t0, t0, 0 from the old lla expansion
    put_u32(&mut image, 0x08, 0x4982_8067);
    put_u32(&mut image, 0x0c, 0x0000_0013); // nop
    put_u64(&mut image, 0x10, 0x20_0000);
    put_u64(&mut image, 0x18, image_size);
    image[0x38..0x3d].copy_from_slice(b"RISCV");
    image[0x40..0x44].copy_from_slice(b"RSC\x05");

    let error = validate_riscv_image_header(
        &image,
        head_addr,
        load_end_addr,
        code_end_addr,
        Some(0x40_0000),
    )
    .unwrap_err();

    assert!(error.to_string().contains("code1"), "{error:#}");
}

#[test]
fn aarch64_image_header_requires_image_size_to_cover_bss_and_boot_stack() {
    let head_addr = 0xffff_ffff_8000_0000_u64;
    let load_end_addr = head_addr + 0x40_0000;
    let code_end_addr = head_addr + 0x48_0000;
    let valid = aarch64_image_fixture(code_end_addr - head_addr);

    validate_aarch64_image_header(
        &valid,
        head_addr,
        load_end_addr,
        code_end_addr,
        Some(0x40_0000),
    )
    .unwrap();

    let load_only = aarch64_image_fixture(load_end_addr - head_addr);
    let err = validate_aarch64_image_header(
        &load_only,
        head_addr,
        load_end_addr,
        code_end_addr,
        Some(0x40_0000),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("__kernel_code_end - _head"),
        "{err:#}"
    );

    let mut bad_magic = valid.clone();
    bad_magic[0x38..0x3c].copy_from_slice(b"NOPE");
    let err = validate_aarch64_image_header(
        &bad_magic,
        head_addr,
        load_end_addr,
        code_end_addr,
        Some(0x40_0000),
    )
    .unwrap_err();
    assert!(err.to_string().contains("ARM\\x64"), "{err:#}");

    let err = validate_aarch64_image_header(
        &valid,
        head_addr,
        load_end_addr,
        code_end_addr,
        Some(code_end_addr - head_addr),
    )
    .unwrap_err();
    assert!(err.to_string().contains("must exceed"), "{err:#}");
}

fn aarch64_image_fixture(image_size: u64) -> Vec<u8> {
    let mut head = vec![0_u8; 0x40];
    put_u32(&mut head, 0x00, 0xd503_201f); // nop
    put_u32(&mut head, 0x04, 0x9400_0000); // bl kernel_entry
    put_u64(&mut head, 0x08, 0); // text_offset
    put_u64(&mut head, 0x10, image_size);
    put_u64(&mut head, 0x18, 0x0a); // flags
    head[0x38..0x3c].copy_from_slice(b"ARM\x64");
    head
}

fn riscv_image_fixture(code0: u32, code1: u32, image_size: u64) -> Vec<u8> {
    let mut image = vec![0_u8; 0x80];
    put_u32(&mut image, 0x00, code0);
    put_u32(&mut image, 0x04, code1);
    put_u64(&mut image, 0x08, 0x20_0000);
    put_u64(&mut image, 0x10, image_size);
    image[0x30..0x35].copy_from_slice(b"RISCV");
    image[0x38..0x3c].copy_from_slice(b"RSC\x05");
    image
}

fn put_u32(image: &mut [u8], offset: usize, value: u32) {
    image[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(image: &mut [u8], offset: usize, value: u64) {
    image[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}
// weave: run 'weave explain scripts/axbuild/src/starry/build/tests.rs' for per-hunk detail, 'weave check' to verify your resolution
