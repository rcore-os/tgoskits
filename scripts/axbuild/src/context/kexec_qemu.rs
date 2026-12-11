use std::{fs, path::Path};

use anyhow::Context;

/// Starry test profiles opt in explicitly; guest command lines are not selectors.
pub(crate) fn requested(path: &Path) -> anyhow::Result<bool> {
    #[derive(serde::Deserialize)]
    struct Profile {
        #[serde(default)]
        kexec_qemu: bool,
    }

    let source = fs::read_to_string(path)
        .with_context(|| format!("read Starry QEMU profile {}", path.display()))?;
    let profile: Profile = toml::from_str(&source)
        .with_context(|| format!("parse Starry QEMU profile {}", path.display()))?;
    Ok(profile.kexec_qemu)
}

#[cfg(target_os = "linux")]
pub(super) use linux::prepare;

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        borrow::Cow,
        collections::BTreeMap,
        env,
        ffi::OsStr,
        fmt::Write as _,
        fs::{self, File, Permissions},
        io,
        os::unix::fs::{MetadataExt as _, PermissionsExt as _},
        path::{Path, PathBuf},
        process::Command,
    };

    use anyhow::{Context, bail, ensure};
    use ostool::run::qemu::QemuConfig;
    use sha2::{Digest, Sha256};

    // This Nix output is rooted in the 11.1.2 release. The exact backend ELFs
    // both tail-call fw_cfg_dma_transfer from fw_cfg_dma_mem_write, as in:
    // https://github.com/qemu/qemu/blob/v11.1.2/hw/nvram/fw_cfg.c#L334-L465
    // The transfer completes the descriptor, data copy, and status write inline.
    const QEMU_PACKAGE: &str = "/nix/store/c1qqfhwjfxrg1cr7cngz02f5a5bz1f7z-qemu-11.1.2";
    const QEMU_VERSION: &[u8] = b"QEMU emulator version 11.1.2";
    const NVME: &str = "nvme,serial=deadbeef,drive=nvm,max_ioqpairs=64,msix_qsize=65";
    const OPENSBI: &str = "share/qemu/opensbi-riscv64-generic-fw_dynamic.bin";

    #[derive(Clone, Copy)]
    enum Machine {
        Arm,
        Riscv,
    }

    impl Machine {
        fn from_target(target: &str) -> anyhow::Result<Self> {
            let name = Path::new(target)
                .file_name()
                .and_then(OsStr::to_str)
                .unwrap_or(target);
            let name = name.strip_suffix(".json").unwrap_or(name);
            match name.split('-').next() {
                Some("aarch64") => Ok(Self::Arm),
                Some("riscv64gc" | "riscv64") => Ok(Self::Riscv),
                _ => bail!("unsupported target {target}"),
            }
        }

        fn program(self) -> &'static str {
            match self {
                Self::Arm => "qemu-system-aarch64",
                Self::Riscv => "qemu-system-riscv64",
            }
        }

        fn cpu(self) -> &'static str {
            match self {
                Self::Arm => "cortex-a53",
                Self::Riscv => "rv64",
            }
        }

        fn select_backend(self, path: &OsStr) -> anyhow::Result<PathBuf> {
            let package = Path::new(QEMU_PACKAGE);
            let expected = package.join("bin").join(self.program());
            // The approved Nix store path is the explicit backend source:
            // prefer it directly so PATH contents cannot shadow the pinned
            // emulator. The PATH lookup stays as a diagnostic for hosts that
            // have not provisioned the approved package yet.
            let selected = if expected.is_file() {
                expected.clone()
            } else {
                let found = find_executable(path, self.program())?;
                ensure!(
                    found == expected,
                    "{found:?} is not the approved {expected:?}; provision QEMU 11.1.2 at the \
                     approved store path"
                );
                found
            };

            // Nix's public entry is a launcher. Check it and the real emulator,
            // then bypass the launcher and run that exact emulator ourselves.
            let backend = selected.with_file_name(format!(".{}-wrapped", self.program()));
            let (entry_digest, backend_digest) = match self {
                Self::Arm => (
                    "3a8dbac4a5f2d41ad6d9f412d2a34b22f6af1e635bab8b1268698aa0c1396b5d",
                    "dc50928a774d4d37a4aafbe126f3bd01f026250feb0416b7566bf30a1c7ef7aa",
                ),
                Self::Riscv => (
                    "9597208ca7caa6a3d634d02cae92da0dbf06b41ad764b0e380727c33332c2998",
                    "aeee96b2d3ec4e8d9614ff585d51050c199f3addc7f01869b770b06995a432e7",
                ),
            };
            verify_file(&selected, entry_digest)?;
            verify_file(&backend, backend_digest)?;
            if matches!(self, Self::Riscv) {
                verify_file(
                    &package.join(OPENSBI),
                    "894e2aef99590fc07ec6c60ab00282b8bc5d5d5bb2a1d0c6ada0c52df24274c0",
                )?;
            }
            let version = Command::new(&backend)
                .env_clear()
                .arg("--version")
                .output()?;
            ensure!(
                version.status.success()
                    && version.stdout.split(|&b| b == b'\n').next() == Some(QEMU_VERSION),
                "{backend:?} did not report the approved QEMU 11.1.2 version"
            );
            Ok(backend)
        }

        fn command_args(self, qemu: &QemuConfig) -> anyhow::Result<Vec<String>> {
            ensure!(
                !qemu.uefi && qemu.to_bin,
                "requires direct FDT boot from a raw kernel image"
            );
            let mut opts = BTreeMap::new();
            let mut args = qemu.args.iter().map(String::as_str);
            while let Some(key) = args.next() {
                let value = match key {
                    "-nographic" | "-no-reboot" => "",
                    "-machine" | "-cpu" | "-smp" | "-m" | "-nic" | "-monitor" | "-device"
                    | "-drive" => args
                        .next()
                        .with_context(|| format!("missing value for {key}"))?,
                    _ => bail!("unsupported option {key}"),
                };
                ensure!(opts.insert(key, value).is_none(), "duplicate option {key}");
            }
            match (self, opts.get("-machine").copied()) {
                (Self::Arm, Some("virt,gic-version=2")) | (Self::Riscv, None | Some("virt")) => {}
                _ => bail!("requires virt, with GICv2 on AArch64"),
            }
            ensure!(
                opts.get("-cpu") == Some(&self.cpu()),
                "requires CPU {}",
                self.cpu()
            );
            ensure!(
                matches!(
                    opts.get("-smp"),
                    Some(&("1" | "1,maxcpus=1" | "cpus=1,maxcpus=1"))
                ),
                "requires one vCPU and maxcpus=1"
            );
            ensure!(
                opts.get("-m") == Some(&"512M"),
                "requires 512M of guest RAM"
            );
            ensure!(opts.get("-nic") == Some(&"none"), "requires -nic none");
            ensure!(
                opts.contains_key("-nographic"),
                "requires serial console on stdio"
            );
            ensure!(
                opts.get("-monitor").is_none_or(|&mode| mode == "none"),
                "requires -monitor none"
            );
            ensure!(
                opts.get("-device") == Some(&NVME),
                "requires exactly the NVMe root endpoint"
            );

            let root = nvme_root(
                opts.get("-drive")
                    .copied()
                    .context("missing NVMe root drive")?,
            )?;
            let cmdline = qemu
                .boot
                .cmdline
                .as_deref()
                .context("missing NVMe root cmdline")?;
            let mut roots = cmdline
                .split_ascii_whitespace()
                .filter(|arg| arg.starts_with("root="));
            ensure!(
                roots.next() == Some("root=/dev/nvme0n1") && roots.next().is_none(),
                "requires root=/dev/nvme0n1 exactly once"
            );

            let machine = match self {
                Self::Arm => "virt,gic-version=2,its=off,secure=off,virtualization=off,acpi=off",
                Self::Riscv => "virt,aia=none,acpi=off",
            };
            let mut args = [
                "-no-user-config",
                "-nodefaults",
                "-machine",
                machine,
                "-accel",
                "tcg",
                "-cpu",
                self.cpu(),
                "-smp",
                "cpus=1,maxcpus=1",
                "-m",
                "512M",
                "-display",
                "none",
                "-monitor",
                "none",
                "-serial",
                "stdio",
                "-nic",
                "none",
                "-no-reboot",
                "-device",
                NVME,
                "-drive",
            ]
            .map(str::to_owned)
            .to_vec();
            args.push(format!("id=nvm,if=none,format=raw,snapshot=on,file={root}"));
            if matches!(self, Self::Riscv) {
                args.extend(["-bios".into(), format!("{QEMU_PACKAGE}/{OPENSBI}")]);
            }
            Ok(args)
        }
    }

    pub(in crate::context) fn prepare(
        target: &str,
        qemu: &mut QemuConfig,
        debug: bool,
        path: &OsStr,
    ) -> anyhow::Result<tempfile::TempDir> {
        ensure!(!debug, "debugger sockets are not supported");
        let machine = Machine::from_target(target)?;
        let args = machine.command_args(qemu)?;
        let backend = machine.select_backend(path)?;
        let shim = tempfile::tempdir()?;
        let launcher = shim.path().join(machine.program());
        write_launcher(&launcher, &backend, &args, qemu)?;
        qemu.args = args;
        println!(
            "  admitted kexec QEMU 11.1.2 backend: {}",
            backend.display()
        );
        Ok(shim)
    }

    fn find_executable(path: &OsStr, program: &str) -> anyhow::Result<PathBuf> {
        for directory in env::split_paths(path) {
            let candidate = directory.join(program);
            match candidate.metadata() {
                Ok(meta) if meta.is_file() && meta.mode() & 0o111 != 0 => {
                    return candidate
                        .canonicalize()
                        .context("resolve selected QEMU entry");
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).with_context(|| format!("inspect {candidate:?}")),
            }
        }
        bail!("{program} not found in PATH");
    }

    fn verify_file(path: &Path, digest: &str) -> anyhow::Result<()> {
        let mut file = File::open(path).with_context(|| format!("open {path:?}"))?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.uid() == 0 && metadata.mode() & 0o222 == 0,
            "{path:?} is not a read-only, root-owned Nix store artifact"
        );
        ensure!(
            path.canonicalize()? == path,
            "{path:?} is not the pinned store path"
        );
        let mut hash = Sha256::new();
        io::copy(&mut file, &mut hash)?;
        ensure!(
            format!("{:x}", hash.finalize()) == digest,
            "unapproved SHA-256 for {path:?}"
        );
        Ok(())
    }

    fn nvme_root(drive: &str) -> anyhow::Result<&str> {
        let mut root = None;
        let mut keys = BTreeMap::new();
        for entry in drive.split(',') {
            let (key, value) = entry
                .split_once('=')
                .context("malformed NVMe drive property")?;
            ensure!(
                keys.insert(key, value).is_none(),
                "duplicate NVMe drive property {key}"
            );
            match (key, value) {
                ("id", "nvm") | ("if", "none") | ("format", "raw") | ("snapshot", "on") => {}
                ("file", path) if Path::new(path).is_absolute() => root = Some(path),
                _ => bail!("unsupported NVMe drive property {key}"),
            }
        }
        ensure!(
            ["id", "if", "format", "snapshot"]
                .iter()
                .all(|key| keys.contains_key(key)),
            "requires one raw NVMe root drive with snapshot=on"
        );
        root.context("missing local NVMe root image")
    }

    fn write_launcher(
        path: &Path,
        backend: &Path,
        args: &[String],
        qemu: &QemuConfig,
    ) -> anyhow::Result<()> {
        // ostool 0.32 renders the final argv privately and resolves the program
        // from PATH. This one-run launcher checks that argv before it execs the
        // exact backend; config expansion or runner-added flags cannot bypass it.
        let mut script = String::from(
            "#!/bin/sh\nreject() { echo 'kexec QEMU admission: unexpected final argv' >&2; exit \
             1; }\ncheck() {\n",
        );
        for arg in args {
            writeln!(script, "[ \"${{1-}}\" = {} ] || reject; shift", quote(arg)?)?;
        }
        script.push_str(
            "[ \"${1-}\" = -kernel ] || reject; case ${2-} in /*) ;; *) reject;; esac; shift 2\n",
        );
        if qemu.boot.initramfs.is_some() {
            script.push_str(
                "[ \"${1-}\" = -initrd ] || reject; case ${2-} in /*) ;; *) reject;; esac; shift \
                 2\n",
            );
        }
        let cmdline = qemu
            .boot
            .cmdline
            .as_deref()
            .context("missing direct boot cmdline")?;
        writeln!(
            script,
            "[ \"$#\" = 2 ] && [ \"$1\" = -append ] && [ \"$2\" = {} ] || reject",
            quote(cmdline)?
        )?;
        let backend = backend.to_str().context("non-UTF-8 QEMU backend path")?;
        writeln!(
            script,
            "}}\ncheck \"$@\"\nexec /usr/bin/env -i {} \"$@\"",
            quote(backend)?
        )?;
        fs::write(path, script)?;
        fs::set_permissions(path, Permissions::from_mode(0o500))?;
        Ok(())
    }

    fn quote(value: &str) -> anyhow::Result<Cow<'_, str>> {
        shlex::try_quote(value)
            .map_err(|error| anyhow::anyhow!("quote QEMU launch argument: {error}"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn profile(machine: Machine) -> QemuConfig {
            let mut qemu = QemuConfig {
                args: [
                    "-nic",
                    "none",
                    "-nographic",
                    "-m",
                    "512M",
                    "-cpu",
                    machine.cpu(),
                    "-smp",
                    "1",
                    "-device",
                    NVME,
                    "-drive",
                    "id=nvm,if=none,format=raw,file=/tmp/root.img,snapshot=on",
                ]
                .map(str::to_owned)
                .to_vec(),
                to_bin: true,
                ..Default::default()
            };
            if matches!(machine, Machine::Arm) {
                qemu.args
                    .extend(["-machine".into(), "virt,gic-version=2".into()]);
            }
            qemu.boot.cmdline = Some("root=/dev/nvme0n1 rw kexec".into());
            qemu
        }

        #[test]
        fn profile_builds_a_fixed_topology_or_rejects() {
            for machine in [Machine::Arm, Machine::Riscv] {
                let qemu = profile(machine);
                let args = machine.command_args(&qemu).unwrap();
                for (flag, value) in [
                    ("-smp", "cpus=1,maxcpus=1"),
                    ("-monitor", "none"),
                    ("-nic", "none"),
                ] {
                    assert!(args.windows(2).any(|pair| pair == [flag, value]));
                }
                for extra in [
                    ["-monitor", "stdio"],
                    ["-qmp", "unix:/tmp/control,server=on"],
                    ["-device", "virtio-net-pci"],
                    ["-netdev", "user,id=net0"],
                    ["-readconfig", "/tmp/extra.conf"],
                    ["-serial", "mon:stdio"],
                ] {
                    let mut rejected = qemu.clone();
                    rejected.args.extend(extra.map(str::to_owned));
                    assert!(
                        machine.command_args(&rejected).is_err(),
                        "admitted {extra:?}"
                    );
                }
                let mut rejected = qemu.clone();
                let smp = rejected.args.iter().position(|arg| arg == "-smp").unwrap();
                for cpus in ["2", "1,maxcpus=2"] {
                    rejected.args[smp + 1] = cpus.into();
                    assert!(machine.command_args(&rejected).is_err(), "admitted {cpus}");
                }
                let mut rejected = qemu;
                rejected.uefi = true;
                assert!(machine.command_args(&rejected).is_err());
            }
        }

        #[test]
        fn first_path_match_must_be_the_approved_entry() {
            let directory = tempfile::tempdir().unwrap();
            let candidate = directory.path().join(Machine::Arm.program());
            let marker = directory.path().join("spawned");
            write_sentinel(&candidate, &marker);
            let expected_bin = Path::new(QEMU_PACKAGE).join("bin");
            let paths = env::join_paths([directory.path(), &expected_bin]).unwrap();
            assert!(
                Machine::Arm
                    .select_backend(&paths)
                    .unwrap_err()
                    .to_string()
                    .contains("not the approved")
            );
            assert!(
                !marker.exists(),
                "even a plausible version banner must not admit the entry"
            );
        }

        #[test]
        fn final_runner_arguments_cannot_start_an_unapproved_machine() {
            let directory = tempfile::tempdir().unwrap();
            let launcher = directory.path().join("launcher");
            let backend = directory.path().join("sentinel");
            let marker = directory.path().join("spawned");
            write_sentinel(&backend, &marker);
            let qemu = profile(Machine::Arm);
            let mut args = Machine::Arm.command_args(&qemu).unwrap();
            write_launcher(&launcher, &backend, &args, &qemu).unwrap();
            let append = qemu.boot.cmdline.as_deref().unwrap();
            args.extend(["-kernel", "/tmp/kernel.bin", "-append", append, "-s"].map(str::to_owned));
            let output = Command::new(launcher).args(args).output().unwrap();
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected final argv"));
            assert!(!marker.exists());
        }

        fn write_sentinel(path: &Path, marker: &Path) {
            let marker = shlex::try_quote(marker.to_str().unwrap()).unwrap();
            fs::write(
                path,
                format!("#!/bin/sh\n: > {marker}\necho 'QEMU emulator version 11.1.2'\n"),
            )
            .unwrap();
            fs::set_permissions(path, Permissions::from_mode(0o500)).unwrap();
        }
    }
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[test]
    fn only_explicit_profiles_request_admission() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("qemu.toml");
        fs::write(&config, "cmdline = 'root=/dev/nvme0n1 kexec'\n").unwrap();
        assert!(!requested(&config).unwrap());
        fs::write(&config, "kexec_qemu = true\n").unwrap();
        assert!(requested(&config).unwrap());
        fs::write(&config, "kexec_qemu = 'true'\n").unwrap();
        assert!(requested(&config).is_err());
    }
}
