use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use futures_util::io::{AsyncReadExt as _, AsyncWriteExt as _};
use ostool::board::serial_stream::{BoxedAsyncRead, BoxedAsyncWrite};
use ostool_service::shell_check::{
    SHELL_CHECK_CHUNK_DELAY, SHELL_CHECK_CHUNK_SIZE, SHELL_CHECK_DELAY, ShellCheckEvent,
    ShellCheckMatcher, prepare_shell_cmd,
};

use super::{
    super::board::shell_single_quote, LinuxAffinityPlan, LinuxCpuObservation, LinuxSerialRun,
    plan_linux_cpu_affinity,
};

const LINUX_DEFAULT_SHELL_READY_TIMEOUT: Duration = Duration::from_secs(300);
const LINUX_UBOOT_PROMPT_GRACE: Duration = Duration::from_secs(5);
const LINUX_INTERACTIVE_LOGIN_GRACE: Duration = Duration::from_secs(15);
const LINUX_COMPLETION_EXIT_GRACE: Duration = Duration::from_secs(10);
const LINUX_COMMAND_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const LINUX_RESULT_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const PROMPT_TAIL_BYTES: usize = 8 * 1024;
const IDENTITY_TEXT_BYTES: usize = 64 * 1024;
const FAIL_REGEX_TAIL_BYTES: usize = 64 * 1024;

const LINUX_IDENTITY_BEGIN: &str = "AXBUILD_BENCH_LINUX_ID_BEGIN";
const LINUX_PROC_BEGIN: &str = "AXBUILD_BENCH_LINUX_PROC_BEGIN";
const LINUX_PROC_END: &str = "AXBUILD_BENCH_LINUX_PROC_END";
const LINUX_IDENTITY_END: &str = "AXBUILD_BENCH_LINUX_ID_END";
const LINUX_EXIT_PREFIX: &str = "AXBUILD_BENCH_LINUX_EXIT=";
const LINUX_CLEANUP_FAILED: &str = "AXBUILD_BENCH_LINUX_CLEANUP=failed";
const LINUX_INTEGRITY_FAILED: &str = "AXBUILD_BENCH_LINUX_INTEGRITY=failed";
const LINUX_MARKER_PRINTF: &str = "printf '\\nAXBUILD_BENCH_LINUX_%s\\n'";
const LINUX_VALUE_PRINTF: &str = "printf '\\nAXBUILD_BENCH_LINUX_%s=%s\\n'";
const LINUX_CPU_ALLOWED_PREFIX: &str = "AXBUILD_BENCH_LINUX_ALLOWED=";
const LINUX_CPU_PRESENT_PREFIX: &str = "AXBUILD_BENCH_LINUX_present=";
const LINUX_CPU_ONLINE_PREFIX: &str = "AXBUILD_BENCH_LINUX_online=";
const LINUX_CPU_POSSIBLE_PREFIX: &str = "AXBUILD_BENCH_LINUX_possible=";

#[derive(Debug)]
struct LinuxIdentity {
    kernel_release: String,
    machine: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SerialPrompt {
    None,
    Shell,
    Login,
    Uboot,
    Initramfs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PromptObservation {
    Wait,
    Shell,
    Initramfs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PromptTimeout {
    InteractiveLogin,
    Uboot,
    Ready,
}

#[derive(Debug)]
enum SanitizeState {
    Normal,
    Escape,
    Csi,
    Osc,
    OscEscape,
}

struct TerminalSanitizer {
    state: SanitizeState,
    pending_cr: bool,
}

impl Default for TerminalSanitizer {
    fn default() -> Self {
        Self {
            state: SanitizeState::Normal,
            pending_cr: false,
        }
    }
}

impl TerminalSanitizer {
    fn push(&mut self, bytes: &[u8]) -> String {
        let mut filtered = Vec::with_capacity(bytes.len());
        for byte in bytes.iter().copied() {
            if self.pending_cr {
                self.pending_cr = false;
                if byte == b'\n' {
                    filtered.push(b'\n');
                    continue;
                }
                filtered.push(b'\n');
            }

            match self.state {
                SanitizeState::Normal => match byte {
                    b'\r' => self.pending_cr = true,
                    b'\n' | b'\t' => filtered.push(byte),
                    0x1b => self.state = SanitizeState::Escape,
                    byte if byte >= 0x20 && byte != 0x7f => filtered.push(byte),
                    _ => {}
                },
                SanitizeState::Escape => match byte {
                    b'[' => self.state = SanitizeState::Csi,
                    b']' => self.state = SanitizeState::Osc,
                    _ => self.state = SanitizeState::Normal,
                },
                SanitizeState::Csi => {
                    if (0x40..=0x7e).contains(&byte) {
                        self.state = SanitizeState::Normal;
                    }
                }
                SanitizeState::Osc => match byte {
                    b'\x07' => self.state = SanitizeState::Normal,
                    0x1b => self.state = SanitizeState::OscEscape,
                    _ => {}
                },
                SanitizeState::OscEscape => {
                    if byte == b'\\' {
                        self.state = SanitizeState::Normal;
                    } else if byte == b'[' {
                        self.state = SanitizeState::Csi;
                    } else {
                        self.state = SanitizeState::Osc;
                    }
                }
            }
        }
        String::from_utf8_lossy(&filtered).into_owned()
    }
}

struct PromptTracker {
    tail: String,
    ready_deadline: Instant,
    login_deadline: Option<Instant>,
    uboot_deadline: Option<Instant>,
}

impl PromptTracker {
    fn new(ready_deadline: Instant) -> Self {
        Self {
            tail: String::new(),
            ready_deadline,
            login_deadline: None,
            uboot_deadline: None,
        }
    }

    fn next_deadline(&self) -> Instant {
        let mut deadline = self.ready_deadline;
        if let Some(login) = self.login_deadline {
            deadline = deadline.min(login);
        }
        if let Some(uboot) = self.uboot_deadline {
            deadline = deadline.min(uboot);
        }
        deadline
    }

    fn observe(&mut self, sanitized: &str, now: Instant) -> PromptObservation {
        append_bounded_text(&mut self.tail, sanitized, PROMPT_TAIL_BYTES);
        match classify_serial_prompt(&self.tail) {
            SerialPrompt::Shell => PromptObservation::Shell,
            SerialPrompt::Initramfs => PromptObservation::Initramfs,
            SerialPrompt::Login => {
                if self.login_deadline.is_none() {
                    self.login_deadline = Some(grace_deadline(
                        now,
                        LINUX_INTERACTIVE_LOGIN_GRACE,
                        Some(self.ready_deadline),
                    ));
                }
                self.uboot_deadline = None;
                PromptObservation::Wait
            }
            SerialPrompt::Uboot => {
                if self.uboot_deadline.is_none() {
                    self.uboot_deadline = Some(grace_deadline(
                        now,
                        LINUX_UBOOT_PROMPT_GRACE,
                        Some(self.ready_deadline),
                    ));
                }
                self.login_deadline = None;
                PromptObservation::Wait
            }
            SerialPrompt::None => {
                self.login_deadline = None;
                self.uboot_deadline = None;
                PromptObservation::Wait
            }
        }
    }

    fn on_timeout(&self, now: Instant) -> PromptTimeout {
        let login_due = self.login_deadline.filter(|deadline| *deadline <= now);
        let uboot_due = self.uboot_deadline.filter(|deadline| *deadline <= now);
        match (login_due, uboot_due) {
            (Some(login), Some(uboot)) if login <= uboot => PromptTimeout::InteractiveLogin,
            (_, Some(_)) => PromptTimeout::Uboot,
            (Some(_), None) => PromptTimeout::InteractiveLogin,
            (None, None) => PromptTimeout::Ready,
        }
    }
}

pub(super) async fn interact_with_linux_serial(
    mut writer: BoxedAsyncWrite,
    mut reader: BoxedAsyncRead,
    run: &LinuxSerialRun<'_>,
    script_url: &str,
    script_sha256: &str,
) -> anyhow::Result<()> {
    let ready_timeout = run
        .board_config
        .timeout
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .unwrap_or(LINUX_DEFAULT_SHELL_READY_TIMEOUT);
    let ready_deadline = Instant::now()
        .checked_add(ready_timeout)
        .context("Linux shell readiness timeout overflow")?;

    // Leave the shared tty echo mode unchanged: a timeout must not send extra
    // commands into an unknown shell or login prompt. Marker commands are split
    // so normal echo and serial-width wrapping cannot impersonate control lines.
    wait_for_linux_prompt(&mut reader, ready_deadline).await?;
    let (identity, cpu) = read_linux_identity(&mut writer, &mut reader, ready_deadline).await?;
    println!(
        "\n[axbuild] verified Linux baseline kernel: {} ({})",
        identity.kernel_release, identity.machine
    );
    let affinity = plan_linux_cpu_affinity(run.cpu_budget, &cpu)?;
    println!(
        "\n[axbuild] Linux benchmark CPU affinity: current={} target={} action={}",
        cpu.allowed.trim(),
        affinity.expected_list,
        if affinity.tighten {
            "taskset"
        } else {
            "unchanged"
        }
    );
    run_linux_workload(
        &mut writer,
        &mut reader,
        run,
        script_url,
        script_sha256,
        &affinity,
    )
    .await
}

async fn wait_for_linux_prompt(
    reader: &mut BoxedAsyncRead,
    ready_deadline: Instant,
) -> anyhow::Result<()> {
    let mut sanitizer = TerminalSanitizer::default();
    let mut tracker = PromptTracker::new(ready_deadline);

    loop {
        let read_deadline = tracker.next_deadline();
        let Some(sanitized) =
            read_sanitized_chunk(reader, &mut sanitizer, Some(read_deadline)).await?
        else {
            match tracker.on_timeout(Instant::now()) {
                PromptTimeout::InteractiveLogin => {
                    bail!(
                        "board remained at an interactive login prompt; automatic Linux login is \
                         required and no credentials were sent"
                    );
                }
                PromptTimeout::Uboot => {
                    bail!(
                        "board stopped at a U-Boot prompt; refusing to send Linux benchmark \
                         commands"
                    );
                }
                PromptTimeout::Ready => {
                    bail!("timed out waiting for an automatically logged-in Linux shell");
                }
            }
        };
        match tracker.observe(&sanitized, Instant::now()) {
            PromptObservation::Shell => return Ok(()),
            PromptObservation::Initramfs => {
                bail!(
                    "board serial reached an initramfs prompt; refusing to run outside booted \
                     Linux"
                );
            }
            PromptObservation::Wait => {}
        }
    }
}

async fn read_linux_identity(
    writer: &mut BoxedAsyncWrite,
    reader: &mut BoxedAsyncRead,
    ready_deadline: Instant,
) -> anyhow::Result<(LinuxIdentity, LinuxCpuObservation)> {
    send_serial_command(writer, &linux_identity_command()).await?;
    let mut sanitizer = TerminalSanitizer::default();
    let mut text = String::new();

    loop {
        let Some(sanitized) =
            read_sanitized_chunk(reader, &mut sanitizer, Some(ready_deadline)).await?
        else {
            bail!("timed out verifying the default Linux kernel");
        };
        append_bounded_text(&mut text, &sanitized, IDENTITY_TEXT_BYTES);
        if contains_exact_line(&text, LINUX_IDENTITY_END) {
            return Ok((
                parse_linux_identity(&text)?,
                parse_linux_cpu_observation(&text)?,
            ));
        }
    }
}

fn parse_linux_identity(text: &str) -> anyhow::Result<LinuxIdentity> {
    let lines = text.lines().collect::<Vec<_>>();
    let begin = lines
        .iter()
        .rposition(|line| line_is_marker(line, LINUX_IDENTITY_BEGIN))
        .context("missing Linux identity begin marker")?;
    let end = marker_position(&lines, begin + 1, lines.len(), LINUX_IDENTITY_END)
        .context("missing Linux identity end marker")?;
    let proc_begin = marker_position(&lines, begin + 1, end, LINUX_PROC_BEGIN)
        .context("missing /proc/version begin marker")?;
    let proc_end = marker_position(&lines, proc_begin + 1, end, LINUX_PROC_END)
        .context("missing /proc/version end marker")?;

    let uname = lines[begin + 1..proc_begin]
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    ensure!(uname.len() == 3, "unexpected uname response: {uname:?}");
    let kernel_name = uname[0];
    let kernel_release = uname[1];
    let machine = uname[2];
    ensure!(
        kernel_name == "Linux",
        "board baseline is not Linux (`{kernel_name}`)"
    );
    ensure!(
        !kernel_release.is_empty(),
        "Linux kernel release must not be empty"
    );
    ensure!(!machine.is_empty(), "Linux machine must not be empty");

    // Joining wrapped serial lines reconstructs /proc/version without
    // assuming the board's active serial width.
    let proc_version = lines[proc_begin + 1..proc_end]
        .iter()
        .copied()
        .collect::<String>();
    let proc_version = proc_version.trim();
    let mut proc_fields = proc_version.split_whitespace();
    ensure!(
        proc_fields.next() == Some("Linux") && proc_fields.next() == Some("version"),
        "unexpected /proc/version output `{proc_version}`"
    );
    let proc_release = proc_fields
        .next()
        .context("missing kernel release in /proc/version")?;
    ensure!(
        proc_release == kernel_release,
        "uname release `{kernel_release}` does not match /proc/version release `{proc_release}`"
    );

    Ok(LinuxIdentity {
        kernel_release: kernel_release.to_string(),
        machine: machine.to_string(),
    })
}

fn parse_linux_cpu_observation(text: &str) -> anyhow::Result<LinuxCpuObservation> {
    let lines = text.lines().collect::<Vec<_>>();
    let begin = lines
        .iter()
        .rposition(|line| line_is_marker(line, LINUX_IDENTITY_BEGIN))
        .context("missing Linux identity begin marker")?;
    let proc_end = marker_position(&lines, begin + 1, lines.len(), LINUX_PROC_END)
        .context("missing /proc/version end marker")?;
    let end = marker_position(&lines, proc_end + 1, lines.len(), LINUX_IDENTITY_END)
        .context("missing Linux identity end marker")?;
    let section = &lines[proc_end + 1..end];
    let find = |prefix: &str| {
        section.iter().rev().find_map(|line| {
            line.strip_prefix(prefix)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
    };
    Ok(LinuxCpuObservation {
        allowed: find(LINUX_CPU_ALLOWED_PREFIX)
            .context("missing Linux Cpus_allowed_list from /proc/self/status")?,
        present: find(LINUX_CPU_PRESENT_PREFIX),
        online: find(LINUX_CPU_ONLINE_PREFIX),
        possible: find(LINUX_CPU_POSSIBLE_PREFIX),
    })
}

async fn run_linux_workload(
    writer: &mut BoxedAsyncWrite,
    reader: &mut BoxedAsyncRead,
    run: &LinuxSerialRun<'_>,
    script_url: &str,
    script_sha256: &str,
    affinity: &LinuxAffinityPlan,
) -> anyhow::Result<()> {
    let command = build_linux_bootstrap_command(script_url, script_sha256, affinity);
    send_serial_command(writer, &command).await?;
    let started_at = Instant::now();
    let overall_deadline = timeout_deadline(started_at, run.board_config.timeout)?;
    let step_deadline = timeout_deadline(started_at, run.shell_step.timeout)?;
    let deadline = match (overall_deadline, step_deadline) {
        (Some(overall), Some(step)) => Some(overall.min(step)),
        (Some(overall), None) => Some(overall),
        (None, Some(step)) => Some(step),
        (None, None) => None,
    };

    let mut passive_step = run.shell_step.clone();
    passive_step.shell_prefix = None;
    passive_step.shell_cmd = None;
    passive_step.timeout = None;
    let mut matcher = ShellCheckMatcher::from_steps(vec![passive_step])?;
    let mut sanitizer = TerminalSanitizer::default();
    let mut fail_tail = String::new();
    // Preserve the benchmark failure while still waiting briefly for the
    // bootstrap command to exit and report temporary-file cleanup.
    let mut failure: Option<anyhow::Error> = None;
    let mut cleanup_failed = false;
    let mut integrity_failed = false;
    let mut top_fail_recorded = false;
    let mut success = false;
    let mut command_exited = false;
    let mut exit_deadline = None;
    let mut drain_deadline = None;

    loop {
        let read_deadline = drain_deadline.or(exit_deadline).or(deadline);
        let Some(sanitized) = read_sanitized_chunk(reader, &mut sanitizer, read_deadline).await?
        else {
            if command_exited {
                return benchmark_outcome(failure);
            }
            if let Some(error) = failure {
                return Err(error.context(
                    "additionally failed to confirm temporary script exit and cleanup before the \
                     deadline",
                ));
            }
            if success {
                bail!(
                    "Linux benchmark matched success_regex but did not exit and clean up before \
                     the completion deadline"
                );
            }
            bail!(
                "Linux benchmark timed out before matching the configured success_regex; \
                 temporary script cleanup could not be confirmed"
            );
        };
        if sanitized.is_empty() {
            continue;
        }
        append_bounded_text(&mut fail_tail, &sanitized, FAIL_REGEX_TAIL_BYTES);

        if !cleanup_failed && contains_exact_line(&fail_tail, LINUX_CLEANUP_FAILED) {
            cleanup_failed = true;
            record_failure(
                &mut failure,
                anyhow::anyhow!("Linux benchmark temporary script cleanup failed"),
            );
        }
        if !integrity_failed && contains_exact_line(&fail_tail, LINUX_INTEGRITY_FAILED) {
            integrity_failed = true;
            record_failure(
                &mut failure,
                anyhow::anyhow!("Linux benchmark script integrity verification failed"),
            );
        }
        if !top_fail_recorded
            && let Some(pattern) = run
                .top_fail_regex
                .iter()
                .find(|pattern| pattern.is_match(&fail_tail))
        {
            top_fail_recorded = true;
            record_failure(
                &mut failure,
                anyhow::anyhow!(
                    "Linux benchmark matched board fail_regex `{}`",
                    pattern.as_str()
                ),
            );
        }

        match matcher.observe_chunk(sanitized.as_bytes()) {
            ShellCheckEvent::SequenceCompleted => success = true,
            ShellCheckEvent::Failed { step, pattern } => record_failure(
                &mut failure,
                anyhow::anyhow!(
                    "Linux benchmark shell_check_steps[{step}] matched fail_regex `{pattern}`"
                ),
            ),
            ShellCheckEvent::PendingOutputLimitExceeded {
                step,
                buffered,
                limit,
            } => record_failure(
                &mut failure,
                anyhow::anyhow!(
                    "Linux benchmark shell_check_steps[{step}] buffered {buffered} bytes, limit \
                     {limit}"
                ),
            ),
            ShellCheckEvent::Send(_) => record_failure(
                &mut failure,
                anyhow::anyhow!(
                    "Linux benchmark shell check attempted unexpected command delivery"
                ),
            ),
            ShellCheckEvent::None | ShellCheckEvent::StepCompleted(_) => {}
        }

        if !command_exited && let Some(status) = parse_bootstrap_exit_status(&fail_tail) {
            if status != 0 {
                record_failure(
                    &mut failure,
                    anyhow::anyhow!("Linux benchmark command exited with status {status}"),
                );
            } else if !success && failure.is_none() {
                record_failure(
                    &mut failure,
                    anyhow::anyhow!(
                        "Linux benchmark command exited without matching the configured \
                         success_regex"
                    ),
                );
            }
            command_exited = true;
            exit_deadline = None;
            drain_deadline = Some(grace_deadline(
                Instant::now(),
                LINUX_RESULT_DRAIN_TIMEOUT,
                None,
            ));
        }

        if !command_exited && (failure.is_some() || success) && exit_deadline.is_none() {
            exit_deadline = Some(grace_deadline(
                Instant::now(),
                LINUX_COMPLETION_EXIT_GRACE,
                deadline,
            ));
        }
        if let Some(drain) = drain_deadline
            && Instant::now() >= drain
        {
            return benchmark_outcome(failure);
        }
    }
}

fn linux_marker_printf(marker: &str) -> String {
    let mut command = String::from(LINUX_MARKER_PRINTF);
    command.push(' ');
    command.push_str(marker);
    command
}

fn linux_identity_command() -> String {
    format!(
        "{}; uname -s; uname -r; uname -m; {}; cat /proc/version; {}; ({}); {}",
        linux_marker_printf("ID_BEGIN"),
        linux_marker_printf("PROC_BEGIN"),
        linux_marker_printf("PROC_END"),
        linux_cpu_probe_command(),
        linux_marker_printf("ID_END"),
    )
}

fn linux_cpu_probe_command() -> &'static str {
    "tg_tab=$(printf '\\t'); while IFS=\" $tg_tab\" read -r name value; do case \"$name\" in \
     Cpus_allowed_list:) printf 'AXBUILD_BENCH_LINUX_ALLOWED=%s\\n' \"$value\";; esac; done < \
     /proc/self/status; for file in present online possible; do p=/sys/devices/system/cpu/$file; \
     if [ -r \"$p\" ]; then printf 'AXBUILD_BENCH_LINUX_%s=' \"$file\"; while IFS= read -r line || \
     [ -n \"$line\" ]; do printf '%s' \"$line\"; done < \"$p\"; printf '\\n'; fi; done"
}

fn build_linux_bootstrap_command(
    script_url: &str,
    expected_sha256: &str,
    affinity: &LinuxAffinityPlan,
) -> String {
    let quoted_url = shell_single_quote(script_url);
    let quoted_sha256 = shell_single_quote(expected_sha256);
    let quoted_expected = shell_single_quote(&affinity.expected_list);
    let value_printf = LINUX_VALUE_PRINTF;
    let run_command = if affinity.tighten {
        format!(
            "if command -v taskset >/dev/null 2>&1; then taskset -c {quoted_expected} sh \"$f\" \
             {quoted_expected}; rc=$?; else {value_printf} AFFINITY taskset-missing; rc=125; fi"
        )
    } else {
        format!("sh \"$f\" {quoted_expected}; rc=$?")
    };
    format!(
        "f=$(mktemp /tmp/tg-bench.XXXXXX); rc=125; if [ -n \"$f\" ]; then i=0; rc=1; while [ \
         \"$i\" -lt 15 ] && [ \"$rc\" -ne 0 ]; do i=$((i+1)); if command -v curl >/dev/null 2>&1; \
         then curl --connect-timeout 5 --max-time 20 -fsSL {quoted_url} -o \"$f\"; else wget -q \
         -T 20 -O \"$f\" {quoted_url}; fi; rc=$?; [ \"$rc\" -eq 0 ] || sleep 2; done; if [ \
         \"$rc\" -eq 0 ]; then if printf '%s  %s\\n' {quoted_sha256} \"$f\" | sha256sum -c - \
         >/dev/null 2>&1; then {run_command}; else {value_printf} INTEGRITY failed; rc=125; fi; \
         fi; rm -f \"$f\"; cleanup_rc=$?; if [ \"$cleanup_rc\" -ne 0 ]; then {value_printf} \
         CLEANUP failed; rc=125; fi; fi; {value_printf} EXIT \"$rc\""
    )
}

fn line_is_marker(line: &str, marker: &str) -> bool {
    line.trim_end_matches([' ', '\t']) == marker
}

fn marker_position(lines: &[&str], start: usize, end: usize, marker: &str) -> Option<usize> {
    lines[start..end]
        .iter()
        .position(|line| line_is_marker(line, marker))
        .map(|offset| start + offset)
}

fn contains_exact_line(text: &str, expected: &str) -> bool {
    text.lines().any(|line| line_is_marker(line, expected))
}

fn parse_bootstrap_exit_status(text: &str) -> Option<i32> {
    text.lines().rev().find_map(|line| {
        line.trim_end_matches([' ', '\t'])
            .strip_prefix(LINUX_EXIT_PREFIX)?
            .parse::<i32>()
            .ok()
    })
}

fn record_failure(failure: &mut Option<anyhow::Error>, error: anyhow::Error) {
    *failure = Some(match failure.take() {
        Some(existing) => existing.context(format!("additionally failed: {error:#}")),
        None => error,
    });
}

fn benchmark_outcome(failure: Option<anyhow::Error>) -> anyhow::Result<()> {
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn deadline_after(
    start: Instant,
    duration: Duration,
    cap: Option<Instant>,
) -> anyhow::Result<Instant> {
    let deadline = start
        .checked_add(duration)
        .context("Linux serial deadline overflow")?;
    Ok(cap.map_or(deadline, |cap| deadline.min(cap)))
}

fn grace_deadline(now: Instant, grace: Duration, cap: Option<Instant>) -> Instant {
    deadline_after(now, grace, cap).unwrap_or_else(|_| cap.unwrap_or(now))
}

fn timeout_deadline(start: Instant, seconds: Option<u64>) -> anyhow::Result<Option<Instant>> {
    match seconds.filter(|seconds| *seconds > 0) {
        Some(seconds) => deadline_after(start, Duration::from_secs(seconds), None).map(Some),
        None => Ok(None),
    }
}

fn classify_serial_prompt(text: &str) -> SerialPrompt {
    let Some(last) = text
        .rsplit('\n')
        .map(|line| line.trim_end_matches([' ', '\t']))
        .find(|line| !line.is_empty())
    else {
        return SerialPrompt::None;
    };
    if last.len() > 1024 {
        return SerialPrompt::None;
    }
    let lower = last.to_ascii_lowercase();
    if !lower.contains("automatic login")
        && (lower.contains("login:") || lower.contains("password:") || lower.contains("username:"))
    {
        return SerialPrompt::Login;
    }
    if last.ends_with("=>")
        || last.ends_with(">>")
        || last.eq_ignore_ascii_case("u-boot")
        || (lower.starts_with("u-boot") && matches!(last.chars().last(), Some('>' | '#')))
    {
        return SerialPrompt::Uboot;
    }
    let ends_shell_prompt = matches!(last.chars().last(), Some('#' | '$'));
    if ends_shell_prompt && (lower.contains("(initramfs)") || lower.starts_with("initramfs")) {
        return SerialPrompt::Initramfs;
    }
    if ends_shell_prompt
        && (last == "#"
            || last == "$"
            || last.contains('@')
            || last.contains(':')
            || last.starts_with('~')
            || last.starts_with('/')
            || lower.starts_with("sh-")
            || lower.starts_with("bash-")
            || lower.starts_with("ash-"))
    {
        return SerialPrompt::Shell;
    }
    SerialPrompt::None
}

async fn send_serial_command(writer: &mut BoxedAsyncWrite, command: &str) -> anyhow::Result<()> {
    match tokio::time::timeout(
        LINUX_COMMAND_WRITE_TIMEOUT,
        send_serial_command_inner(writer, command),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => bail!("timed out writing to the Linux serial console"),
    }
}

async fn send_serial_command_inner(
    writer: &mut BoxedAsyncWrite,
    command: &str,
) -> anyhow::Result<()> {
    let bytes = prepare_shell_cmd(command);
    tokio::time::sleep(SHELL_CHECK_DELAY).await;
    for (index, chunk) in bytes.chunks(SHELL_CHECK_CHUNK_SIZE).enumerate() {
        if index > 0 {
            tokio::time::sleep(SHELL_CHECK_CHUNK_DELAY).await;
        }
        writer
            .write_all(chunk)
            .await
            .context("failed to write Linux serial command")?;
    }
    writer
        .flush()
        .await
        .context("failed to flush Linux serial command")
}

async fn read_sanitized_chunk(
    reader: &mut BoxedAsyncRead,
    sanitizer: &mut TerminalSanitizer,
    deadline: Option<Instant>,
) -> anyhow::Result<Option<String>> {
    let mut buffer = [0u8; 4096];
    let read_result = match deadline {
        Some(deadline) => {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            match tokio::time::timeout(remaining, reader.read(&mut buffer)).await {
                Ok(result) => result,
                Err(_) => return Ok(None),
            }
        }
        None => reader.read(&mut buffer).await,
    };
    let read = read_result.context("failed to read Linux serial output")?;
    if read == 0 {
        bail!("Linux serial stream closed before benchmark completion");
    }
    let bytes = &buffer[..read];
    write_serial_output(bytes)?;
    Ok(Some(sanitizer.push(bytes)))
}

fn write_serial_output(bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write as _;

    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(bytes)
        .context("failed to write Linux serial output to stdout")?;
    stdout
        .flush()
        .context("failed to flush Linux serial output to stdout")
}

fn append_bounded_text(buffer: &mut String, chunk: &str, limit: usize) {
    buffer.push_str(chunk);
    if buffer.len() <= limit {
        return;
    }

    let overflow = buffer.len() - limit;
    let mut cut = overflow;
    while cut < buffer.len() && !buffer.is_char_boundary(cut) {
        cut += 1;
    }
    if let Some(newline) = buffer[cut..].find('\n') {
        let aligned = cut + newline + 1;
        if aligned < buffer.len() {
            cut = aligned;
        }
    }
    buffer.drain(..cut);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn affinity_plan(expected_list: &str, tighten: bool) -> super::super::LinuxAffinityPlan {
        super::super::LinuxAffinityPlan {
            expected_list: expected_list.to_string(),
            tighten,
        }
    }

    #[test]
    fn prompt_tracker_handles_split_auto_login_uboot_and_interactive_login() {
        let base = Instant::now();
        let ready = base + Duration::from_secs(60);

        let mut sanitizer = TerminalSanitizer::default();
        let mut tracker = PromptTracker::new(ready);
        let frame = sanitizer.push(b"orangepi5plus login:");
        assert_eq!(
            tracker.observe(&frame, base + Duration::from_secs(1)),
            PromptObservation::Wait
        );
        assert_eq!(tracker.next_deadline(), base + Duration::from_secs(16));
        let frame = sanitizer.push(b" orangepi (automatic login)\r\n");
        assert_eq!(
            tracker.observe(&frame, base + Duration::from_secs(2)),
            PromptObservation::Wait
        );
        assert_eq!(tracker.next_deadline(), ready);
        let frame = sanitizer.push(b"\x1b[32morangepi@orangepi5plus:~$ \x1b[0m");
        assert_eq!(
            tracker.observe(&frame, base + Duration::from_secs(3)),
            PromptObservation::Shell
        );

        let mut prompt_tracker = PromptTracker::new(ready);
        let mut sanitizer = TerminalSanitizer::default();
        let frame = sanitizer.push(b"\x1b[3");
        assert_eq!(
            prompt_tracker.observe(&frame, base + Duration::from_secs(1)),
            PromptObservation::Wait
        );
        let frame = sanitizer.push(b"2morangepi@orangepi5plus:~$ \x1b[0m");
        assert_eq!(
            prompt_tracker.observe(&frame, base + Duration::from_secs(2)),
            PromptObservation::Shell
        );

        let mut login_tracker = PromptTracker::new(ready);
        let mut sanitizer = TerminalSanitizer::default();
        let frame = sanitizer.push(b"orangepi5plus log");
        assert_eq!(
            login_tracker.observe(&frame, base + Duration::from_secs(1)),
            PromptObservation::Wait
        );
        let frame = sanitizer.push(b"in: ");
        assert_eq!(
            login_tracker.observe(&frame, base + Duration::from_secs(2)),
            PromptObservation::Wait
        );
        assert_eq!(
            login_tracker.on_timeout(base + Duration::from_secs(17)),
            PromptTimeout::InteractiveLogin
        );

        let mut uboot_tracker = PromptTracker::new(ready);
        let mut sanitizer = TerminalSanitizer::default();
        let frame = sanitizer.push(b"U-B");
        assert_eq!(
            uboot_tracker.observe(&frame, base + Duration::from_secs(1)),
            PromptObservation::Wait
        );
        let frame = sanitizer.push(b"oot# ");
        assert_eq!(
            uboot_tracker.observe(&frame, base + Duration::from_secs(2)),
            PromptObservation::Wait
        );
        assert_eq!(
            uboot_tracker.on_timeout(base + Duration::from_secs(7)),
            PromptTimeout::Uboot
        );

        let mut continued_boot = PromptTracker::new(ready);
        continued_boot.observe("U-Boot# ", base + Duration::from_secs(1));
        continued_boot.observe("\nStarting kernel...", base + Duration::from_secs(2));
        assert_eq!(continued_boot.next_deadline(), ready);
    }

    #[test]
    fn identity_verification_uses_uname_and_proc_version_for_ordinary_users() {
        let identity = [
            LINUX_IDENTITY_BEGIN,
            "\nLinux\n5.15.0-board\naarch64\n",
            LINUX_PROC_BEGIN,
            "\nLinux version 5.15.0-\nboard (buildd@board) gcc 11.2.0\n",
            LINUX_PROC_END,
            "\n",
            LINUX_IDENTITY_END,
            "\n",
        ]
        .iter()
        .copied()
        .collect::<String>();
        let echoed = format!("{}\n{identity}", linux_identity_command());
        let parsed = parse_linux_identity(&echoed).unwrap();
        assert_eq!(parsed.kernel_release, "5.15.0-board");
        assert_eq!(parsed.machine, "aarch64");

        let wrong_kernel = identity.replace("Linux\n5.15.0-board", "StarryOS\n5.15.0-board");
        assert!(parse_linux_identity(&wrong_kernel).is_err());
        let mismatched_proc = identity.replace(
            "Linux version 5.15.0-\nboard",
            "Linux version 5.15.1-\nboard",
        );
        assert!(parse_linux_identity(&mismatched_proc).is_err());
    }

    #[test]
    fn cpu_observation_reads_board_capacity_without_using_command_echo() {
        let transcript = [
            LINUX_IDENTITY_BEGIN,
            "\nLinux\n6.1.0-board\naarch64\n",
            LINUX_PROC_BEGIN,
            "\nLinux version 6.1.0-board (buildd@board)\n",
            LINUX_PROC_END,
            "\nAXBUILD_BENCH_LINUX_ALLOWED=0-7\n",
            "AXBUILD_BENCH_LINUX_present=0-7\n",
            "AXBUILD_BENCH_LINUX_online=0-3\n",
            "AXBUILD_BENCH_LINUX_possible=0-7\n",
            LINUX_IDENTITY_END,
            "\n",
        ]
        .concat();
        let echoed = format!("{}\n{transcript}", linux_identity_command());
        let identity = parse_linux_identity(&echoed).unwrap();
        assert_eq!(identity.kernel_release, "6.1.0-board");
        let observation = parse_linux_cpu_observation(&echoed).unwrap();
        assert_eq!(observation.allowed, "0-7");
        assert_eq!(observation.present.as_deref(), Some("0-7"));
        assert_eq!(observation.online.as_deref(), Some("0-3"));
        assert_eq!(observation.possible.as_deref(), Some("0-7"));
    }

    #[test]
    fn bootstrap_command_uses_secure_temp_file_integrity_and_cleanup_checks() {
        let digest = "a".repeat(64);
        let command = build_linux_bootstrap_command(
            "http://192.0.2.1/entry.sh",
            &digest,
            &affinity_plan("0-3", false),
        );
        assert!(command.contains("mktemp /tmp/tg-bench.XXXXXX"));
        assert!(!command.contains("tg-bench-$$"));
        assert!(command.contains(digest.as_str()));
        assert!(command.contains("sha256sum -c -"));
        assert!(command.contains("sh \"$f\""));
        assert!(command.contains("sh \"$f\" '0-3'"));
        assert!(command.contains("rm -f \"$f\""));
        assert!(command.contains("cleanup_rc=$?"));
        assert!(command.contains("CLEANUP failed"));
        assert!(command.contains("EXIT \"$rc\""));
        assert!(!command.contains("sudo"));
        assert!(!command.contains(LINUX_CLEANUP_FAILED));
        assert!(!command.contains(LINUX_INTEGRITY_FAILED));
        assert!(!command.contains(LINUX_EXIT_PREFIX));
    }

    #[test]
    fn bootstrap_command_uses_taskset_only_when_narrowing_is_required() {
        let digest = "a".repeat(64);
        let exact = build_linux_bootstrap_command(
            "http://192.0.2.1/entry.sh",
            &digest,
            &affinity_plan("0-3", false),
        );
        assert!(exact.contains("sh \"$f\" '0-3'"));
        assert!(!exact.contains("taskset"));

        let narrowed = build_linux_bootstrap_command(
            "http://192.0.2.1/entry.sh",
            &digest,
            &affinity_plan("0-3", true),
        );
        assert!(narrowed.contains("command -v taskset >/dev/null 2>&1"));
        assert!(narrowed.contains("taskset -c '0-3' sh \"$f\" '0-3'"));
        assert!(!narrowed.contains("taskset -p"));
        assert!(!narrowed.contains("sudo"));
    }

    #[test]
    fn serial_commands_avoid_tty_mutation_and_echo_marker_collisions() {
        let digest = "a".repeat(64);
        let identity = linux_identity_command();
        let bootstrap = build_linux_bootstrap_command(
            "http://192.0.2.1/entry.sh",
            &digest,
            &affinity_plan("0-3", false),
        );
        for command in [&identity, &bootstrap] {
            assert!(command.len() < 4096);
            assert!(!command.contains("stty -echo"));
            assert!(!command.contains("stty echo"));
        }

        assert!(identity.contains("uname -s"));
        assert!(identity.contains("uname -r"));
        assert!(identity.contains("uname -m"));
        assert!(identity.contains("cat /proc/version"));
        assert!(identity.contains("Cpus_allowed_list"));
        assert!(identity.contains("/sys/devices/system/cpu"));
        for marker in [
            LINUX_IDENTITY_BEGIN,
            LINUX_PROC_BEGIN,
            LINUX_PROC_END,
            LINUX_IDENTITY_END,
        ] {
            assert!(!identity.contains(marker));
        }
    }

    #[test]
    fn serial_commands_contain_only_printable_characters() {
        let digest = "a".repeat(64);
        let identity = linux_identity_command();
        let exact = build_linux_bootstrap_command(
            "http://192.0.2.1/entry.sh",
            &digest,
            &affinity_plan("0-3", false),
        );
        let narrowed = build_linux_bootstrap_command(
            "http://192.0.2.1/entry.sh",
            &digest,
            &affinity_plan("0-3", true),
        );
        for command in [&identity, &exact, &narrowed] {
            assert!(
                command
                    .chars()
                    .all(|character| character == ' ' || character.is_ascii_graphic()),
                "serial command contains a control or non-ASCII character: {command:?}"
            );
        }
    }
}
