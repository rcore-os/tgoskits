// Copyright 2025 The Axvisor Team
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! AArch64 management commands for a fixed CPU-frequency benchmark checkpoint.

use std::vec::Vec;

use anyhow::{Context, ensure};
use ax_runtime::cpufreq::DomainId;

#[cfg(target_arch = "aarch64")]
pub(super) use command::cpufreq_command;

#[cfg(target_arch = "aarch64")]
mod command {
    use std::{
        string::{String, ToString},
        sync::{Mutex, MutexGuard},
        vec::Vec,
    };

    use anyhow::{Context, ensure};
    use ax_runtime::cpufreq;

    use super::{DomainId, parse_domains};
    use crate::shell::command::{CommandNode, OptionDef, ParsedCommand};

    type FixedCheckpoint = (u64, Vec<DomainId>);

    static FIXED_CHECKPOINT: Mutex<Option<FixedCheckpoint>> = Mutex::new(None);

    pub(crate) fn cpufreq_command() -> CommandNode {
        CommandNode::new("Manage exact CPU-frequency checkpoints")
            .add_subcommand(
                "set",
                CommandNode::new("Set selected CPU domains to one exact available frequency")
                    .with_usage(
                        "cpufreq set --frequency-hz <HZ> --domains <DOMAIN_ID[,DOMAIN_ID...]>",
                    )
                    .with_handler(cpufreq_set)
                    .with_option(
                        OptionDef::new("frequency-hz", "Exact nominal frequency in hertz")
                            .with_long("frequency-hz")
                            .required(),
                    )
                    .with_option(
                        OptionDef::new("domains", "Comma-separated domain IDs")
                            .with_long("domains")
                            .required(),
                    ),
            )
            .add_subcommand(
                "status",
                CommandNode::new("Compare the last fixed checkpoint with driver read-back")
                    .with_usage("cpufreq status [--domains <DOMAIN_ID[,DOMAIN_ID...]>]")
                    .with_handler(cpufreq_status)
                    .with_option(
                        OptionDef::new("domains", "Comma-separated domain IDs")
                            .with_long("domains"),
                    ),
            )
    }

    fn cpufreq_set(cmd: &ParsedCommand) {
        match set_fixed_checkpoint(cmd) {
            Ok((nominal_hz, domains)) => println!(
                "AXVISOR_CPUFREQ_SET=PASS domains={} nominal_hz={nominal_hz}",
                format_domains(&domains)
            ),
            Err(error) => println!("AXVISOR_CPUFREQ_SET=FAIL reason={error:#}"),
        }
    }

    fn cpufreq_status(cmd: &ParsedCommand) {
        match check_fixed_checkpoint(cmd) {
            Ok((nominal_hz, domains)) => println!(
                "AXVISOR_CPUFREQ_STATUS=PASS domains={} nominal_hz={nominal_hz}",
                format_domains(&domains)
            ),
            Err(error) => println!("AXVISOR_CPUFREQ_STATUS=FAIL reason={error:#}"),
        }
    }

    fn set_fixed_checkpoint(cmd: &ParsedCommand) -> anyhow::Result<FixedCheckpoint> {
        ensure!(
            cmd.positional_args.is_empty(),
            "cpufreq set does not accept positional arguments"
        );
        let nominal_hz = parse_frequency(cmd.options.get("frequency-hz"))?;
        let domains = parse_domains(
            cmd.options
                .get("domains")
                .context("missing --domains option")?,
        )?;

        // Validate the complete selection first so a known unavailable OPP
        // cannot leave an earlier domain changed.
        for domain in &domains {
            let snapshot = cpufreq::snapshot(*domain).map_err(|error| {
                anyhow::anyhow!(
                    "failed_domain={} succeeded_domains=none preflight={error}",
                    domain.raw()
                )
            })?;
            ensure!(
                snapshot
                    .available_opps
                    .iter()
                    .any(|opp| opp.frequency_hz == nominal_hz),
                "failed_domain={} succeeded_domains=none nominal_hz={nominal_hz} is unavailable; \
                 limits are {}..={} Hz",
                domain.raw(),
                snapshot.limits.min_hz,
                snapshot.limits.max_hz
            );
        }

        // Keep the previous checkpoint across pure validation failures, but
        // clear it immediately before the first mutation so a partial set can
        // never validate as a complete checkpoint. The runtime does not expose
        // a previous governor policy to restore safely after a late failure.
        *checkpoint_lock()? = None;

        let mut verified = Vec::with_capacity(domains.len());
        // Only the explicitly selected domains enter the driver path.
        for domain in &domains {
            if let Err(error) = cpufreq::set_fixed_frequency(*domain, nominal_hz) {
                return Err(anyhow::anyhow!(
                    "failed_domain={} succeeded_domains={} set={error}",
                    domain.raw(),
                    format_domains_or_none(&verified)
                ));
            }
            let readback_hz = cpufreq::snapshot(*domain)
                .map(|snapshot| snapshot.current_opp.frequency_hz)
                .map_err(|error| {
                    anyhow::anyhow!(
                        "failed_domain={} succeeded_domains={} readback={error}",
                        domain.raw(),
                        format_domains_or_none(&verified)
                    )
                })?;
            ensure!(
                readback_hz == nominal_hz,
                "failed_domain={} succeeded_domains={} nominal_hz={nominal_hz} \
                 readback_hz={readback_hz}",
                domain.raw(),
                format_domains_or_none(&verified)
            );
            verified.push(*domain);
            println!(
                "AXVISOR_CPUFREQ_FIXED domain={} nominal_hz={nominal_hz} \
                 readback_hz={readback_hz} readback_source=runtime-current-opp",
                domain.raw()
            );
        }

        let checkpoint = (nominal_hz, domains);
        *checkpoint_lock()? = Some(checkpoint.clone());
        Ok(checkpoint)
    }

    fn check_fixed_checkpoint(cmd: &ParsedCommand) -> anyhow::Result<FixedCheckpoint> {
        ensure!(
            cmd.positional_args.is_empty(),
            "cpufreq status does not accept positional arguments"
        );
        let checkpoint = checkpoint_lock()?
            .clone()
            .context("no successful cpufreq set in this boot")?;
        let (nominal_hz, checkpoint_domains) = &checkpoint;
        if let Some(value) = cmd.options.get("domains") {
            let requested = parse_domains(value)?;
            ensure!(
                requested.as_slice() == checkpoint_domains.as_slice(),
                "requested domains={} do not match checkpoint domains={}",
                format_domains(&requested),
                format_domains(checkpoint_domains)
            );
        }

        let mut mismatches = Vec::new();
        for domain in checkpoint_domains {
            let readback_hz = cpufreq::snapshot(*domain)
                .map(|snapshot| snapshot.current_opp.frequency_hz)
                .with_context(|| format!("read failed_domain={}", domain.raw()))?;
            let matches = readback_hz == *nominal_hz;
            println!(
                "AXVISOR_CPUFREQ_STATUS domain={} nominal_hz={nominal_hz} \
                 readback_hz={readback_hz} readback_source=runtime-current-opp match={matches}",
                domain.raw()
            );
            if !matches {
                mismatches.push(*domain);
            }
        }
        ensure!(
            mismatches.is_empty(),
            "readback_mismatch domains={} nominal_hz={nominal_hz}",
            format_domains(&mismatches)
        );
        Ok(checkpoint)
    }

    fn checkpoint_lock() -> anyhow::Result<MutexGuard<'static, Option<FixedCheckpoint>>> {
        FIXED_CHECKPOINT
            .lock()
            .map_err(|_| anyhow::anyhow!("CPU-frequency checkpoint lock is poisoned"))
    }

    fn parse_frequency(value: Option<&String>) -> anyhow::Result<u64> {
        let value = value.context("missing --frequency-hz option")?;
        let frequency_hz = value
            .parse::<u64>()
            .with_context(|| format!("invalid --frequency-hz value `{value}`"))?;
        ensure!(frequency_hz > 0, "--frequency-hz must be positive");
        Ok(frequency_hz)
    }

    fn format_domains(domains: &[DomainId]) -> String {
        domains
            .iter()
            .map(|domain| domain.raw().to_string())
            .collect::<Vec<_>>()
            .join(",")
    }

    fn format_domains_or_none(domains: &[DomainId]) -> String {
        if domains.is_empty() {
            "none".to_string()
        } else {
            format_domains(domains)
        }
    }
}

fn parse_domains(value: &str) -> anyhow::Result<Vec<DomainId>> {
    ensure!(!value.trim().is_empty(), "--domains must not be empty");
    let mut domains = Vec::new();
    for item in value.split(',') {
        let item = item.trim();
        ensure!(!item.is_empty(), "--domains contains an empty domain ID");
        let raw = item
            .parse::<u32>()
            .with_context(|| format!("invalid domain ID `{item}`"))?;
        let domain = DomainId::new(raw);
        ensure!(
            !domains.contains(&domain),
            "duplicate domain ID {raw} in --domains"
        );
        domains.push(domain);
    }
    domains.sort_unstable_by_key(|domain| domain.raw());
    Ok(domains)
}

#[cfg(test)]
mod tests {
    use super::parse_domains;

    #[test]
    fn domain_option_requires_distinct_numeric_ids() {
        let domains = parse_domains("2, 1").unwrap();
        assert_eq!(
            domains
                .iter()
                .map(|domain| domain.raw())
                .collect::<std::vec::Vec<_>>(),
            [1, 2]
        );
        assert!(parse_domains("1,1").is_err());
        assert!(parse_domains("").is_err());
        assert!(parse_domains("1,,2").is_err());
        assert!(parse_domains("1,big").is_err());
    }
}
