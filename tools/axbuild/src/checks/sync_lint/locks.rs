//! Optional source boundaries for workspaces that own their kernel locks.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, ensure};
use cargo_metadata::{DependencyKind, Package};
use serde::Deserialize;
use syn::{
    Ident, Type, UseTree, Visibility,
    visit::{self, Visit},
};

use super::rules::{Finding, Rule};

/// No registration means no policy. A project may opt in with zero adapters.
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub(super) struct Policy {
    lock_adapters: BTreeMap<PathBuf, Vec<String>>,
    #[serde(default)]
    lock_api_reexports: BTreeMap<PathBuf, Vec<String>>,
    #[serde(default)]
    private_lock_types: BTreeSet<String>,
    #[serde(skip)]
    dependencies: BTreeMap<PathBuf, Dependencies>,
}

#[derive(Default)]
struct Dependencies {
    lock_api: BTreeSet<String>,
    spin: BTreeSet<String>,
}

impl Policy {
    pub(super) fn load(
        metadata: &serde_json::Value,
        root: &Path,
        packages: &[Package],
    ) -> anyhow::Result<Option<Self>> {
        let Some(config) = metadata.pointer("/axbuild/sync-lint") else {
            return Ok(None);
        };
        let mut policy =
            Self::deserialize(config).context("invalid [workspace.metadata.axbuild.sync-lint]")?;
        for (path, types) in std::mem::take(&mut policy.lock_adapters) {
            ensure!(
                path.components()
                    .all(|part| matches!(part, Component::Normal(_)))
                    && path.extension().is_some_and(|ext| ext == "rs")
                    && root.join(&path).is_file(),
                "lock adapter {} must name an existing workspace-relative Rust file",
                path.display()
            );
            policy.lock_adapters.insert(root.join(path), types);
        }
        for (path, items) in std::mem::take(&mut policy.lock_api_reexports) {
            ensure!(
                path.components()
                    .all(|part| matches!(part, Component::Normal(_)))
                    && path.extension().is_some_and(|ext| ext == "rs")
                    && root.join(&path).is_file(),
                "lock-api re-export {} must name an existing workspace-relative Rust file",
                path.display()
            );
            policy.lock_api_reexports.insert(root.join(path), items);
        }
        // Validate direct dependencies even for manifest-only incremental diffs.
        // Use Cargo's original name for the policy and the alias for source lookup.
        for package in packages {
            let dir = package
                .manifest_path
                .parent()
                .context("missing package directory")?
                .as_std_path();
            let deps = policy.dependencies.entry(dir.to_owned()).or_default();
            for dep in &package.dependencies {
                if dep.kind != DependencyKind::Normal {
                    continue;
                }
                let names = match dep.name.as_str() {
                    "lock_api" => &mut deps.lock_api,
                    "spinning_top" => anyhow::bail!(
                        "{}: spinning_top wraps lock_api outside the adapter boundary \
                         [foreign_lock_boundary]",
                        package.manifest_path
                    ),
                    "spin" => &mut deps.spin,
                    _ => continue,
                };
                names.insert(dep.rename.as_ref().unwrap_or(&dep.name).replace('-', "_"));
            }
        }
        for (dir, deps) in &policy.dependencies {
            // An empty list registers a client only. It may consume lock_api
            // types but cannot implement foreign lock traits.
            let owns = |path: &Path| {
                path.ancestors()
                    .find(|p| policy.dependencies.contains_key(*p))
                    == Some(dir.as_path())
            };
            ensure!(
                deps.lock_api.is_empty() || policy.lock_adapters.keys().any(|path| owns(path)),
                "{}: lock_api dependency outside registered adapter packages \
                 [foreign_lock_boundary]",
                dir.join("Cargo.toml").display()
            );
        }
        Ok(Some(policy))
    }

    pub(super) fn check(&self, path: &Path, file: &syn::File, findings: &mut Vec<Finding>) {
        let Some(deps) = path.ancestors().find_map(|dir| self.dependencies.get(dir)) else {
            return;
        };
        LockCheck {
            path,
            deps,
            allowed: self.lock_adapters.get(path).map(Vec::as_slice),
            allowed_lock_api_reexports: self.lock_api_reexports.get(path).map(Vec::as_slice),
            private: &self.private_lock_types,
            findings,
        }
        .visit_file(file);
    }
}

struct LockCheck<'a> {
    path: &'a Path,
    deps: &'a Dependencies,
    allowed: Option<&'a [String]>,
    allowed_lock_api_reexports: Option<&'a [String]>,
    private: &'a BTreeSet<String>,
    findings: &'a mut Vec<Finding>,
}

impl LockCheck<'_> {
    fn report(&mut self, ident: &Ident, message: &'static str) {
        self.findings.push(Finding::new(
            self.path,
            ident.span(),
            Rule::LockBoundary,
            message,
        ));
    }

    fn is_spin(&self, ident: &Ident) -> bool {
        self.deps.spin.iter().any(|name| ident == name)
    }

    fn is_lock_api(&self, ident: &Ident) -> bool {
        self.deps.lock_api.iter().any(|name| ident == name)
    }

    fn check_root(&mut self, ident: &Ident) {
        if self.allowed.is_none() && self.is_lock_api(ident) {
            self.report(
                ident,
                "use native locks outside registered third-party adapters",
            );
        }
    }

    fn allowed_backend(&self, ty: &Type) -> bool {
        let Type::Path(path) = ty else { return false };
        let Some(backend) = path.path.segments.last() else {
            return false;
        };
        self.allowed
            .is_some_and(|names| names.iter().any(|name| backend.ident == name))
    }

    fn allowed_lock_api_reexport(&self, ident: &Ident) -> bool {
        self.allowed_lock_api_reexports
            .is_some_and(|names| names.iter().any(|name| ident == name))
    }

    fn check_use(&mut self, tree: &UseTree, root: Option<&Ident>, public: bool) {
        let ident = match tree {
            UseTree::Path(path) => {
                self.check_use(&path.tree, root.or(Some(&path.ident)), public);
                return;
            }
            UseTree::Group(group) => {
                for child in &group.items {
                    self.check_use(child, root, public);
                }
                return;
            }
            UseTree::Name(name) => &name.ident,
            UseTree::Rename(rename) => &rename.ident,
            UseTree::Glob(_) => {
                if let Some(root) = root {
                    self.check_root(root);
                    if self.is_spin(root) || self.is_lock_api(root) {
                        self.report(root, "import foreign lock names explicitly");
                    }
                }
                return;
            }
        };
        let bare_crate = root.is_none() || ident == "self";
        let root = root.unwrap_or(ident);
        self.check_root(root);
        if public
            && (self.private.contains(&ident.to_string())
                || (self.is_lock_api(root) && !self.allowed_lock_api_reexport(ident)))
        {
            self.report(ident, "do not re-export private lock backends");
        }
        if self.is_lock_api(root)
            && matches!(tree, UseTree::Rename(_))
            && (ident == "RawMutex" || ident == "RawRwLock")
        {
            self.report(
                ident,
                "use the foreign lock trait's original name for policy checks",
            );
        }
        if self.is_spin(root)
            && (bare_crate
                || ident == "Mutex"
                || ident == "RwLock"
                || ident == "mutex"
                || ident == "rwlock")
        {
            self.report(ident, "use native locks instead of external spin locks");
        }
    }
}

impl Visit<'_> for LockCheck<'_> {
    fn visit_item_use(&mut self, item: &syn::ItemUse) {
        self.check_use(&item.tree, None, !matches!(item.vis, Visibility::Inherited));
    }

    fn visit_item_extern_crate(&mut self, item: &syn::ItemExternCrate) {
        self.check_root(&item.ident);
        if self.is_spin(&item.ident) && item.rename.is_some() {
            self.report(&item.ident, "import external spin items explicitly");
        }
    }

    fn visit_path(&mut self, path: &syn::Path) {
        if let Some(first) = path.segments.first() {
            self.check_root(&first.ident);
            if self.is_spin(&first.ident)
                && let Some(lock) = path
                    .segments
                    .iter()
                    .skip(1)
                    .find(|seg| seg.ident == "Mutex" || seg.ident == "RwLock")
            {
                self.report(
                    &lock.ident,
                    "use native locks instead of external spin locks",
                );
            }
        }
        visit::visit_path(self, path);
    }

    fn visit_item_type(&mut self, item: &syn::ItemType) {
        if !matches!(item.vis, Visibility::Inherited)
            && let Type::Path(path) = &*item.ty
            && let Some(target) = path.path.segments.last()
            && self.private.contains(&target.ident.to_string())
        {
            self.report(&target.ident, "do not re-export private lock backends");
        }
        visit::visit_item_type(self, item);
    }

    fn visit_item_impl(&mut self, item: &syn::ItemImpl) {
        if let Some((path, _)) = &item.trait_
            && let Some(name) = path.segments.last()
            && (name.ident == "RawRwLock"
                || (name.ident == "RawMutex" && !self.allowed_backend(&item.self_ty)))
        {
            self.report(
                &name.ident,
                "only registered RawMutex adapters may implement the foreign lock interface",
            );
        }
        visit::visit_item_impl(self, item);
    }
}
