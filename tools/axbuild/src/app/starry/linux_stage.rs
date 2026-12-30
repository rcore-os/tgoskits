use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};

use anyhow::{Context, bail, ensure};
use ax_config::RuntimeValues;
use ostool::{
    board::{
        BoardRunRequest, RunBoardOptions,
        client::BoardServerClient,
        config::BoardRunConfig,
        global_config::BoardEndpoint,
        serial_stream::connect_serial_stream,
        session::{BoardSession, BoardSessionContext},
    },
    utils::replace_placeholders,
};
use ostool_service::shell_check::{ResolvedShellCheckStep, normalize_shell_check_steps};
use regex::Regex;
use sha2::{Digest, Sha256};

use super::{
    ArgsAppBoard,
    board_assets::{AppBoardSessionUploads, normalize_session_relative_path},
};
use crate::{
    starry::test::PreparedBoardSessionAssets,
    tools::board::{SessionFileArg, connect_with_session_files},
};

mod serial;

const BOARD_SESSION_WAIT: Duration = Duration::from_secs(30 * 60);
const LINUX_AFFINITY_CHECK: &str = concat!(
    "tg_bench_expected=$1\n",
    "shift\n",
    "tg_bench_allowed=\n",
    "tg_bench_tab=$(printf '\\t')\n",
    "while IFS=\" $tg_bench_tab\" read -r tg_bench_name tg_bench_value; do\n",
    "  case \"$tg_bench_name\" in\n",
    "    Cpus_allowed_list:) tg_bench_allowed=$tg_bench_value ;;\n",
    "  esac\n",
    "done < /proc/self/status\n",
    "unset tg_bench_tab\n",
    "printf '\\nAXBUILD_BENCH_LINUX_AFFINITY expected=%s observed=%s\\n' \"$tg_bench_expected\" \
     \"$tg_bench_allowed\"\n",
    "[ -n \"$tg_bench_expected\" ] && [ -n \"$tg_bench_allowed\" ] && [ \"$tg_bench_allowed\" = \
     \"$tg_bench_expected\" ] || exit 125\n",
);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CpuAffinityBudget {
    cpus: CpuList,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct LinuxCpuObservation {
    pub(super) allowed: String,
    pub(super) present: Option<String>,
    pub(super) online: Option<String>,
    pub(super) possible: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LinuxAffinityPlan {
    pub(super) expected_list: String,
    pub(super) tighten: bool,
}

pub(super) struct LinuxSerialRun<'a> {
    pub(super) board_config: &'a BoardRunConfig,
    pub(super) shell_step: ResolvedShellCheckStep,
    pub(super) top_fail_regex: &'a [Regex],
    pub(super) cpu_budget: &'a CpuAffinityBudget,
}

pub(crate) fn shared_cpu_budget(runtime: &RuntimeValues) -> anyhow::Result<CpuAffinityBudget> {
    ensure!(
        runtime.cpu_capacity > 0,
        "Starry runtime CPU capacity must be nonzero"
    );
    let exclusive = runtime.exclusive_cpu_pool.mask();
    // housekeeping_cpus only narrows housekeeping workers; ordinary shared
    // threads remain eligible on every CPU outside exclusive_cpu_pool.
    let cpus = CpuList(
        (0..runtime.cpu_capacity)
            .filter(|cpu| *cpu >= u128::BITS as usize || (exclusive & (1_u128 << *cpu)) == 0)
            .collect::<Vec<_>>(),
    );
    ensure!(
        !cpus.0.is_empty(),
        "Starry runtime exclusive_cpu_pool excludes every shared CPU for ordinary processes"
    );
    Ok(CpuAffinityBudget { cpus })
}

/// Upload the prepared app assets and connect to the board's default Linux.
///
/// This path deliberately stops before building or booting Starry. The
/// operator can run and persist the exact uploaded helper from Linux, release
/// the lease, and then start the normal Starry board flow.
pub(crate) async fn stage_in_default_linux(
    args: &ArgsAppBoard,
    board_config: &BoardRunConfig,
    assets: &PreparedBoardSessionAssets,
) -> anyhow::Result<()> {
    let session_files = assets
        .relative_paths
        .iter()
        .map(|relative_path| {
            let relative_path_text = relative_path.to_str().ok_or_else(|| {
                anyhow::anyhow!(
                    "session file path is not valid UTF-8: {}",
                    relative_path.display()
                )
            })?;
            SessionFileArg::new(
                relative_path_text.to_string(),
                assets.root.join(relative_path),
            )
            .map_err(anyhow::Error::msg)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let endpoint = resolve_board_endpoint(args, board_config)?;
    let board_type = resolved_board_type(args, board_config);

    connect_with_session_files(endpoint, board_type, &session_files).await
}

pub(crate) async fn run_benchmark_linux(
    args: &ArgsAppBoard,
    board_config: &BoardRunConfig,
    uploads: &AppBoardSessionUploads,
    script_template: &str,
    cpu_budget: &CpuAffinityBudget,
) -> anyhow::Result<String> {
    let mut steps = board_config.shell_check_steps.clone();
    let resolved_steps = normalize_shell_check_steps(&mut steps, "benchmark board config")?;
    ensure!(
        resolved_steps.len() == 1,
        "benchmark board execution requires exactly one shell check step"
    );
    let shell_step = resolved_steps
        .into_iter()
        .next()
        .context("benchmark board shell check step is missing")?;
    ensure!(
        shell_step
            .success_regex
            .as_deref()
            .is_some_and(|patterns| !patterns.is_empty()),
        "benchmark board shell check step requires a success_regex"
    );
    let top_fail_regex = compile_regexes(&board_config.fail_regex)?;

    // Validate the exact same explicit and prepared session-file set before
    // allocating the board that Starry will later reuse.
    BoardRunRequest::new(board_config.clone(), RunBoardOptions::default())
        .with_session_files(&uploads.root, &uploads.relative_paths)?;

    let endpoint = resolve_board_endpoint(args, board_config)?;
    let board_type = resolved_board_type(args, board_config);
    let client = BoardServerClient::connect(endpoint).await?;
    let session =
        BoardSession::acquire_waiting(client.clone(), board_type, None, BOARD_SESSION_WAIT)
            .await
            .with_context(|| format!("failed to acquire default Linux board `{board_type}`"))?;
    print_allocated_linux_session(&session, board_type);

    let board_id = session.info().board_id.clone();
    let session_result = if board_id.trim().is_empty() {
        Err(anyhow::anyhow!(
            "Linux board session did not report a physical board_id"
        ))
    } else {
        let serial_run = LinuxSerialRun {
            board_config,
            shell_step,
            top_fail_regex: &top_fail_regex,
            cpu_budget,
        };
        run_allocated_linux_session(&client, &session, uploads, script_template, &serial_run).await
    };
    let release_result = session.release().await;
    combine_cleanup(
        session_result,
        release_result,
        "release the Linux board session",
    )?;
    Ok(board_id)
}

fn resolve_board_endpoint(
    args: &ArgsAppBoard,
    board_config: &BoardRunConfig,
) -> anyhow::Result<BoardEndpoint> {
    let global_config = ostool::board::load_board_global_config_with_notice()?;
    let server = args
        .server
        .as_deref()
        .or(board_config.server.as_deref())
        .unwrap_or(&global_config.board.server);
    let port = args.port.or(board_config.port).or(global_config.board.port);
    let auth_mode = board_config
        .auth_mode
        .unwrap_or(global_config.board.auth_mode);
    BoardEndpoint::new(server, port, auth_mode)
}

fn resolved_board_type<'a>(args: &'a ArgsAppBoard, board_config: &'a BoardRunConfig) -> &'a str {
    args.board_type
        .as_deref()
        .unwrap_or(&board_config.board_type)
}

async fn run_allocated_linux_session(
    client: &BoardServerClient,
    session: &BoardSession,
    uploads: &AppBoardSessionUploads,
    script_template: &str,
    run: &LinuxSerialRun<'_>,
) -> anyhow::Result<()> {
    if !session.info().serial_available {
        bail!("board has no serial configuration");
    }

    let context = session.context().await?;
    let uploaded_files = upload_session_assets(session, uploads).await?;
    let rendered_script = expand_session_placeholders(script_template, &context, &uploaded_files)?;
    let rendered_script = add_linux_affinity_check(&rendered_script)?;
    let script_sha256 = format!("{:x}", Sha256::digest(rendered_script.as_bytes()));
    let script_relative_path = "tg-bench/linux-entry.sh";
    ensure!(
        !uploaded_files.contains_key(script_relative_path),
        "session assets collide with reserved Linux benchmark script path `{script_relative_path}`"
    );
    let shared_script = session
        .upload_shared_file(script_relative_path, rendered_script.into_bytes())
        .await?;

    let ws_path = session
        .info()
        .ws_url
        .as_deref()
        .context("server did not return a serial websocket URL")?;
    let ws_url = client.resolve_ws_url(ws_path)?;
    let authorization = client.websocket_authorization().await?;
    let (writer, reader, tasks) = connect_serial_stream(ws_url, authorization).await?;
    let interaction = serial::interact_with_linux_serial(
        writer,
        reader,
        run,
        shared_script.http_url.as_str(),
        &script_sha256,
    )
    .await;
    let shutdown = tasks.shutdown_with_timeout(Duration::from_secs(2)).await;
    combine_cleanup(interaction, shutdown, "shut down the Linux serial stream")
}

async fn upload_session_assets(
    session: &BoardSession,
    uploads: &AppBoardSessionUploads,
) -> anyhow::Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    for relative_path in &uploads.relative_paths {
        let relative = normalize_session_relative_path(relative_path)?;
        let source = uploads.root.join(relative_path);
        let bytes = tokio::fs::read(&source).await.with_context(|| {
            format!(
                "failed to read Linux benchmark session file `{}`",
                source.display()
            )
        })?;
        let shared = session.upload_shared_file(&relative, bytes).await?;
        if files
            .insert(relative.clone(), shared.http_url.to_string())
            .is_some()
        {
            bail!("duplicate Linux benchmark session file path `{relative}`");
        }
    }
    Ok(files)
}

fn add_linux_affinity_check(script: &str) -> anyhow::Result<String> {
    let (header, body) = script
        .split_once('\n')
        .context("Linux benchmark script is missing its operating-system header")?;
    ensure!(
        header == "export TG_BENCH_OS=linux",
        "Linux benchmark script must start with `export TG_BENCH_OS=linux`, found `{header}`"
    );
    Ok(format!("{header}\n{LINUX_AFFINITY_CHECK}{body}"))
}

pub(super) fn plan_linux_cpu_affinity(
    budget: &CpuAffinityBudget,
    observation: &LinuxCpuObservation,
) -> anyhow::Result<LinuxAffinityPlan> {
    let (capacity_source, capacity_raw) = [
        ("present", observation.present.as_deref()),
        ("online", observation.online.as_deref()),
        ("possible", observation.possible.as_deref()),
    ]
    .into_iter()
    .find_map(|(source, raw)| {
        raw.filter(|raw| !raw.trim().is_empty())
            .map(|raw| (source, raw))
    })
    .context(
        "Linux did not report a board CPU capacity set from \
         /sys/devices/system/cpu/{present,online,possible}",
    )?;
    let capacity = CpuList::parse(
        &format!("Linux {capacity_source} CPU capacity"),
        capacity_raw,
    )?;
    ensure!(
        capacity.is_contiguous_from_zero(),
        "Linux board CPU capacity `{}` from `{capacity_source}` is sparse or missing CPU 0; \
         refusing to use it as a Starry-comparable CPU set",
        capacity.linux_list()
    );

    let allowed = CpuList::parse("Linux Cpus_allowed_list", &observation.allowed)?;
    // Match logical shared CPU IDs only; physical big/little equivalence is
    // intentionally outside this budget.
    let target = CpuList(
        budget
            .cpus
            .0
            .iter()
            .copied()
            .filter(|cpu| capacity.contains(*cpu))
            .collect(),
    );
    ensure!(
        !target.0.is_empty(),
        "Starry shared CPU set `{}` has no intersection with Linux board CPU capacity `{}`",
        budget.cpus.linux_list(),
        capacity.linux_list()
    );
    let missing = CpuList(
        target
            .0
            .iter()
            .copied()
            .filter(|cpu| !allowed.contains(*cpu))
            .collect(),
    );
    ensure!(
        missing.0.is_empty(),
        "Linux allowed CPUs `{}` do not cover the required Starry shared CPU set `{}` (missing \
         `{}`)",
        allowed.linux_list(),
        target.linux_list(),
        missing.linux_list()
    );

    let tighten = allowed != target;
    Ok(LinuxAffinityPlan {
        expected_list: target.linux_list(),
        tighten,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CpuList(Vec<usize>);

impl CpuList {
    fn parse(label: &str, raw: &str) -> anyhow::Result<Self> {
        let raw = raw.trim();
        ensure!(!raw.is_empty(), "{label} is empty");
        let mut cpus = BTreeSet::new();
        for part in raw.split(',') {
            let part = part.trim();
            ensure!(
                !part.is_empty(),
                "{label} `{raw}` contains an empty CPU entry"
            );
            let (first, last) = part.split_once('-').unwrap_or((part, part));
            let first = Self::parse_id(label, raw, first)?;
            let last = Self::parse_id(label, raw, last)?;
            ensure!(
                first <= last,
                "{label} `{raw}` contains descending CPU range `{part}`"
            );
            for cpu in first..=last {
                ensure!(
                    cpus.insert(cpu),
                    "{label} `{raw}` contains duplicate CPU {cpu}"
                );
            }
        }
        ensure!(!cpus.is_empty(), "{label} is empty");
        Ok(Self(cpus.into_iter().collect()))
    }

    fn parse_id(label: &str, raw: &str, value: &str) -> anyhow::Result<usize> {
        value
            .trim()
            .parse::<usize>()
            .with_context(|| format!("invalid CPU id `{value}` in {label} `{raw}`"))
    }

    fn contains(&self, cpu: usize) -> bool {
        self.0.binary_search(&cpu).is_ok()
    }

    fn is_contiguous_from_zero(&self) -> bool {
        self.0.iter().copied().eq(0..self.0.len())
    }

    fn linux_list(&self) -> String {
        let mut output = String::new();
        let mut index = 0;
        while index < self.0.len() {
            let start = self.0[index];
            let mut end = start;
            while index + 1 < self.0.len() && self.0[index + 1].checked_sub(end) == Some(1) {
                index += 1;
                end = self.0[index];
            }
            if !output.is_empty() {
                output.push(',');
            }
            output.push_str(&start.to_string());
            if end != start {
                output.push('-');
                output.push_str(&end.to_string());
            }
            index += 1;
        }
        output
    }
}

fn expand_session_placeholders(
    input: &str,
    context: &BoardSessionContext,
    uploaded_files: &BTreeMap<String, String>,
) -> anyhow::Result<String> {
    replace_placeholders(input, |placeholder| match placeholder {
        "boardServerIp" => Ok(Some(context.server_ip.to_string())),
        "boardServerHttpBaseUrl" => Ok(Some(context.http_base_url.to_string())),
        "sessionFile" => bail!("session file placeholder must include a relative path"),
        value if value.starts_with("sessionFile:") => {
            let relative = value.strip_prefix("sessionFile:").unwrap_or(value);
            let relative = normalize_session_relative_path(Path::new(relative))?;
            let url = uploaded_files.get(&relative).ok_or_else(|| {
                anyhow::anyhow!(
                    "board script references session file `{relative}` that was not uploaded"
                )
            })?;
            Ok(Some(url.clone()))
        }
        value if value.starts_with("boardServer") || value.starts_with("sessionFile") => {
            bail!("unknown board session placeholder `${{{value}}}`")
        }
        _ => Ok(None),
    })
}

fn print_allocated_linux_session(session: &BoardSession, board_type: &str) {
    let info = session.info();
    println!("Allocated Linux baseline board session:");
    println!("  board_type: {board_type}");
    println!("  board_id: {}", info.board_id);
    println!("  session_id: {}", info.session_id);
    println!("  lease_expires_at: {}", info.lease_expires_at);
    println!("  boot_mode: {}", info.boot_mode);
}

fn compile_regexes(patterns: &[String]) -> anyhow::Result<Vec<Regex>> {
    patterns
        .iter()
        .map(|pattern| {
            Regex::new(pattern).with_context(|| format!("invalid board fail_regex `{pattern}`"))
        })
        .collect()
}

fn combine_cleanup(
    primary: anyhow::Result<()>,
    cleanup: anyhow::Result<()>,
    cleanup_action: &str,
) -> anyhow::Result<()> {
    match (primary, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => Err(error.context(format!("failed to {cleanup_action}"))),
        (Err(error), Err(cleanup_error)) => Err(error.context(format!(
            "additionally failed to {cleanup_action}: {cleanup_error:#}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_placeholders_use_uploaded_urls_and_preserve_shell_variables() {
        let context = BoardSessionContext {
            session_id: "session-1".into(),
            server_ip: "192.0.2.1".parse().unwrap(),
            http_base_url: "http://192.0.2.1:2999/".parse().unwrap(),
        };
        let files = BTreeMap::from([(
            "share/payload.bin".to_string(),
            "http://192.0.2.1:2999/share/payload.bin".to_string(),
        )]);
        let expanded = expand_session_placeholders(
            concat!(
                "server=${boardServerIp}\n",
                "base=${boardServerHttpBaseUrl}\n",
                "payload=${sessionFile:share/payload.bin}\n",
                "keep=${HOME}\n",
            ),
            &context,
            &files,
        )
        .unwrap();
        assert!(expanded.contains("server=192.0.2.1"));
        assert!(expanded.contains("base=http://192.0.2.1:2999/"));
        assert!(expanded.contains("payload=http://192.0.2.1:2999/share/payload.bin"));
        assert!(expanded.contains("keep=${HOME}"));
        assert!(
            expand_session_placeholders("${sessionFile:missing.bin}", &context, &files).is_err()
        );
    }

    #[test]
    fn cleanup_errors_are_reported_with_the_primary_failure() {
        let error = combine_cleanup(
            Err(anyhow::anyhow!("benchmark command failed")),
            Err(anyhow::anyhow!("board release failed")),
            "release the Linux board session",
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("benchmark command failed"));
        assert!(message.contains("board release failed"));
    }

    #[test]
    fn resolved_runtime_shared_mask_drives_linux_affinity_plan() {
        let budget = shared_cpu_budget(
            &ax_config::resolve_runtime(
                Some(4),
                ax_config::RuntimeOptions {
                    exclusive_cpu_pool: Some("1".parse().unwrap()),
                    ..Default::default()
                },
                &ax_config::RuntimeEnv::default(),
            )
            .unwrap(),
        )
        .unwrap();
        let narrowed = plan_linux_cpu_affinity(
            &budget,
            &LinuxCpuObservation {
                allowed: "0-7".into(),
                present: Some("0-7".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(narrowed.expected_list, "0,2-3");
        assert!(narrowed.tighten);

        let exact = plan_linux_cpu_affinity(
            &budget,
            &LinuxCpuObservation {
                allowed: "0,2-3".into(),
                online: Some("0-7".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(exact.expected_list, "0,2-3");
        assert!(!exact.tighten);

        let eight_cpus = shared_cpu_budget(
            &ax_config::resolve_runtime(
                Some(8),
                ax_config::RuntimeOptions::default(),
                &ax_config::RuntimeEnv::default(),
            )
            .unwrap(),
        )
        .unwrap();
        let network = plan_linux_cpu_affinity(
            &eight_cpus,
            &LinuxCpuObservation {
                allowed: "0-7".into(),
                present: Some("0-7".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(network.expected_list, "0-7");
        assert!(!network.tighten);

        let aka_runtime = ax_config::resolve_runtime(
            None,
            ax_config::RuntimeOptions::default(),
            &ax_config::RuntimeEnv::default(),
        )
        .unwrap();
        assert_eq!(aka_runtime.cpu_capacity, ax_config::DEFAULT_CPU_CAPACITY);
        let aka = plan_linux_cpu_affinity(
            &shared_cpu_budget(&aka_runtime).unwrap(),
            &LinuxCpuObservation {
                allowed: "0".into(),
                present: Some("0".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(aka.expected_list, "0");
        assert!(!aka.tighten);
    }

    #[test]
    fn linux_affinity_rejects_missing_or_sparse_cpu_subsets() {
        let budget = shared_cpu_budget(
            &ax_config::resolve_runtime(
                Some(4),
                ax_config::RuntimeOptions::default(),
                &ax_config::RuntimeEnv::default(),
            )
            .unwrap(),
        )
        .unwrap();

        let missing_start = plan_linux_cpu_affinity(
            &budget,
            &LinuxCpuObservation {
                allowed: "1-7".into(),
                present: Some("0-7".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(missing_start.to_string().contains("missing `0`"));

        let sparse_allowed = plan_linux_cpu_affinity(
            &budget,
            &LinuxCpuObservation {
                allowed: "0,2-3".into(),
                present: Some("0-7".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(sparse_allowed.to_string().contains("missing `1`"));

        let sparse_capacity = plan_linux_cpu_affinity(
            &budget,
            &LinuxCpuObservation {
                allowed: "0-3".into(),
                present: Some("0,2-3".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(sparse_capacity.to_string().contains("sparse"));

        let missing_capacity = plan_linux_cpu_affinity(
            &budget,
            &LinuxCpuObservation {
                allowed: "0-3".into(),
                possible: Some("1-3".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(missing_capacity.to_string().contains("missing CPU 0"));
    }

    #[test]
    fn linux_benchmark_script_injects_child_affinity_verification() {
        let script = "export TG_BENCH_OS=linux\nexport FIXTURE=1\necho run\n";
        let wrapped = add_linux_affinity_check(script).unwrap();
        assert!(wrapped.starts_with("export TG_BENCH_OS=linux\n"));
        assert!(wrapped.contains("tg_bench_expected=$1\n"));
        assert!(wrapped.contains("Cpus_allowed_list:)"));
        assert!(wrapped.contains("AXBUILD_BENCH_LINUX_AFFINITY expected=%s observed=%s"));
        assert!(wrapped.contains("|| exit 125"));
        assert!(wrapped.contains("export FIXTURE=1\necho run\n"));
        assert!(!wrapped.contains("taskset"));
        assert!(!wrapped.contains("sudo"));
    }
}
