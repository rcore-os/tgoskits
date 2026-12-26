use std::collections::BTreeSet;

use cargo_metadata::Package;
use serde::Deserialize;

use super::HOST_TEST_FEATURE;

const CLIPPY_TARGET_ALIASES: &[(&str, &str)] = &[
    (
        "aarch64-unknown-linux-gnu",
        "aarch64-unknown-none-softfloat",
    ),
    ("aarch64-unknown-none", "aarch64-unknown-none-softfloat"),
    (
        "loongarch64-unknown-none",
        "loongarch64-unknown-none-softfloat",
    ),
];

#[derive(Debug, Default, Deserialize)]
struct PackageDocsMetadata {
    #[serde(default, rename = "docs.rs")]
    docs_rs: DocsRsMetadata,
    #[serde(default)]
    docs: NestedDocsMetadata,
}

#[derive(Debug, Default, Deserialize)]
struct NestedDocsMetadata {
    #[serde(default)]
    rs: DocsRsMetadata,
}

#[derive(Debug, Default, Deserialize)]
struct DocsRsMetadata {
    #[serde(default)]
    targets: Vec<String>,
}

pub(super) fn docs_rs_targets(package: &Package) -> Vec<String> {
    let Ok(metadata) = serde_json::from_value::<PackageDocsMetadata>(package.metadata.clone())
    else {
        return Vec::new();
    };
    let targets = if metadata.docs_rs.targets.is_empty() {
        metadata.docs.rs.targets
    } else {
        metadata.docs_rs.targets
    };

    let mut unique_targets = BTreeSet::new();
    for target in targets {
        unique_targets.insert(normalize_clippy_target(&target).to_string());
    }

    unique_targets.into_iter().collect()
}

pub(super) fn normalize_clippy_target(target: &str) -> &str {
    CLIPPY_TARGET_ALIASES
        .iter()
        .find_map(|(source, normalized)| (*source == target).then_some(*normalized))
        .unwrap_or(target)
}

pub(super) fn feature_requires_host_target(package: &Package, feature: &str) -> bool {
    fn requires_host_target<'a>(
        package: &'a Package,
        feature: &'a str,
        visited: &mut BTreeSet<&'a str>,
    ) -> bool {
        // Host tools use the native standard library even in a kernel package.
        if matches!(feature, HOST_TEST_FEATURE | "host-xtask") {
            return true;
        }
        if !visited.insert(feature) {
            return false;
        }

        package.features.get(feature).is_some_and(|dependencies| {
            dependencies.iter().any(|dependency| {
                package.features.contains_key(dependency)
                    && requires_host_target(package, dependency, visited)
            })
        })
    }

    requires_host_target(package, feature, &mut BTreeSet::new())
}
