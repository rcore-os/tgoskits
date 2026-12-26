//! Verification package selection (`-p`, `--all`, `--since`) and dependency planning.

use std::{collections::BTreeSet, process::Command};

use anyhow::{Context, bail};

use super::manifest::{REQUIRED_PACKAGES, VerifiedPackage, Workspace};

#[derive(Debug, Clone)]
pub struct PlanItem {
    pub package: VerifiedPackage,
    pub is_root: bool,
    pub dependencies: Vec<String>,
}

impl Workspace {
    fn all_registered(&self) -> Vec<String> {
        self.packages.keys().cloned().collect()
    }

    fn require_expected_set(&self) -> anyhow::Result<()> {
        for package in REQUIRED_PACKAGES {
            if !self.packages.contains_key(*package) {
                bail!("`--all` requires registered verification package `{package}`");
            }
        }
        Ok(())
    }

    fn package_for_path(&self, path: &str) -> Option<String> {
        self.package_info
            .iter()
            .filter(|package| {
                path == package.root
                    || path
                        .strip_prefix(&package.root)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
            .max_by_key(|package| package.root.len())
            .map(|package| package.name.clone())
    }

    fn selected_since(&self, since: &str) -> anyhow::Result<(BTreeSet<String>, Option<String>)> {
        let mut rev = Command::new("git");
        rev.args(["rev-parse", "--verify"])
            .arg(format!("{since}^{{commit}}"));
        let output = rev
            .current_dir(&self.root)
            .output()
            .context("failed to run git rev-parse")?;
        if !output.status.success() {
            bail!(
                "cannot resolve verification diff base `{since}`: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let commit = String::from_utf8(output.stdout)
            .context("git rev-parse output is not UTF-8")?
            .trim()
            .to_string();
        let base = Command::new("git")
            .args(["merge-base", &commit, "HEAD"])
            .current_dir(&self.root)
            .output()
            .context("failed to run git merge-base")?;
        if !base.status.success() {
            bail!(
                "cannot find merge-base between `{since}` and HEAD: {}",
                String::from_utf8_lossy(&base.stderr).trim()
            );
        }
        let base = String::from_utf8(base.stdout)
            .context("git merge-base output is not UTF-8")?
            .trim()
            .to_string();
        let diff = Command::new("git")
            .args([
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                &format!("{base}...HEAD"),
                "--",
            ])
            .current_dir(&self.root)
            .output()
            .context("failed to run git diff")?;
        if !diff.status.success() {
            bail!(
                "git diff failed: {}",
                String::from_utf8_lossy(&diff.stderr).trim()
            );
        }
        let paths = diff
            .stdout
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).replace('\\', "/"))
            .collect::<Vec<_>>();
        let mut affected = BTreeSet::new();
        for path in paths {
            if is_global_verification_input(&path) {
                self.require_expected_set()?;
                return Ok((
                    self.all_registered().into_iter().collect(),
                    Some(format!("global verification input `{path}` changed")),
                ));
            }
            if let Some(package) = self.package_for_path(&path) {
                if !self.packages.contains_key(&package)
                    && (self.verus_capable.contains(&package)
                        || REQUIRED_PACKAGES.contains(&package.as_str()))
                {
                    bail!(
                        "affected verification package `{package}` lacks verification metadata \
                         (`{path}`)"
                    );
                }
                affected.insert(package);
            }
        }
        let mut closure = affected.clone();
        let mut stack: Vec<String> = affected.into_iter().collect();
        while let Some(package) = stack.pop() {
            if let Some(parents) = self.reverse_dependencies.get(&package) {
                for parent in parents {
                    if closure.insert(parent.clone()) {
                        stack.push(parent.clone());
                    }
                }
            }
        }
        let selected = closure
            .into_iter()
            .filter(|name| self.packages.contains_key(name))
            .collect::<BTreeSet<_>>();
        Ok((selected, None))
    }

    pub fn select(
        &self,
        requested: &[String],
        all: bool,
        since: Option<&str>,
    ) -> anyhow::Result<Vec<PlanItem>> {
        if requested.is_empty() && !all && since.is_none() {
            bail!("select verification packages with `--package`, `--all`, or `--since`");
        }
        if (!requested.is_empty() && all)
            || (all && since.is_some())
            || (!requested.is_empty() && since.is_some())
        {
            bail!("`--package`, `--all`, and `--since` are mutually exclusive");
        }
        let mut roots = BTreeSet::new();
        if !requested.is_empty() {
            for name in requested {
                if !self.packages.contains_key(name) {
                    bail!("unknown or unregistered verification package `{name}`");
                }
                if !roots.insert(name.clone()) {
                    bail!("duplicate verification package `{name}`");
                }
            }
        } else if all {
            self.require_expected_set()?;
            roots.extend(self.all_registered());
        } else if let Some(since) = since {
            let (selected, reason) = self.selected_since(since)?;
            if selected.is_empty() {
                println!("no registered verification packages affected by changes since `{since}`");
                return Ok(Vec::new());
            }
            if let Some(reason) = reason {
                println!("{reason}; selecting all registered verification packages");
            }
            roots.extend(selected);
        }
        let mut selected = roots.clone();
        let mut stack = roots.iter().cloned().collect::<Vec<_>>();
        while let Some(name) = stack.pop() {
            for dep in &self.packages[&name].dependencies {
                if self.packages.contains_key(dep) && selected.insert(dep.clone()) {
                    stack.push(dep.clone());
                }
            }
        }
        fn visit(
            name: &str,
            workspace: &Workspace,
            selected: &BTreeSet<String>,
            visiting: &mut BTreeSet<String>,
            done: &mut BTreeSet<String>,
            order: &mut Vec<String>,
        ) -> anyhow::Result<()> {
            if done.contains(name) {
                return Ok(());
            }
            if !visiting.insert(name.to_string()) {
                bail!("cycle in verification dependency graph at `{name}`");
            }
            for dep in &workspace.packages[name].dependencies {
                if selected.contains(dep) {
                    visit(dep, workspace, selected, visiting, done, order)?;
                }
            }
            visiting.remove(name);
            done.insert(name.to_string());
            order.push(name.to_string());
            Ok(())
        }
        let mut order = Vec::new();
        let mut visiting = BTreeSet::new();
        let mut done = BTreeSet::new();
        for name in &selected {
            visit(name, self, &selected, &mut visiting, &mut done, &mut order)?;
        }
        Ok(order
            .into_iter()
            .map(|name| PlanItem {
                dependencies: self.packages[&name]
                    .dependencies
                    .iter()
                    .filter(|dep| selected.contains(*dep))
                    .cloned()
                    .collect(),
                is_root: roots.contains(&name),
                package: self.packages[&name].clone(),
            })
            .collect())
    }
}

fn is_global_verification_input(path: &str) -> bool {
    ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"].contains(&path)
        || [
            ".cargo",
            "tools/xtask",
            "tools/ci",
            "tools/containers/formal-verification",
        ]
        .iter()
        .any(|prefix| path == *prefix || path.starts_with(&format!("{prefix}/")))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        path::{Path, PathBuf},
    };

    use super::*;
    use crate::verify::manifest::{PackageInfo, PropertySpec};

    #[test]
    fn global_inputs_include_verification_infrastructure() {
        assert!(is_global_verification_input("Cargo.lock"));
        assert!(is_global_verification_input("tools/ci/std_crates.csv"));
        assert!(is_global_verification_input(
            "tools/xtask/src/verify/mod.rs"
        ));
        assert!(!is_global_verification_input("docs/README.md"));
        assert!(!is_global_verification_input("tools/ci_extra/file"));
    }

    fn package(name: &str, dependencies: &[&str]) -> VerifiedPackage {
        VerifiedPackage {
            name: name.to_string(),
            version: "0.1.0".to_string(),
            crate_name: name.replace('-', "_"),
            manifest_dir: PathBuf::from("/tmp").join(name),
            features: vec!["verus".to_string()],
            properties: vec![PropertySpec {
                id: "property".to_string(),
                production: vec![format!("{}::f", name.replace('-', "_"))],
                proofs: vec![format!("{}::proof", name.replace('-', "_"))],
                note: "property".to_string(),
                witnesses: Vec::new(),
            }],
            exclusions: Vec::new(),
            external_trait_specifications: Vec::new(),
            dependencies: dependencies
                .iter()
                .map(|value| (*value).to_string())
                .collect(),
        }
    }

    fn workspace(packages: Vec<VerifiedPackage>) -> Workspace {
        let mut map = BTreeMap::new();
        for package in packages {
            map.insert(package.name.clone(), package);
        }
        Workspace {
            root: PathBuf::from("/tmp"),
            packages: map,
            package_info: Vec::new(),
            reverse_dependencies: BTreeMap::new(),
            verus_capable: BTreeSet::new(),
        }
    }

    fn git(root: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(root)
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?}");
    }

    fn commit_file(root: &Path, path: &str, contents: &str) {
        let target = root.join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(target, contents).unwrap();
        git(root, &["add", "."]);
        git(
            root,
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", path],
        );
    }

    #[test]
    fn since_rejects_missing_metadata_and_global_missing_required() {
        let temp = tempfile::tempdir().unwrap();
        git(temp.path(), &["init", "-q"]);
        git(temp.path(), &["config", "user.name", "Verify Test"]);
        git(
            temp.path(),
            &["config", "user.email", "verify@example.invalid"],
        );
        commit_file(temp.path(), "README.md", "initial\n");

        let mut ws = workspace(vec![package("ax-memory-set", &["ax-memory-addr"])]);
        ws.root = temp.path().to_path_buf();
        ws.package_info = vec![PackageInfo {
            name: "ax-memory-addr".to_string(),
            root: "components/memory/memory_addr".to_string(),
        }];
        ws.verus_capable.insert("ax-memory-addr".to_string());
        commit_file(
            temp.path(),
            "components/memory/memory_addr/src/lib.rs",
            "pub fn f() {}\n",
        );
        let error = ws.selected_since("HEAD~1").unwrap_err().to_string();
        assert!(error.contains("lacks verification metadata"), "{error}");

        let mut ws = workspace(vec![
            package("ax-memory-addr", &[]),
            package("ax-memory-set", &["ax-memory-addr"]),
        ]);
        ws.root = temp.path().to_path_buf();
        commit_file(temp.path(), "Cargo.lock", "# lock\n");
        let error = ws.selected_since("HEAD~1").unwrap_err().to_string();
        assert!(error.contains("rsext4"), "{error}");
    }

    #[test]
    fn selected_packages_visit_registered_dependencies_first() {
        let ws = workspace(vec![
            package("ax-memory-addr", &[]),
            package("ax-memory-set", &["ax-memory-addr"]),
            package("rsext4", &[]),
        ]);
        let plan = ws
            .select(&["ax-memory-set".to_string()], false, None)
            .unwrap();
        let order = plan
            .iter()
            .map(|item| (item.package.name.as_str(), item.is_root))
            .collect::<Vec<_>>();
        assert_eq!(
            order,
            vec![("ax-memory-addr", false), ("ax-memory-set", true)]
        );
        assert_eq!(plan[1].dependencies, vec!["ax-memory-addr".to_string()]);
    }

    #[test]
    fn all_requires_the_reviewed_package_set() {
        let ws = workspace(vec![
            package("ax-memory-addr", &[]),
            package("ax-memory-set", &["ax-memory-addr"]),
        ]);
        let error = ws.select(&[], true, None).unwrap_err().to_string();
        assert!(error.contains("rsext4"), "{error}");
        let ws = workspace(vec![
            package("ax-memory-addr", &[]),
            package("ax-memory-set", &["ax-memory-addr"]),
            package("rsext4", &[]),
        ]);
        let plan = ws.select(&[], true, None).unwrap();
        assert_eq!(plan.len(), 3);
        assert!(plan.iter().all(|item| item.is_root));
    }

    #[test]
    fn since_selects_reverse_dependencies_and_global_inputs() {
        let temp = tempfile::tempdir().unwrap();
        git(temp.path(), &["init", "-q"]);
        git(temp.path(), &["config", "user.name", "Verify Test"]);
        git(
            temp.path(),
            &["config", "user.email", "verify@example.invalid"],
        );
        commit_file(temp.path(), "README.md", "initial\n");

        let mut ws = workspace(vec![
            package("ax-memory-addr", &[]),
            package("ax-memory-set", &["ax-memory-addr"]),
            package("rsext4", &[]),
        ]);
        ws.root = temp.path().to_path_buf();
        ws.package_info = vec![
            PackageInfo {
                name: "ax-memory-addr".to_string(),
                root: "components/memory/memory_addr".to_string(),
            },
            PackageInfo {
                name: "ax-memory-set".to_string(),
                root: "components/memory/memory_set".to_string(),
            },
            PackageInfo {
                name: "rsext4".to_string(),
                root: "components/fs/rsext4".to_string(),
            },
        ];
        ws.reverse_dependencies.insert(
            "ax-memory-addr".to_string(),
            BTreeSet::from(["ax-memory-set".to_string()]),
        );

        commit_file(
            temp.path(),
            "components/memory/memory_addr/src/lib.rs",
            "pub fn f() {}\n",
        );
        let (selected, reason) = ws.selected_since("HEAD~1").unwrap();
        assert_eq!(
            selected,
            BTreeSet::from(["ax-memory-addr".to_string(), "ax-memory-set".to_string()])
        );
        assert!(reason.is_none());

        commit_file(temp.path(), "README.md", "docs only\n");
        let (selected, reason) = ws.selected_since("HEAD~1").unwrap();
        assert!(selected.is_empty());
        assert!(reason.is_none());

        commit_file(temp.path(), "Cargo.lock", "# lock\n");
        let (selected, reason) = ws.selected_since("HEAD~1").unwrap();
        assert_eq!(selected.len(), 3);
        assert!(reason.unwrap().contains("global verification input"));
    }

    #[test]
    fn duplicate_or_unknown_requests_fail() {
        let ws = workspace(vec![package("ax-memory-addr", &[])]);
        assert!(ws.select(&["missing".to_string()], false, None).is_err());
        assert!(
            ws.select(
                &["ax-memory-addr".to_string(), "ax-memory-addr".to_string()],
                false,
                None
            )
            .is_err()
        );
        assert!(ws.select(&[], false, None).is_err());
    }
}
