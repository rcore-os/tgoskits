use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
    process::Command,
    thread::{self, JoinHandle},
};

use anyhow::{Context, bail, ensure};
use filedescriptor::{FileDescriptor, Pipe, StdioDescriptor};
use serde::Deserialize;
use tempfile::NamedTempFile;

use super::BoardTestGroup;

const POSTPROCESS_FILE: &str = "postprocess.toml";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct BoardPostprocessConfig {
    performance_report: PerformanceReportConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct PerformanceReportConfig {
    parser: ReportParser,
    id: String,
    name: String,
    #[serde(default)]
    require_complete_iperf3_matrix: bool,
    #[serde(default)]
    expected_iperf3_pairs: Option<usize>,
    #[serde(default)]
    expected_iperf3_pair_order: Vec<String>,
    #[serde(default)]
    expected_iperf3_duration_seconds: Option<u64>,
    #[serde(default)]
    iperf3_duration_tolerance_seconds: Option<u64>,
    #[serde(default)]
    expected_iperf3_streams: Option<u32>,
    #[serde(default)]
    expected_cpufreq_hz: Option<u64>,
    #[serde(default)]
    expected_cpufreq_domains: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReportParser {
    CiPerfReport,
}

pub(super) struct CasePostprocess {
    config: PerformanceReportConfig,
}

pub(super) struct StdoutCapture {
    saved_stdout: Option<FileDescriptor>,
    reader: Option<JoinHandle<io::Result<()>>>,
    log: Option<NamedTempFile>,
}

pub(super) fn load(group: &BoardTestGroup) -> anyhow::Result<Option<CasePostprocess>> {
    if group.selected_checks.is_some() {
        return Ok(None);
    }
    let case_dir = group
        .board_test_config_path
        .parent()
        .context("board test config has no directory")?;
    let path = case_dir.join(POSTPROCESS_FILE);
    let source = match fs::read_to_string(&path) {
        Ok(source) => source,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    let config: BoardPostprocessConfig =
        toml::from_str(&source).with_context(|| format!("failed to parse {}", path.display()))?;
    validate_report_config(&config.performance_report, &path)?;
    Ok(Some(CasePostprocess {
        config: config.performance_report,
    }))
}

impl CasePostprocess {
    pub(super) fn start_capture(&self) -> anyhow::Result<StdoutCapture> {
        StdoutCapture::start()
    }

    pub(super) async fn render(
        &self,
        workspace_root: &Path,
        log_path: &Path,
    ) -> anyhow::Result<()> {
        let workspace_root = workspace_root.to_path_buf();
        let config = self.config.clone();
        let log_path = log_path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            render_stdout_report(&workspace_root, &config, &log_path)
        })
        .await
        .context("board stdout postprocess task failed")?
    }
}

impl StdoutCapture {
    fn start() -> anyhow::Result<Self> {
        io::stdout()
            .flush()
            .context("failed to flush stdout before capture")?;
        let pipe = Pipe::new().context("failed to create stdout capture pipe")?;
        let log = NamedTempFile::new().context("failed to create stdout capture log")?;
        let saved_stdout = FileDescriptor::redirect_stdio(&pipe.write, StdioDescriptor::Stdout)
            .context("failed to redirect stdout")?;
        drop(pipe.write);

        let mut capture = Self {
            saved_stdout: Some(saved_stdout),
            reader: None,
            log: Some(log),
        };
        let terminal = capture
            .saved_stdout
            .as_ref()
            .context("stdout capture lost its saved descriptor")?
            .try_clone()
            .context("failed to duplicate saved stdout")?
            .as_file()
            .context("failed to open saved stdout")?;
        let log = capture
            .log
            .as_ref()
            .context("stdout capture lost its log")?
            .reopen()
            .context("failed to reopen stdout capture log")?;
        let reader = pipe.read;
        capture.reader = Some(
            thread::Builder::new()
                .name("axvisor-board-stdout".to_string())
                .spawn(move || tee_stdout(reader, terminal, log))
                .context("failed to start stdout capture reader")?,
        );
        Ok(capture)
    }

    pub(super) fn finish(mut self) -> anyhow::Result<NamedTempFile> {
        self.restore()?;
        self.join_reader()?;
        self.log
            .take()
            .context("stdout capture log was already taken")
    }

    fn restore(&mut self) -> anyhow::Result<()> {
        let Some(saved_stdout) = self.saved_stdout.as_ref() else {
            return Ok(());
        };
        let _ = io::stdout().flush();
        let pipe_end = FileDescriptor::redirect_stdio(saved_stdout, StdioDescriptor::Stdout)
            .context("failed to restore stdout")?;
        drop(pipe_end);
        self.saved_stdout.take();
        Ok(())
    }

    fn join_reader(&mut self) -> anyhow::Result<()> {
        let Some(reader) = self.reader.take() else {
            return Ok(());
        };
        reader
            .join()
            .map_err(|_| anyhow::anyhow!("stdout capture reader panicked"))?
            .context("stdout capture reader failed")
    }
}

impl Drop for StdoutCapture {
    fn drop(&mut self) {
        let _ = self.restore();
        let _ = self.join_reader();
    }
}

fn tee_stdout(mut reader: FileDescriptor, mut terminal: File, mut log: File) -> io::Result<()> {
    let mut buffer = [0u8; 8192];
    let mut log_error = None;
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        let _ = terminal.write_all(chunk);
        let _ = terminal.flush();
        if log_error.is_none()
            && let Err(error) = log.write_all(chunk)
        {
            log_error = Some(error);
        }
    }
    let _ = terminal.flush();
    if let Some(error) = log_error {
        return Err(error);
    }
    log.flush()
}

fn validate_report_config(config: &PerformanceReportConfig, path: &Path) -> anyhow::Result<()> {
    ensure!(
        !config.id.trim().is_empty(),
        "`performance_report.id` must not be empty in {}",
        path.display()
    );
    ensure!(
        !config.name.trim().is_empty(),
        "`performance_report.name` must not be empty in {}",
        path.display()
    );
    ensure!(
        config.expected_iperf3_pairs != Some(0),
        "`performance_report.expected_iperf3_pairs` must be greater than zero in {}",
        path.display()
    );
    let has_iperf3_expectations = config.expected_iperf3_pairs.is_some()
        || !config.expected_iperf3_pair_order.is_empty()
        || config.expected_iperf3_duration_seconds.is_some()
        || config.iperf3_duration_tolerance_seconds.is_some()
        || config.expected_iperf3_streams.is_some()
        || config.expected_cpufreq_hz.is_some()
        || !config.expected_cpufreq_domains.is_empty();
    ensure!(
        !has_iperf3_expectations || config.require_complete_iperf3_matrix,
        "iperf3 matrix expectations require `require_complete_iperf3_matrix = true` in {}",
        path.display()
    );
    ensure!(
        config
            .expected_iperf3_pair_order
            .iter()
            .all(|pair| !pair.trim().is_empty() && !pair.contains(',')),
        "`performance_report.expected_iperf3_pair_order` entries must be non-empty and contain no \
         commas in {}",
        path.display()
    );
    ensure!(
        config
            .expected_iperf3_pair_order
            .iter()
            .collect::<HashSet<_>>()
            .len()
            == config.expected_iperf3_pair_order.len(),
        "`performance_report.expected_iperf3_pair_order` must not contain duplicates in {}",
        path.display()
    );
    if let Some(expected_pairs) = config.expected_iperf3_pairs
        && !config.expected_iperf3_pair_order.is_empty()
    {
        ensure!(
            config.expected_iperf3_pair_order.len() == expected_pairs,
            "`performance_report.expected_iperf3_pair_order` length must match \
             `expected_iperf3_pairs` in {}",
            path.display()
        );
    }
    ensure!(
        config.expected_iperf3_duration_seconds != Some(0),
        "`performance_report.expected_iperf3_duration_seconds` must be greater than zero in {}",
        path.display()
    );
    ensure!(
        config.expected_iperf3_streams != Some(0),
        "`performance_report.expected_iperf3_streams` must be greater than zero in {}",
        path.display()
    );
    ensure!(
        config.expected_cpufreq_hz != Some(0),
        "`performance_report.expected_cpufreq_hz` must be greater than zero in {}",
        path.display()
    );
    ensure!(
        config
            .expected_cpufreq_domains
            .iter()
            .all(|&domain| domain > 0),
        "`performance_report.expected_cpufreq_domains` must contain positive domains in {}",
        path.display()
    );
    ensure!(
        config
            .expected_cpufreq_domains
            .iter()
            .collect::<HashSet<_>>()
            .len()
            == config.expected_cpufreq_domains.len(),
        "`performance_report.expected_cpufreq_domains` must not contain duplicates in {}",
        path.display()
    );
    ensure!(
        config.expected_cpufreq_hz.is_none() || !config.expected_cpufreq_domains.is_empty(),
        "`performance_report.expected_cpufreq_domains` must not be empty when \
         `expected_cpufreq_hz` is set in {}",
        path.display()
    );
    Ok(())
}

fn render_stdout_report(
    workspace_root: &Path,
    config: &PerformanceReportConfig,
    log_path: &Path,
) -> anyhow::Result<()> {
    let report_dir = tempfile::tempdir().context("failed to create report output directory")?;
    let report_path = report_dir.path().join("report.md");
    let script = workspace_root.join("scripts/test/ci_perf_report.py");
    match config.parser {
        ReportParser::CiPerfReport => {
            run_ci_perf_report(workspace_root, &script, config, log_path, &report_path)?
        }
    }
    let report = fs::read_to_string(report_path).context("failed to read rendered report")?;
    println!("\n[axbuild] board performance summary:");
    print!("{report}");
    if !report.ends_with('\n') {
        println!();
    }
    io::stdout()
        .flush()
        .context("failed to flush board performance summary")
}

fn run_ci_perf_report(
    workspace_root: &Path,
    script: &Path,
    config: &PerformanceReportConfig,
    log_path: &Path,
    report_path: &Path,
) -> anyhow::Result<()> {
    let mut command = Command::new("python3");
    command
        .current_dir(workspace_root)
        .arg(script)
        .arg("--check-id")
        .arg(config.id.trim())
        .arg("--check-name")
        .arg(config.name.trim())
        .arg("--log")
        .arg(log_path)
        .arg("--output")
        .arg(report_path);
    if config.require_complete_iperf3_matrix {
        command.arg("--require-complete-iperf3-matrix");
    }
    if let Some(expected_pairs) = config.expected_iperf3_pairs {
        command
            .arg("--expect-iperf3-pairs")
            .arg(expected_pairs.to_string());
    }
    if !config.expected_iperf3_pair_order.is_empty() {
        command
            .arg("--expect-iperf3-pair-order")
            .arg(config.expected_iperf3_pair_order.join(","));
    }
    if let Some(duration) = config.expected_iperf3_duration_seconds {
        command
            .arg("--expect-iperf3-duration-seconds")
            .arg(duration.to_string());
    }
    if let Some(tolerance) = config.iperf3_duration_tolerance_seconds {
        command
            .arg("--iperf3-duration-tolerance-seconds")
            .arg(tolerance.to_string());
    }
    if let Some(streams) = config.expected_iperf3_streams {
        command
            .arg("--expect-iperf3-streams")
            .arg(streams.to_string());
    }
    if let Some(cpufreq_hz) = config.expected_cpufreq_hz {
        command
            .arg("--expect-cpufreq-hz")
            .arg(cpufreq_hz.to_string());
    }
    if !config.expected_cpufreq_domains.is_empty() {
        let domains = config
            .expected_cpufreq_domains
            .iter()
            .map(|domain| domain.to_string())
            .collect::<Vec<_>>()
            .join(",");
        command.arg("--expect-cpufreq-domains").arg(domains);
    }
    let output = command
        .output()
        .with_context(|| format!("failed to run {}", script.display()))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    bail!(
        "{} failed with {}: {}",
        script.display(),
        output.status,
        stderr.trim()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(path: &Path) -> BoardTestGroup {
        BoardTestGroup {
            selected_checks: None,
            name: "fixture/performance".into(),
            board_name: "fixture".into(),
            build_config: std::path::PathBuf::from("build.toml"),
            board_test_config_path: path.to_path_buf(),
        }
    }

    #[test]
    fn parses_declared_stdout_performance_report() {
        let config: BoardPostprocessConfig = toml::from_str(
            r#"
[performance_report]
parser = "ci_perf_report"
id = "fixture/performance"
name = "Fixture performance"
require_complete_iperf3_matrix = true
expected_iperf3_pairs = 4
expected_iperf3_pair_order = [
  "linux-linux",
  "starryos-starryos",
  "arceos-arceos",
  "linux-starryos",
]
expected_iperf3_duration_seconds = 60
iperf3_duration_tolerance_seconds = 1
expected_iperf3_streams = 1
expected_cpufreq_hz = 1800000000
expected_cpufreq_domains = [1, 2]
"#,
        )
        .unwrap();

        assert_eq!(
            config.performance_report,
            PerformanceReportConfig {
                parser: ReportParser::CiPerfReport,
                id: "fixture/performance".into(),
                name: "Fixture performance".into(),
                require_complete_iperf3_matrix: true,
                expected_iperf3_pairs: Some(4),
                expected_iperf3_pair_order: vec![
                    "linux-linux".into(),
                    "starryos-starryos".into(),
                    "arceos-arceos".into(),
                    "linux-starryos".into(),
                ],
                expected_iperf3_duration_seconds: Some(60),
                iperf3_duration_tolerance_seconds: Some(1),
                expected_iperf3_streams: Some(1),
                expected_cpufreq_hz: Some(1_800_000_000),
                expected_cpufreq_domains: vec![1, 2],
            }
        );
    }

    #[test]
    fn rejects_mismatched_iperf3_pair_order() {
        let config: BoardPostprocessConfig = toml::from_str(
            r#"
[performance_report]
parser = "ci_perf_report"
id = "fixture/performance"
name = "Fixture performance"
require_complete_iperf3_matrix = true
expected_iperf3_pairs = 4
expected_iperf3_pair_order = ["linux-linux"]
"#,
        )
        .unwrap();

        let error =
            validate_report_config(&config.performance_report, Path::new("postprocess.toml"))
                .unwrap_err();

        assert!(error.to_string().contains("length must match"));
    }

    #[test]
    fn discovers_postprocess_beside_the_selected_board_config() {
        let temp = tempfile::tempdir().unwrap();
        let board_config = temp.path().join("board-fixture.toml");
        std::fs::write(&board_config, "").unwrap();
        std::fs::write(
            temp.path().join(POSTPROCESS_FILE),
            r#"
[performance_report]
parser = "ci_perf_report"
id = "fixture/performance"
name = "Fixture performance"
require_complete_iperf3_matrix = true
expected_iperf3_pairs = 4
"#,
        )
        .unwrap();

        let postprocess = load(&group(&board_config)).unwrap().unwrap();

        assert_eq!(postprocess.config.id, "fixture/performance");
        assert_eq!(postprocess.config.expected_iperf3_pairs, Some(4));

        let mut selected_checks = group(&board_config);
        selected_checks.selected_checks = Some(vec!["subset".into()]);
        assert!(load(&selected_checks).unwrap().is_none());
    }
}
