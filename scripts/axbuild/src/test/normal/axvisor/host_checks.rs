//! AxVisor checks retain member boundaries over one QEMU lifetime.
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use ostool::run::{ShellCheckStep, qemu::QemuConfig};

use super::{
    AxvisorQemuCase,
    host_probe::{self, HostHttpProbeOutcome},
    http_probe,
    types::{AxvisorCheckConfig, AxvisorHttpProbeConfig},
};
use crate::execution::{
    qemu::checks::{QemuChecks, member_deadline},
    serial_checks::SerialChecks,
};

pub(super) struct HostChecks(Option<QemuChecks>);
impl HostChecks {
    pub(super) fn is_configured(&self) -> bool {
        self.0.is_some()
    }
    pub(super) fn finish(self) -> Option<HostHttpProbeOutcome> {
        self.0.map(|guard| match guard.finish() {
            Ok(output) => HostHttpProbeOutcome {
                output,
                verdict: Ok(()),
            },
            Err(error) => HostHttpProbeOutcome::failed(error),
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ForwardingEndpoint {
    guest_port: u16,
    nic_model: String,
}
impl ForwardingEndpoint {
    fn from_config(config: &AxvisorHttpProbeConfig) -> Result<Self> {
        ensure!(
            config.guest_port != 0 && !config.nic_model.trim().is_empty(),
            "HTTP endpoint requires a port and NIC model"
        );
        Ok(Self {
            guest_port: config.guest_port,
            nic_model: config.nic_model.clone(),
        })
    }
    fn compatible(&self, config: &AxvisorHttpProbeConfig, path: &Path) -> Result<()> {
        let other = Self::from_config(config)?;
        ensure!(
            *self == other,
            "incompatible HTTP endpoint in {}: expected port={} nic={}, got port={} nic={}",
            path.display(),
            self.guest_port,
            self.nic_model,
            other.guest_port,
            other.nic_model
        );
        Ok(())
    }
    fn attach(&self, qemu: &mut QemuConfig) -> Result<String> {
        let port = pick_free_local_port()?;
        qemu.args.extend([
            "-netdev".into(),
            format!(
                "user,id=net0,hostfwd=tcp:127.0.0.1:{port}-:{}",
                self.guest_port
            ),
            "-device".into(),
            format!("{},netdev=net0", self.nic_model),
        ]);
        Ok(format!("127.0.0.1:{port}"))
    }
}

struct Member {
    path: PathBuf,
    prerequisite: bool,
    budget: Duration,
    steps: Vec<ShellCheckStep>,
    config: AxvisorCheckConfig,
}

pub(super) fn prepare(qemu: &mut QemuConfig, case: &AxvisorQemuCase) -> Result<HostChecks> {
    let plan = super::checks::load_selected_runtime_checks(
        &case.case.qemu_config_path,
        case.selected_checks.as_deref(),
    )?;
    let inline = load_check_config(&case.case.qemu_config_path)?;
    if plan.checks.is_empty()
        && inline.host_http_probe.is_none()
        && inline.case_cleanup_steps.is_empty()
    {
        return Ok(HostChecks(None));
    }
    let mut members = Vec::new();
    let mut resolved = qemu.shell_check_steps.iter();
    if plan.checks.is_empty() {
        members.push(Member {
            path: case.case.qemu_config_path.clone(),
            prerequisite: false,
            budget: Duration::from_secs(
                qemu.timeout
                    .filter(|s| *s > 0)
                    .context("ordered check requires a finite timeout")?,
            ),
            steps: resolved.by_ref().cloned().collect(),
            config: inline,
        });
    } else {
        for check in plan.checks {
            let seconds = check
                .document
                .get("timeout")
                .map(|v| v.as_integer().context("member timeout must be an integer"))
                .transpose()?
                .map(u64::try_from)
                .transpose()?
                .or(qemu.timeout)
                .context("check requires a finite timeout")?;
            ensure!(
                seconds > 0,
                "member timeout must be positive: {}",
                check.path.display()
            );
            let count = check
                .document
                .get("shell_check_steps")
                .and_then(toml::Value::as_array)
                .map_or(0, Vec::len);
            let steps: Vec<_> = resolved.by_ref().take(count).cloned().collect();
            ensure!(
                steps.len() == count,
                "resolved steps do not match member {}",
                check.path.display()
            );
            members.push(Member {
                config: load_check_config(&check.path)?,
                path: check.path,
                prerequisite: check.prerequisite,
                budget: Duration::from_secs(seconds),
                steps,
            });
        }
    }
    ensure!(resolved.next().is_none(), "unclaimed serial steps");
    let cleanup_seconds = cleanup_allowance(&members)?;
    let mut endpoint: Option<(ForwardingEndpoint, PathBuf)> = None;
    for member in &members {
        if let Some(config) = &member.config.host_http_probe {
            ensure!(
                config.connect_timeout_secs > 0 && config.request_timeout_secs > 0,
                "HTTP timeouts must be positive in {}",
                member.path.display()
            );
            if let Some((endpoint, first)) = &endpoint {
                endpoint
                    .compatible(config, &member.path)
                    .with_context(|| format!("first HTTP member {}", first.display()))?;
            } else {
                endpoint = Some((
                    ForwardingEndpoint::from_config(config)?,
                    member.path.clone(),
                ));
            }
        }
    }
    let address = endpoint.map(|(e, _)| e.attach(qemu)).transpose()?;
    let builtin = qemu
        .boot
        .initramfs
        .as_ref()
        .map(|p| PathBuf::from(p).with_extension("configs"));
    let guard = QemuChecks::start(
        qemu,
        cleanup_seconds,
        move |serial, deadline, stop, _qmp| {
            let context = CheckContext {
                address: address.as_deref(),
                builtin: builtin.as_deref(),
                stop,
                has_cleanup: cleanup_seconds != 0,
            };
            run_cases(serial, &members, deadline, &context)
        },
    )?;
    Ok(HostChecks(Some(guard)))
}

// The expansion orders each case's effective prerequisites just before its owner.
fn case_windows(members: &[Member]) -> impl Iterator<Item = Result<(&[Member], &Member)>> {
    members
        .split_inclusive(|member| !member.prerequisite)
        .map(|window| {
            let owner = window
                .last()
                .filter(|member| !member.prerequisite)
                .context("prerequisite without an owning case")?;
            Ok((window, owner))
        })
}

fn cleanup_allowance(members: &[Member]) -> Result<u64> {
    case_windows(members).try_fold(0_u64, |seconds, case| {
        let (window, owner) = case?;
        let cleanup = &owner.config.case_cleanup_steps;
        if cleanup.is_empty() {
            return Ok(seconds);
        }
        for command in cleanup
            .iter()
            .filter_map(|step| step.after_shell_cmd.as_deref())
        {
            let matches = window
                .iter()
                .flat_map(|member| &member.steps)
                .filter(|step| step.shell_cmd.as_deref() == Some(command))
                .count();
            ensure!(
                matches == 1,
                "cleanup guard in {} must match exactly one resolved shell command in its case \
                 window: {command:?} matched {matches}",
                owner.path.display()
            );
        }
        seconds
            .checked_add(owner.config.cleanup_timeout)
            .context("boot group cleanup allowance overflow")
    })
}

struct CheckContext<'a> {
    address: Option<&'a str>,
    builtin: Option<&'a Path>,
    stop: Arc<AtomicBool>,
    has_cleanup: bool,
}

fn run_cases(
    serial: &mut SerialChecks,
    members: &[Member],
    mut group_deadline: Instant,
    context: &CheckContext<'_>,
) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut first = true;
    for case in case_windows(members) {
        let (window, owner) = case?;
        let mut attempted = BTreeSet::new();
        let result = window.iter().try_for_each(|member| {
            let start = if first {
                first = false;
                serial.connected_at()?
            } else {
                Instant::now()
            };
            let deadline = member_deadline(start, member.budget, group_deadline)?;
            run_member(serial, member, deadline, context, &mut output, |command| {
                // SerialChecks observes the command just before its first write.
                // A failed write or assertion cannot prove the resource absent.
                if owner
                    .config
                    .case_cleanup_steps
                    .iter()
                    .any(|step| step.after_shell_cmd.as_deref() == Some(command))
                {
                    attempted.insert(command.to_owned());
                }
            })
            .with_context(|| format!("check {}", member.path.display()))
        });
        let cleanup_started = Instant::now();
        let verdict = finalize_case(result, || run_case_cleanup(serial, owner, &attempted));
        let verdict = if owner.config.case_cleanup_steps.is_empty() {
            verdict
        } else {
            verdict.and_then(|()| {
                serial.verdict()?;
                group_deadline = group_deadline
                    .checked_add(cleanup_started.elapsed())
                    .context("group deadline overflow after cleanup")?;
                Ok(())
            })
        };
        if let Err(error) = verdict {
            use std::io::Write;
            if let Err(replay_error) = std::io::stdout().write_all(&output) {
                eprintln!("replay host check output: {replay_error}");
            }
            return Err(error);
        }
    }
    Ok(output)
}

fn run_member(
    serial: &mut SerialChecks,
    member: &Member,
    deadline: Instant,
    context: &CheckContext<'_>,
    output: &mut Vec<u8>,
    on_command: impl FnMut(&str),
) -> Result<()> {
    println!(
        "[axbuild] {}: {} budget={:?}",
        if member.prerequisite {
            "prerequisite"
        } else {
            "member check"
        },
        member.path.display(),
        member.budget
    );
    serial.run_until_observed(&member.steps, deadline, on_command)?;
    if let Some(config) = &member.config.host_http_probe {
        let probe_result = (|| {
            let address = context
                .address
                .context("HTTP member has no forwarding endpoint")?;
            host_probe::wait_for_port_ready_until(
                address,
                Duration::from_secs(config.connect_timeout_secs),
                deadline,
                &context.stop,
            )?;
            let outcome = http_probe::run_until(
                address,
                config,
                member.path.parent().context("member has no directory")?,
                context.builtin,
                context.stop.clone(),
                Some(deadline),
            );
            output.extend(outcome.output);
            outcome.verdict
        })();
        // The monitor can cancel a probe on a global failure without shutting
        // down the serial reader. Report the failure, not its cancellation.
        if context.has_cleanup && context.stop.load(Ordering::Acquire) {
            serial.verdict()?;
        }
        probe_result?;
    }
    serial.verdict()
}

#[derive(Debug)]
struct CheckAndCleanupError {
    check: anyhow::Error,
    cleanup: anyhow::Error,
}

impl std::fmt::Display for CheckAndCleanupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{:#}; additionally, {:#}",
            self.check, self.cleanup
        )
    }
}

impl std::error::Error for CheckAndCleanupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.check.as_ref())
    }
}

fn finalize_case(check: Result<()>, cleanup: impl FnOnce() -> Result<()>) -> Result<()> {
    let cleanup = cleanup();
    if let Err(error) = &cleanup {
        // Still report cleanup diagnostics if QEMU itself fails to shut down.
        eprintln!("[axbuild] {error:#}");
    }
    match (check, cleanup) {
        (Err(check), Err(cleanup)) => Err(CheckAndCleanupError { check, cleanup }.into()),
        (check, cleanup) => check.and(cleanup),
    }
}

fn run_case_cleanup(
    serial: &mut SerialChecks,
    member: &Member,
    attempted: &BTreeSet<String>,
) -> Result<()> {
    if member.config.case_cleanup_steps.is_empty() {
        return Ok(());
    }
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(member.config.cleanup_timeout))
        .context("case cleanup deadline overflow")?;
    println!("[axbuild] case cleanup: {}", member.path.display());
    let steps = member
        .config
        .case_cleanup_steps
        .iter()
        .enumerate()
        .rev()
        .filter_map(|(index, cleanup)| {
            if let Some(command) = &cleanup.after_shell_cmd
                && !attempted.contains(command)
            {
                println!(
                    "[axbuild] case cleanup: skip step {index}, acquisition not attempted: \
                     {command}"
                );
                return None;
            }
            Some((index, &cleanup.step))
        });
    serial
        .run_cleanup(steps, deadline)
        .with_context(|| format!("case cleanup failed in {}", member.path.display()))
}

pub(super) fn pick_free_local_port() -> Result<u16> {
    Ok(std::net::TcpListener::bind(("127.0.0.1", 0))
        .context("pick HTTP forwarding port")?
        .local_addr()?
        .port())
}

fn load_check_config(path: &Path) -> Result<AxvisorCheckConfig> {
    let config: AxvisorCheckConfig = toml::from_str(&std::fs::read_to_string(path)?)
        .with_context(|| format!("parse AxVisor checks {}", path.display()))?;
    ensure!(
        config.case_cleanup_steps.is_empty() || config.cleanup_timeout > 0,
        "cleanup_timeout must be positive in {}",
        path.display()
    );
    Ok(config)
}

#[cfg(test)]
pub(super) fn load_axvisor_http_probe_config(
    path: &Path,
) -> Result<Option<AxvisorHttpProbeConfig>> {
    Ok(load_check_config(path)?.host_http_probe)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cleanup_config_is_opt_in_and_uses_a_short_budget() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("case.toml");
        std::fs::write(&path, "timeout = 90").unwrap();
        let legacy = load_check_config(&path).unwrap();
        assert!(legacy.case_cleanup_steps.is_empty());

        let step = "[[case_cleanup_steps]]\nshell_cmd = 'release'\nshell_prefix = 'guest>'";
        std::fs::write(&path, step).unwrap();
        let defaulted = load_check_config(&path).unwrap();
        assert_eq!(defaulted.cleanup_timeout, 5);
        assert_eq!(
            defaulted.case_cleanup_steps[0].step.shell_cmd.as_deref(),
            Some("release")
        );

        std::fs::write(&path, format!("cleanup_timeout = 2\n{step}")).unwrap();
        assert_eq!(load_check_config(&path).unwrap().cleanup_timeout, 2);
        std::fs::write(&path, format!("cleanup_timeout = 0\n{step}")).unwrap();
        assert!(load_check_config(&path).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn failed_serial_check_unwinds_in_reverse_and_preserves_the_primary_error() {
        use std::{
            io::{self, BufRead, BufReader, Write},
            os::unix::net::UnixListener,
            sync::{Arc, atomic::AtomicBool},
            thread,
        };

        use crate::execution::serial_checks::SerialMonitor;

        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("serial.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let console = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream.write_all(b"GLOBAL_FAILURE\nguest> ").unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut command = String::new();
            reader.read_line(&mut command).unwrap();
            assert_eq!(command, "release second\n");
            stream.write_all(b"RELEASE_ERROR\nguest> ").unwrap();
            command.clear();
            reader.read_line(&mut command).unwrap();
            assert_eq!(command, "release first\n");
            stream.write_all(b"FIRST_RELEASED\n").unwrap();
        });
        let (monitor, mut serial) = SerialMonitor::start(
            &socket,
            &["GLOBAL_FAILURE".into()],
            Arc::new(AtomicBool::new(false)),
            Duration::from_secs(5),
            Some(Arc::new(AtomicBool::new(false))),
            io::sink(),
        )
        .unwrap();
        let prerequisite = Member {
            path: root.path().join("prepare.toml"),
            prerequisite: true,
            budget: Duration::from_secs(5),
            steps: vec![ShellCheckStep {
                success_regex: Some(vec!["NEVER_PRINTED".into()]),
                ..Default::default()
            }],
            config: toml::from_str("").unwrap(),
        };
        let member = Member {
            path: root.path().join("case.toml"),
            prerequisite: false,
            budget: Duration::from_secs(5),
            steps: Vec::new(),
            config: toml::from_str(
                r#"
                [[case_cleanup_steps]]
                shell_prefix = "guest>"
                shell_cmd = "release first"
                success_regex = ["FIRST_RELEASED"]

                [[case_cleanup_steps]]
                shell_prefix = "guest>"
                shell_cmd = "release second"
                success_regex = ["SECOND_RELEASED"]
                fail_regex = ["RELEASE_ERROR"]
                "#,
            )
            .unwrap(),
        };
        let result = run_cases(
            &mut serial,
            &[prerequisite, member],
            Instant::now() + Duration::from_secs(5),
            &CheckContext {
                address: None,
                builtin: None,
                stop: Arc::new(AtomicBool::new(false)),
                has_cleanup: true,
            },
        );
        let error = result.unwrap_err();
        let failures = error.downcast_ref::<CheckAndCleanupError>().unwrap();
        let primary = format!("{:#}", failures.check);
        assert!(
            primary.contains("prepare.toml") && primary.contains("GLOBAL_FAILURE"),
            "{primary}"
        );
        assert!(format!("{:#}", failures.cleanup).contains("RELEASE_ERROR"));
        console.join().unwrap();
        assert!(monitor.finish().is_err());
    }

    #[test]
    fn prerequisite_cleanup_is_rejected_when_loading_the_selected_case() {
        use super::super::checks::load_runtime_checks;

        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("runtime.toml");
        std::fs::write(&runtime, "[axbuild]\nchecks=['owner.toml']\n").unwrap();
        std::fs::write(
            root.path().join("owner.toml"),
            "requires=['prepare.toml']\n[[shell_check_steps]]\nshell_cmd='owner'\n",
        )
        .unwrap();
        let prerequisite = root.path().join("prepare.toml");
        let check = "[[shell_check_steps]]\nshell_cmd='prepare'\n";
        for cleanup in ["", "case_cleanup_steps=[]\n"] {
            std::fs::write(&prerequisite, format!("{cleanup}{check}")).unwrap();
            if let Err(error) = load_runtime_checks(&runtime) {
                panic!("valid prerequisite with cleanup header {cleanup:?} rejected: {error:#}");
            }
        }

        std::fs::write(
            &prerequisite,
            format!("{check}[[case_cleanup_steps]]\nshell_cmd='release'\n"),
        )
        .unwrap();
        let error = load_runtime_checks(&runtime).err().unwrap().to_string();
        assert!(error.contains("prerequisite case_cleanup_steps"), "{error}");
        assert!(error.contains(prerequisite.to_str().unwrap()), "{error}");
    }

    fn serial_member(path: &str, prerequisite: bool, commands: &[&str]) -> Member {
        Member {
            path: path.into(),
            prerequisite,
            budget: Duration::from_secs(5),
            steps: commands
                .iter()
                .map(|&command| ShellCheckStep {
                    shell_prefix: Some("host>".into()),
                    shell_cmd: Some(command.into()),
                    success_regex: Some(vec!["CHECK_OK".into()]),
                    fail_regex: Some(vec!["CHECK_FAILED".into()]),
                    ..Default::default()
                })
                .collect(),
            config: toml::from_str("").unwrap(),
        }
    }

    #[test]
    fn cleanup_guard_must_match_once_in_its_resolved_window() {
        let mut owner = serial_member("owner.toml", false, &["run owner"]);
        owner.config = toml::from_str(
            r#"
            [[case_cleanup_steps]]
            after_shell_cmd = "acquire"
            shell_cmd = "release"
            "#,
        )
        .unwrap();
        let mut members = [
            serial_member("prepare.toml", true, &["acquire"]),
            owner,
            serial_member("other.toml", false, &["acquire"]),
        ];
        assert_eq!(cleanup_allowance(&members).unwrap(), 5);

        members[1].steps[0].shell_cmd = Some("acquire".into());
        let error = cleanup_allowance(&members).unwrap_err().to_string();
        assert!(
            error.contains("owner.toml") && error.contains("matched 2"),
            "{error}"
        );

        members[0].steps.clear();
        members[1].steps.clear();
        let error = cleanup_allowance(&members).unwrap_err().to_string();
        assert!(
            error.contains("owner.toml") && error.contains("matched 0"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn owner_unwinds_attempted_commands_on_window_failure_and_stops_the_batch() {
        use std::{
            io::{self, BufRead, BufReader, Write},
            os::unix::net::UnixListener,
            thread,
        };

        use crate::execution::serial_checks::SerialMonitor;

        let cases = [
            ("before send", Some("prepare.toml"), false, &[][..]),
            (
                "first prepare failed",
                Some("prepare.toml"),
                false,
                &[
                    ("acquire first", "CHECK_FAILED"),
                    ("release first", "RELEASED"),
                ][..],
            ),
            (
                "second prepare failed and cleanup failed",
                Some("prepare.toml"),
                true,
                &[
                    ("acquire first", "CHECK_OK"),
                    ("acquire second", "CHECK_FAILED"),
                    ("release second", "RELEASE_FAILED"),
                    ("release first", "RELEASED"),
                ][..],
            ),
            (
                "owner failed",
                Some("owner.toml"),
                false,
                &[
                    ("acquire first", "CHECK_OK"),
                    ("acquire second", "CHECK_OK"),
                    ("run owner", "CHECK_FAILED"),
                    ("release owner", "RELEASED"),
                    ("release second", "RELEASED"),
                    ("release first", "RELEASED"),
                ][..],
            ),
            (
                "cleanup failed after successful owner",
                None,
                true,
                &[
                    ("acquire first", "CHECK_OK"),
                    ("acquire second", "CHECK_OK"),
                    ("run owner", "CHECK_OK"),
                    ("release owner", "RELEASE_FAILED"),
                    ("release second", "RELEASED"),
                    ("release first", "RELEASED"),
                ][..],
            ),
        ];
        for (name, failed_member, cleanup_failed, exchange) in cases {
            let root = tempfile::tempdir().unwrap();
            let socket = root.path().join("serial.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let console = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                stream.write_all(b"host> ").unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                for (command, response) in exchange {
                    assert_eq!(lines.next().unwrap().unwrap(), *command, "{name}");
                    writeln!(stream, "{response}").unwrap();
                    write!(stream, "host> ").unwrap();
                }
                assert!(
                    lines.next().is_none(),
                    "{name}: unexpected command after cleanup"
                );
            });
            let (monitor, mut serial) = SerialMonitor::start(
                &socket,
                &[],
                Arc::new(AtomicBool::new(false)),
                Duration::from_secs(5),
                None,
                io::sink(),
            )
            .unwrap();
            let mut prerequisite =
                serial_member("prepare.toml", true, &["acquire first", "acquire second"]);
            if exchange.is_empty() {
                prerequisite.budget = Duration::ZERO;
                prerequisite.steps[0].shell_prefix = Some("not visible>".into());
            }
            let mut owner = serial_member("owner.toml", false, &["run owner"]);
            owner.config = toml::from_str(
                r#"
                [[case_cleanup_steps]]
                after_shell_cmd = "acquire first"
                shell_prefix = "host>"
                shell_cmd = "release first"
                success_regex = ["RELEASED"]
                fail_regex = ["RELEASE_FAILED"]

                [[case_cleanup_steps]]
                after_shell_cmd = "acquire second"
                shell_prefix = "host>"
                shell_cmd = "release second"
                success_regex = ["RELEASED"]
                fail_regex = ["RELEASE_FAILED"]

                [[case_cleanup_steps]]
                after_shell_cmd = "run owner"
                shell_prefix = "host>"
                shell_cmd = "release owner"
                success_regex = ["RELEASED"]
                fail_regex = ["RELEASE_FAILED"]
                "#,
            )
            .unwrap();
            let members = [
                prerequisite,
                owner,
                serial_member("next.toml", false, &["run next member"]),
            ];
            assert_eq!(cleanup_allowance(&members).unwrap(), 5);
            let result = run_cases(
                &mut serial,
                &members,
                Instant::now() + Duration::from_secs(5),
                &CheckContext {
                    address: None,
                    builtin: None,
                    stop: Arc::new(AtomicBool::new(false)),
                    has_cleanup: true,
                },
            );
            drop(serial);
            monitor.finish().unwrap();
            console.join().unwrap();

            let error = result.unwrap_err();
            let message = format!("{error:#}");
            if let Some(member) = failed_member {
                assert!(
                    message.contains(&format!("check {member}")),
                    "{name}: {message}"
                );
                let primary = if exchange.is_empty() {
                    "serial check timed out"
                } else {
                    "CHECK_FAILED"
                };
                assert!(message.contains(primary), "{name}: {message}");
            } else {
                assert!(!message.contains("CHECK_FAILED"), "{name}: {message}");
            }
            assert_eq!(
                message.contains("case cleanup failed in owner.toml")
                    && message.contains("RELEASE_FAILED"),
                cleanup_failed,
                "{name}: {message}"
            );
            assert_eq!(
                error.is::<CheckAndCleanupError>(),
                failed_member.is_some() && cleanup_failed,
                "{name}: {message}"
            );
        }
    }

    #[test]
    fn all_members_share_an_endpoint_but_keep_their_request_budgets() {
        let read = |text| toml::from_str::<AxvisorHttpProbeConfig>(text).unwrap();
        let first = read("guest_port=8080\nnic_model='virtio-net-pci'\nrequest_timeout_secs=5");
        let endpoint = ForwardingEndpoint::from_config(&first).unwrap();
        let same = read("guest_port=8080\nnic_model='virtio-net-pci'\nrequest_timeout_secs=30");
        endpoint
            .compatible(&same, Path::new("second.toml"))
            .unwrap();
        for text in ["guest_port=9090", "nic_model='e1000'", "guest_port=0"] {
            assert!(
                endpoint
                    .compatible(&read(text), Path::new("conflict.toml"))
                    .is_err()
            );
        }
    }
}

#[cfg(test)]
mod endpoint_batches {
    use super::*;
    use crate::execution::case::{GroupedCommandSelection, TestQemuCase};
    #[test]
    fn incompatible_member_endpoints_are_rejected_before_any_runtime_is_started() {
        for interactive in [false, true] {
            for other in ["guest_port=9090", "nic_model='e1000'"] {
                let root = tempfile::tempdir().unwrap();
                let path = root.path().join("qemu-aarch64.toml");
                std::fs::write(
                    &path,
                    "args=[]\ntimeout=20\n[axbuild]\nchecks=['first.toml','second.toml']",
                )
                .unwrap();
                let serial = if interactive {
                    "[[shell_check_steps]]\nshell_prefix='>'\nshell_cmd='ping'\nsuccess_regex=['OK'\
                     ]\n"
                } else {
                    ""
                };
                std::fs::write(
                    root.path().join("first.toml"),
                    format!("timeout=10\n{serial}[host_http_probe]\nguest_port=8080"),
                )
                .unwrap();
                std::fs::write(
                    root.path().join("second.toml"),
                    format!("timeout=10\n[host_http_probe]\n{other}"),
                )
                .unwrap();
                let case = AxvisorQemuCase {
                    selected_checks: None,
                    build_group: "fixture".into(),
                    build_config_path: root.path().join("build.toml"),
                    case: TestQemuCase {
                        name: "fixture".into(),
                        display_name: "fixture".into(),
                        case_dir: root.path().into(),
                        qemu_config_path: path.clone(),
                        test_commands: vec![],
                        grouped_command_selection: GroupedCommandSelection::default(),
                        host_http_server: None,
                        subcases: vec![],
                        grouped_subcase_filter: None,
                        ltp_case_id: None,
                    },
                };
                let plan = super::super::checks::load_runtime_checks(&path).unwrap();
                let steps = plan
                    .runtime
                    .get("shell_check_steps")
                    .map(|v| v.clone().try_into().unwrap())
                    .unwrap_or_default();
                let mut qemu = QemuConfig {
                    timeout: Some(20),
                    shell_check_steps: steps,
                    ..Default::default()
                };
                let error = match prepare(&mut qemu, &case) {
                    Ok(_) => panic!("conflicting endpoints accepted"),
                    Err(error) => error,
                };
                assert!(
                    format!("{error:#}").contains("incompatible HTTP endpoint"),
                    "{error:#}"
                );
                assert!(
                    qemu.args.is_empty(),
                    "endpoint mismatch must fail before attaching runtime transports"
                );
            }
        }
    }
}
