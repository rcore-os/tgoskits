//! Conversion and execution helpers for Starry benchmark Linux baselines.

use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, bail, ensure};
use ostool::run::{ShellCheckStep, qemu::QemuConfig};

use crate::{
    context::LinuxQemuSpec,
    image::{config::ImageConfig, spec::ImageSpecRef, storage::Storage},
    starry::app::ArgsAppQemu,
};

// The prompt is printed only after the init script verifies `uname -s`, so one
// shell-check step gates both Linux identity and shell readiness.
const LINUX_READY_PROMPT: &str = "TG_BENCH_LINUX_READY=Linux root@linux:~#";
const LINUX_KERNEL_RELEASE_PREFIX: &str = "LINUX_KERNEL_RELEASE=";
const LINUX_KERNEL_MISMATCH: &str = "TG_BENCH_LINUX_KERNEL_MISMATCH";
const LINUX_SETUP_FAILED: &str = "TG_BENCH_LINUX_SETUP_FAILED";
const LINUX_FAILURE_PATTERN: &str = r"(?m)^TG_BENCH_LINUX_(?:KERNEL_MISMATCH|SETUP_FAILED)\s*$";
// LoongArch truncates the boot command line at 512 bytes including the NUL;
// retain 128 bytes of headroom across all supported architectures.
const LINUX_KERNEL_CMDLINE_BUDGET: usize = 512 - 128;
const LINUX_INIT_PATH: &str = "/linux-init";

/// Validates the intentionally narrow benchmark QEMU selection contract.
pub(crate) fn validate_benchmark_args(args: &ArgsAppQemu) -> anyhow::Result<()> {
    ensure!(
        !args.all,
        "Starry benchmark requires one explicit benchmark/<case>, not `--all`"
    );
    ensure!(
        args.nixos_case.is_none() && !args.all_nixos_cases && !args.list_nixos_cases,
        "Starry benchmark does not accept NixOS selection controls"
    );
    ensure!(
        args.studio_request.is_none(),
        "Starry benchmark does not accept Studio submission"
    );
    ensure!(
        !args.debug,
        "Starry benchmark does not accept debugger mode"
    );

    let raw = args
        .test_case
        .as_deref()
        .context("Starry benchmark requires -t/--test-case benchmark/<case>")?;
    let case = raw.trim();
    let Some(relative) = case.strip_prefix("benchmark/") else {
        bail!("Starry benchmark requires a `benchmark/<case>` selection, got `{case}`");
    };
    ensure!(
        !relative.is_empty()
            && Path::new(case)
                .components()
                .all(|component| matches!(component, Component::Normal(_))),
        "invalid Starry benchmark case `{case}`"
    );
    Ok(())
}

/// Resolves an explicit Linux kernel or acquires the verified managed image.
pub(crate) async fn ensure_linux_kernel(
    workspace_root: &Path,
    target_dir: &Path,
    arch: &str,
    explicit: Option<PathBuf>,
) -> anyhow::Result<PathBuf> {
    if let Some(path) = explicit {
        return checked_kernel_path(path);
    }

    let mut config = ImageConfig::read_config(workspace_root, target_dir)?;
    let images_dir = target_dir.join("axbuild").join("images");
    config.extract_dir = images_dir.clone();
    let storage = Storage::new_from_config(&config).await?;
    let image_name = format!("qemu-{arch}");
    let extracted = storage
        .pull_image(ImageSpecRef::parse(&image_name), true)
        .await
        .with_context(|| format!("failed to prepare managed Linux QEMU image `{image_name}`"))?;
    let expected = images_dir.join(&image_name);
    ensure!(
        extracted == expected,
        "managed Linux QEMU image `{image_name}` extracted to {}, expected {}",
        extracted.display(),
        expected.display()
    );
    checked_kernel_path(extracted.join("linux").join("linux-qemu"))
}

fn checked_kernel_path(path: PathBuf) -> anyhow::Result<PathBuf> {
    let metadata = fs::metadata(&path)
        .with_context(|| format!("missing Linux kernel image {}", path.display()))?;
    ensure!(
        metadata.is_file() && metadata.len() > 0,
        "Linux kernel image must be a non-empty file: {}",
        path.display()
    );
    fs::canonicalize(&path)
        .with_context(|| format!("failed to resolve Linux kernel image {}", path.display()))
}

/// Converts a prepared Starry benchmark config into a direct-boot Linux config.
///
/// Hardware and workload arguments are preserved. UEFI is disabled and the
/// Starry boot payload is replaced with a direct Linux kernel command line.
pub(crate) fn linux_benchmark_config(
    arch: &str,
    source: QemuConfig,
    rootfs: &Path,
    linux_kernel: &Path,
) -> anyhow::Result<QemuConfig> {
    let spec = crate::context::linux_qemu_spec_for_arch_checked(arch)?;
    let QemuConfig {
        mut args,
        mut fail_regex,
        shell_check_steps: source_shell_check_steps,
        timeout,
        ..
    } = source;

    crate::rootfs::qemu::validate_nvme_rootfs(&args, rootfs)?;
    if !args.iter().any(|arg| arg == "-machine" || arg == "-M") {
        args.push("-machine".to_string());
        args.push(spec.machine.to_string());
    }

    let kernel = linux_kernel
        .to_str()
        .context("Linux kernel path is not valid UTF-8")?
        .to_string();
    args.push("-kernel".to_string());
    args.push(kernel);

    let cmdline = linux_kernel_cmdline(spec);
    let cmdline_bytes = cmdline.len() + 1;
    ensure!(
        cmdline_bytes <= LINUX_KERNEL_CMDLINE_BUDGET,
        "Linux kernel command line for `{arch}` is {cmdline_bytes} bytes including NUL, exceeding \
         the conservative {LINUX_KERNEL_CMDLINE_BUDGET}-byte budget"
    );
    args.push("-append".to_string());
    args.push(cmdline);

    let shell_check_steps = linux_shell_check_steps(source_shell_check_steps)?;
    if !fail_regex
        .iter()
        .any(|pattern| pattern == LINUX_FAILURE_PATTERN)
    {
        fail_regex.push(LINUX_FAILURE_PATTERN.to_string());
    }

    Ok(QemuConfig {
        args,
        uefi: false,
        to_bin: false,
        fail_regex,
        shell_check_steps,
        timeout,
        ..Default::default()
    })
}

fn linux_kernel_cmdline(spec: LinuxQemuSpec) -> String {
    let mut parts = vec![
        format!("console={}", spec.console),
        "root=/dev/nvme0n1".to_string(),
        "rw".to_string(),
        "rootwait".to_string(),
        "rootfstype=ext4".to_string(),
        "quiet".to_string(),
        "loglevel=3".to_string(),
    ];
    parts.extend(spec.kernel_args.iter().map(|arg| (*arg).to_string()));
    parts.extend([
        "init=/bin/sh".to_string(),
        "HOME=/root".to_string(),
        "USER=root".to_string(),
        "HOSTNAME=linux".to_string(),
        "TERM=linux".to_string(),
        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
        "--".to_string(),
        LINUX_INIT_PATH.to_string(),
    ]);
    parts.join(" ")
}

fn linux_init_script() -> String {
    format!(
        "#!/bin/sh\nfail() {{ printf '\\n{LINUX_SETUP_FAILED}\\n'; exit 1; }}\nmkdir -p /proc \
         /sys /dev || fail\nmount -t proc proc /proc || fail\nmount -t sysfs sysfs /sys || \
         fail\ngrep -q ' /dev devtmpfs ' /proc/mounts || mount -t devtmpfs devtmpfs /dev || \
         fail\nip link set lo up || fail\nuname -s | grep -qx Linux || {{ printf \
         '\\n{LINUX_KERNEL_MISMATCH}\\n'; exit 1; }}\nstty -echo || fail\ncd /root || \
         fail\nprintf '\\n{LINUX_KERNEL_RELEASE_PREFIX}'; uname -r\nPS1='{LINUX_READY_PROMPT} '; \
         export PS1; exec /bin/sh -i\n"
    )
}

/// Installs the Linux-only init script into a disposable benchmark rootfs copy.
pub(crate) fn install_linux_init(rootfs: &Path) -> anyhow::Result<()> {
    let overlay = tempfile::Builder::new()
        .prefix("axbuild-linux-init-")
        .tempdir()
        .context("failed to create Linux init overlay directory")?;
    let script_path = overlay.path().join(LINUX_INIT_PATH.trim_start_matches('/'));
    fs::write(&script_path, linux_init_script())
        .with_context(|| format!("failed to write {}", script_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("failed to chmod {}", script_path.display()))?;
    }
    crate::rootfs::inject::inject_overlay(rootfs, overlay.path()).with_context(|| {
        format!(
            "failed to install Linux benchmark init script in {}",
            rootfs.display()
        )
    })
}

fn linux_shell_check_steps(
    mut source_steps: Vec<ShellCheckStep>,
) -> anyhow::Result<Vec<ShellCheckStep>> {
    ensure!(
        !source_steps.is_empty(),
        "Starry benchmark QEMU config must define shell_check_steps for the Linux baseline"
    );
    ensure!(
        source_steps.iter().any(|step| step.shell_cmd.is_some()),
        "Starry benchmark Linux baseline requires an original shell_cmd"
    );
    ensure!(
        source_steps
            .last()
            .and_then(|step| step.success_regex.as_ref())
            .is_some_and(|patterns| !patterns.is_empty()),
        "Starry benchmark Linux baseline requires success_regex on the final shell_check_steps \
         entry"
    );

    ensure!(
        source_steps.iter().any(|step| step.shell_prefix.is_some()),
        "Starry benchmark Linux baseline requires an explicit shell_prefix"
    );
    for step in &mut source_steps {
        if step.shell_prefix.is_some() {
            step.shell_prefix = Some(LINUX_READY_PROMPT.to_string());
        }
        if let Some(command) = &mut step.shell_cmd {
            // Echo suppression removes the input newline as well, so print a
            // fresh line before the unchanged workload command.
            let original_command = std::mem::take(command);
            *command = format!("printf '\\n'; {original_command}");
        }
    }
    Ok(source_steps)
}

#[cfg(test)]
mod tests {
    use ostool_service::shell_check::{
        ShellCheckEvent, ShellCheckMatcher, normalize_shell_check_steps,
    };

    use super::*;

    fn option_values<'a>(args: &'a [String], option: &str) -> Vec<&'a str> {
        args.windows(2)
            .filter_map(|pair| (pair[0] == option).then_some(pair[1].as_str()))
            .collect()
    }

    fn benchmark_args(case: Option<&str>) -> ArgsAppQemu {
        ArgsAppQemu {
            all: false,
            test_case: case.map(str::to_string),
            nixos_case: None,
            all_nixos_cases: false,
            list_nixos_cases: false,
            caps: Vec::new(),
            arch: Some("x86_64".to_string()),
            qemu_config: Some("qemu-x86_64-benchmark.toml".into()),
            studio_request: None,
            debug: false,
        }
    }

    fn source_qemu(args: Vec<&str>, shell_check_steps: Vec<ShellCheckStep>) -> QemuConfig {
        QemuConfig {
            args: args.into_iter().map(str::to_string).collect(),
            uefi: true,
            to_bin: true,
            fail_regex: vec![r"(?m)^BENCH_FAILED$".to_string()],
            shell_check_steps,
            timeout: Some(60),
            ..QemuConfig::default()
        }
    }

    fn benchmark_step() -> ShellCheckStep {
        ShellCheckStep {
            shell_prefix: Some("root@starry:".to_string()),
            shell_cmd: Some("/usr/bin/benchmark-workload".to_string()),
            success_regex: Some(vec![r"(?m)^BENCH_PASSED$".to_string()]),
            fail_regex: Some(vec![r"(?m)^BENCH_FAILED$".to_string()]),
            timeout: Some(30),
        }
    }

    #[test]
    fn converts_nvme_benchmark_into_real_linux_boot_config() {
        let rootfs = Path::new("/tmp/rootfs-x86_64-alpine.img");
        let kernel = Path::new("/tmp/linux-qemu");
        let source = source_qemu(
            vec![
                "-nographic",
                "-m",
                "512M",
                "-smp",
                "4",
                "-cpu",
                "max",
                "-accel",
                "tcg,thread=multi",
                "-drive",
                "id=disk0,if=none,format=raw,file=/tmp/rootfs-x86_64-alpine.img,snapshot=on",
                "-device",
                "nvme,drive=disk0,serial=tgoskits,max_ioqpairs=64,msix_qsize=65",
            ],
            vec![benchmark_step()],
        );

        let linux = linux_benchmark_config("x86_64", source, rootfs, kernel).unwrap();

        assert!(!linux.uefi);
        assert!(!linux.to_bin);
        assert_eq!(option_values(&linux.args, "-machine"), vec!["q35"]);
        assert_eq!(
            option_values(&linux.args, "-kernel"),
            vec!["/tmp/linux-qemu"]
        );
        assert_eq!(option_values(&linux.args, "-cpu"), vec!["max"]);
        assert_eq!(
            option_values(&linux.args, "-accel"),
            vec!["tcg,thread=multi"]
        );
        assert!(linux.args.windows(2).any(|args| {
            args[0] == "-device"
                && args[1] == "nvme,drive=disk0,serial=tgoskits,max_ioqpairs=64,msix_qsize=65"
        }));
        assert!(linux.args.windows(2).any(|args| {
            args[0] == "-drive"
                && args[1]
                    == "id=disk0,if=none,format=raw,file=/tmp/rootfs-x86_64-alpine.img,snapshot=on"
        }));

        let append = option_values(&linux.args, "-append");
        assert_eq!(append.len(), 1);
        let cmdline = append[0];
        assert!(cmdline.contains("console=ttyS0"));
        assert!(cmdline.contains("root=/dev/nvme0n1"));
        assert!(cmdline.contains("init=/bin/sh"));
        assert!(cmdline.ends_with(&format!("-- {LINUX_INIT_PATH}")));
        assert!(!cmdline.contains(" -c "));
        assert!(!cmdline.contains("stty -echo"));
        assert!(!cmdline.contains("TG_BENCH_LINUX_KERNEL=Linux"));

        let init_script = linux_init_script();
        assert!(init_script.starts_with("#!/bin/sh\n"));
        assert!(init_script.contains("mount -t proc proc /proc"));
        assert!(init_script.contains("mount -t sysfs sysfs /sys"));
        assert!(init_script.contains("mount -t devtmpfs devtmpfs /dev"));
        assert!(init_script.contains("ip link set lo up"));
        assert!(init_script.contains("uname -s | grep -qx Linux"));
        assert!(init_script.contains("stty -echo"));
        assert!(init_script.contains(&format!("printf '\\n{LINUX_KERNEL_RELEASE_PREFIX}'")));
        assert!(init_script.contains(&format!("PS1='{LINUX_READY_PROMPT} '")));
        assert!(init_script.contains(LINUX_SETUP_FAILED));
        assert!(init_script.contains(LINUX_KERNEL_MISMATCH));

        assert_eq!(linux.shell_check_steps.len(), 1);
        let workload = &linux.shell_check_steps[0];
        assert_eq!(workload.shell_prefix.as_deref(), Some(LINUX_READY_PROMPT));
        assert_eq!(
            workload.shell_cmd.as_deref(),
            Some(r"printf '\n'; /usr/bin/benchmark-workload")
        );
        assert_eq!(
            workload.success_regex,
            Some(vec![r"(?m)^BENCH_PASSED$".to_string()])
        );
        assert_eq!(
            workload.fail_regex,
            Some(vec![r"(?m)^BENCH_FAILED$".to_string()])
        );
        assert_eq!(workload.timeout, Some(30));
        assert!(
            linux
                .fail_regex
                .contains(&r"(?m)^BENCH_FAILED$".to_string())
        );
        assert!(
            linux
                .fail_regex
                .contains(&LINUX_FAILURE_PATTERN.to_string())
        );

        let mut steps = linux.shell_check_steps.clone();
        let resolved = normalize_shell_check_steps(&mut steps, "Linux benchmark").unwrap();
        let mut matcher = ShellCheckMatcher::from_steps(resolved).unwrap();
        let serial = b"Booting from ROM..\x1bc\x1b[?7l\x1b[2J\
                       LINUX_KERNEL_RELEASE=6.8.0\r\n\
                       /bin/sh: can't access tty; job control turned off\r\n\
                       TG_BENCH_LINUX_READY=Linux root@linux:~# ";
        let event = matcher.observe_chunk(serial);
        let command = match event {
            ShellCheckEvent::Send(command) => command,
            other => panic!("Linux prompt was not consumed in one step: {other:?}"),
        };
        assert_eq!(
            String::from_utf8(command).unwrap(),
            "printf '\\n'; /usr/bin/benchmark-workload\n"
        );
    }

    #[test]
    fn linux_kernel_cmdline_fits_all_supported_arches() {
        for arch in ["aarch64", "x86_64", "riscv64", "loongarch64"] {
            let spec = crate::context::linux_qemu_spec_for_arch_checked(arch).unwrap();
            let cmdline = linux_kernel_cmdline(spec);
            let bytes_with_nul = cmdline.len() + 1;
            assert!(
                bytes_with_nul <= LINUX_KERNEL_CMDLINE_BUDGET,
                "{arch} command line uses {bytes_with_nul} bytes including NUL, budget is \
                 {LINUX_KERNEL_CMDLINE_BUDGET}"
            );
            assert!(cmdline.ends_with(&format!("-- {LINUX_INIT_PATH}")));
        }
    }

    #[test]
    fn rejects_unverified_rootfs_wiring() {
        let rootfs = Path::new("/tmp/rootfs-x86_64-alpine.img");
        let non_nvme = source_qemu(
            vec![
                "-drive",
                "id=disk0,if=none,format=raw,file=/tmp/rootfs-x86_64-alpine.img,snapshot=on",
                "-device",
                "virtio-blk-pci,drive=disk0",
            ],
            vec![benchmark_step()],
        );

        let error =
            linux_benchmark_config("x86_64", non_nvme, rootfs, Path::new("/tmp/linux-qemu"))
                .unwrap_err()
                .to_string();

        assert!(error.contains("NVMe"), "unexpected error: {error}");

        let writable = source_qemu(
            vec![
                "-drive",
                "id=disk0,if=none,format=raw,file=/tmp/rootfs-x86_64-alpine.img,snapshot=off",
                "-device",
                "nvme,drive=disk0",
            ],
            vec![benchmark_step()],
        );
        let error =
            linux_benchmark_config("x86_64", writable, rootfs, Path::new("/tmp/linux-qemu"))
                .unwrap_err()
                .to_string();

        assert!(error.contains("snapshot=on"), "unexpected error: {error}");
    }

    #[test]
    fn rejects_missing_shell_check_contract() {
        let rootfs = Path::new("/tmp/rootfs-x86_64-alpine.img");
        let args = vec![
            "-drive",
            "id=disk0,if=none,format=raw,file=/tmp/rootfs-x86_64-alpine.img,snapshot=on",
            "-device",
            "nvme,drive=disk0",
        ];

        let empty = linux_benchmark_config(
            "x86_64",
            source_qemu(args.clone(), Vec::new()),
            rootfs,
            Path::new("/tmp/linux-qemu"),
        )
        .unwrap_err();
        assert!(empty.to_string().contains("shell_check_steps"));

        let mut incomplete = benchmark_step();
        incomplete.success_regex = None;
        let missing_success = linux_benchmark_config(
            "x86_64",
            source_qemu(args, vec![incomplete]),
            rootfs,
            Path::new("/tmp/linux-qemu"),
        )
        .unwrap_err();
        assert!(missing_success.to_string().contains("success_regex"));
    }

    #[test]
    fn benchmark_selection_requires_one_explicit_benchmark_case() {
        assert!(
            validate_benchmark_args(&benchmark_args(Some("benchmark/qemu/ltp-hackbench"))).is_ok()
        );

        let mut all = benchmark_args(Some("benchmark/qemu/ltp-hackbench"));
        all.all = true;
        assert!(validate_benchmark_args(&all).is_err());

        assert!(validate_benchmark_args(&benchmark_args(Some("qemu/ltp-hackbench"))).is_err());

        let mut studio = benchmark_args(Some("benchmark/qemu/ltp-hackbench"));
        studio.studio_request = Some("/tmp/request.json".into());
        assert!(validate_benchmark_args(&studio).is_err());
    }
}
