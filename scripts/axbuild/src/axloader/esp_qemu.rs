//! Exercise local ELF handoff with EDK II, without an OTA disk or network.
use std::{fs, path::Path};

use anyhow::{Context, ensure};
use object::{Object, ObjectSection, ObjectSymbol};
use ostool::ovmf::Arch;
use regex::Regex;
use tokio::process::Command;

use super::OvmfFirmware;
use crate::{
    context::{AppContext, BuildCliArgs, RequestEnvironment, WorkspaceContext},
    execution::qemu::scaled_timeout_secs,
    support::process::{output_tail, run_process},
};

const QEMU: &str = "qemu-system-riscv64";
const ENTRY: &str = "RISC-V64 UEFI kernel entry.";
const CMDLINE: &str = "riscv-uefi-smoke=1";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    Flat,
    Runtime,
    Reject,
}

pub(super) async fn test(
    workspace: &WorkspaceContext,
    loader: &Path,
    firmware: Option<OvmfFirmware>,
) -> anyhow::Result<()> {
    let firmware = match firmware {
        Some(pair) => pair,
        None => OvmfFirmware::fetch(Arch::Riscv64).await?,
    };
    let root = workspace.axbuild_artifact_dir().join("arceos-riscv64-uefi");
    fs::create_dir_all(&root)?;
    let mut app = AppContext::from_workspace_root(workspace.root(), Some(workspace.target_dir()))?;
    let fixtures = workspace
        .root()
        .join("bootloader/axloader/test-payloads/riscv64-efi");
    for (case, config) in [
        (Case::Flat, "build-flat.toml"),
        (Case::Runtime, "build-runtime.toml"),
    ] {
        let mut bytes = build_kernel(&mut app, &fixtures.join(config)).await?;
        let elf = object::File::parse(&*bytes)?;
        let link = elf
            .symbol_by_name("_head")
            .context("missing kernel base")?
            .address();
        run_case(workspace, &firmware, &root, loader, &bytes, case, link).await?;
        if case == Case::Runtime {
            // Exercise the same image that just completed GetTime, changing only
            // one RELATIVE target. The stack is in writable PT_LOAD memory, but
            // someboot must exclude it while executing on that very stack.
            let stack = elf
                .symbol_by_name("__cpu0_stack")
                .context("missing boot stack")?
                .address();
            let (offset, size) = elf
                .section_by_name(".rela.dyn")
                .and_then(|section| section.file_range())
                .context("missing RELA")?;
            ensure!(size >= 24, "missing ELF64 Rela record");
            let record = bytes
                .get_mut(usize::try_from(offset)?..)
                .and_then(|data| data.get_mut(..24))
                .context("truncated RELA")?;
            ensure!(
                record[8..16] == 3u64.to_le_bytes(),
                "expected R_RISCV_RELATIVE"
            );
            record[..8].copy_from_slice(&stack.to_le_bytes());
            run_case(
                workspace,
                &firmware,
                &root,
                loader,
                &bytes,
                Case::Reject,
                link,
            )
            .await?;
        }
    }
    Ok(())
}

async fn build_kernel(app: &mut AppContext, config: &Path) -> anyhow::Result<Vec<u8>> {
    // The payload config owns its features. Do not inherit or save CLI selections.
    let input = crate::build::load_config_input(app.workspace_root(), Some(config), None)?;
    let (request, _) = app.prepare_arceos_request_from_input(
        BuildCliArgs::default(),
        input,
        RequestEnvironment {
            runtime: ax_config::RuntimeEnv::capture()?,
            features: Vec::new(),
        },
        None,
        None,
    )?;
    let cargo = crate::arceos::build::load_cargo_config(&request, app.workspace_context())?;
    let output = app.build(cargo, config.to_path_buf()).await?;
    fs::read(output.elf_path()).with_context(|| format!("read {}", output.elf_path().display()))
}

async fn run_case(
    workspace: &WorkspaceContext,
    firmware: &OvmfFirmware,
    root: &Path,
    loader: &Path,
    bytes: &[u8],
    case: Case,
    link: u64,
) -> anyhow::Result<()> {
    let run = tempfile::Builder::new()
        .prefix("run-")
        .tempdir_in(root)?
        .keep();
    println!("RISC-V UEFI QEMU artifacts: {}", run.display());
    let boot = run.join("esp/EFI/BOOT");
    fs::create_dir_all(&boot)?;
    fs::copy(loader, boot.join("BOOTRISCV64.EFI"))?;
    fs::write(boot.join("kernel.elf"), bytes)?;
    // After the rejected ELF returns, try a slot with no state records.
    // It must not re-enter the stale kernel left on the same ESP.
    let startup = if case == Case::Reject {
        let slots = run.join("esp/EFI/AXLOADER");
        fs::create_dir_all(&slots)?;
        fs::copy(loader, slots.join("A.EFI"))?;
        "fs0:\\EFI\\AXLOADER\\A.EFI\r\nreset -s\r\n"
    } else {
        "reset -s\r\n"
    };
    fs::write(run.join("esp/startup.nsh"), startup)?;
    let cmdline = if case == Case::Flat {
        crate::image::pack_initramfs_dir(
            &workspace.root().join("test-suit/host-initramfs"),
            &boot.join("initramfs.cpio"),
        )?;
        CMDLINE.to_owned()
    } else {
        format!("{CMDLINE} earlycon=uart8250,mmio,0x10000000")
    };
    fs::write(boot.join("cmdline.txt"), format!("{cmdline}\n"))?;
    // Keep host paths out of QEMU's comma-separated drive options. Create
    // writable NVRAM even when the firmware template is installed read-only.
    fs::copy(firmware.code(), run.join("code.fd"))?;
    std::io::copy(
        &mut fs::File::open(firmware.vars())?,
        &mut fs::File::create(run.join("vars.fd"))?,
    )?;
    let path = run.join("serial.log");
    let serial = fs::File::create(&path)?;
    let result = boot_qemu(&run, serial).await;
    let bytes = fs::read(&path)?;
    let log = String::from_utf8_lossy(&bytes);
    result
        .and_then(|()| check_serial(&log, case, link))
        .with_context(|| format!("{} tail:\n{}", path.display(), output_tail(&log, 4096)))
}

async fn boot_qemu(run: &Path, serial: fs::File) -> anyhow::Result<()> {
    let mut command = Command::new(QEMU);
    command
        .current_dir(run)
        .args([
            "-machine",
            "virt,acpi=off",
            "-m",
            "1G",
            "-smp",
            "1",
            "-display",
            "none",
            "-serial",
            "stdio",
            "-monitor",
            "none",
            "-nic",
            "none",
            "-no-reboot",
            "-drive",
            "if=pflash,format=raw,unit=0,readonly=on,file=code.fd",
            "-drive",
            "if=pflash,format=raw,unit=1,file=vars.fd",
            "-drive",
            "id=esp,if=none,format=raw,readonly=on,file=fat:ro:esp",
            "-device",
            "virtio-blk-pci,drive=esp",
        ])
        .stdout(serial.try_clone()?)
        .stderr(serial);
    run_process(&mut command, scaled_timeout_secs(90), QEMU).await
}

fn check_serial(log: &str, case: Case, link: u64) -> anyhow::Result<()> {
    ensure!(
        !Regex::new(r"(?i)ARCEOS_PANIC|\bpanic(?:ked)?\b")?.is_match(log),
        "kernel panic"
    );
    let loaded = log
        .split_once("elf_loaded: load=0x")
        .context("axloader did not load the ELF")?
        .1;
    if case == Case::Reject {
        let (_, returned) = loaded
            .split_once("kernel_entry_returned: LOAD_ERROR")
            .context("kernel did not return EFI_LOAD_ERROR")?;
        let rejected = Regex::new(
            r#"BdsDxe: failed to start Boot[0-9a-fA-F]{4}\s+"UEFI Misc Device"[^\n]*(?:\n[^\n]*)?: Load Error"#,
        )?;
        ensure!(
            !log.contains(ENTRY) && rejected.is_match(returned),
            "expected firmware to report the rejected kernel"
        );
        println!("Firmware received Load Error from the kernel entry");
        ensure!(
            returned.contains("loader_ota_open_failed: COMPROMISED_DATA")
                && !returned.contains("elf_loaded:")
                && !returned.contains("loader_network_backend:"),
            "invalid A/B slot did not stop before standalone boot"
        );
        return Ok(());
    }
    let base = u64::from_str_radix(
        loaded
            .split_whitespace()
            .next()
            .context("missing load address")?,
        16,
    )?;
    let offset = base.wrapping_sub(link);
    ensure!(
        (offset == 0) == (case == Case::Flat),
        "unexpected kernel load bias {offset:#x}"
    );
    let mut lines = loaded.lines().map(str::trim);
    let mut expect = |marker: &str| -> anyhow::Result<()> {
        ensure!(
            lines.any(|line| line == marker),
            "missing ordered kernel marker {marker:?}"
        );
        println!("{marker}");
        Ok(())
    };
    expect(ENTRY)?;
    expect("Exiting UEFI boot services...")?;
    expect(&format!("VM Load @PA:{base:#x}"))?;
    expect(&format!("VM Load Offset: {offset:#x}"))?;
    if case == Case::Flat {
        expect("BOOT_RESOURCES_PASSED")?;
        expect(&format!("HOST_CMDLINE: {CMDLINE}"))?;
        expect("HOST_INITRAMFS_PASSED")?;
        expect("Hello, world!")?;
    } else {
        let aliases =
            Regex::new(r"(?m)^Console\s+: \[(0x[0-9a-f]+), .*? -> \[0x0*10000000, 0x0*10001000\)")?
                .captures_iter(log)
                .map(|c| u64::from_str_radix(&c[1][2..], 16))
                .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
        ensure!(
            aliases == [0x10000000, 0xffffffc010000000].into(),
            "missing UART identity or direct mapping"
        );
        expect("EARLY_UART_REBOUND phys=0x10000000 virt=0xffffffc010000000 len=0x7")?;
        expect("UEFI_RUNTIME_SERVICES_PASSED")?;
    }
    Ok(())
}
