//! Read-only feasibility evidence. Environment values never enter a suite plan.
use std::{collections::BTreeSet, fs, path::Path};

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{Case, Target, policy::Policy};
use crate::support::process::find_optional_host_binary;

#[derive(Default)]
pub(crate) struct EnvEvidence(BTreeSet<String>);

impl EnvEvidence {
    pub(crate) fn capture() -> Self {
        Self::from_vars(std::env::vars_os())
    }

    pub(crate) fn missing(&self, names: &BTreeSet<String>) -> Vec<String> {
        names.difference(&self.0).cloned().collect()
    }

    pub(super) fn from_vars(
        vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    ) -> Self {
        Self(
            vars.into_iter()
                .filter(|(_, value)| !value.is_empty())
                .filter_map(|(key, _)| key.into_string().ok())
                .collect(),
        )
    }
}

#[derive(Default)]
pub(super) struct HostEvidence {
    pub env: EnvEvidence,
    qemu: bool,
    user_qemu: bool,
    rust_lld: bool,
    kvm: bool,
    cpu_flags: BTreeSet<String>,
    allowed_cpus: BTreeSet<usize>,
    lvz: bool,
    tun: bool,
    vfio: bool,
}

impl HostEvidence {
    pub(super) fn capture(target: &Target) -> Self {
        let env = EnvEvidence::capture();
        if target.env != "qemu" {
            return Self {
                env,
                ..Self::default()
            };
        }
        let lvz =
            target.name == "loongarch64" && crate::context::find_loongarch_qemu_dir().is_some();
        let binary = format!("qemu-system-{}", target.name);
        let qemu = lvz || find_optional_host_binary(&binary).is_some();
        let user_qemu = crate::context::cross_compile_spec_for_arch_checked(&target.name)
            .is_ok_and(|spec| {
                spec.qemu_user_binaries
                    .iter()
                    .any(|name| find_optional_host_binary(name).is_some())
            });
        let rust_lld = find_optional_host_binary("rust-lld").is_some();
        let cpu_flags = if cfg!(target_os = "linux") && target.name == "x86_64" {
            fs::read_to_string("/proc/cpuinfo")
                .unwrap_or_default()
                .split_ascii_whitespace()
                .filter(|flag| matches!(*flag, "vmx" | "svm"))
                .map(str::to_owned)
                .collect()
        } else {
            BTreeSet::new()
        };
        Self {
            env,
            qemu,
            user_qemu,
            rust_lld,
            kvm: device_access(c"/dev/kvm"),
            cpu_flags,
            allowed_cpus: crate::execution::qemu::allowed_host_cpus().unwrap_or_default(),
            lvz,
            tun: device_access(c"/dev/net/tun"),
            vfio: device_access(c"/dev/vfio/vfio"),
        }
    }

    #[cfg(test)]
    pub(super) fn with_environment(env: EnvEvidence) -> Self {
        Self {
            env,
            ..Self::default()
        }
    }

    pub(super) fn blockers(&self, target: &Target, case: &Case, policy: &Policy) -> Vec<String> {
        let mut blocked = Vec::new();
        let missing = self.env.missing(&policy.required_env);
        if !missing.is_empty() {
            blocked.push(format!(
                "missing required environment: {}",
                missing.join(", ")
            ));
        }
        if target.env == "qemu" {
            if case.run.is_some() && !self.qemu {
                blocked.push(format!("missing qemu-system-{} in PATH", target.name));
            } else if case.run.is_none() {
                if !self.user_qemu {
                    blocked.push(format!(
                        "missing QEMU user-mode emulator for {}",
                        target.name
                    ));
                }
                if !self.rust_lld {
                    blocked.push("missing rust-lld in PATH".into());
                }
            }
            if policy
                .requires
                .iter()
                .any(|name| matches!(name.as_str(), "vmx" | "svm" | "kvm"))
                && !self.kvm
            {
                blocked.push("missing accessible /dev/kvm on Linux".into());
            }
            for feature in ["vmx", "svm"] {
                if policy.requires.contains(feature) && !self.cpu_flags.contains(feature) {
                    blocked.push(format!(
                        "missing {feature} host CPU support; select the proper --resource"
                    ));
                }
            }
            if policy.requires.contains("lvz") && !self.lvz {
                blocked.push(
                    "LVZ needs the dedicated LoongArch QEMU (set AXBUILD_QEMU_SYSTEM_LOONGARCH64)"
                        .into(),
                );
            }
            if policy.requires.contains("host-network") && !self.tun {
                blocked.push("QEMU tap/bridge needs access to /dev/net/tun".into());
            }
            if policy.requires.contains("host-device") && !self.vfio {
                blocked.push("QEMU VFIO needs access to /dev/vfio/vfio".into());
            }
            if !case
                .host_cpu_affinity
                .iter()
                .all(|cpu| self.allowed_cpus.contains(cpu))
            {
                blocked.push(format!(
                    "Linux host CPU affinity needs allowed CPU(s) {:?}",
                    case.host_cpu_affinity
                ));
            }
        }
        blocked.extend(
            case.host_files
                .iter()
                .filter(|file| !file.is_file())
                .map(|file| format!("missing required runtime input {}", file.display())),
        );
        blocked
    }
}

#[derive(Deserialize)]
struct Runtime {
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    standalone: bool,
    success_regex: Option<Vec<String>>,
    #[serde(default)]
    shell_check_steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    success_regex: Option<Vec<String>>,
}

/// Read metadata only; preserve adapters' separate completion protocols.
pub(super) fn apply_runtime_policy(
    target: &Target,
    case: &mut Case,
    policy: &mut Policy,
) -> Result<()> {
    let Some(path) = &case.run else {
        return Ok(());
    };
    let runtime: Runtime = toml::from_str(&fs::read_to_string(path)?)
        .with_context(|| format!("failed to parse test options from {}", path.display()))?;
    case.explicit_only |= runtime.standalone;
    let has_pattern = |patterns: &Option<Vec<String>>| {
        patterns
            .as_ref()
            .is_some_and(|patterns| patterns.iter().any(|pattern| !pattern.trim().is_empty()))
    };
    case.missing_verdict |= !case.adapter_verdict
        && !has_pattern(&runtime.success_regex)
        && !runtime
            .shell_check_steps
            .iter()
            .any(|step| has_pattern(&step.success_regex));
    if (case.explicit_only || case.missing_verdict) && !policy.declared_tier {
        policy.tier = "manual".into();
    }
    if case.missing_verdict && case.skip.is_none() {
        case.skip = Some("runtime has no automated success check".into());
    }
    if target.env == "qemu" {
        apply_qemu_requirements(&runtime.args, policy);
    }
    Ok(())
}

/// Infer restrictions from host-facing QEMU options, not from guest commands.
fn apply_qemu_requirements(args: &[String], policy: &mut Policy) {
    for capability in qemu_capabilities(args) {
        if capability != "kvm"
            || !policy
                .requires
                .iter()
                .any(|requirement| matches!(requirement.as_str(), "vmx" | "svm"))
        {
            policy.requires.insert(capability.into());
        }
    }
}

fn qemu_capabilities(args: &[String]) -> BTreeSet<&'static str> {
    let mut requires = BTreeSet::new();
    for (index, arg) in args.iter().enumerate() {
        let (option, value) = arg
            .split_once('=')
            .unwrap_or_else(|| (arg.as_str(), args.get(index + 1).map_or("", String::as_str)));
        let driver = value.split(',').next().unwrap_or("");
        match option {
            "-enable-kvm" => {
                requires.insert("kvm");
            }
            "-accel" if driver == "kvm" => {
                requires.insert("kvm");
            }
            "-machine" | "-M" if value.split(',').any(|arg| arg == "accel=kvm") => {
                requires.insert("kvm");
            }
            "-netdev" | "-nic" if matches!(driver, "tap" | "bridge") => {
                requires.insert("host-network");
            }
            "-device" if matches!(driver, "vfio-pci" | "vfio-platform") => {
                requires.insert("host-device");
            }
            _ => {}
        }
    }
    requires
}

fn device_access(path: &std::ffi::CStr) -> bool {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: The path is a static, NUL-terminated device name; this only checks access.
        unsafe { libc::access(path.as_ptr(), libc::R_OK | libc::W_OK) == 0 }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        false
    }
}
