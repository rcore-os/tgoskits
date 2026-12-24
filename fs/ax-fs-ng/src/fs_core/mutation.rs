//! Path-based mutations select names before acquiring the namespace writer.

use alloc::borrow::Cow;

use axfs_ng_vfs::{
    AccessPolicy, CreateAttr, CreateSpec, Location, NamespaceOutcome, NamespaceWrite,
    NodePermission, RemoveEffect, RenameEffect, RenameObservation, RenameOptions, VfsDomain,
    VfsError, VfsResult,
    path::{Path, PathBuf},
};

use super::{
    FsContext, ResolveFlags,
    walk::{WalkError, retry_walk},
};

/// Retry only a rejected epoch. A policy, resolver or backend can return its
/// own WouldBlock even when an unrelated publication happened concurrently.
fn with_writer<S, T>(
    domain: &VfsDomain,
    select: impl Fn() -> VfsResult<S>,
    commit: impl FnOnce(&mut NamespaceWrite<'_>, &S) -> VfsResult<T>,
) -> VfsResult<T> {
    let (selected, mut writer) = retry_walk(ResolveFlags::empty(), || {
        let epoch = domain.stable_epoch();
        let selected = select()?;
        let writer = domain.write_if_epoch(epoch).map_err(WalkError::epoch)?;
        Ok((selected, writer))
    })?;
    // The selected owners outlive the guard, including on a completion error.
    commit(&mut writer, &selected)
}

impl FsContext {
    /// Removes a file from the filesystem.
    pub fn remove_file(&self, path: impl AsRef<Path>, policy: &dyn AccessPolicy) -> VfsResult<()> {
        self.remove_path(path.as_ref(), false, policy, |_| {}, |_, _| {})?
            .status
    }

    /// Removes a directory from the filesystem.
    pub fn remove_dir(&self, path: impl AsRef<Path>, policy: &dyn AccessPolicy) -> VfsResult<()> {
        self.remove_path(path.as_ref(), true, policy, |_| {}, |_, _| {})?
            .status
    }

    /// Reports the native removal and the name selected for notification,
    /// even when persistence of that removal reports an error.
    pub fn remove_path_with_effect(
        &self,
        path: &Path,
        is_dir: bool,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<(NamespaceOutcome<RemoveEffect>, Option<PathBuf>)> {
        let mut spelling = None;
        let outcome = self.remove_path(
            path,
            is_dir,
            policy,
            |entry| {
                spelling = entry.absolute_path().ok();
            },
            |_, _| {},
        )?;
        Ok((outcome, spelling))
    }

    /// Removes a path while observing the selected entry and committed outcome
    /// inside the namespace write transaction.
    ///
    /// Both callbacks run while the namespace write lock is held and must not
    /// reenter the VFS domain.
    pub fn remove_path_with_observer<T>(
        &self,
        path: &Path,
        is_dir: bool,
        policy: &dyn AccessPolicy,
        observe: impl FnOnce(&Location) -> T,
        on_committed: impl FnOnce(&NamespaceOutcome<RemoveEffect>, Option<T>),
    ) -> VfsResult<NamespaceOutcome<RemoveEffect>> {
        self.remove_path(path, is_dir, policy, observe, on_committed)
    }

    fn remove_path<T>(
        &self,
        path: &Path,
        is_dir: bool,
        policy: &dyn AccessPolicy,
        observe: impl FnOnce(&Location) -> T,
        on_committed: impl FnOnce(&NamespaceOutcome<RemoveEffect>, Option<T>),
    ) -> VfsResult<NamespaceOutcome<RemoveEffect>> {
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
            let mut observed = None;
            let outcome = directory.unlink_checked_in(
                write,
                name,
                is_dir,
                text.ends_with('/'),
                policy,
                |entry| {
                    observed = Some(observe(entry));
                },
            )?;
            on_committed(&outcome, observed);
            Ok(outcome)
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
    pub fn rename_paths_with_effect(
        &self,
        from: &Path,
        destination: (&Self, &Path),
        options: RenameOptions,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<NamespaceOutcome<RenameEffect>> {
        self.rename_paths_with_observer(from, destination, options, policy, |_| {}, |_, _| {})
    }

    /// Renames paths while observing the authorized operands and committed
    /// outcome inside the namespace write transaction.
    ///
    /// Both callbacks run while the namespace write lock is held and must not
    /// reenter the VFS domain.
    pub fn rename_paths_with_observer<T>(
        &self,
        from: &Path,
        destination: (&Self, &Path),
        options: RenameOptions,
        policy: &dyn AccessPolicy,
        observe: impl FnOnce(RenameObservation<'_>) -> T,
        on_committed: impl FnOnce(&NamespaceOutcome<RenameEffect>, Option<T>),
    ) -> VfsResult<NamespaceOutcome<RenameEffect>> {
        let (target_context, to) = destination;
        let source_start = self.path_start(from);
        let domain = source_start.mountpoint().domain();
        // A special final component can synthesize a name from a dentry's
        // position. Only that case depends on the selection epoch.
        let derived_name = from.file_name().is_none() || to.file_name().is_none();
        let (source, name, target, new_name, mut write) =
            retry_walk(ResolveFlags::empty(), || {
                let epoch = derived_name.then(|| domain.stable_epoch());
                let (source, name) = self.mutation_parent(from, policy)?;
                let (target, new_name) = target_context.mutation_parent(to, policy)?;
                source.prepare_namespace_lookup(&name)?;
                target.prepare_namespace_lookup(&new_name)?;
                let write = match epoch {
                    Some(epoch) => domain.write_if_epoch(epoch).map_err(WalkError::epoch)?,
                    None => domain.write_namespace(),
                };
                Ok((source, name, target, new_name, write))
            })?;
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
        let mut observed = None;
        let outcome = source.rename_checked_with_observer_in(
            &mut write,
            &name,
            (&target, &new_name),
            options,
            policy,
            |obs| {
                observed = Some(observe(obs));
            },
        )?;
        on_committed(&outcome, observed);
        Ok(outcome)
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
    fn remove_path_with_observer_runs_under_namespace_writer() {
        use axfs_ng_vfs::AllowAllPolicy;

        let root = test_memory::isolated_root();
        let domain = root.mountpoint().domain().clone();
        let fs = FsContext::new(root).unwrap();
        let mode = NodePermission::from_bits_truncate(0o755);
        let created = fs
            .create_node(
                "target",
                CreateSpec::Regular,
                CreateAttr::new(mode, 0, 0),
                &AllowAllPolicy,
            )
            .unwrap();

        let mut observed_under_writer = false;
        let mut committed_under_writer = false;
        let mut committed_inode = None;
        let outcome = fs
            .remove_path_with_observer(
                Path::new("target"),
                false,
                &AllowAllPolicy,
                |entry| {
                    observed_under_writer = domain.namespace_epoch() & 1 == 1;
                    entry.inode()
                },
                |outcome, observed| {
                    committed_under_writer = domain.namespace_epoch() & 1 == 1;
                    if matches!(outcome.effect, RemoveEffect::Removed) {
                        committed_inode = observed;
                    }
                },
            )
            .unwrap();
        outcome.status.unwrap();
        assert!(observed_under_writer);
        assert!(committed_under_writer);
        assert_eq!(committed_inode, Some(created.inode()));
        assert!(matches!(fs.resolve("target"), Err(VfsError::NotFound)));
    }

    #[test]
    fn rename_paths_with_observer_runs_under_namespace_writer() {
        use axfs_ng_vfs::{AllowAllPolicy, SlotAfter};

        let root = test_memory::isolated_root();
        let domain = root.mountpoint().domain().clone();
        let fs = FsContext::new(root).unwrap();
        let mode = NodePermission::from_bits_truncate(0o755);
        let src = fs
            .create_node(
                "src",
                CreateSpec::Regular,
                CreateAttr::new(mode, 0, 0),
                &AllowAllPolicy,
            )
            .unwrap();
        let dst = fs
            .create_node(
                "dst",
                CreateSpec::Regular,
                CreateAttr::new(mode, 0, 0),
                &AllowAllPolicy,
            )
            .unwrap();

        let mut rejected_called_commit = false;
        let rejected = fs.rename_paths_with_observer(
            Path::new("src"),
            (&fs, Path::new("dst")),
            RenameOptions::NO_REPLACE,
            &AllowAllPolicy,
            |_| (),
            |_, _| {
                rejected_called_commit = true;
            },
        );
        assert!(matches!(rejected, Err(VfsError::AlreadyExists)));
        assert!(!rejected_called_commit);

        let mut observed_under_writer = false;
        let mut committed_under_writer = false;
        let mut committed_pair = None;
        let outcome = fs
            .rename_paths_with_observer(
                Path::new("src"),
                (&fs, Path::new("dst")),
                RenameOptions::REPLACE,
                &AllowAllPolicy,
                |obs| {
                    observed_under_writer = domain.namespace_epoch() & 1 == 1;
                    (
                        obs.source.inode(),
                        obs.target.map(Location::inode),
                        obs.no_op,
                    )
                },
                |outcome, observed| {
                    committed_under_writer = domain.namespace_epoch() & 1 == 1;
                    if matches!(outcome.effect.target, SlotAfter::Source)
                        && !matches!(outcome.effect.source, SlotAfter::Source)
                    {
                        committed_pair = observed;
                    }
                },
            )
            .unwrap();
        outcome.status.unwrap();
        assert!(observed_under_writer);
        assert!(committed_under_writer);
        assert_eq!(
            committed_pair,
            Some((src.inode(), Some(dst.inode()), false))
        );
        assert!(fs.resolve("dst").unwrap().ptr_eq(&src));
        assert!(matches!(fs.resolve("src"), Err(VfsError::NotFound)));
    }
}
