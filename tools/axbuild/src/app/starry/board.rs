use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail, ensure};
use ostool::{board::config::BoardRunConfig, run::ShellCheckStep, utils::replace_placeholders};
use sha2::{Digest, Sha256};

use super::{
    StarryAppBoardCase,
    board_assets::{GeneratedBoardUpload, normalize_session_relative_path},
    build_config::{
        collect_prefixed_toml_files, default_build_config_for_board_config,
        discover_case_build_config,
    },
    discovery::{resolve_case_dir, resolve_case_relative_path, validate_case_name},
};

const STARRY_BENCHMARK_RUNNER_PATH: &str = "tg-bench/starry-runner.sh";
const STARRY_BENCHMARK_TEMPLATE_PATH: &str = "tg-bench/starry-template.sh";
const STARRY_BENCHMARK_COMPLETION_REGEX: &str = r"(?m)^AXBUILD_BENCH_STARRY_DONE\s*$";
const STARRY_BENCHMARK_FAILURE_REGEX: &str = r"(?m)^AXBUILD_BENCH_STARRY_FAILED\s*$";
const MAX_STARRY_BENCHMARK_COMMAND_BYTES: usize = 4096;

const STARRY_BENCHMARK_RUNNER: &str = r#"#!/bin/sh
[ "$#" -ge 3 ] || exit 1
tg_dir=$1
tg_url=$2
tg_sha=$3
shift 3
[ -n "$tg_dir" ] && [ -d "$tg_dir" ] || exit 1

tg_script="$tg_dir/template.sh"
tg_attempt=0
tg_download_rc=1
while [ "$tg_attempt" -lt 15 ] && [ "$tg_download_rc" -ne 0 ]; do
  tg_attempt=$((tg_attempt + 1))
  rm -f "$tg_script" || exit 1
  if command -v curl >/dev/null 2>&1; then
    curl --connect-timeout 5 --max-time 20 -fsSL "$tg_url" -o "$tg_script" 2>/dev/null
  else
    wget -q -T 20 -O "$tg_script" "$tg_url" 2>/dev/null
  fi
  tg_download_rc=$?
  [ "$tg_download_rc" -eq 0 ] || sleep 2
done
[ "$tg_download_rc" -eq 0 ] && [ -s "$tg_script" ] || exit 1
command -v sha256sum >/dev/null 2>&1 || exit 1
printf '%s  %s\n' "$tg_sha" "$tg_script" |
  sha256sum -c - >/dev/null 2>&1 || exit 1

replace_all() {
  tg_rest=$1
  tg_token=$2
  tg_value=$3
  tg_out=
  while :; do
    case "$tg_rest" in
      *"$tg_token"*) ;;
      *)
        tg_rendered_line=$tg_out$tg_rest
        return 0
        ;;
    esac
    tg_out=$tg_out${tg_rest%%"$tg_token"*}${tg_value}
    tg_rest=${tg_rest#*"$tg_token"}
  done
}

while [ "$#" -ge 2 ]; do
  tg_token=$1
  tg_value=$2
  shift 2
  : > "$tg_dir/render.tmp" || exit 1
  while IFS= read -r tg_line || [ -n "$tg_line" ]; do
    replace_all "$tg_line" "$tg_token" "$tg_value"
    printf '%s\n' "$tg_rendered_line" || exit 1
  done < "$tg_script" > "$tg_dir/render.tmp" || exit 1
  mv "$tg_dir/render.tmp" "$tg_script" || exit 1
done
[ "$#" -eq 0 ] || exit 1

sh "$tg_script"
"#;

#[derive(Debug)]
pub(crate) struct StarryBenchmarkPlan {
    pub(crate) board_config: BoardRunConfig,
    pub(crate) generated_uploads: Vec<GeneratedBoardUpload>,
}

pub(crate) fn resolve_board_case(
    workspace_root: &Path,
    case_name: &str,
    explicit_board_config: Option<&Path>,
) -> anyhow::Result<StarryAppBoardCase> {
    let case_name = validate_case_name(case_name)?;
    let case_dir = resolve_case_dir(workspace_root, case_name)?;

    let init_path = case_dir.join("init.sh");
    ensure!(
        init_path.is_file(),
        "Starry app case `{case_name}` is missing `{}`",
        init_path.display()
    );
    let init_cmd = fs::read_to_string(&init_path)
        .with_context(|| format!("failed to read {}", init_path.display()))?;
    let init_cmd = init_cmd.trim().to_string();
    ensure!(
        !init_cmd.is_empty(),
        "Starry app case `{case_name}` has an empty init script `{}`",
        init_path.display()
    );

    let board_config_path = match explicit_board_config {
        Some(path) => resolve_explicit_board_config(&case_dir, path),
        None => discover_case_board_config(&case_dir)?,
    };
    let (build_input, target) =
        match default_build_config_for_board_config(workspace_root, &case_dir, &board_config_path)?
        {
            Some((board_build_config, target)) => (board_build_config, target),
            None => discover_case_build_config(workspace_root, &case_dir, None)?,
        };

    Ok(StarryAppBoardCase {
        name: case_name.to_string(),
        case_dir,
        init_path,
        init_cmd,
        build_input,
        board_config_path,
        target,
    })
}

pub(crate) fn configure_board_init_step(
    board: &mut BoardRunConfig,
    init_cmd: &str,
) -> anyhow::Result<()> {
    match board.shell_check_steps.as_mut_slice() {
        [step] => {
            ensure!(
                step.shell_prefix.is_some(),
                "Starry app board shell check step requires `shell_prefix`"
            );
            step.shell_cmd = Some(merge_board_init_command(
                init_cmd,
                step.shell_cmd.as_deref(),
            ));
        }
        [] => {
            bail!("Starry app board config must define `shell_check_steps` before board init");
        }
        _ => bail!("Starry app board config must define at most one shell check step"),
    }
    Ok(())
}

pub(crate) fn benchmark_board_script(
    board: &BoardRunConfig,
    init_cmd: &str,
    os: &str,
) -> anyhow::Result<String> {
    let init_cmd = init_cmd.trim();
    ensure!(
        !init_cmd.is_empty(),
        "Starry app board benchmark requires a non-empty init script"
    );

    let mut script = benchmark_prelude(board, os)?;
    script.push('\n');
    script.push_str(init_cmd);
    script.push('\n');
    Ok(script)
}

pub(crate) fn prepare_starry_benchmark_board(
    board: &BoardRunConfig,
    init_cmd: &str,
    uploaded_paths: &[PathBuf],
) -> anyhow::Result<StarryBenchmarkPlan> {
    let step = single_shell_check_step(board)?;
    ensure!(
        step.shell_prefix.is_some(),
        "Starry app board shell check step requires `shell_prefix`"
    );
    ensure!(
        step.success_regex
            .as_ref()
            .is_some_and(|patterns| !patterns.is_empty()),
        "Starry app benchmark board shell check step requires `success_regex`"
    );

    let script = benchmark_board_script(board, init_cmd, "starry")?;
    let uploaded_paths = normalize_uploaded_paths(uploaded_paths)?;
    for reserved in [STARRY_BENCHMARK_RUNNER_PATH, STARRY_BENCHMARK_TEMPLATE_PATH] {
        ensure!(
            !uploaded_paths.contains(reserved),
            "board session assets collide with reserved Starry benchmark path `{reserved}`"
        );
    }
    let (template, placeholders) = tokenize_starry_benchmark_script(&script, &uploaded_paths)?;
    // ostool expands session placeholders only in shell_cmd, so keep the
    // workload in an uploaded template and pass resolved values to the runner.
    let runner = STARRY_BENCHMARK_RUNNER.as_bytes().to_vec();
    let runner_sha256 = sha256_hex(&runner);
    let template_sha256 = sha256_hex(template.as_bytes());
    let command = build_starry_bootstrap_command(&runner_sha256, &template_sha256, &placeholders);
    ensure!(
        !command.contains('\r') && !command.contains('\n'),
        "Starry benchmark bootstrap command must be a single serial line"
    );
    ensure!(
        command.len() < MAX_STARRY_BENCHMARK_COMMAND_BYTES,
        "Starry benchmark bootstrap command is {} bytes, exceeding the {} byte budget",
        command.len(),
        MAX_STARRY_BENCHMARK_COMMAND_BYTES
    );

    let mut board_config = board.clone();
    let original_fail_regex = board_config.shell_check_steps[0].fail_regex.clone();
    board_config.shell_check_steps[0].shell_cmd = Some(command);
    // Preserve the configured success check, then wait for the runner's
    // post-cleanup marker before allowing the board session to complete.
    board_config.shell_check_steps.push(ShellCheckStep {
        shell_prefix: None,
        shell_cmd: None,
        success_regex: Some(vec![STARRY_BENCHMARK_COMPLETION_REGEX.to_string()]),
        fail_regex: original_fail_regex,
        timeout: None,
    });
    if !board_config
        .fail_regex
        .iter()
        .any(|pattern| pattern.as_str() == STARRY_BENCHMARK_FAILURE_REGEX)
    {
        board_config
            .fail_regex
            .push(STARRY_BENCHMARK_FAILURE_REGEX.to_string());
    }

    Ok(StarryBenchmarkPlan {
        board_config,
        generated_uploads: vec![
            GeneratedBoardUpload {
                relative_path: PathBuf::from(STARRY_BENCHMARK_RUNNER_PATH),
                contents: runner,
            },
            GeneratedBoardUpload {
                relative_path: PathBuf::from(STARRY_BENCHMARK_TEMPLATE_PATH),
                contents: template.into_bytes(),
            },
        ],
    })
}

#[derive(Debug)]
struct StarryBenchmarkPlaceholder {
    token: String,
    placeholder: String,
}

fn normalize_uploaded_paths(paths: &[PathBuf]) -> anyhow::Result<BTreeSet<String>> {
    let mut uploaded = BTreeSet::new();
    for path in paths {
        let normalized = normalize_session_relative_path(path)?;
        ensure!(
            uploaded.insert(normalized.clone()),
            "duplicate board session file path `{normalized}`"
        );
    }
    Ok(uploaded)
}

fn tokenize_starry_benchmark_script(
    script: &str,
    uploaded_paths: &BTreeSet<String>,
) -> anyhow::Result<(String, Vec<StarryBenchmarkPlaceholder>)> {
    let mut placeholders: Vec<StarryBenchmarkPlaceholder> = Vec::new();
    let template = replace_placeholders(script, |placeholder| {
        let placeholder = match placeholder {
            "boardServerIp" | "boardServerHttpBaseUrl" => {
                format!("${{{placeholder}}}")
            }
            "sessionFile" => {
                bail!("session file placeholder must include a relative path")
            }
            value if value.starts_with("sessionFile:") => {
                let relative = value.strip_prefix("sessionFile:").unwrap_or(value);
                let normalized = normalize_session_relative_path(Path::new(relative))?;
                ensure!(
                    uploaded_paths.contains(&normalized),
                    "Starry benchmark script references session file `{normalized}` that was not \
                     uploaded"
                );
                format!("${{sessionFile:{normalized}}}")
            }
            value if value.starts_with("boardServer") || value.starts_with("sessionFile") => {
                bail!("unknown board session placeholder `${{{value}}}`")
            }
            _ => return Ok(None),
        };
        if let Some(existing) = placeholders
            .iter()
            .find(|binding| binding.placeholder == placeholder)
        {
            return Ok(Some(existing.token.clone()));
        }
        let token = format!("__TG_BENCH_{}__", placeholders.len());
        ensure!(
            !script.contains(&token),
            "generated Starry benchmark placeholder token collides with script content"
        );
        placeholders.push(StarryBenchmarkPlaceholder {
            token: token.clone(),
            placeholder,
        });
        Ok(Some(token))
    })?;
    Ok((template, placeholders))
}

fn build_starry_bootstrap_command(
    runner_sha256: &str,
    template_sha256: &str,
    placeholders: &[StarryBenchmarkPlaceholder],
) -> String {
    let runner_url =
        shell_single_quote(&["${sessionFile:", STARRY_BENCHMARK_RUNNER_PATH, "}"].concat());
    let template_url =
        shell_single_quote(&["${sessionFile:", STARRY_BENCHMARK_TEMPLATE_PATH, "}"].concat());
    let runner_sha256 = shell_single_quote(runner_sha256);
    let template_sha256 = shell_single_quote(template_sha256);
    let mut command = format!(
        "(set +e;set +u;tg_d=$(mktemp -d \
         /tmp/tg-bench.XXXXXX)||tg_d=;tg_r=\"$tg_d/r.sh\";tg_u={runner_url};tg_rc=1;tg_i=0;while \
         [ -n \"$tg_d\" ]&&[ \"$tg_i\" -lt 15 ]&&[ \"$tg_rc\" -ne 0 ];do tg_i=$((tg_i+1));rm -f \
         \"$tg_r\";if command -v curl >/dev/null 2>&1;then curl --connect-timeout 5 --max-time 20 \
         -fsSL \"$tg_u\" -o \"$tg_r\" 2>/dev/null;else wget -q -T 20 -O \"$tg_r\" \"$tg_u\" \
         2>/dev/null;fi;tg_rc=$?;[ \"$tg_rc\" -eq 0 ]||sleep 2;done;if [ \"$tg_rc\" -eq 0 ]&&[ -s \
         \"$tg_r\" ]&&command -v sha256sum >/dev/null 2>&1&&printf '%s  %s\\n' {runner_sha256} \
         \"$tg_r\"|sha256sum -c - >/dev/null 2>&1;then sh \"$tg_r\" \"$tg_d\" {template_url} \
         {template_sha256}"
    );
    for placeholder in placeholders {
        command.push(' ');
        command.push_str(&shell_single_quote(&placeholder.token));
        command.push(' ');
        command.push_str(&shell_single_quote(&placeholder.placeholder));
    }
    // Keep the marker split so command echo cannot trigger the fail regex.
    command.push_str(
        ";tg_rc=$?;else tg_rc=1;fi;if [ -n \"$tg_d\" ];then rm -rf \"$tg_d\";tg_clean=$?;else \
         tg_clean=0;fi;if [ \"$tg_clean\" -ne 0 ];then printf '\\nAXBUILD_BENCH_STARRY_%s\\n' \
         CLEANUP_FAILED;fi;if [ \"$tg_rc\" -eq 0 ]&&[ \"$tg_clean\" -eq 0 ];then printf \
         '\\nAXBUILD_BENCH_STARRY_%s\\n' DONE;else printf '\\nAXBUILD_BENCH_STARRY_%s\\n' \
         FAILED;fi)",
    );
    command
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn benchmark_prelude(board: &BoardRunConfig, os: &str) -> anyhow::Result<String> {
    let mut prelude = format!("export TG_BENCH_OS={os}");
    if let Some(original) = single_shell_check_step(board)?
        .shell_cmd
        .as_deref()
        .map(str::trim)
        .filter(|prelude| !prelude.is_empty())
    {
        prelude.push('\n');
        prelude.push_str(original);
    }
    Ok(prelude)
}

fn single_shell_check_step(board: &BoardRunConfig) -> anyhow::Result<&ostool::run::ShellCheckStep> {
    match board.shell_check_steps.as_slice() {
        [step] => Ok(step),
        [] => bail!("Starry app board config must define one shell check step for benchmarks"),
        _ => {
            bail!("Starry app board config must define at most one shell check step for benchmarks")
        }
    }
}

pub(crate) fn merge_board_init_command(init_cmd: &str, board_prelude: Option<&str>) -> String {
    let script = match board_prelude
        .map(str::trim)
        .filter(|prelude| !prelude.is_empty())
    {
        Some(prelude) => format!("{prelude}\n{init_cmd}"),
        None => init_cmd.to_string(),
    };

    // ostool sends shell_cmd to an interactive serial shell. If every
    // script line is sent as an interactive command, early commands may start
    // producing console output while later chunks are still arriving. Keep
    // the complete script inert in one quoted argument and execute it only
    // after the terminating newline reaches the shell.
    format!(
        "printf %b {} | sh",
        shell_single_quote(&encode_printf_script(&script))
    )
}

pub(crate) fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn encode_printf_script(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => encoded.push_str("\\\\"),
            '\n' => encoded.push_str("\\n"),
            '\r' => encoded.push_str("\\r"),
            _ => encoded.push(character),
        }
    }
    encoded
}

fn discover_case_board_config(case_dir: &Path) -> anyhow::Result<PathBuf> {
    let mut configs = collect_prefixed_toml_files(case_dir, "board-")?;
    match configs.len() {
        0 => bail!(
            "Starry app case `{}` does not provide a board-<board>.toml config",
            case_dir.display()
        ),
        1 => Ok(configs.remove(0)),
        _ => bail!(
            "Starry app case `{}` provides multiple board configs; pass --board-config",
            case_dir.display()
        ),
    }
}

fn resolve_explicit_board_config(case_dir: &Path, path: &Path) -> PathBuf {
    resolve_case_relative_path(case_dir, path)
}

#[cfg(test)]
#[path = "tests/board.rs"]
mod tests;
