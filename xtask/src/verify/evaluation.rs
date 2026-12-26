//! Verus proof-evidence evaluation and diagnostic classification.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{
    manifest::{TARGET, VERUS_COMMIT, VERUS_TOOLCHAIN, VERUS_VERSION, VerifiedPackage},
    report_parse::JValue,
    source_audit::SourceAudit,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Finding {
    pub category: String,
    pub message: String,
}

impl Finding {
    pub fn new(category: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            category: category.into(),
            message: message.into(),
        }
    }
}

const INCOMPLETE_MARKERS: &[&str] = &[
    "timeout",
    "timed out",
    "time limit",
    "rlimit",
    "resource limit",
    "out of memory",
    "killed",
    "interrupted",
    "unsupported",
    "not supported",
    "not currently supported",
    "vir error",
    "internal error",
    "did not finish",
];
const COUNTEREXAMPLE_MARKERS: &[&str] = &[
    "assertion failed",
    "postcondition not satisfied",
    "failed this postcondition",
    "precondition not satisfied",
    "invariant not satisfied",
    "arithmetic overflow",
    "index out of bounds",
    "failed proof",
    "counterexample",
];
const COMPILE_ERROR_MARKERS: &[&str] =
    &["could not compile", "error: expected", "mismatched types"];

fn classify_diagnostics(text: &str) -> Option<(&'static str, String)> {
    let lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    for (category, markers) in [
        ("incomplete", INCOMPLETE_MARKERS),
        ("counterexample", COUNTEREXAMPLE_MARKERS),
        ("unproved", COMPILE_ERROR_MARKERS),
    ] {
        if let Some(line) = lines.iter().find(|line| {
            let lower = line.to_lowercase();
            markers.iter().any(|marker| lower.contains(marker))
        }) {
            return Some((category, (*line).to_string()));
        }
    }
    None
}

#[derive(Debug, Clone, Serialize)]
pub struct PropertyReport {
    pub id: String,
    pub note: String,
    pub status: String,
    pub production: Vec<String>,
    pub proofs: Vec<String>,
    pub witnesses: Vec<String>,
    pub missing: Vec<String>,
    pub obligations: BTreeMap<String, Vec<String>>,
    pub failed_proof_notes: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Evaluation {
    pub findings: Vec<Finding>,
    pub properties: Vec<PropertyReport>,
    pub verified_functions: Vec<String>,
    pub trust_uses: Vec<String>,
    pub exclusion_sites: Vec<String>,
}

fn evaluate_metadata(doc: &JValue, findings: &mut Vec<Finding>) {
    let Some(verus) = doc.get("verus") else {
        findings.push(Finding::new(
            "invalid",
            "Verus report does not record tool versions",
        ));
        return;
    };
    if verus.object().is_none() {
        findings.push(Finding::new(
            "invalid",
            "Verus report does not record tool versions",
        ));
        return;
    }
    for (key, expected) in [
        ("version", VERUS_VERSION),
        ("commit", VERUS_COMMIT),
        ("profile", "release"),
    ] {
        if verus.get(key).and_then(JValue::string) != Some(expected) {
            findings.push(Finding::new(
                "invalid",
                format!(
                    "Verus {key} mismatch: {:?}, expected {expected:?}",
                    verus.get(key).and_then(JValue::string)
                ),
            ));
        }
    }
    let platform_ok = verus
        .get("platform")
        .and_then(JValue::object)
        .is_some_and(|platform| {
            platform.get("os").and_then(JValue::string) == Some("linux")
                && platform.get("arch").and_then(JValue::string) == Some("x86_64")
        });
    if !platform_ok {
        findings.push(Finding::new(
            "invalid",
            "Verus platform mismatch: expected linux/x86_64",
        ));
    }
    let toolchain = format!("{VERUS_TOOLCHAIN}-{TARGET}");
    let observed = verus.get("toolchain").and_then(JValue::string);
    if observed != Some(toolchain.as_str())
        && observed
            != Some(
                format!("{toolchain} (overridden by environment variable RUSTUP_TOOLCHAIN)")
                    .as_str(),
            )
    {
        findings.push(Finding::new(
            "invalid",
            format!("Verus toolchain mismatch: {observed:?}, expected {toolchain:?}"),
        ));
    }
}

fn evaluate_results(doc: &JValue, findings: &mut Vec<Finding>, diagnostic: Option<&str>) {
    let Some(results) = doc.get("verification-results") else {
        findings.push(Finding::new(
            "incomplete",
            "Verus report lacks verification-results",
        ));
        return;
    };
    let Some(results_object) = results.object() else {
        findings.push(Finding::new(
            "incomplete",
            "Verus report lacks verification-results",
        ));
        return;
    };
    for key in [
        "success",
        "encountered-error",
        "encountered-vir-error",
        "is-verifying-entire-crate",
    ] {
        if results_object.get(key).and_then(JValue::bool).is_none() {
            findings.push(Finding::new(
                "invalid",
                format!("Verus verification-results is missing a boolean {key:?}"),
            ));
        }
    }
    for key in ["errors", "verified"] {
        let value = results_object.get(key).and_then(JValue::integer);
        if !matches!(value, Some(value) if value >= 0) {
            findings.push(Finding::new(
                "invalid",
                format!("invalid Verus {key} count: {value:?}"),
            ));
        }
    }
    if results_object
        .get("encountered-vir-error")
        .and_then(JValue::bool)
        == Some(true)
    {
        findings.push(Finding::new("incomplete", "Verus encountered a VIR error"));
    }
    if results_object
        .get("is-verifying-entire-crate")
        .and_then(JValue::bool)
        != Some(true)
    {
        findings.push(Finding::new(
            "incomplete",
            "Verus did not verify the entire crate (focus/partial rejected)",
        ));
    }
    if results_object.get("success").and_then(JValue::bool) == Some(true)
        && results_object.get("verified").and_then(JValue::integer) == Some(0)
    {
        findings.push(Finding::new("incomplete", "Verus verified no functions"));
    }
    let success = results_object.get("success").and_then(JValue::bool);
    let errors = results_object.get("errors").and_then(JValue::integer);
    let encountered_error = results_object
        .get("encountered-error")
        .and_then(JValue::bool);
    if (success != Some(true) || errors != Some(0) || encountered_error != Some(false))
        && diagnostic.is_none()
    {
        findings.push(Finding::new(
            "unproved",
            format!("Verus did not report success with zero errors: {results}"),
        ));
    }
}

#[derive(Debug, Clone)]
struct FunctionEvidence {
    obligation_proof_notes: Vec<String>,
    failed_proof_notes: Vec<String>,
}

fn evaluate_functions(
    doc: &JValue,
    package: &VerifiedPackage,
    findings: &mut Vec<Finding>,
    diagnostic_category: Option<&str>,
) -> BTreeMap<String, FunctionEvidence> {
    let Some(details) = doc.get("func-details") else {
        findings.push(Finding::new(
            "incomplete",
            "Verus report lacks nonempty func-details; summary/model-only output rejected",
        ));
        return BTreeMap::new();
    };
    let Some(details_object) = details.object() else {
        findings.push(Finding::new(
            "incomplete",
            "Verus report lacks nonempty func-details; summary/model-only output rejected",
        ));
        return BTreeMap::new();
    };
    if details_object.is_empty() {
        findings.push(Finding::new(
            "incomplete",
            "Verus report lacks nonempty func-details; summary/model-only output rejected",
        ));
        return BTreeMap::new();
    }
    let mut functions = BTreeMap::new();
    for (name, evidence) in details_object {
        let Some(evidence_object) = evidence.object() else {
            findings.push(Finding::new(
                "invalid",
                format!("malformed func-details entry: {name:?}"),
            ));
            continue;
        };
        let mut valid = true;
        let mut obligations = Vec::new();
        let mut failed = Vec::new();
        for (field, target) in [
            ("obligation_proof_notes", &mut obligations),
            ("failed_proof_notes", &mut failed),
        ] {
            let Some(values) = evidence_object.get(field).and_then(JValue::array) else {
                findings.push(Finding::new(
                    "invalid",
                    format!("{name}: missing or malformed {field}"),
                ));
                valid = false;
                break;
            };
            for value in values {
                let Some(note) = value.string().filter(|note| !note.trim().is_empty()) else {
                    findings.push(Finding::new(
                        "invalid",
                        format!("{name}: missing or malformed {field}"),
                    ));
                    valid = false;
                    break;
                };
                target.push(note.to_string());
            }
            if !valid {
                break;
            }
        }
        if !valid {
            continue;
        }
        if name.starts_with(&format!("{}::", package.crate_name)) {
            functions.insert(
                name.clone(),
                FunctionEvidence {
                    obligation_proof_notes: obligations,
                    failed_proof_notes: failed.clone(),
                },
            );
        }
        for note in &failed {
            let category = diagnostic_category.unwrap_or("unproved");
            let message = format!("{name}: failed proof obligation note {note:?}");
            findings.push(Finding::new(category, message));
        }
    }
    functions
}

fn reported_trust_uses(audit: &SourceAudit) -> Vec<String> {
    let mut uses = audit.trust_uses.clone();
    uses.extend(audit.authorized_trusts.clone());
    uses.sort();
    uses.dedup();
    uses
}

pub fn evaluate(
    package: &VerifiedPackage,
    audit: &SourceAudit,
    parsed: Option<&JValue>,
    stdout: &str,
    stderr: &str,
) -> Evaluation {
    let mut findings = audit.findings.clone();
    for site in &audit.trust_uses {
        findings.push(Finding::new(
            "trust",
            format!("unauthorized explicit trust: {site}"),
        ));
    }
    for exclusion in &audit.exclusions {
        if !package
            .exclusions
            .iter()
            .any(|allowed| allowed == exclusion)
        {
            // Unauthorized sites already have a specific finding; keep this guard for
            // externally constructed audits.
            let message = format!("unauthorized or unresolved Verus exclusion: {exclusion}");
            if !findings.iter().any(|finding| finding.message == message) {
                findings.push(Finding::new("trust", message));
            }
        }
    }
    for declared in &package.exclusions {
        if !audit.exclusions.iter().any(|site| site == declared) {
            findings.push(Finding::new(
                "invalid",
                format!("declared exclusion `{declared}` was not found in audited source"),
            ));
        }
    }

    let stdout_diagnostics = stdout
        .lines()
        .take_while(|line| !line.trim_start().starts_with('{'))
        .collect::<Vec<_>>()
        .join("\n");
    let combined_diagnostics = format!("{stderr}\n{stdout_diagnostics}");
    let (diagnostic_category, diagnostic_message) =
        match classify_diagnostics(&combined_diagnostics) {
            Some((category, line)) => {
                findings.push(Finding::new(category, format!("Verus diagnostic: {line}")));
                (Some(category), Some(line))
            }
            None => (None, None),
        };
    let diagnostic = diagnostic_message.as_deref();

    let mut functions = BTreeMap::new();
    if let Some(doc) = parsed {
        evaluate_metadata(doc, &mut findings);
        evaluate_results(doc, &mut findings, diagnostic);
        functions = evaluate_functions(doc, package, &mut findings, diagnostic_category);
    }
    if parsed.is_none() {
        let properties = package
            .properties
            .iter()
            .map(|property| PropertyReport {
                id: property.id.clone(),
                note: property.note.clone(),
                status: "incomplete".to_string(),
                production: Vec::new(),
                proofs: Vec::new(),
                witnesses: Vec::new(),
                missing: Vec::new(),
                obligations: BTreeMap::new(),
                failed_proof_notes: BTreeMap::new(),
            })
            .collect();
        return Evaluation {
            findings,
            properties,
            verified_functions: Vec::new(),
            trust_uses: reported_trust_uses(audit),
            exclusion_sites: audit.exclusions.clone(),
        };
    }
    let report_valid = findings.is_empty();

    let mut properties = Vec::with_capacity(package.properties.len());
    for property in &package.properties {
        let mut production = Vec::new();
        let mut proofs = Vec::new();
        let mut witnesses = Vec::new();
        let mut missing_entries = Vec::new();
        let mut obligations = BTreeMap::new();
        let mut failed = BTreeMap::new();
        for (targets, present, kind) in [
            (&property.production, &mut production, "production function"),
            (&property.proofs, &mut proofs, "proof entry"),
            (&property.witnesses, &mut witnesses, "witness"),
        ] {
            for name in targets {
                let Some(evidence) = functions.get(name) else {
                    findings.push(Finding::new(
                        "missing",
                        format!("{}: {kind} missing: {name}", property.id),
                    ));
                    missing_entries.push(name.clone());
                    continue;
                };
                present.push(name.clone());
                if !evidence.failed_proof_notes.is_empty() {
                    failed.insert(name.clone(), evidence.failed_proof_notes.clone());
                }
            }
        }
        for name in &property.production {
            if let Some(evidence) = functions.get(name) {
                obligations.insert(name.clone(), evidence.obligation_proof_notes.clone());
            }
            let has_note = functions
                .get(name)
                .is_some_and(|evidence| evidence.obligation_proof_notes.contains(&property.note));
            if !has_note {
                findings.push(Finding::new(
                    "missing",
                    format!(
                        "{}: proof obligation note {:?} missing from {name}",
                        property.id, property.note
                    ),
                ));
                missing_entries.push(format!("{name}#{}", property.note));
            }
        }
        let bound = missing_entries.is_empty();
        let failed_relevant = failed.iter().any(|(name, notes)| {
            name == &property.note
                || notes.iter().any(|note| note == &property.note)
                || property.proofs.contains(name)
                || property.witnesses.contains(name)
        });
        let status = if failed_relevant {
            diagnostic_category.unwrap_or("unproved").to_string()
        } else if functions.is_empty() || diagnostic_category == Some("incomplete") {
            "incomplete".to_string()
        } else if !bound {
            "missing".to_string()
        } else if report_valid {
            "verified".to_string()
        } else {
            "incomplete".to_string()
        };
        properties.push(PropertyReport {
            id: property.id.clone(),
            note: property.note.clone(),
            status,
            production,
            proofs,
            witnesses,
            missing: missing_entries,
            obligations,
            failed_proof_notes: failed,
        });
    }
    Evaluation {
        findings,
        properties,
        verified_functions: functions.keys().cloned().collect(),
        trust_uses: reported_trust_uses(audit),
        exclusion_sites: audit.exclusions.clone(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::verify::{manifest::PropertySpec, report_parse::parse_root_report};

    fn package(production: &[&str], proofs: &[&str], witnesses: &[&str]) -> VerifiedPackage {
        VerifiedPackage {
            name: "pkg".to_string(),
            version: "0.1.0".to_string(),
            crate_name: "pkg".to_string(),
            manifest_dir: std::path::PathBuf::from("/tmp/pkg"),
            features: vec!["verus".to_string()],
            properties: vec![PropertySpec {
                id: "property".to_string(),
                production: production
                    .iter()
                    .map(|value| (*value).to_string())
                    .collect(),
                proofs: proofs.iter().map(|value| (*value).to_string()).collect(),
                note: "property_note".to_string(),
                witnesses: witnesses.iter().map(|value| (*value).to_string()).collect(),
            }],
            exclusions: Vec::new(),
            external_trait_specifications: Vec::new(),
            dependencies: Vec::new(),
        }
    }

    fn valid_report_json() -> String {
        json!({
            "verus": {
                "version": VERUS_VERSION,
                "commit": VERUS_COMMIT,
                "platform": {"os": "linux", "arch": "x86_64"},
                "profile": "release",
                "toolchain": format!("{VERUS_TOOLCHAIN}-{TARGET} (overridden by environment variable RUSTUP_TOOLCHAIN)")
            },
            "verification-results": {
                "success": true,
                "errors": 0,
                "verified": 3,
                "encountered-error": false,
                "encountered-vir-error": false,
                "is-verifying-entire-crate": true
            },
            "func-details": {
                "pkg::f": {
                    "obligation_proof_notes": ["property_note"],
                    "failed_proof_notes": []
                },
                "pkg::proof": {
                    "obligation_proof_notes": [],
                    "failed_proof_notes": []
                },
                "pkg::witness": {
                    "obligation_proof_notes": [],
                    "failed_proof_notes": []
                },
                "core::external": {
                    "obligation_proof_notes": [],
                    "failed_proof_notes": []
                }
            }
        })
        .to_string()
    }

    fn evaluate_json(package: &VerifiedPackage, json_text: &str) -> Evaluation {
        let parsed = parse_root_report(json_text).expect("valid root report");
        let empty_audit = SourceAudit::default();
        evaluate(package, &empty_audit, Some(&parsed), json_text, "")
    }

    #[test]
    fn pre_run_evaluation_does_not_report_missing_properties() {
        let package = package(&["pkg::f"], &["pkg::proof"], &[]);
        let audit = SourceAudit::default();
        let evaluation = evaluate(&package, &audit, None, "", "");
        assert!(evaluation.findings.is_empty(), "{:?}", evaluation.findings);
        assert_eq!(evaluation.properties.len(), 1);
        assert_eq!(evaluation.properties[0].status, "incomplete");
    }

    #[test]
    fn complete_report_verifies_bound_property() {
        let package = package(&["pkg::f"], &["pkg::proof"], &["pkg::witness"]);
        let evaluation = evaluate_json(&package, &valid_report_json());
        assert!(evaluation.findings.is_empty(), "{:?}", evaluation.findings);
        assert_eq!(evaluation.properties.len(), 1);
        assert_eq!(evaluation.properties[0].status, "verified");
        assert_eq!(evaluation.properties[0].witnesses, vec!["pkg::witness"]);
    }

    #[test]
    fn missing_notes_and_failed_notes_are_rejected() {
        let package = package(&["pkg::f"], &["pkg::proof"], &[]);
        let mut document: serde_json::Value = serde_json::from_str(&valid_report_json()).unwrap();
        document["func-details"]["pkg::f"]["obligation_proof_notes"] = json!([]);
        let evaluation = evaluate_json(&package, &document.to_string());
        assert!(
            evaluation
                .findings
                .iter()
                .any(|finding| finding.category == "missing")
        );
        assert_eq!(evaluation.properties[0].status, "missing");

        let mut document: serde_json::Value = serde_json::from_str(&valid_report_json()).unwrap();
        document["func-details"]["pkg::proof"]["failed_proof_notes"] = json!(["property_note"]);
        let evaluation = evaluate_json(&package, &document.to_string());
        assert!(
            evaluation
                .findings
                .iter()
                .any(|finding| finding.category == "unproved")
        );
        assert_eq!(evaluation.properties[0].status, "unproved");
    }

    #[test]
    fn wrong_toolchain_and_partial_verification_are_rejected() {
        let package = package(&["pkg::f"], &["pkg::proof"], &[]);
        let mut document: serde_json::Value = serde_json::from_str(&valid_report_json()).unwrap();
        document["verus"]["toolchain"] = json!("nightly");
        document["verification-results"]["is-verifying-entire-crate"] = json!(false);
        let evaluation = evaluate_json(&package, &document.to_string());
        assert!(
            evaluation
                .findings
                .iter()
                .any(|finding| finding.category == "invalid")
        );
        assert!(
            evaluation
                .findings
                .iter()
                .any(|finding| finding.category == "incomplete")
        );
    }

    #[test]
    fn diagnostic_categories_follow_priority_over_line_order() {
        let text = "error: assertion failed\nresource limit exceeded";
        assert_eq!(
            classify_diagnostics(text).map(|(category, _)| category),
            Some("incomplete")
        );
        let text = "error: could not compile `pkg`\nerror: postcondition not satisfied";
        assert_eq!(
            classify_diagnostics(text).map(|(category, _)| category),
            Some("counterexample")
        );
    }

    #[test]
    fn report_symbol_names_do_not_trigger_diagnostics() {
        let package = package(&["pkg::f"], &["pkg::proof"], &[]);
        let json = valid_report_json().replacen(
            "\"pkg::f\":",
            "\"pkg::unsupported_feature\": {\"obligation_proof_notes\": [], \
             \"failed_proof_notes\": []}, \"pkg::f\":",
            1,
        );
        let evaluation = evaluate_json(&package, &json);
        assert!(evaluation.findings.is_empty(), "{:?}", evaluation.findings);
        assert_eq!(evaluation.properties[0].status, "verified");
    }
}
