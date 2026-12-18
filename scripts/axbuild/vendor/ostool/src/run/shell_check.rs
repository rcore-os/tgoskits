use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
pub use ostool_service::shell_check::*;

use crate::{
    project::variables::{self, VariableScope},
    sterm::{TerminalHandle, WeakTerminalHandle},
};

pub(crate) fn replace_strings(step: &mut ShellCheckStep, scope: &VariableScope) -> Result<()> {
    step.shell_prefix = step
        .shell_prefix
        .as_deref()
        .map(|value| variables::expand_variables(value, scope))
        .transpose()?;
    step.shell_cmd = step
        .shell_cmd
        .as_deref()
        .map(|value| variables::expand_variables(value, scope))
        .transpose()?;
    step.success_regex = expand_patterns(step.success_regex.as_deref(), scope)?;
    step.fail_regex = expand_patterns(step.fail_regex.as_deref(), scope)?;
    Ok(())
}
fn expand_patterns(
    patterns: Option<&[String]>,
    scope: &VariableScope,
) -> Result<Option<Vec<String>>> {
    patterns
        .map(|patterns| {
            patterns
                .iter()
                .map(|pattern| variables::expand_variables(pattern, scope))
                .collect::<Result<Vec<_>>>()
        })
        .transpose()
}

const SHELL_CHECK_RESULT_DRAIN_DURATION: Duration = Duration::from_millis(500);

#[derive(Debug, Default)]
struct ShellCheckDriverOutcome {
    completed: bool,
    failure: Option<String>,
}

#[derive(Clone)]
pub(crate) struct ShellCheckDriver {
    matcher: Arc<Mutex<ShellCheckMatcher>>,
    outcome: Arc<Mutex<ShellCheckDriverOutcome>>,
}

impl ShellCheckDriver {
    pub(crate) fn new(matcher: ShellCheckMatcher) -> Self {
        Self {
            matcher: Arc::new(Mutex::new(matcher)),
            outcome: Arc::new(Mutex::new(ShellCheckDriverOutcome::default())),
        }
    }

    pub(crate) fn observe_chunk(&self, handle: &TerminalHandle, chunk: &[u8]) {
        let event = self.matcher.lock().unwrap().observe_chunk(chunk);
        self.handle_event(handle, event);
    }

    pub(crate) fn completed(&self) -> bool {
        self.outcome.lock().unwrap().completed
    }

    pub(crate) fn take_failure(&self) -> Option<anyhow::Error> {
        self.outcome
            .lock()
            .unwrap()
            .failure
            .take()
            .map(anyhow::Error::msg)
    }

    pub(crate) fn completion_error(&self) -> Option<anyhow::Error> {
        if let Some(error) = self.take_failure() {
            return Some(error);
        }
        let matcher = self.matcher.lock().unwrap();
        if matcher.requires_completion() && !self.completed() {
            Some(anyhow::anyhow!(
                "shell check sequence ended before shell_check_steps[{}] completed",
                matcher.current_step()
            ))
        } else {
            None
        }
    }

    fn handle_event(&self, handle: &TerminalHandle, event: ShellCheckEvent) {
        match event {
            ShellCheckEvent::None | ShellCheckEvent::StepCompleted(_) => {}
            ShellCheckEvent::Send(command) => {
                let driver = self.clone();
                handle.send_after_chunks_then(
                    SHELL_CHECK_DELAY,
                    command,
                    SHELL_CHECK_CHUNK_SIZE,
                    SHELL_CHECK_CHUNK_DELAY,
                    move |handle, result| match result {
                        Ok(()) => driver.command_flushed(handle),
                        Err(error) => driver.fail(
                            handle,
                            format!("failed to send shell check command: {error}"),
                        ),
                    },
                );
            }
            ShellCheckEvent::SequenceCompleted => {
                self.outcome.lock().unwrap().completed = true;
                handle.stop_after(SHELL_CHECK_RESULT_DRAIN_DURATION);
            }
            ShellCheckEvent::Failed { step, pattern } => {
                self.fail(
                    handle,
                    format!("shell_check_steps[{step}] matched fail_regex `{pattern}`"),
                );
            }
            ShellCheckEvent::PendingOutputLimitExceeded {
                step,
                buffered,
                limit,
            } => {
                self.fail(handle, pending_output_limit_message(step, buffered, limit));
            }
        }
    }

    fn command_flushed(&self, handle: &TerminalHandle) {
        let (event, pending) = {
            let mut matcher = self.matcher.lock().unwrap();
            let event = matcher.command_flushed();
            let pending = matcher.pending_result();
            (event, pending)
        };
        self.handle_event(handle, event);
        if let Some((step, Some(timeout))) = pending {
            self.start_step_timeout(handle.downgrade(), step, timeout);
        }
    }

    fn start_step_timeout(&self, handle: WeakTerminalHandle, step: usize, timeout: u64) {
        let driver = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(timeout)).await;
            if driver.complete_step_timeout(step, timeout)
                && let Some(handle) = handle.upgrade()
            {
                handle.stop_after(SHELL_CHECK_RESULT_DRAIN_DURATION);
            }
        });
    }

    fn complete_step_timeout(&self, step: usize, timeout: u64) -> bool {
        let timeout_won = self.matcher.lock().unwrap().timeout_step(step);
        if !timeout_won {
            return false;
        }
        self.record_failure(format!(
            "shell_check_steps[{step}] timed out after {timeout}s"
        ));
        true
    }

    fn fail(&self, handle: &TerminalHandle, message: String) {
        if self.record_failure(message) {
            handle.stop_after(SHELL_CHECK_RESULT_DRAIN_DURATION);
        }
    }

    fn record_failure(&self, message: String) -> bool {
        let mut outcome = self.outcome.lock().unwrap();
        if outcome.failure.is_none() {
            outcome.failure = Some(message);
            true
        } else {
            false
        }
    }
}

fn pending_output_limit_message(step: usize, buffered: usize, limit: usize) -> String {
    format!(
        "shell_check_steps[{step}] pending output would reach {buffered} bytes, exceeding the \
         {limit}-byte limit"
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier, Mutex};

    use super::{
        SHELL_CHECK_PENDING_OUTPUT_LIMIT, ShellCheckEvent, ShellCheckMatcher, ShellCheckStep,
        normalize_shell_check_steps, pending_output_limit_message, prepare_shell_cmd,
    };

    #[test]
    fn normalize_shell_check_steps_rejects_missing_first_prefix() {
        let mut steps = vec![ShellCheckStep {
            shell_cmd: Some("echo ready".into()),
            ..Default::default()
        }];

        let err = normalize_shell_check_steps(&mut steps, "QEMU config").unwrap_err();

        assert!(err.to_string().contains("shell_prefix"));
    }

    #[test]
    fn normalize_shell_check_steps_preserves_command_whitespace() {
        let mut steps = vec![ShellCheckStep {
            shell_prefix: Some("  login: ".into()),
            shell_cmd: Some("  printf x  \r\n".into()),
            ..Default::default()
        }];

        normalize_shell_check_steps(&mut steps, "QEMU config").unwrap();

        assert_eq!(steps[0].shell_prefix.as_deref(), Some("login:"));
        assert_eq!(steps[0].shell_cmd.as_deref(), Some("  printf x  \r\n"));
        assert_eq!(
            prepare_shell_cmd(steps[0].shell_cmd.as_deref().unwrap()),
            b"  printf x  \n"
        );
    }

    #[test]
    fn empty_shell_check_steps_normalize_to_no_shell_check() {
        let mut steps = Vec::new();

        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();

        assert!(resolved.is_empty());
    }

    #[test]
    fn normalize_shell_check_steps_rejects_explicit_empty_prefix() {
        for prefix in ["", " \t\r\n "] {
            let mut steps = vec![ShellCheckStep {
                shell_prefix: Some(prefix.into()),
                shell_cmd: Some("run".into()),
                ..Default::default()
            }];

            let error = normalize_shell_check_steps(&mut steps, "test config").unwrap_err();

            assert!(error.to_string().contains("shell_prefix"), "{error:#}");
        }
    }

    #[test]
    fn normalize_shell_check_steps_rejects_empty_command() {
        for command in ["", " \t\r\n "] {
            let mut steps = vec![ShellCheckStep {
                shell_prefix: Some("ready>".into()),
                shell_cmd: Some(command.into()),
                ..Default::default()
            }];

            let error = normalize_shell_check_steps(&mut steps, "test config").unwrap_err();

            assert!(error.to_string().contains("shell_cmd"), "{error:#}");
        }
    }

    #[test]
    fn normalize_shell_check_steps_rejects_empty_regex_arrays() {
        for (success_regex, fail_regex, field) in [
            (Some(Vec::new()), None, "success_regex"),
            (Some(vec!["PASS".into()]), Some(Vec::new()), "fail_regex"),
        ] {
            let mut steps = vec![ShellCheckStep {
                shell_prefix: Some("ready>".into()),
                shell_cmd: Some("run".into()),
                success_regex,
                fail_regex,
                ..Default::default()
            }];

            let error = normalize_shell_check_steps(&mut steps, "test config").unwrap_err();

            assert!(error.to_string().contains(field), "{error:#}");
        }
    }

    #[test]
    fn normalize_shell_check_steps_rejects_empty_regex_entries() {
        for (success_regex, fail_regex, field) in [
            (Some(vec![" \t".into()]), None, "success_regex"),
            (
                Some(vec!["PASS".into()]),
                Some(vec![" \r\n".into()]),
                "fail_regex",
            ),
        ] {
            let mut steps = vec![ShellCheckStep {
                shell_prefix: Some("ready>".into()),
                shell_cmd: Some("run".into()),
                success_regex,
                fail_regex,
                ..Default::default()
            }];

            let error = normalize_shell_check_steps(&mut steps, "test config").unwrap_err();

            assert!(error.to_string().contains(field), "{error:#}");
        }
    }

    #[test]
    fn normalize_shell_check_steps_rejects_invalid_regex() {
        let mut steps = vec![ShellCheckStep {
            shell_prefix: Some("ready>".into()),
            shell_cmd: Some("run".into()),
            success_regex: Some(vec!["[".into()]),
            ..Default::default()
        }];

        let error = normalize_shell_check_steps(&mut steps, "test config").unwrap_err();

        assert!(error.to_string().contains("success_regex"), "{error:#}");
    }

    #[test]
    fn normalize_shell_check_steps_rejects_zero_timeout() {
        let mut steps = vec![ShellCheckStep {
            shell_prefix: Some("ready>".into()),
            shell_cmd: Some("run".into()),
            success_regex: Some(vec!["PASS".into()]),
            timeout: Some(0),
            ..Default::default()
        }];

        let error = normalize_shell_check_steps(&mut steps, "test config").unwrap_err();

        assert!(error.to_string().contains("timeout"), "{error:#}");
    }

    #[test]
    fn normalize_shell_check_steps_rejects_timeout_without_command() {
        let mut steps = vec![ShellCheckStep {
            success_regex: Some(vec!["PASS".into()]),
            timeout: Some(3),
            ..Default::default()
        }];

        let error = normalize_shell_check_steps(&mut steps, "QEMU config").unwrap_err();

        assert!(
            error.to_string().contains("passive") && error.to_string().contains("timeout"),
            "{error:#}"
        );
    }

    #[test]
    fn prepare_shell_cmd_appends_single_newline() {
        assert_eq!(prepare_shell_cmd("root"), b"root\n");
        assert_eq!(prepare_shell_cmd("root\n"), b"root\n");
        assert_eq!(prepare_shell_cmd("root\r\n"), b"root\n");
    }

    #[test]
    fn shell_check_matcher_triggers_once() {
        let mut steps = vec![ShellCheckStep {
            shell_prefix: Some("login:".into()),
            shell_cmd: Some("root".into()),
            ..Default::default()
        }];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();
        let mut matcher = ShellCheckMatcher::from_steps(resolved).unwrap();

        let mut matched = None;
        for byte in b"noise login: login:" {
            if let Some(command) = matcher.observe_byte(*byte) {
                matched = Some(command);
            }
        }

        assert_eq!(matched.as_deref(), Some(&b"root\n"[..]));
        assert_eq!(matcher.observe_byte(b':'), None);
    }

    #[test]
    fn retained_history_never_starts_inside_a_utf8_character() {
        let mut steps = vec![ShellCheckStep {
            shell_prefix: Some("target>".into()),
            shell_cmd: Some("run".into()),
            ..Default::default()
        }];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();
        let mut matcher = ShellCheckMatcher::from_steps(resolved).unwrap();

        let mut output = "✓".as_bytes().to_vec();
        output.extend_from_slice(&vec![b'x'; 2047]);
        assert_eq!(matcher.observe_chunk(&output), ShellCheckEvent::None);
        assert_eq!(
            matcher.observe_chunk(b"target>"),
            ShellCheckEvent::Send(b"run\n".to_vec())
        );
    }

    #[test]
    fn prefix_matches_when_utf8_character_is_split_across_chunks() {
        let mut steps = vec![ShellCheckStep {
            shell_prefix: Some("你好>".into()),
            shell_cmd: Some("run".into()),
            ..Default::default()
        }];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();
        let mut matcher = ShellCheckMatcher::from_steps(resolved).unwrap();
        let prefix = "你好>".as_bytes();

        assert_eq!(matcher.observe_chunk(&prefix[..1]), ShellCheckEvent::None);
        assert_eq!(
            matcher.observe_chunk(&prefix[1..]),
            ShellCheckEvent::Send(b"run\n".to_vec())
        );
    }

    #[test]
    fn ordered_steps_inherit_prefix_and_advance_after_success() {
        let mut steps = vec![
            ShellCheckStep {
                shell_prefix: Some("axvisor:/$".into()),
                shell_cmd: Some("vm console 1".into()),
                success_regex: Some(vec!["Attached VM\\[1\\] console".into()]),
                ..Default::default()
            },
            ShellCheckStep {
                shell_cmd: Some("echo pass".into()),
                success_regex: Some(vec!["(?m)^pass$".into()]),
                ..Default::default()
            },
        ];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();
        assert_eq!(resolved[1].shell_prefix.as_deref(), Some("axvisor:/$"));

        let mut sequence = ShellCheckMatcher::from_steps(resolved).unwrap();
        assert_eq!(
            sequence.observe_chunk(b"axvisor:/$"),
            ShellCheckEvent::Send(b"vm console 1\n".to_vec())
        );
        sequence.command_flushed();
        assert_eq!(
            sequence.observe_chunk(b"Attached VM[1] console"),
            ShellCheckEvent::StepCompleted(0)
        );
        assert_eq!(
            sequence.observe_chunk(b"axvisor:/$"),
            ShellCheckEvent::Send(b"echo pass\n".to_vec())
        );
        sequence.command_flushed();
        assert_eq!(
            sequence.observe_chunk(b"pass"),
            ShellCheckEvent::SequenceCompleted
        );
    }

    #[test]
    fn step_without_result_patterns_advances_after_command_is_sent() {
        let mut steps = vec![
            ShellCheckStep {
                shell_prefix: Some("first>".into()),
                shell_cmd: Some("next".into()),
                ..Default::default()
            },
            ShellCheckStep {
                shell_prefix: Some("second>".into()),
                shell_cmd: Some("done".into()),
                ..Default::default()
            },
        ];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();
        let mut sequence = ShellCheckMatcher::from_steps(resolved).unwrap();

        assert!(matches!(
            sequence.observe_chunk(b"first>"),
            ShellCheckEvent::Send(_)
        ));
        assert_eq!(
            sequence.command_flushed(),
            ShellCheckEvent::StepCompleted(0)
        );
        assert!(matches!(
            sequence.observe_chunk(b"second>"),
            ShellCheckEvent::Send(_)
        ));
        assert_eq!(
            sequence.command_flushed(),
            ShellCheckEvent::SequenceCompleted
        );
    }

    #[test]
    fn output_received_while_command_is_sending_is_replayed_after_send() {
        let mut steps = vec![ShellCheckStep {
            shell_prefix: Some("shell>".into()),
            shell_cmd: Some("echo pass".into()),
            success_regex: Some(vec!["pass".into()]),
            ..Default::default()
        }];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();
        let mut sequence = ShellCheckMatcher::from_steps(resolved).unwrap();

        assert_eq!(
            sequence.observe_chunk(b"shell>"),
            ShellCheckEvent::Send(b"echo pass\n".to_vec())
        );
        assert_eq!(sequence.observe_chunk(b"pass"), ShellCheckEvent::None);
        assert_eq!(
            sequence.command_flushed(),
            ShellCheckEvent::SequenceCompleted
        );
    }

    #[test]
    fn sending_output_larger_than_old_window_keeps_early_success_until_flush() {
        let mut steps = vec![ShellCheckStep {
            shell_prefix: Some("shell>".into()),
            shell_cmd: Some("run".into()),
            success_regex: Some(vec!["PASS".into()]),
            ..Default::default()
        }];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();
        let mut sequence = ShellCheckMatcher::from_steps(resolved).unwrap();
        sequence.observe_chunk(b"shell>");

        let mut sending_output = b"PASS".to_vec();
        sending_output.extend_from_slice(&vec![b'x'; 4096]);
        assert_eq!(
            sequence.observe_chunk(&sending_output),
            ShellCheckEvent::None
        );

        assert_eq!(
            sequence.command_flushed(),
            ShellCheckEvent::SequenceCompleted
        );
    }

    #[test]
    fn sending_output_over_fixed_limit_fails_without_truncation() {
        let mut steps = vec![ShellCheckStep {
            shell_prefix: Some("shell>".into()),
            shell_cmd: Some("attach".into()),
            success_regex: Some(vec!["PASS".into()]),
            ..Default::default()
        }];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();
        let mut sequence = ShellCheckMatcher::from_steps(resolved).unwrap();
        sequence.observe_chunk(b"shell>");

        let buffered = SHELL_CHECK_PENDING_OUTPUT_LIMIT + 1;
        assert_eq!(
            sequence.observe_chunk(&vec![b'x'; buffered]),
            ShellCheckEvent::PendingOutputLimitExceeded {
                step: 0,
                buffered,
                limit: SHELL_CHECK_PENDING_OUTPUT_LIMIT,
            }
        );
        assert_eq!(sequence.command_flushed(), ShellCheckEvent::None);
        assert_eq!(
            pending_output_limit_message(0, buffered, SHELL_CHECK_PENDING_OUTPUT_LIMIT),
            format!(
                "shell_check_steps[0] pending output would reach {buffered} bytes, exceeding the \
                 {}-byte limit",
                SHELL_CHECK_PENDING_OUTPUT_LIMIT
            )
        );
    }

    #[test]
    fn no_result_step_replays_sending_output_into_next_prefix_after_flush() {
        let mut steps = vec![
            ShellCheckStep {
                shell_prefix: Some("axvisor#".into()),
                shell_cmd: Some("attach".into()),
                ..Default::default()
            },
            ShellCheckStep {
                shell_prefix: Some("root#".into()),
                shell_cmd: Some("run".into()),
                ..Default::default()
            },
        ];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();
        let mut sequence = ShellCheckMatcher::from_steps(resolved).unwrap();

        assert_eq!(
            sequence.observe_chunk(b"axvisor#"),
            ShellCheckEvent::Send(b"attach\n".to_vec())
        );
        assert_eq!(sequence.observe_chunk(b"root#"), ShellCheckEvent::None);

        assert_eq!(
            sequence.command_flushed(),
            ShellCheckEvent::Send(b"run\n".to_vec())
        );
    }

    #[test]
    fn suffix_after_next_prefix_is_pending_for_newly_scheduled_command() {
        let mut steps = vec![
            ShellCheckStep {
                shell_prefix: Some("host#".into()),
                shell_cmd: Some("attach".into()),
                success_regex: Some(vec!["ATTACHED".into()]),
                ..Default::default()
            },
            ShellCheckStep {
                shell_prefix: Some("guest#".into()),
                shell_cmd: Some("run".into()),
                success_regex: Some(vec!["PASS".into()]),
                ..Default::default()
            },
        ];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();
        let mut sequence = ShellCheckMatcher::from_steps(resolved).unwrap();
        sequence.observe_chunk(b"host#");
        sequence.command_flushed();

        assert_eq!(
            sequence.observe_chunk(b"ATTACHED\nguest# PASS"),
            ShellCheckEvent::Send(b"run\n".to_vec())
        );

        assert_eq!(
            sequence.command_flushed(),
            ShellCheckEvent::SequenceCompleted
        );
    }

    #[test]
    fn step_fail_pattern_wins_over_success() {
        let mut steps = vec![ShellCheckStep {
            shell_prefix: Some("ready>".into()),
            shell_cmd: Some("run".into()),
            success_regex: Some(vec!["PASS".into()]),
            fail_regex: Some(vec!["FAIL".into()]),
            ..Default::default()
        }];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();
        let mut sequence = ShellCheckMatcher::from_steps(resolved).unwrap();
        sequence.observe_chunk(b"ready>");
        sequence.command_flushed();

        assert!(matches!(
            sequence.observe_chunk(b"PASS FAIL"),
            ShellCheckEvent::Failed { .. }
        ));
    }

    #[test]
    fn whole_waiting_result_chunk_checks_fail_after_earlier_success() {
        let mut steps = vec![ShellCheckStep {
            shell_prefix: Some("ready>".into()),
            shell_cmd: Some("run".into()),
            success_regex: Some(vec!["PASS".into()]),
            fail_regex: Some(vec!["panic".into()]),
            ..Default::default()
        }];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();
        let mut sequence = ShellCheckMatcher::from_steps(resolved).unwrap();
        sequence.observe_chunk(b"ready>");
        sequence.command_flushed();

        assert_eq!(
            sequence.observe_chunk(b"PASS before a later panic"),
            ShellCheckEvent::Failed {
                step: 0,
                pattern: "panic".into(),
            }
        );
    }

    #[test]
    fn earliest_success_end_preserves_guest_prefix_before_repeated_success() {
        let mut steps = vec![
            ShellCheckStep {
                shell_prefix: Some("host#".into()),
                shell_cmd: Some("attach".into()),
                success_regex: Some(vec!["OK".into()]),
                ..Default::default()
            },
            ShellCheckStep {
                shell_prefix: Some("guest#".into()),
                shell_cmd: Some("run".into()),
                ..Default::default()
            },
        ];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();
        let mut sequence = ShellCheckMatcher::from_steps(resolved).unwrap();
        sequence.observe_chunk(b"host#");
        sequence.command_flushed();

        assert_eq!(
            sequence.observe_chunk(b"OK\nguest# trailing OK"),
            ShellCheckEvent::Send(b"run\n".to_vec())
        );
    }

    #[test]
    fn next_step_prefix_in_same_chunk_as_success_is_not_lost() {
        let mut steps = vec![
            ShellCheckStep {
                shell_prefix: Some("first>".into()),
                shell_cmd: Some("switch".into()),
                success_regex: Some(vec!["attached".into()]),
                ..Default::default()
            },
            ShellCheckStep {
                shell_prefix: Some("guest#".into()),
                shell_cmd: Some("run".into()),
                ..Default::default()
            },
        ];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();
        let mut sequence = ShellCheckMatcher::from_steps(resolved).unwrap();
        sequence.observe_chunk(b"first>");
        sequence.command_flushed();

        assert_eq!(
            sequence.observe_chunk(b"attached\nguest# attached"),
            ShellCheckEvent::Send(b"run\n".to_vec())
        );
    }

    #[test]
    fn any_step_success_pattern_completes_the_step() {
        let mut steps = vec![ShellCheckStep {
            shell_prefix: Some("shell>".into()),
            shell_cmd: Some("run".into()),
            success_regex: Some(vec!["primary pass".into(), "alternate pass".into()]),
            ..Default::default()
        }];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();
        let mut sequence = ShellCheckMatcher::from_steps(resolved).unwrap();
        sequence.observe_chunk(b"shell>");
        sequence.command_flushed();

        assert_eq!(
            sequence.observe_chunk(b"alternate pass"),
            ShellCheckEvent::SequenceCompleted
        );
    }

    #[test]
    fn step_timeout_and_success_are_mutually_exclusive_state_transitions() {
        let mut steps = vec![ShellCheckStep {
            shell_prefix: Some("shell>".into()),
            shell_cmd: Some("run".into()),
            success_regex: Some(vec!["pass".into()]),
            ..Default::default()
        }];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();

        let mut timeout_first = ShellCheckMatcher::from_steps(resolved.clone()).unwrap();
        timeout_first.observe_chunk(b"shell>");
        timeout_first.command_flushed();
        assert!(timeout_first.timeout_step(0));
        assert_eq!(timeout_first.observe_chunk(b"pass"), ShellCheckEvent::None);

        let mut success_first = ShellCheckMatcher::from_steps(resolved).unwrap();
        success_first.observe_chunk(b"shell>");
        success_first.command_flushed();
        assert_eq!(
            success_first.observe_chunk(b"pass"),
            ShellCheckEvent::SequenceCompleted
        );
        assert!(!success_first.timeout_step(0));
    }

    #[test]
    fn timeout_and_success_race_under_the_same_matcher_mutex() {
        let mut steps = vec![ShellCheckStep {
            shell_prefix: Some("shell>".into()),
            shell_cmd: Some("run".into()),
            success_regex: Some(vec!["PASS".into()]),
            ..Default::default()
        }];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();
        let mut matcher = ShellCheckMatcher::from_steps(resolved).unwrap();
        matcher.observe_chunk(b"shell>");
        matcher.command_flushed();

        let matcher = Arc::new(Mutex::new(matcher));
        let start = Arc::new(Barrier::new(3));
        let timeout_thread = {
            let matcher = Arc::clone(&matcher);
            let start = Arc::clone(&start);
            std::thread::spawn(move || {
                start.wait();
                matcher.lock().unwrap().timeout_step(0)
            })
        };
        let success_thread = {
            let matcher = Arc::clone(&matcher);
            let start = Arc::clone(&start);
            std::thread::spawn(move || {
                start.wait();
                matcher.lock().unwrap().observe_chunk(b"PASS") == ShellCheckEvent::SequenceCompleted
            })
        };
        start.wait();

        let timeout_won = timeout_thread.join().unwrap();
        let success_won = success_thread.join().unwrap();
        assert_ne!(timeout_won, success_won);
    }

    #[test]
    fn timeout_winner_records_failure_without_a_live_terminal_handle() {
        let mut steps = vec![ShellCheckStep {
            shell_prefix: Some("shell>".into()),
            shell_cmd: Some("run".into()),
            success_regex: Some(vec!["PASS".into()]),
            timeout: Some(3),
            ..Default::default()
        }];
        let resolved = normalize_shell_check_steps(&mut steps, "test config").unwrap();
        let mut matcher = ShellCheckMatcher::from_steps(resolved).unwrap();
        matcher.observe_chunk(b"shell>");
        matcher.command_flushed();
        let driver = super::ShellCheckDriver::new(matcher);

        assert!(driver.complete_step_timeout(0, 3));

        let error = driver.completion_error().unwrap();
        assert_eq!(error.to_string(), "shell_check_steps[0] timed out after 3s");
    }

    #[test]
    fn steps_reject_fail_without_success() {
        let mut fail_only = vec![ShellCheckStep {
            shell_prefix: Some("ready>".into()),
            shell_cmd: Some("run".into()),
            fail_regex: Some(vec!["FAIL".into()]),
            ..Default::default()
        }];
        assert!(
            normalize_shell_check_steps(&mut fail_only, "test config")
                .unwrap_err()
                .to_string()
                .contains("success_regex")
        );
    }
}
