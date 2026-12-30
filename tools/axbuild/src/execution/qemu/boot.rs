use super::*;

// QEMU platform, firmware, CPU, and acceleration flags come from the selected TOML file. The
// helpers retained here only apply explicit test controls such as `--smp` and timeout scaling.
pub(super) struct QemuArgs<'a> {
    args: &'a [String],
}

impl<'a> QemuArgs<'a> {
    fn new(args: &'a [String]) -> Self {
        Self { args }
    }

    fn option_position(&self, option: &str) -> Option<usize> {
        self.args.iter().position(|arg| arg == option)
    }

    fn option_count(&self, option: &str) -> usize {
        self.args
            .iter()
            .filter(|arg| arg.as_str() == option)
            .count()
    }

    fn option_value(&self, option: &str) -> Option<&str> {
        let index = self.option_position(option)?;
        self.args.get(index + 1).map(String::as_str)
    }
}

pub(super) struct QemuArgsMut<'a> {
    args: &'a mut Vec<String>,
}

impl<'a> QemuArgsMut<'a> {
    fn new(args: &'a mut Vec<String>) -> Self {
        Self { args }
    }

    fn set_option_value(&mut self, option: &str, value: String) {
        if let Some(index) = self.args.iter().position(|arg| arg == option) {
            if let Some(existing) = self.args.get_mut(index + 1) {
                *existing = value;
            } else {
                self.args.push(value);
            }
            return;
        }

        self.args.push(option.to_string());
        self.args.push(value);
    }
}

pub(crate) fn apply_smp_qemu_arg(qemu: &mut QemuConfig, smp: Option<usize>) {
    let Some(cpu_num) = smp else {
        return;
    };

    QemuArgsMut::new(&mut qemu.args).set_option_value("-smp", cpu_num.to_string());
}

pub(crate) fn smp_from_qemu_arg(qemu: &QemuConfig) -> Option<usize> {
    let args = QemuArgs::new(&qemu.args);
    let value = args.option_value("-smp")?;
    parse_smp_qemu_value(value)
}

/// Resolves and normalizes QEMU `-smp` arguments shared by planning and execution.
///
/// Structural validation runs before any mutation: duplicate `-smp` options or a
/// `-smp` option without a value (at the end of `qemu.args` or immediately
/// followed by another option starting with `-`) fail explicitly without
/// modifying `qemu.args`, even when `explicit_smp` is set.
///
/// Priority:
/// 1. Explicit CLI override (`explicit_smp`), replacing or appending `-smp`.
/// 2. Explicit `-smp` already present in `qemu.args`, preserved verbatim while
///    parsing its guest CPU count; malformed values fail explicitly instead of
///    being silently overwritten.
/// 3. Build `max_cpu_num`, or `1` when neither is configured.
pub(crate) fn resolve_smp_qemu_arg(
    qemu: &mut QemuConfig,
    explicit_smp: Option<usize>,
    max_cpu_num: Option<usize>,
) -> anyhow::Result<usize> {
    {
        let args = QemuArgs::new(&qemu.args);
        let smp_count = args.option_count("-smp");
        if smp_count > 1 {
            bail!("QEMU config contains duplicate `-smp` options");
        }
        if smp_count == 1 {
            match args.option_value("-smp") {
                None => bail!("QEMU config `-smp` option is missing a value"),
                Some(raw) if raw.starts_with('-') => {
                    bail!("QEMU config `-smp` option is missing a value before `{raw}`");
                }
                Some(raw) if explicit_smp.is_none() => {
                    let Some(cpu_num) = parse_smp_qemu_value(raw) else {
                        bail!(
                            "invalid QEMU `-smp` argument `{raw}`: unable to parse guest CPU count"
                        );
                    };
                    return Ok(cpu_num);
                }
                Some(_) => {}
            }
        }
    }

    if let Some(cpu_num) = explicit_smp {
        anyhow::ensure!(
            cpu_num > 0,
            "explicit QEMU `-smp` CPU count must be greater than zero"
        );
        apply_smp_qemu_arg(qemu, Some(cpu_num));
        return Ok(cpu_num);
    }

    let guest_cpus = max_cpu_num.unwrap_or(1);
    anyhow::ensure!(
        guest_cpus > 0,
        "fallback QEMU `-smp` CPU count must be greater than zero"
    );
    apply_smp_qemu_arg(qemu, Some(guest_cpus));
    Ok(guest_cpus)
}

pub(super) fn parse_smp_qemu_value(value: &str) -> Option<usize> {
    let first = value.split(',').next()?;
    if let Ok(cpu_num) = first.parse::<usize>() {
        return (cpu_num > 0).then_some(cpu_num);
    }

    value.split(',').find_map(|part| {
        let cpu_num = part.strip_prefix("cpus=")?;
        cpu_num.parse::<usize>().ok().filter(|&count| count > 0)
    })
}

pub(crate) fn apply_timeout_scale(qemu: &mut QemuConfig) {
    qemu.timeout = qemu.timeout.map(scaled_timeout_secs);
}

pub(crate) fn scaled_timeout_secs(timeout: u64) -> u64 {
    if timeout == 0 {
        return timeout;
    }

    let scale = match std::env::var(TIMEOUT_SCALE_ENV) {
        Ok(value) => match value.trim().parse::<u64>() {
            Ok(scale) if scale > 1 => scale,
            Ok(_) | Err(_) => {
                eprintln!(
                    "warning: ignoring invalid {TIMEOUT_SCALE_ENV} value `{}`; expected integer > \
                     1",
                    value.trim()
                );
                return timeout;
            }
        },
        Err(_) => return timeout,
    };

    timeout.saturating_mul(scale)
}

pub(crate) fn qemu_timeout_summary(qemu: &QemuConfig) -> String {
    match qemu.timeout {
        Some(0) | None => "disabled".to_string(),
        Some(timeout) => format!("{timeout}s"),
    }
}

/// Temporarily pins the current process (and spawned QEMU child processes) to
/// the requested host CPUs on Linux, restoring the original mask on drop.
pub(crate) struct HostCpuAffinityGuard {
    #[cfg(target_os = "linux")]
    previous: Option<libc::cpu_set_t>,
}

impl HostCpuAffinityGuard {
    pub(crate) fn apply(cpus: &[usize]) -> anyhow::Result<Self> {
        if cpus.is_empty() {
            return Ok(Self {
                #[cfg(target_os = "linux")]
                previous: None,
            });
        }
        #[cfg(target_os = "linux")]
        {
            use std::mem::size_of;

            let max_cpus = libc::CPU_SETSIZE as usize;
            // SAFETY: `cpu_set_t` is a plain C bitmask initialized via `CPU_ZERO`.
            let mut previous: libc::cpu_set_t = unsafe { std::mem::zeroed() };
            // SAFETY: pid 0 targets the calling thread with a valid buffer of `size_of::<cpu_set_t>()`.
            let get_rc =
                unsafe { libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &mut previous) };
            if get_rc != 0 {
                return Err(std::io::Error::last_os_error())
                    .context("failed to read current host CPU affinity");
            }
            // SAFETY: `cpu_set_t` is initialized via `CPU_ZERO` before setting bits.
            let mut target: libc::cpu_set_t = unsafe { std::mem::zeroed() };
            // SAFETY: `target` is a valid aligned `cpu_set_t`.
            unsafe { libc::CPU_ZERO(&mut target) };
            for &cpu in cpus {
                anyhow::ensure!(
                    cpu < max_cpus,
                    "host CPU index {cpu} exceeds CPU_SETSIZE ({max_cpus})"
                );
                // SAFETY: `cpu < CPU_SETSIZE` was verified immediately above.
                unsafe { libc::CPU_SET(cpu, &mut target) };
            }
            // SAFETY: pid 0 targets the calling thread with an initialized `cpu_set_t`.
            let set_rc =
                unsafe { libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &target) };
            if set_rc != 0 {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("failed to pin host CPU affinity to {cpus:?}"));
            }
            Ok(Self {
                previous: Some(previous),
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            eprintln!(
                "warning: --host-cpu-affinity {cpus:?} is only supported on Linux; continuing \
                 without pinning"
            );
            Ok(Self {})
        }
    }
}

impl Drop for HostCpuAffinityGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(previous) = &self.previous {
            // SAFETY: `previous` was populated by a successful `sched_getaffinity` call.
            let _ = unsafe {
                libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), previous)
            };
        }
    }
}
