//! Generic board test case parameter and DTB override helpers.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail, ensure};
use ostool::board::config::BoardRunConfig;

use crate::support::fingerprint::sha256_hex;

const PLACEHOLDER_PREFIX: &str = "${caseParam:";

pub(super) struct ResolvedDtbOverride {
    pub(super) canonical_path: PathBuf,
    pub(super) size: u64,
    pub(super) sha256: String,
}

pub(super) struct PreparedBoardConfigInput {
    pub(super) declared_params: BTreeMap<String, String>,
    pub(super) stripped_toml: Option<String>,
}

/// Parses repeatable `--case-param key=value` CLI arguments.
///
/// Rejects malformed pairs, duplicate keys, and keys or values containing
/// characters outside the safe identifier/value alphabet.
pub(super) fn parse_cli_params(raw: &[String]) -> anyhow::Result<BTreeMap<String, String>> {
    let mut params = BTreeMap::new();
    for entry in raw {
        let Some((key, value)) = entry.split_once('=') else {
            bail!("invalid --case-param `{entry}`: expected KEY=VALUE");
        };
        validate_param_key(key)?;
        validate_param_value(key, value)?;
        if params.insert(key.to_string(), value.to_string()).is_some() {
            bail!("duplicate --case-param key `{key}`");
        }
    }
    Ok(params)
}

/// Extracts optional top-level `[params]` defaults from a board TOML.
///
/// When `[params]` is present, returns a serialized copy with `[params]`
/// removed so `ostool` can parse the remaining board configuration cleanly.
pub(super) fn extract_params_table(raw_toml: &str) -> anyhow::Result<PreparedBoardConfigInput> {
    let mut table: toml::Table =
        toml::from_str(raw_toml).context("failed to parse board test TOML")?;
    let Some(params_value) = table.remove("params") else {
        return Ok(PreparedBoardConfigInput {
            declared_params: BTreeMap::new(),
            stripped_toml: None,
        });
    };
    let params_table = params_value
        .as_table()
        .context("board test `[params]` must be a TOML table")?;
    let mut declared_params = BTreeMap::new();
    for (key, value) in params_table {
        validate_param_key(key)?;
        let value = value
            .as_str()
            .with_context(|| format!("board test parameter `{key}` default must be a string"))?;
        validate_param_value(key, value)?;
        declared_params.insert(key.clone(), value.to_string());
    }
    let stripped_toml =
        toml::to_string(&table).context("failed to serialize stripped board test TOML")?;
    Ok(PreparedBoardConfigInput {
        declared_params,
        stripped_toml: Some(stripped_toml),
    })
}

/// Rejects CLI override keys that are not declared by any selected board case.
pub(super) fn validate_batch_cli_params(
    overrides: &BTreeMap<String, String>,
    declared_across_batch: &[&BTreeMap<String, String>],
) -> anyhow::Result<()> {
    let mut declared_keys = BTreeSet::new();
    for declared in declared_across_batch {
        declared_keys.extend(declared.keys().map(String::as_str));
    }
    for key in overrides.keys() {
        ensure!(
            declared_keys.contains(key.as_str()),
            "unknown --case-param `{key}` for selected board cases (declared: {:?})",
            declared_keys.iter().copied().collect::<Vec<_>>()
        );
    }
    Ok(())
}

/// Merges batch-validated CLI overrides onto one case's declared defaults.
///
/// Keys declared only by other cases in the same batch are skipped here;
/// callers must run [`validate_batch_cli_params`] across the batch first so
/// keys unknown to every selected case are still rejected.
pub(super) fn resolve_case_params(
    declared: &BTreeMap<String, String>,
    overrides: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut resolved = declared.clone();
    for (key, value) in overrides {
        if resolved.contains_key(key) {
            resolved.insert(key.clone(), value.clone());
        }
    }
    resolved
}

/// Substitutes `${caseParam:<key>}` placeholders in command and regex fields.
///
/// Command fields (`shell_cmd`) receive raw parameter values verbatim, while
/// regex fields (`fail_regex`, `success_regex`, and per-step `fail_regex`)
/// escape substituted values with [`regex::escape`] so metacharacters such as
/// `.` and `+` match literally.
///
/// Rejects malformed placeholders, references to undeclared keys, and declared
/// parameters that are never referenced.
pub(super) fn apply_case_params(
    config: &mut BoardRunConfig,
    params: &BTreeMap<String, String>,
) -> anyhow::Result<()> {
    let mut consumed = BTreeSet::new();
    for pattern in &mut config.fail_regex {
        *pattern = substitute_placeholders(
            pattern,
            params,
            &mut consumed,
            SubstitutionMode::RegexLiteral,
        )?;
    }
    for step in &mut config.shell_check_steps {
        if let Some(cmd) = &mut step.shell_cmd {
            *cmd = substitute_placeholders(cmd, params, &mut consumed, SubstitutionMode::Literal)?;
        }
        if let Some(patterns) = &mut step.success_regex {
            for pattern in patterns {
                *pattern = substitute_placeholders(
                    pattern,
                    params,
                    &mut consumed,
                    SubstitutionMode::RegexLiteral,
                )?;
            }
        }
        if let Some(patterns) = &mut step.fail_regex {
            for pattern in patterns {
                *pattern = substitute_placeholders(
                    pattern,
                    params,
                    &mut consumed,
                    SubstitutionMode::RegexLiteral,
                )?;
            }
        }
    }
    let unused: Vec<_> = params
        .keys()
        .filter(|key| !consumed.contains(*key))
        .collect();
    ensure!(
        unused.is_empty(),
        "unused board test parameter(s): {:?}",
        unused
    );
    Ok(())
}

/// Resolves an explicit `--dtb-file` from the invocation directory, not the case.
pub(super) fn resolve_dtb_override(
    path: &Path,
    invocation_dir: &Path,
) -> anyhow::Result<ResolvedDtbOverride> {
    let path = invocation_dir.join(path);
    let canonical_path = path
        .canonicalize()
        .with_context(|| format!("failed to resolve --dtb-file `{}`", path.display()))?;
    let metadata = fs::metadata(&canonical_path)
        .with_context(|| format!("failed to stat --dtb-file `{}`", canonical_path.display()))?;
    ensure!(
        metadata.is_file(),
        "--dtb-file `{}` is not a regular file",
        canonical_path.display()
    );
    let bytes = fs::read(&canonical_path)
        .with_context(|| format!("failed to read --dtb-file `{}`", canonical_path.display()))?;
    let sha256 = sha256_hex(&bytes);
    Ok(ResolvedDtbOverride {
        canonical_path,
        size: metadata.len(),
        sha256,
    })
}

/// Applies the resolved `--dtb-file` override uniformly to a board run config.
pub(super) fn apply_dtb_override(config: &mut BoardRunConfig, dtb: &ResolvedDtbOverride) {
    config.dtb_file = Some(dtb.canonical_path.to_string_lossy().into_owned());
}

/// Resolves the DTB value after ostool variable expansion, without accessing the filesystem.
///
/// Relative paths use the original board TOML location, even when ostool loaded a
/// materialized copy. Callers should supply an absolute original config path.
pub(crate) fn resolve_board_test_dtb_path(
    expanded_dtb: Option<&str>,
    original_config_path: &Path,
) -> anyhow::Result<Option<PathBuf>> {
    let Some(value) = expanded_dtb else {
        return Ok(None);
    };
    let path = Path::new(value);
    if path.is_absolute() {
        return Ok(Some(path.to_path_buf()));
    }

    let case_dir = original_config_path
        .parent()
        .context("board config has no parent")?;
    Ok(Some(case_dir.join(path)))
}

fn validate_param_key(key: &str) -> anyhow::Result<()> {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        bail!("board test parameter key must not be empty");
    };
    ensure!(
        first.is_ascii_alphanumeric() || first == '_',
        "invalid board test parameter key `{key}`"
    );
    ensure!(
        chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-')),
        "invalid board test parameter key `{key}`"
    );
    Ok(())
}

fn validate_param_value(key: &str, value: &str) -> anyhow::Result<()> {
    ensure!(
        !value.is_empty(),
        "board test parameter `{key}` value must not be empty"
    );
    ensure!(
        value.chars().all(|ch| {
            ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-' | ':' | '/' | '+')
        }),
        "board test parameter `{key}` value `{value}` contains disallowed characters"
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum SubstitutionMode {
    Literal,
    RegexLiteral,
}

fn substitute_placeholders(
    input: &str,
    params: &BTreeMap<String, String>,
    consumed: &mut BTreeSet<String>,
    mode: SubstitutionMode,
) -> anyhow::Result<String> {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(PLACEHOLDER_PREFIX) {
        output.push_str(&rest[..start]);
        let after_prefix = &rest[start + PLACEHOLDER_PREFIX.len()..];
        let Some(end) = after_prefix.find('}') else {
            bail!("unterminated `${{caseParam:...}}` placeholder in `{input}`");
        };
        let key = &after_prefix[..end];
        validate_param_key(key)?;
        let Some(value) = params.get(key) else {
            bail!("undeclared board test parameter `${{caseParam:{key}}}`");
        };
        consumed.insert(key.to_string());
        match mode {
            SubstitutionMode::Literal => output.push_str(value),
            SubstitutionMode::RegexLiteral => output.push_str(&regex::escape(value)),
        }
        rest = &after_prefix[end + 1..];
    }
    output.push_str(rest);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use ostool::{board::config::BoardRunConfig, run::ShellCheckStep};

    use super::*;
    use crate::test::normal::starry::board_batch;

    fn sample_config(cmd: &str) -> BoardRunConfig {
        BoardRunConfig {
            board_type: "fixture-board".into(),
            timeout: Some(60),
            shell_check_steps: vec![ShellCheckStep {
                shell_prefix: Some("root>".into()),
                shell_cmd: Some(cmd.into()),
                success_regex: Some(vec!["^OK$".into()]),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn cli_params_reject_duplicates_malformed_pairs_and_unsafe_chars() {
        let parsed = parse_cli_params(&["dma_mode=direct".into()]).unwrap();
        assert_eq!(parsed.get("dma_mode").map(String::as_str), Some("direct"));
        let parsed_path = parse_cli_params(&["dtb_path=/boot/rk3588+v1.0.dtb".into()]).unwrap();
        assert_eq!(
            parsed_path.get("dtb_path").map(String::as_str),
            Some("/boot/rk3588+v1.0.dtb")
        );
        assert!(parse_cli_params(&["missing_eq".into()]).is_err());
        assert!(parse_cli_params(&["dma_mode=a".into(), "dma_mode=b".into()]).is_err());
        assert!(parse_cli_params(&["bad key=val".into()]).is_err());
        assert!(parse_cli_params(&["dma_mode=direct;rm -rf /".into()]).is_err());
        assert!(parse_cli_params(&["dma_mode=".into()]).is_err());
    }

    #[test]
    fn regex_fields_escape_metacharacters_while_shell_cmd_stays_literal() {
        let dtb_path = "/boot/rk3588+v1.0.dtb";
        let params =
            parse_cli_params(&[format!("dtb_path={dtb_path}"), "dma_mode=direct".into()]).unwrap();
        let mut config =
            sample_config("run --dtb ${caseParam:dtb_path} --mode ${caseParam:dma_mode}");
        config.fail_regex = vec!["(?m)^FAILED dtb=${caseParam:dtb_path}$".into()];
        config.shell_check_steps[0].success_regex =
            Some(vec!["(?m)^LOADED dtb=${caseParam:dtb_path}$".into()]);
        config.shell_check_steps[0].fail_regex =
            Some(vec!["(?m)^BAD dtb=${caseParam:dtb_path}$".into()]);

        apply_case_params(&mut config, &params).unwrap();

        assert_eq!(
            config.shell_check_steps[0].shell_cmd.as_deref(),
            Some("run --dtb /boot/rk3588+v1.0.dtb --mode direct")
        );

        let global_fail = regex::Regex::new(&config.fail_regex[0]).unwrap();
        assert!(global_fail.is_match("FAILED dtb=/boot/rk3588+v1.0.dtb"));
        assert!(!global_fail.is_match("FAILED dtb=/boot/rk3588+v1X0Ydtb"));
        assert!(!global_fail.is_match("FAILED dtb=/boot/rk358888v1.0.dtb"));
        assert!(!global_fail.is_match("prefix FAILED dtb=/boot/rk3588+v1.0.dtb suffix"));

        let step_ok =
            regex::Regex::new(&config.shell_check_steps[0].success_regex.as_ref().unwrap()[0])
                .unwrap();
        assert!(step_ok.is_match("LOADED dtb=/boot/rk3588+v1.0.dtb"));
        assert!(!step_ok.is_match("LOADED dtb=/boot/rk3588+v1X0Ydtb"));
        assert!(!step_ok.is_match("LOADED dtb=/boot/rk358888v1.0.dtb"));
        assert!(!step_ok.is_match("prefix LOADED dtb=/boot/rk3588+v1.0.dtb suffix"));

        let step_fail =
            regex::Regex::new(&config.shell_check_steps[0].fail_regex.as_ref().unwrap()[0])
                .unwrap();
        assert!(step_fail.is_match("BAD dtb=/boot/rk3588+v1.0.dtb"));
        assert!(!step_fail.is_match("BAD dtb=/boot/rk3588+v1X0Ydtb"));
        assert!(!step_fail.is_match("BAD dtb=/boot/rk358888v1.0.dtb"));
    }

    #[test]
    fn params_extraction_substitution_and_error_cases() {
        let toml_text = r#"
board_type = "fixture-board"
timeout = 60

[params]
dma_mode = "translated"
"#;
        let extracted = extract_params_table(toml_text).unwrap();
        assert_eq!(
            extracted
                .declared_params
                .get("dma_mode")
                .map(String::as_str),
            Some("translated")
        );
        let stripped = extracted.stripped_toml.as_deref().unwrap();
        assert!(!stripped.contains("[params]"));

        let overrides = parse_cli_params(&["dma_mode=direct".into()]).unwrap();
        validate_batch_cli_params(&overrides, &[&extracted.declared_params]).unwrap();
        let resolved = resolve_case_params(&extracted.declared_params, &overrides);
        let mut config = sample_config("run ${caseParam:dma_mode} ${sessionFile:bin}");
        apply_case_params(&mut config, &resolved).unwrap();
        assert_eq!(
            config.shell_check_steps[0].shell_cmd.as_deref(),
            Some("run direct ${sessionFile:bin}")
        );

        let unknown = parse_cli_params(&["other=1".into()]).unwrap();
        assert!(validate_batch_cli_params(&unknown, &[&extracted.declared_params]).is_err());

        let mut unused_config = sample_config("run without placeholder");
        assert!(apply_case_params(&mut unused_config, &resolved).is_err());

        let mut bad_ref = sample_config("run ${caseParam:missing}");
        assert!(apply_case_params(&mut bad_ref, &resolved).is_err());
    }

    #[test]
    fn batch_cli_params_apply_only_to_declaring_cases_and_reject_unknown_keys() {
        let declaring = extract_params_table(
            r#"
board_type = "fixture-board"
timeout = 60

[params]
dma_mode = "translated"
"#,
        )
        .unwrap();
        let non_declaring = extract_params_table(
            r#"
board_type = "fixture-board"
timeout = 60
"#,
        )
        .unwrap();
        let declared_across_batch = [&declaring.declared_params, &non_declaring.declared_params];

        let overrides = parse_cli_params(&["dma_mode=direct".into()]).unwrap();
        validate_batch_cli_params(&overrides, &declared_across_batch).unwrap();

        let mut declaring_config = sample_config("run ${caseParam:dma_mode}");
        let declaring_resolved = resolve_case_params(&declaring.declared_params, &overrides);
        apply_case_params(&mut declaring_config, &declaring_resolved).unwrap();
        assert_eq!(
            declaring_config.shell_check_steps[0].shell_cmd.as_deref(),
            Some("run direct")
        );

        let mut non_declaring_config = sample_config("run smoke");
        let non_declaring_resolved =
            resolve_case_params(&non_declaring.declared_params, &overrides);
        assert!(non_declaring_resolved.is_empty());
        apply_case_params(&mut non_declaring_config, &non_declaring_resolved).unwrap();
        assert_eq!(
            non_declaring_config.shell_check_steps[0]
                .shell_cmd
                .as_deref(),
            Some("run smoke")
        );

        let unknown = parse_cli_params(&["undeclared=1".into()]).unwrap();
        assert!(validate_batch_cli_params(&unknown, &declared_across_batch).is_err());
    }

    #[test]
    fn dtb_override_preserves_shared_boot_batch_compatibility() {
        let dir = tempfile::tempdir().unwrap();
        let dtb_path = dir.path().join("override.dtb");
        fs::write(&dtb_path, b"fake-dtb-bytes").unwrap();
        let dtb = resolve_dtb_override(Path::new("override.dtb"), dir.path()).unwrap();
        assert_eq!(dtb.canonical_path, dtb_path.canonicalize().unwrap());
        assert_eq!(dtb.size, 14);
        assert_eq!(dtb.sha256.len(), 64);

        let mut left = sample_config("first");
        let mut right = sample_config("second");
        right.dtb_file = Some("other.dtb".into());
        assert!(!board_batch::compatible(&left, &right));

        apply_dtb_override(&mut left, &dtb);
        apply_dtb_override(&mut right, &dtb);
        assert!(board_batch::compatible(&left, &right));
    }
}
