use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

use anyhow::{Context as _, anyhow, bail};
pub use ax_config::CommonConfig;
use cargo_metadata::Metadata;
use object::{Object as _, ObjectSection as _, ObjectSymbol as _};
use ostool::build::config::Cargo;

use super::Starry;
pub use super::config::StarryConfig;
pub use crate::build::LogLevel;
use crate::{
    build::BareKernelLinkMode,
    context::{ResolvedStarryRequest, WorkspaceContext},
    support::process::{ProcessExt, find_optional_host_binary},
};

const STARRY_MMU_FEATURE: &str = "starry/paging";

pub(crate) fn load_build_info(request: &ResolvedStarryRequest) -> anyhow::Result<CommonConfig> {
    request.config.validate()?;
    let mut common = request.config.common.clone();
    for feature in &mut common.features {
        if feature == "paging" {
            *feature = STARRY_MMU_FEATURE.to_string();
        }
    }
    Ok(common)
}

pub(crate) fn load_cargo_config(
    request: &ResolvedStarryRequest,
    workspace: &WorkspaceContext,
) -> anyhow::Result<Cargo> {
    request.config.validate_resources(workspace.root())?;
    let metadata = workspace.metadata();
    let mut build_info = load_build_info(request)?;
    build_info.features.sort();
    build_info.features.dedup();
    let mut cargo = crate::build::into_prepared_no_std_cargo_config_with_metadata(
        build_info,
        &request.package,
        &request.target,
        metadata,
        BareKernelLinkMode::Pie,
        request.runtime,
    )?;
    patch_starry_cargo_config(&mut cargo, request, metadata)?;
    // AXBT takes names from the ELF symbol table. qperf also needs DWARF
    // linkage names to distinguish functions in different Rust modules.
    let debuginfo = if request.debug || crate::build::env_truthy(&cargo.env, "DWARF") {
        "-Cdebuginfo=2"
    } else if cargo.features.iter().any(|feature| feature == "qperf") {
        "-Cdebuginfo=limited"
    } else {
        "-Cdebuginfo=line-tables-only"
    };
    crate::build::append_cargo_rustflags(
        &mut cargo,
        &[debuginfo, "-Cstrip=none", "-Cforce-frame-pointers=yes"],
    );
    crate::build::append_cargo_rustflags(&mut cargo, &["-D", "warnings"]);
    Ok(cargo)
}

fn patch_starry_cargo_config(
    cargo: &mut Cargo,
    request: &ResolvedStarryRequest,
    metadata: &Metadata,
) -> anyhow::Result<()> {
    cargo
        .env
        .insert("AX_BOOT_PRODUCT".into(), "StarryOS".into());
    cargo.package = request.package.clone();
    if request.package == crate::context::STARRY_PACKAGE {
        cargo.bin = Some("starry".into());
    } else {
        ensure_starry_bin_arg(&mut cargo.args, &request.package, metadata)?;
    }
    apply_starry_bin_override(cargo)?;
    cargo
        .env
        .insert("AX_ARCH".to_string(), request.arch.clone());
    cargo
        .env
        .insert("AX_TARGET".to_string(), request.target.clone());

    Ok(())
}

pub(crate) async fn build_starry_artifact(
    starry: &mut Starry,
    request: &ResolvedStarryRequest,
    cargo: Cargo,
) -> anyhow::Result<ostool::build::CargoBuildOutput> {
    let stage = StageLog::start(format!(
        "starry build package={} target={} arch={}",
        cargo.package, request.target, request.arch
    ));
    let report_session = if request.arch == "aarch64" {
        Some(crate::build::start_future_incompat_report_session(
            starry.app.target_dir(),
        )?)
    } else {
        None
    };
    let build_result = starry
        .app
        .build(cargo.clone(), request.config_path().map(Path::to_path_buf))
        .await;
    let output = crate::build::finish_future_incompat_report_session(report_session, build_result)?;
    stage.done();
    postprocess_starry_artifact(starry.app.workspace_root(), request, &cargo, &output)?;
    Ok(output)
}

pub(crate) fn postprocess_starry_artifact(
    workspace_root: &Path,
    request: &ResolvedStarryRequest,
    _cargo: &Cargo,
    build_output: &ostool::build::CargoBuildOutput,
) -> anyhow::Result<()> {
    let elf = build_output.elf_path();
    println!("[axbuild] starry artifact elf={}", elf.display());
    refresh_bin_if_present(elf)?;

    if let Some(plan) = uimage_generation_plan(&request.config, workspace_root, elf)? {
        generate_uimage_from_its(workspace_root, &plan, &request.arch, &request.target, elf)?;
    }

    validate_riscv_image_artifact(&request.arch, elf)?;
    validate_aarch64_image_artifact(&request.arch, elf)?;

    Ok(())
}

fn refresh_bin_if_present(kernel_elf: &Path) -> anyhow::Result<()> {
    let bin = kernel_elf.with_extension("bin");
    if !bin.exists() {
        println!(
            "[axbuild] starry bin refresh skipped: {} does not exist",
            bin.display()
        );
        return Ok(());
    }
    let stage = StageLog::start(format!("starry bin refresh {}", bin.display()));
    Command::new("rust-objcopy")
        .arg("--strip-all")
        .arg("-O")
        .arg("binary")
        .arg(kernel_elf)
        .arg(&bin)
        .exec()
        .with_context(|| format!("failed to refresh {}", bin.display()))?;
    stage.done();
    Ok(())
}

const LINUX_IMAGE_HEADER_SIZE: usize = 0x40;

fn validate_linux_image_artifact(
    arch_label: &str,
    kernel_elf: &Path,
    require_bin: bool,
    validate_header: impl FnOnce(&[u8], u64, u64, u64, Option<u64>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let elf_bytes = fs::read(kernel_elf)
        .with_context(|| format!("failed to read {arch_label} ELF {}", kernel_elf.display()))?;
    let elf = object::File::parse(&*elf_bytes)
        .with_context(|| format!("failed to parse {arch_label} ELF {}", kernel_elf.display()))?;

    let head_section = elf
        .section_by_name(".head.text")
        .with_context(|| format!("{arch_label} ELF is missing `.head.text` section"))?;
    let head_data = head_section
        .data()
        .with_context(|| format!("failed to read {arch_label} `.head.text` section data"))?;

    let symbol_addr = |name: &str| -> anyhow::Result<u64> {
        elf.symbols()
            .find(|sym| sym.name() == Ok(name))
            .map(|sym| sym.address())
            .with_context(|| {
                format!(
                    "{arch_label} ELF {} is missing required symbol `{name}`",
                    kernel_elf.display()
                )
            })
    };

    let head_addr = symbol_addr("_head")?;
    let load_end_addr = symbol_addr("__kernel_load_end")?;
    let code_end_addr = symbol_addr("__kernel_code_end")?;

    let bin = kernel_elf.with_extension("bin");
    let bin_len = if bin.exists() {
        let bin_bytes = fs::read(&bin)
            .with_context(|| format!("failed to read {arch_label} Image {}", bin.display()))?;
        if bin_bytes.len() < LINUX_IMAGE_HEADER_SIZE
            || head_data.len() < LINUX_IMAGE_HEADER_SIZE
            || bin_bytes[..LINUX_IMAGE_HEADER_SIZE] != head_data[..LINUX_IMAGE_HEADER_SIZE]
        {
            bail!(
                "{arch_label} Image {} header does not match `.head.text` in {}",
                bin.display(),
                kernel_elf.display()
            );
        }
        Some(bin_bytes.len() as u64)
    } else if require_bin {
        bail!("{arch_label} Image artifact is missing: {}", bin.display());
    } else {
        None
    };

    let validated_path = if require_bin {
        bin.as_path()
    } else {
        kernel_elf
    };
    validate_header(head_data, head_addr, load_end_addr, code_end_addr, bin_len).with_context(
        || {
            format!(
                "invalid {arch_label} Image header in {}",
                validated_path.display()
            )
        },
    )?;
    println!(
        "[axbuild] validated {arch_label} Image header: {}",
        validated_path.display()
    );
    Ok(())
}

fn validate_linux_image_size(
    arch_label: &str,
    head: &[u8],
    head_addr: u64,
    load_end_addr: u64,
    code_end_addr: u64,
    bin_len: Option<u64>,
) -> anyhow::Result<()> {
    if load_end_addr <= head_addr {
        bail!(
            "invalid {arch_label} layout: __kernel_load_end ({load_end_addr:#x}) <= _head \
             ({head_addr:#x})"
        );
    }
    if code_end_addr <= load_end_addr {
        bail!(
            "invalid {arch_label} layout: __kernel_code_end ({code_end_addr:#x}) <= \
             __kernel_load_end ({load_end_addr:#x})"
        );
    }

    let expected_image_size = code_end_addr - head_addr;
    let load_only_size = load_end_addr - head_addr;
    let image_size = u64::from_le_bytes(head[0x10..0x18].try_into().unwrap());
    if image_size != expected_image_size {
        bail!(
            "{arch_label} image_size at 0x10 is {image_size:#x}, expected __kernel_code_end - \
             _head ({expected_image_size:#x}; load-only size is {load_only_size:#x})"
        );
    }
    if let Some(len) = bin_len
        && image_size <= len
    {
        bail!(
            "{arch_label} image_size ({image_size:#x}) must exceed Image artifact size ({len:#x}) \
             to cover .bss and boot stack"
        );
    }
    Ok(())
}

fn validate_riscv_image_artifact(arch: &str, kernel_elf: &Path) -> anyhow::Result<()> {
    if arch != "riscv64" {
        return Ok(());
    }
    validate_linux_image_artifact("RISC-V", kernel_elf, true, validate_riscv_image_header)
}

fn validate_riscv_image_header(
    head: &[u8],
    head_addr: u64,
    load_end_addr: u64,
    code_end_addr: u64,
    bin_len: Option<u64>,
) -> anyhow::Result<()> {
    const TEXT_OFFSET: u64 = 0x20_0000;
    const AUIPC_T0_FIXED_BITS: u32 = 0x297;
    const JALR_ZERO_T0_FIXED_BITS: u32 = 0x0002_8067;

    if head.len() < LINUX_IMAGE_HEADER_SIZE {
        bail!(
            "image is only {} bytes, need at least {LINUX_IMAGE_HEADER_SIZE}",
            head.len()
        );
    }

    let code0 = u32::from_le_bytes(head[0..4].try_into().unwrap());
    let code1 = u32::from_le_bytes(head[4..8].try_into().unwrap());
    if code0 & 0x0fff != AUIPC_T0_FIXED_BITS {
        bail!("code0 is not `auipc t0, ...`: {code0:#010x}");
    }
    if code1 & 0x000f_ffff != JALR_ZERO_T0_FIXED_BITS {
        bail!("code1 is not `jalr zero, ...(t0)`: {code1:#010x}");
    }

    let text_offset = u64::from_le_bytes(head[0x08..0x10].try_into().unwrap());
    if text_offset != TEXT_OFFSET {
        bail!("text_offset at 0x08 is {text_offset:#x}, expected {TEXT_OFFSET:#x}");
    }
    validate_linux_image_size(
        "RISC-V",
        head,
        head_addr,
        load_end_addr,
        code_end_addr,
        bin_len,
    )?;
    if &head[0x30..0x35] != b"RISCV" {
        bail!("RISC-V magic at 0x30 is missing");
    }
    if &head[0x38..0x3c] != b"RSC\x05" {
        bail!("RISC-V magic2 at 0x38 is missing");
    }
    Ok(())
}

fn validate_aarch64_image_artifact(arch: &str, kernel_elf: &Path) -> anyhow::Result<()> {
    if arch != "aarch64" {
        return Ok(());
    }
    validate_linux_image_artifact("AArch64", kernel_elf, false, validate_aarch64_image_header)
}

fn validate_aarch64_image_header(
    head: &[u8],
    head_addr: u64,
    load_end_addr: u64,
    code_end_addr: u64,
    bin_len: Option<u64>,
) -> anyhow::Result<()> {
    if head.len() < LINUX_IMAGE_HEADER_SIZE {
        bail!(
            "AArch64 header is only {} bytes, need at least {LINUX_IMAGE_HEADER_SIZE}",
            head.len()
        );
    }
    if &head[0x38..0x3c] != b"ARM\x64" {
        bail!("AArch64 Linux Image magic `ARM\\x64` at 0x38 is missing");
    }
    validate_linux_image_size(
        "AArch64",
        head,
        head_addr,
        load_end_addr,
        code_end_addr,
        bin_len,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UimageGenerationPlan {
    source_its: PathBuf,
    rendered_its: PathBuf,
    kernel_bin: PathBuf,
    output_uimg: PathBuf,
}

fn uimage_generation_plan(
    config: &StarryConfig,
    workspace_root: &Path,
    kernel_elf: &Path,
) -> anyhow::Result<Option<UimageGenerationPlan>> {
    let Some(source_its) = &config.fit_its else {
        return Ok(None);
    };
    config.validate_resources(workspace_root)?;
    let rendered_its = temp_file_path(kernel_elf, "uimage.its")?;
    let kernel_bin = kernel_elf.with_extension("bin");
    let output_uimg = kernel_bin.with_extension("uimg");
    Ok(Some(UimageGenerationPlan {
        source_its: workspace_root.join(source_its),
        rendered_its,
        kernel_bin,
        output_uimg,
    }))
}

fn generate_uimage_from_its(
    workspace_root: &Path,
    plan: &UimageGenerationPlan,
    arch: &str,
    target: &str,
    kernel_elf: &Path,
) -> anyhow::Result<()> {
    refresh_bin(kernel_elf, &plan.kernel_bin)?;
    render_uimage_its_template(
        &plan.source_its,
        &plan.rendered_its,
        kernel_elf,
        &plan.kernel_bin,
        arch,
        target,
    )?;
    let stage = StageLog::start(format!(
        "starry uImage arch={} its={} out={}",
        arch,
        plan.source_its.display(),
        plan.output_uimg.display()
    ));
    if !command_available("mkimage") {
        bail!(
            "mkimage is required to generate {} from {}; install u-boot-tools (Debian/Ubuntu) or \
             run the build on a host that provides it",
            plan.output_uimg.display(),
            plan.source_its.display()
        );
    }
    let result = Command::new("mkimage")
        .current_dir(workspace_root)
        .args(mkimage_args_for_its(&plan.rendered_its, &plan.output_uimg))
        .exec()
        .with_context(|| format!("failed to generate {}", plan.output_uimg.display()));
    let cleanup = fs::remove_file(&plan.rendered_its)
        .with_context(|| format!("failed to remove {}", plan.rendered_its.display()));
    result?;
    cleanup?;
    stage.done();
    Ok(())
}

fn command_available(name: &str) -> bool {
    find_optional_host_binary(name).is_some()
}

fn refresh_bin(kernel_elf: &Path, bin: &Path) -> anyhow::Result<()> {
    let stage = StageLog::start(format!("starry bin refresh {}", bin.display()));
    Command::new("rust-objcopy")
        .arg("--strip-all")
        .arg("-O")
        .arg("binary")
        .arg(kernel_elf)
        .arg(bin)
        .exec()
        .with_context(|| format!("failed to refresh {}", bin.display()))?;
    stage.done();
    Ok(())
}

fn render_uimage_its_template(
    template: &Path,
    rendered: &Path,
    kernel_elf: &Path,
    kernel_bin: &Path,
    arch: &str,
    target: &str,
) -> anyhow::Result<()> {
    let content = fs::read_to_string(template)
        .with_context(|| format!("failed to read {}", template.display()))?;
    let rendered_content = content
        .replace("${kernel_bin}", &kernel_bin.display().to_string())
        .replace("${kernel_elf}", &kernel_elf.display().to_string())
        .replace("${arch}", arch)
        .replace("${target}", target);
    fs::write(rendered, rendered_content)
        .with_context(|| format!("failed to write {}", rendered.display()))
}

fn mkimage_args_for_its(rendered_its: &Path, output_uimg: &Path) -> Vec<String> {
    vec![
        "-f".to_string(),
        rendered_its.display().to_string(),
        output_uimg.display().to_string(),
    ]
}

fn temp_file_path(path: &Path, suffix: &str) -> anyhow::Result<PathBuf> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("invalid path without parent: {}", path.display()))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("invalid path filename: {}", path.display()))?;
    Ok(parent.join(format!(".{name}.{suffix}.{}.tmp", std::process::id())))
}

fn apply_starry_bin_override(cargo: &mut Cargo) -> anyhow::Result<()> {
    let Some(bin) = cargo.env.get("AXBUILD_STARRY_BIN").cloned() else {
        return Ok(());
    };
    if bin.trim().is_empty() {
        bail!("AXBUILD_STARRY_BIN must not be empty");
    }

    let mut args = Vec::with_capacity(cargo.args.len() + 2);
    let mut iter = cargo.args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--bin" {
            let _ = iter.next();
            continue;
        }
        args.push(arg.clone());
    }
    cargo.bin = Some(bin);
    cargo.args = args;
    Ok(())
}

fn ensure_starry_bin_arg(
    args: &mut Vec<String>,
    package: &str,
    metadata: &Metadata,
) -> anyhow::Result<()> {
    if args.iter().any(|arg| arg == "--bin") {
        return Ok(());
    }

    if package_has_bin_named(package, package, metadata)? {
        args.push("--bin".to_string());
        args.push(package.to_string());
    }

    Ok(())
}

fn package_has_bin_named(
    package: &str,
    bin_name: &str,
    metadata: &Metadata,
) -> anyhow::Result<bool> {
    let package_info = metadata
        .packages
        .iter()
        .find(|pkg| metadata.workspace_members.contains(&pkg.id) && pkg.name == package)
        .ok_or_else(|| anyhow::anyhow!("workspace package `{package}` not found"))?;

    Ok(package_info.targets.iter().any(|target| {
        target.name == bin_name
            && target
                .kind
                .iter()
                .any(|kind| matches!(kind, cargo_metadata::TargetKind::Bin))
    }))
}

struct StageLog {
    name: String,
    started: Instant,
}

impl StageLog {
    fn start(name: impl Into<String>) -> Self {
        let name = name.into();
        println!("[axbuild] {name} ...");
        Self {
            name,
            started: Instant::now(),
        }
    }

    fn done(self) {
        println!(
            "[axbuild] {} ... done ({:.2?})",
            self.name,
            self.started.elapsed()
        );
    }
}

#[cfg(test)]
mod tests;
