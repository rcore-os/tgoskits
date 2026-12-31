//! Path-based mutations select names before acquiring the namespace writer.

use alloc::{borrow::Cow, sync::Arc};

use axfs_ng_vfs::{
    AccessPolicy, CreateAttr, CreateSpec, Location, NamespaceOutcome, NamespaceWrite,
    NodePermission, RemoveReport, RenameEffect, RenameOptions, RenameReport, VfsDomain, VfsError,
    VfsResult, path::Path,
};

use super::{
    FsContext, ResolveFlags,
    walk::{WalkError, WalkMode, retry_walk},
};

/// Returns whether `path`'s raw final component is `/`, `.`, or `..`.
fn has_special_final_component(path: &Path) -> bool {
    let last = path
        .as_str()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("");
    matches!(last, "" | "." | "..")
}

/// Retry only a rejected epoch. A policy, resolver or backend can return its
/// own WouldBlock even when an unrelated publication happened concurrently.
fn with_writer<S, T>(
    domain: &VfsDomain,
    select: impl Fn() -> VfsResult<S>,
    commit: impl FnOnce(&mut NamespaceWrite<'_>, &S) -> VfsResult<T>,
) -> VfsResult<T> {
    let (selected, mut writer) = retry_walk(ResolveFlags::empty(), |mode| {
        let epoch = (mode == WalkMode::Optimistic).then(|| domain.stable_epoch());
        let selected = select()?;
        let writer = match epoch {
            Some(epoch) => domain.write_if_epoch(epoch).map_err(WalkError::epoch)?,
            None => domain.write_namespace(),
        };
        Ok((selected, writer))
    })?;
    // The selected owners outlive the guard, including on a completion error.
    commit(&mut writer, &selected)
}

impl FsContext {
    /// Removes a file from the filesystem.
    pub fn remove_file(&self, path: impl AsRef<Path>, policy: &dyn AccessPolicy) -> VfsResult<()> {
        self.remove_path_with_effect(path.as_ref(), false, policy)?
            .outcome
            .status
    }

    /// Removes a directory from the filesystem.
    pub fn remove_dir(&self, path: impl AsRef<Path>, policy: &dyn AccessPolicy) -> VfsResult<()> {
        self.remove_path_with_effect(path.as_ref(), true, policy)?
            .outcome
            .status
    }

    /// Reports the native removal and pre-removal entry snapshot, even when
    /// persistence of that removal reports an error.
    pub fn remove_path_with_effect(
        &self,
        path: &Path,
        is_dir: bool,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<RemoveReport> {
        let text = path.as_str();
        if text.is_empty() {
            return Err(VfsError::NotFound);
        }
        let trimmed = text.trim_end_matches('/');
        let last = trimmed.rsplit('/').next().unwrap_or("");
        if matches!(last, "" | "." | "..") {
            if !matches!(trimmed, "" | "." | "..") {
                self.resolve_no_follow_checked(path, |directory| {
                    policy.check_access(directory, NodePermission::OTHER_EXEC)
                })?;
            }
            return Err(match (is_dir, last) {
                (false, _) => VfsError::IsADirectory,
                (true, "") => VfsError::ResourceBusy,
                (true, ".") => VfsError::InvalidInput,
                (true, _) => VfsError::DirectoryNotEmpty,
            });
        }

        self.with_parent_writer(path, policy, |write, directory, name| {
            directory.unlink_checked_in(write, name, is_dir, text.ends_with('/'), policy)
        })
    }

    /// Renames a file or directory to a new name, replacing the original file
    /// if `to` already exists.
    pub fn rename(
        &self,
        from: impl AsRef<Path>,
        to: impl AsRef<Path>,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        self.rename_with_options(from, to, RenameOptions::REPLACE, policy)
    }

    /// Renames a path with typed `renameat2` behavior.
    pub fn rename_with_options(
        &self,
        from: impl AsRef<Path>,
        to: impl AsRef<Path>,
        options: RenameOptions,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        self.rename_paths_with_effect(from.as_ref(), (self, to.as_ref()), options, policy)?
            .status
    }

    /// Resolve each parent once, then select both final names under the writer.
    /// A concurrent move of a parent must not redirect the operation to a
    /// replacement at its old pathname. Disconnected parents fail admission.
    ///
    /// Special final components (`/`, `.`, `..`) are rejected per Linux
    /// `do_renameat2` (`EXDEV` across mounts, `EBUSY` for source or replace
    /// destination, `EEXIST` for `RENAME_NOREPLACE` destination) rather than
    /// synthesized into a normal filename.
    pub fn rename_paths_with_effect(
        &self,
        from: &Path,
        destination: (&Self, &Path),
        options: RenameOptions,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<NamespaceOutcome<RenameEffect>> {
        self.rename_paths_with_report(from, destination, options, policy)
            .map(|report| report.outcome)
    }

    /// Resolves both rename slots like [`Self::rename_paths_with_effect`] and
    /// returns the native outcome together with the pre-rename entry snapshot.
    pub fn rename_paths_with_report(
        &self,
        from: &Path,
        destination: (&Self, &Path),
        options: RenameOptions,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<RenameReport> {
        let (target_context, to) = destination;
        if from.as_str().is_empty() || to.as_str().is_empty() {
            return Err(VfsError::NotFound);
        }
        let from_special = has_special_final_component(from);
        let to_special = has_special_final_component(to);
        if from_special || to_special {
            let from_dir = if from_special {
                self.resolve_special_rename_anchor(from, policy)?
            } else {
                self.mutation_parent(from, policy)?.0
            };
            let to_dir = if to_special {
                target_context.resolve_special_rename_anchor(to, policy)?
            } else {
                target_context.mutation_parent(to, policy)?.0
            };
            if !Arc::ptr_eq(from_dir.mountpoint(), to_dir.mountpoint()) {
                return Err(VfsError::CrossesDevices);
            }
            if from_special {
                return Err(VfsError::ResourceBusy);
            }
            return Err(if options.no_replace() {
                VfsError::AlreadyExists
            } else {
                VfsError::ResourceBusy
            });
        }
        let source_start = self.path_start(from);
        let domain = source_start.mountpoint().domain();
        let (source, name) = self.mutation_parent(from, policy)?;
        let (target, new_name) = target_context.mutation_parent(to, policy)?;
        source.prepare_namespace_lookup(&name)?;
        target.prepare_namespace_lookup(&new_name)?;
        let mut write = domain.write_namespace();
        let origins = [
            source_start,
            target_context.path_start(to),
            self.root_dir(),
            target_context.root_dir(),
        ];
        for (i, origin) in origins.iter().enumerate() {
            if !origins[..i].iter().any(|prior| prior.ptr_eq(origin)) {
                origin.validate_namespace_origin_in(write.access())?;
            }
        }
        let report = source.rename_checked_report_in(
            &mut write,
            &name,
            (&target, &new_name),
            options,
            policy,
        )?;
        drop(write);
        Ok(report)
    }

    fn resolve_special_rename_anchor(
        &self,
        path: &Path,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        let trimmed = path.as_str().trim_end_matches('/');
        let last = trimmed.rsplit('/').next().unwrap_or("");
        let search = |dir: &Location| policy.check_access(dir, NodePermission::OTHER_EXEC);
        match last {
            "" => self.resolve_checked(Path::new("/"), search),
            "." => self.resolve_checked(path, search),
            ".." => match trimmed.rsplit_once('/') {
                Some((prefix, _)) => {
                    let prefix = if prefix.is_empty() { "/" } else { prefix };
                    let parent = self.resolve_checked(Path::new(prefix), search)?;
                    parent.check_is_dir()?;
                    search(&parent)?;
                    Ok(parent)
                }
                None => {
                    let cwd = self.current_dir().clone();
                    let read = cwd.mountpoint().domain().read_namespace();
                    cwd.validate_namespace_origin_in(read.access())?;
                    drop(read);
                    cwd.check_is_dir()?;
                    search(&cwd)?;
                    Ok(cwd)
                }
            },
            _ => unreachable!("caller verified special final component"),
        }
    }

    /// Creates a new, empty directory at the provided path.
    pub fn create_dir(
        &self,
        path: impl AsRef<Path>,
        mode: NodePermission,
        uid: u32,
        gid: u32,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        let path = path.as_ref();
        if path.as_str().is_empty() {
            return Err(VfsError::NotFound);
        }
        self.create_node(
            path,
            CreateSpec::Directory,
            CreateAttr::new(mode, uid, gid),
            policy,
        )
    }

    /// Creates a new hard link on the filesystem.
    pub fn link(
        &self,
        old_path: impl AsRef<Path>,
        new_path: impl AsRef<Path>,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        self.link_from_path(self, old_path.as_ref(), true, new_path.as_ref(), policy)
    }

    /// Links a path selected in the same epoch as the destination parent.
    pub fn link_from_path(
        &self,
        source_context: &Self,
        source_path: &Path,
        follow_final: bool,
        destination: &Path,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        self.link_selected(destination, policy, || {
            let check =
                |directory: &Location| policy.check_access(directory, NodePermission::OTHER_EXEC);
            if follow_final {
                source_context.resolve_checked(source_path, check)
            } else {
                source_context.resolve_no_follow_checked(source_path, check)
            }
        })
    }

    /// Links a held file descriptor object, without resolving its old name.
    pub fn link_from_location(
        &self,
        source: &Location,
        destination: &Path,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        self.link_selected(destination, policy, || Ok(source.clone()))
    }

    fn link_selected(
        &self,
        destination: &Path,
        policy: &dyn AccessPolicy,
        select: impl Fn() -> VfsResult<Location>,
    ) -> VfsResult<Location> {
        let (parent, outcome) = self.with_source_and_parent_writer(
            destination,
            policy,
            select,
            |write, source, parent, name| {
                let outcome = parent.link_checked_in(write, name, source, policy)?;
                Ok((parent.clone(), outcome))
            },
        )?;
        Ok(Location::new(
            parent.mountpoint().clone(),
            outcome.into_result()?,
        ))
    }

    /// Creates a new symbolic link on the filesystem.
    pub fn symlink(
        &self,
        target: impl AsRef<str>,
        link_path: impl AsRef<Path>,
        uid: u32,
        gid: u32,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        self.create_node(
            link_path,
            CreateSpec::Symlink {
                target: target.as_ref(),
            },
            CreateAttr::new(NodePermission::default(), uid, gid),
            policy,
        )
    }

    /// Creates a node after checking the parent directory permissions.
    pub fn create_node(
        &self,
        path: impl AsRef<Path>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Location> {
        let path = path.as_ref();
        let (parent, outcome) = self.with_parent_writer(path, policy, |write, parent, name| {
            // A pathname socket cannot supply a missing directory component.
            // Preserve EEXIST when that final name is already installed.
            if spec == CreateSpec::Socket && path.as_str().ends_with('/') {
                return match parent.lookup_no_follow_in(write.access(), name) {
                    Ok(_) => Err(VfsError::AlreadyExists),
                    Err(error) => Err(error),
                };
            }
            let outcome = parent.create_checked_in(write, name, spec, attr, policy)?;
            Ok((parent.clone(), outcome))
        })?;
        let entry = outcome.into_result()?;
        Ok(Location::new(parent.mountpoint().clone(), entry))
    }

    fn with_parent_writer<T>(
        &self,
        path: &Path,
        policy: &dyn AccessPolicy,
        mutate: impl FnOnce(&mut NamespaceWrite<'_>, &Location, &str) -> VfsResult<T>,
    ) -> VfsResult<T> {
        self.with_source_and_parent_writer(
            path,
            policy,
            || Ok(()),
            |write, (), parent, name| mutate(write, parent, name),
        )
    }

    fn with_source_and_parent_writer<S, T>(
        &self,
        path: &Path,
        policy: &dyn AccessPolicy,
        select: impl Fn() -> VfsResult<S>,
        mutate: impl FnOnce(&mut NamespaceWrite<'_>, &S, &Location, &str) -> VfsResult<T>,
    ) -> VfsResult<T> {
        let start = self.path_start(path);
        with_writer(
            start.mountpoint().domain(),
            || {
                let source = select()?;
                // Creation and hard-link destinations need a normal final name.
                // Never turn an existing "." or ".." into a new lookup above a
                // held dirfd. Removal handles its own special-name errors earlier.
                let text = path.as_str();
                let last = text.trim_end_matches('/').rsplit('/').next().unwrap_or("");
                if !text.is_empty() && matches!(last, "" | "." | "..") {
                    self.resolve_checked(path, |dir| {
                        policy.check_access(dir, NodePermission::OTHER_EXEC)
                    })?;
                    return Err(VfsError::AlreadyExists);
                }
                let (parent, name) = self.mutation_parent(path, policy)?;
                parent.prepare_namespace_lookup(&name)?;
                Ok((source, parent, name))
            },
            |write, (source, parent, name)| {
                start.validate_namespace_origin_in(write.access())?;
                self.root_dir()
                    .validate_namespace_origin_in(write.access())?;
                mutate(write, source, parent, name)
            },
        )
    }

    fn mutation_parent<'a>(
        &self,
        path: &'a Path,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<(Location, Cow<'a, str>)> {
        self.resolve_parent_with_options(
            path,
            ResolveFlags::empty(),
            self.link_resolver().as_mut(),
            |dir| policy.check_access(dir, NodePermission::OTHER_EXEC),
        )
    }

    fn path_start(&self, path: &Path) -> &Location {
        if path.is_absolute() {
            self.root_dir()
        } else {
            self.current_dir()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_memory;

    #[test]
    fn rename_keeps_the_selected_parent_when_its_name_is_reused() {
        use core::cell::Cell;

        use axfs_ng_vfs::AllowAllPolicy;

        struct MoveParent<'a> {
            fs: &'a FsContext,
            destination: Location,
            moved: Cell<bool>,
        }

        impl AccessPolicy for MoveParent<'_> {
            fn check_access(&self, dir: &Location, _: NodePermission) -> VfsResult<()> {
                if dir.ptr_eq(&self.destination) && !self.moved.replace(true) {
                    self.fs.rename("old", "held", &AllowAllPolicy)?;
                    self.fs.rename("replacement", "old", &AllowAllPolicy)?;
                }
                Ok(())
            }

            fn check_sticky_delete(&self, _: &Location, _: &Location) -> VfsResult<()> {
                Ok(())
            }

            fn check_hard_link(&self, _: &Location) -> VfsResult<()> {
                Ok(())
            }
        }

        let fs = FsContext::new(test_memory::isolated_root()).unwrap();
        let mkdir = |name: &str| {
            fs.create_dir(
                name,
                NodePermission::from_bits_truncate(0o755),
                0,
                0,
                &AllowAllPolicy,
            )
            .unwrap()
        };
        mkdir("old");
        mkdir("replacement");
        let original = mkdir("old/item");
        let replacement = mkdir("replacement/item");
        let policy = MoveParent {
            fs: &fs,
            destination: mkdir("dest"),
            moved: Cell::new(false),
        };
        fs.rename("old/item", "dest/item", &policy).unwrap();
        assert!(fs.resolve("dest/item").unwrap().ptr_eq(&original));
        assert!(fs.resolve("old/item").unwrap().ptr_eq(&replacement));
    }

    #[test]
    fn a_concurrent_publication_does_not_turn_a_policy_error_into_a_retry() {
        use core::cell::Cell;

        struct BusyOnce(Cell<bool>);
        impl AccessPolicy for BusyOnce {
            fn check_access(&self, dir: &Location, _: NodePermission) -> VfsResult<()> {
                if self.0.replace(true) {
                    return Ok(());
                }
                // A coincident namespace change cannot authorize replaying this denial.
                drop(dir.mountpoint().domain().write_namespace());
                Err(VfsError::WouldBlock)
            }

            fn check_sticky_delete(&self, _: &Location, _: &Location) -> VfsResult<()> {
                Ok(())
            }

            fn check_hard_link(&self, _: &Location) -> VfsResult<()> {
                Ok(())
            }
        }

        let root = test_memory::isolated_root();
        let fs = FsContext::new(root).unwrap();
        let mode = NodePermission::from_bits_truncate(0o755);
        let original = fs
            .create_dir("source", mode, 0, 0, &axfs_ng_vfs::AllowAllPolicy)
            .unwrap();
        let create = fs.create_dir("created", mode, 0, 0, &BusyOnce(Cell::new(false)));
        let rename = fs.rename("source", "moved", &BusyOnce(Cell::new(false)));
        assert_eq!(create.err(), Some(VfsError::WouldBlock));
        assert_eq!(rename, Err(VfsError::WouldBlock));
        assert!(fs.resolve("source").unwrap().ptr_eq(&original));
        assert!(matches!(fs.resolve("created"), Err(VfsError::NotFound)));
        assert!(matches!(fs.resolve("moved"), Err(VfsError::NotFound)));
    }

    #[test]
    fn rename_rejects_special_final_components_without_mutating() {
        use axfs_ng_vfs::AllowAllPolicy;

        let root = test_memory::isolated_root();
        let fs = FsContext::new(root.clone()).unwrap();
        let mode = NodePermission::from_bits_truncate(0o755);
        let dir_a = fs.create_dir("a", mode, 0, 0, &AllowAllPolicy).unwrap();
        let dir_b = fs.create_dir("b", mode, 0, 0, &AllowAllPolicy).unwrap();
        let file = fs
            .create_node(
                "f",
                CreateSpec::Regular,
                CreateAttr::new(mode, 0, 0),
                &AllowAllPolicy,
            )
            .unwrap();
        let mount_at = fs.create_dir("mnt", mode, 0, 0, &AllowAllPolicy).unwrap();
        let _mounted = mount_at
            .mount(&test_memory::tmpfs_in(root.mountpoint().domain()))
            .unwrap();
        let cwd_a = fs.with_current_dir(dir_a.clone()).unwrap();

        for (ctx, from, to, opts, expected) in [
            (&fs, "", "x", RenameOptions::REPLACE, VfsError::NotFound),
            (&fs, "f", "", RenameOptions::REPLACE, VfsError::NotFound),
            (
                &fs,
                "/",
                "x",
                RenameOptions::REPLACE,
                VfsError::ResourceBusy,
            ),
            (
                &fs,
                "a",
                "/",
                RenameOptions::REPLACE,
                VfsError::ResourceBusy,
            ),
            (
                &fs,
                "a/.",
                "x",
                RenameOptions::REPLACE,
                VfsError::ResourceBusy,
            ),
            (
                &fs,
                "a/..",
                "x",
                RenameOptions::REPLACE,
                VfsError::ResourceBusy,
            ),
            (
                &fs,
                "a",
                "b/.",
                RenameOptions::REPLACE,
                VfsError::ResourceBusy,
            ),
            (
                &fs,
                "f",
                "b/..",
                RenameOptions::REPLACE,
                VfsError::ResourceBusy,
            ),
            (
                &fs,
                "f",
                "b/.",
                RenameOptions::NO_REPLACE,
                VfsError::AlreadyExists,
            ),
            (
                &fs,
                "a/.",
                "b",
                RenameOptions::NO_REPLACE,
                VfsError::ResourceBusy,
            ),
            (
                &cwd_a,
                ".",
                "../x",
                RenameOptions::REPLACE,
                VfsError::ResourceBusy,
            ),
            (
                &cwd_a,
                "..",
                "../x",
                RenameOptions::REPLACE,
                VfsError::ResourceBusy,
            ),
            (
                &cwd_a,
                "../f",
                ".",
                RenameOptions::NO_REPLACE,
                VfsError::AlreadyExists,
            ),
            (
                &fs,
                "missing/.",
                "x",
                RenameOptions::REPLACE,
                VfsError::NotFound,
            ),
            (
                &fs,
                "f/.",
                "x",
                RenameOptions::REPLACE,
                VfsError::NotADirectory,
            ),
            (
                &fs,
                "a",
                "missing/.",
                RenameOptions::REPLACE,
                VfsError::NotFound,
            ),
            (
                &fs,
                "a",
                "f/.",
                RenameOptions::REPLACE,
                VfsError::NotADirectory,
            ),
            (
                &fs,
                "mnt/.",
                "x",
                RenameOptions::REPLACE,
                VfsError::CrossesDevices,
            ),
            (
                &fs,
                "a",
                "mnt/.",
                RenameOptions::REPLACE,
                VfsError::CrossesDevices,
            ),
        ] {
            assert_eq!(
                ctx.rename_with_options(from, to, opts, &AllowAllPolicy),
                Err(expected),
                "rename({from:?}, {to:?}, {opts:?})"
            );
        }

        // No namespace mutation occurred on any rejected call.
        assert!(fs.resolve("a").unwrap().ptr_eq(&dir_a));
        assert!(fs.resolve("b").unwrap().ptr_eq(&dir_b));
        assert!(fs.resolve("f").unwrap().ptr_eq(&file));
        assert!(matches!(fs.resolve("x"), Err(VfsError::NotFound)));
    }
}
