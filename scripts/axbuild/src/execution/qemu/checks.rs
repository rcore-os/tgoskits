//! Execute caller-owned checks while retaining one QEMU and serial lifetime.
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use ostool::run::qemu::QemuConfig;

use crate::execution::{
    case::TestQemuCase,
    serial_checks::{SerialChecks, SerialMonitor},
};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct QmpStep {
    subcase: Option<String>,
    ready_regex: String,
    commands: Vec<super::control::QmpCommand>,
}

fn selected_qmp_steps(steps: Vec<QmpStep>, case: &TestQemuCase) -> Result<Vec<QmpStep>> {
    for step in &steps {
        regex::Regex::new(&step.ready_regex).context("invalid QMP readiness pattern")?;
        anyhow::ensure!(
            !step.ready_regex.is_empty() && !step.commands.is_empty(),
            "empty QMP interaction"
        );
        for command in &step.commands {
            anyhow::ensure!(
                !command.execute.is_empty() && command.arguments.is_object(),
                "invalid QMP interaction command"
            );
        }
        if let Some(name) = &step.subcase {
            anyhow::ensure!(
                case.subcases.iter().any(|subcase| &subcase.name == name),
                "unknown QMP interaction subcase {name} in {}",
                case.qemu_config_path.display()
            );
        }
    }
    Ok(steps
        .into_iter()
        .filter(|step| {
            step.subcase.as_ref().is_none_or(|name| {
                case.grouped_subcase_filter
                    .as_ref()
                    .is_none_or(|selected| selected.contains(name))
            })
        })
        .collect())
}

/// A member deadline also bounds readiness, sends and result observation.
pub(crate) fn member_deadline(start: Instant, budget: Duration, group: Instant) -> Result<Instant> {
    Ok(start
        .checked_add(budget)
        .context("member deadline overflow")?
        .min(group))
}

pub(crate) struct QemuChecks {
    monitor: Option<SerialMonitor>,
    worker: Option<JoinHandle<Result<Vec<u8>>>>,
    stop: Arc<AtomicBool>,
    check_stop: Arc<AtomicBool>,
    has_cleanup: bool,
    _directory: tempfile::TempDir,
}

impl QemuChecks {
    pub(crate) fn start(
        qemu: &mut QemuConfig,
        cleanup_seconds: u64,
        run: impl FnOnce(
            &mut SerialChecks,
            Instant,
            Arc<AtomicBool>,
            &std::path::Path,
        ) -> Result<Vec<u8>>
        + Send
        + 'static,
    ) -> Result<Self> {
        let budget = Duration::from_secs(
            qemu.timeout
                .filter(|s| *s > 0)
                .context("ordered checks require a finite group timeout")?,
        );
        let has_cleanup = cleanup_seconds != 0;
        let outer_timeout = if has_cleanup {
            // Leave time for cleanup after a group deadline and for the QMP
            // shutdown retries. Neither changes the worker's check deadline.
            Some(
                budget
                    .as_secs()
                    .checked_add(cleanup_seconds)
                    .and_then(|seconds| seconds.checked_add(25))
                    .context("QEMU cleanup allowance overflow")?,
            )
        } else {
            qemu.timeout
        };
        let directory = tempfile::tempdir()?;
        let socket = directory.path().join("serial.sock");
        let qmp: PathBuf = directory.path().join("qmp.sock");
        let argument = format!("unix:{},server=on,wait=on", socket.display());
        if let Some(i) = qemu.args.iter().position(|s| s == "-serial") {
            *qemu
                .args
                .get_mut(i + 1)
                .context("-serial requires an argument")? = argument;
        } else {
            qemu.args.extend(["-serial".into(), argument]);
        }
        qemu.args.extend([
            "-qmp".into(),
            format!("unix:{},server=on,wait=off", qmp.display()),
        ]);
        let stop = Arc::new(AtomicBool::new(false));
        let check_stop = if has_cleanup {
            Arc::new(AtomicBool::new(false))
        } else {
            stop.clone()
        };
        let (monitor, mut serial) = SerialMonitor::start(
            &socket,
            &qemu.fail_regex,
            stop.clone(),
            budget,
            has_cleanup.then(|| check_stop.clone()),
            std::io::stdout(),
        )?;
        if has_cleanup {
            // The serial monitor owns global failures so a match cannot cause
            // the process runner to kill QEMU before the case unwinds.
            qemu.fail_regex.clear();
            qemu.timeout = outer_timeout;
        }
        qemu.shell_check_steps.clear();
        let worker_stop = check_stop.clone();
        let worker = thread::spawn(move || {
            let result = (|| {
                let start = serial.connected_at()?;
                let deadline = start
                    .checked_add(budget)
                    .context("group deadline overflow")?;
                run(&mut serial, deadline, worker_stop, &qmp)
            })();
            if let Err(error) = super::control::request_qmp_quit(&qmp) {
                eprintln!("QMP shutdown: {error:#}");
            }
            result
        });
        Ok(Self {
            monitor: Some(monitor),
            worker: Some(worker),
            stop,
            check_stop,
            has_cleanup,
            _directory: directory,
        })
    }

    pub(crate) fn finish(mut self) -> Result<Vec<u8>> {
        self.check_stop.store(true, Ordering::Release);
        self.stop.store(true, Ordering::Release);
        let result = self
            .worker
            .take()
            .context("missing check worker")?
            .join()
            .map_err(|_| anyhow::anyhow!("check worker panicked"))?;
        let serial_result = self
            .monitor
            .take()
            .context("missing serial monitor")?
            .finish();
        if self.has_cleanup {
            result.and_then(|output| serial_result.map(|()| output))
        } else {
            serial_result?;
            result
        }
    }
}

impl Drop for QemuChecks {
    fn drop(&mut self) {
        self.check_stop.store(true, Ordering::Release);
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Guest-driven QMP actions or serial member budgets within one QEMU lifetime.
pub(crate) fn prepare_configured_checks(
    qemu: &mut QemuConfig,
    case: &TestQemuCase,
) -> Result<Option<QemuChecks>> {
    let path = &case.qemu_config_path;
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Group {
        name: String,
        step_count: usize,
        timeout: u64,
    }
    #[derive(serde::Deserialize)]
    struct Groups {
        #[serde(default)]
        shell_check_groups: Vec<Group>,
        #[serde(default)]
        qmp_steps: Vec<QmpStep>,
    }
    let mut groups: Groups = toml::from_str(&std::fs::read_to_string(path)?)?;
    groups.qmp_steps = selected_qmp_steps(groups.qmp_steps, case)?;
    if groups.shell_check_groups.is_empty() && groups.qmp_steps.is_empty() {
        return Ok(None);
    }
    anyhow::ensure!(
        groups.shell_check_groups.is_empty() || groups.qmp_steps.is_empty(),
        "QMP interactions cannot share explicit serial member budgets"
    );
    if !groups.qmp_steps.is_empty() {
        anyhow::ensure!(
            qemu.shell_check_steps
                .iter()
                .all(|step| step.shell_cmd.is_none() && step.timeout.is_none()),
            "QMP interactions require passive checks with the shared case deadline"
        );
        let steps = qemu.shell_check_steps.clone();
        return Ok(Some(QemuChecks::start(
            qemu,
            0,
            move |serial, deadline, stop, qmp| {
                for step in groups.qmp_steps {
                    let ready = ostool::run::ShellCheckStep {
                        success_regex: Some(vec![step.ready_regex]),
                        ..Default::default()
                    };
                    serial.run_until(&[ready], deadline)?;
                    super::control::execute_commands(qmp, &step.commands, deadline, &stop)?;
                }
                serial.run_until(&steps, deadline)?;
                Ok(Vec::new())
            },
        )?));
    }
    let mut steps = qemu.shell_check_steps.iter();
    let mut members = Vec::new();
    for group in groups.shell_check_groups {
        anyhow::ensure!(
            group.step_count > 0 && group.timeout > 0 && !group.name.trim().is_empty(),
            "invalid serial check group in {}",
            path.display()
        );
        let member: Vec<_> = steps.by_ref().take(group.step_count).cloned().collect();
        anyhow::ensure!(
            member.len() == group.step_count,
            "serial group {} exceeds declared steps",
            group.name
        );
        members.push((group.name, Duration::from_secs(group.timeout), member));
    }
    anyhow::ensure!(
        steps.next().is_none(),
        "serial groups must cover every step in {}",
        path.display()
    );
    Ok(Some(QemuChecks::start(
        qemu,
        0,
        move |serial, group_deadline, _stop, _qmp| {
            for (index, (name, budget, steps)) in members.into_iter().enumerate() {
                let start = if index == 0 {
                    serial.connected_at()?
                } else {
                    Instant::now()
                };
                serial
                    .run_until(&steps, member_deadline(start, budget, group_deadline)?)
                    .with_context(|| format!("serial member {name}"))?;
            }
            Ok(Vec::new())
        },
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::case::{TestQemuSubcase, TestQemuSubcaseKind};

    #[test]
    fn qmp_steps_follow_group_selection_and_reject_unknown_members() {
        let mut case = TestQemuCase {
            name: "group".into(),
            display_name: "group".into(),
            case_dir: PathBuf::from("fixture"),
            qemu_config_path: PathBuf::from("fixture/qemu.toml"),
            test_commands: vec!["run-fixture".into()],
            grouped_command_selection: Default::default(),
            host_http_server: None,
            subcases: ["alpha", "beta"]
                .into_iter()
                .map(|name| TestQemuSubcase {
                    name: name.into(),
                    case_dir: PathBuf::from(name),
                    kind: TestQemuSubcaseKind::C,
                })
                .collect(),
            grouped_subcase_filter: Some(["beta".into()].into()),
            ltp_case_id: None,
        };
        let step = || QmpStep {
            subcase: Some("alpha".into()),
            ready_regex: "READY".into(),
            commands: vec![super::super::control::QmpCommand {
                execute: "input-send-event".into(),
                arguments: serde_json::json!({}),
            }],
        };
        assert!(
            selected_qmp_steps(vec![step()], &case).unwrap().is_empty(),
            "an unselected member must not leave an impossible readiness wait"
        );
        case.grouped_subcase_filter = None;
        assert_eq!(selected_qmp_steps(vec![step()], &case).unwrap().len(), 1);
        let mut invalid = step();
        invalid.subcase = Some("missing".into());
        assert!(
            selected_qmp_steps(vec![invalid], &case).is_err(),
            "a misspelled declaration must fail before QEMU starts"
        );
    }

    #[test]
    fn member_budget_is_shared_by_all_phases_and_capped_by_the_group() {
        let start = Instant::now();
        let group = start + Duration::from_secs(60);
        let deadline = member_deadline(start, Duration::from_secs(10), group).unwrap();
        assert_eq!(deadline, start + Duration::from_secs(10));
        // Seven seconds consumed by readiness leave three for the probe.
        assert_eq!(
            deadline.duration_since(start + Duration::from_secs(7)),
            Duration::from_secs(3)
        );
        assert_eq!(
            member_deadline(start, Duration::from_secs(90), group).unwrap(),
            group
        );
    }
}
