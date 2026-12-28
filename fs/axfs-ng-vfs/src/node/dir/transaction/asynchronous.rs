//! Split selection and publication at the backend wait. Never retain a
//! transaction guard across suspension. A cancelled native commit can still
//! reach disk, so retire affected identities and require a flush before reuse.

use super::*;
use crate::{
    AccessPolicy, AllowAllPolicy, Location, NodePermission,
    path::{DOT, DOTDOT},
};

struct Commit<'a> {
    first: &'a CanonicalSlot<'a>,
    second: Option<&'a CanonicalSlot<'a>>,
    published: bool,
}

impl<'a> Commit<'a> {
    fn begin(
        first: &'a CanonicalSlot<'a>,
        second: Option<&'a CanonicalSlot<'a>>,
        txn: &NamespaceWrite<'_>,
    ) -> VfsResult<Self> {
        // Both reservations change under one short domain write transaction.
        for slot in [Some(first), second].into_iter().flatten() {
            txn.access()
                .check_domain(slot.directory.filesystem().domain())?;
            slot.directory.ensure_available()?;
        }
        first.directory.pending.begin();
        if let Some(other) = second
            && !ptr::eq(other.directory, first.directory)
        {
            other.directory.pending.begin();
        }
        Ok(Self {
            first,
            second,
            published: false,
        })
    }

    fn release(&self, txn: &mut NamespaceWrite<'_>, cancelled: bool) {
        self.first.directory.pending.release(txn, cancelled);
        if let Some(other) = self.second
            && !ptr::eq(other.directory, self.first.directory)
        {
            other.directory.pending.release(txn, cancelled);
        }
    }

    fn finish(mut self, txn: &mut NamespaceWrite<'_>) {
        self.published = true;
        self.release(txn, false);
    }
}

impl Drop for Commit<'_> {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        let mut txn = self.first.directory.filesystem().domain().write_namespace();
        for slot in [Some(self.first), self.second].into_iter().flatten() {
            if let Some(entry) = slot.entry() {
                entry.end_binding(true);
                retire_directory(&mut txn, entry);
            }
            // A cancelled request is distinct from a reported native error.
            // Reload from disk once the provider drains the detached request.
            slot.publish(&mut txn, None, false);
        }
        self.release(&mut txn, true);
    }
}

impl DirNode {
    pub(crate) fn ensure_available(&self) -> VfsResult<()> {
        if self.pending.active() {
            return Err(VfsError::WouldBlock);
        }
        Ok(())
    }

    async fn prepare_async(&self, name: &str) -> VfsResult<()> {
        self.ops
            .prepare_namespace_lookup(ValidatedName::parse(name)?)?;
        self.wait_available().await
    }

    async fn select_current<'a>(
        &'a self,
        name: &'a str,
        mutation: bool,
    ) -> VfsResult<(u64, CanonicalSlot<'a>)> {
        let domain = self.filesystem().domain();
        loop {
            self.wait_available().await?;
            let epoch = domain.stable_epoch();
            let selected = self.select_async(name, epoch, mutation).await;
            if matches!(selected, Err(VfsError::WouldBlock))
                && (!domain.confirms_epoch(epoch) || self.pending.active())
            {
                continue;
            }
            return Ok((epoch, selected?));
        }
    }

    async fn select_async<'a>(
        &'a self,
        name: &'a str,
        epoch: u64,
        mutation: bool,
    ) -> VfsResult<CanonicalSlot<'a>> {
        let domain = self.filesystem().domain();
        let spelling = ValidatedName::parse(name)?;
        let (mut slot, generation) = {
            let read = domain.read_if_epoch(epoch)?;
            self.ensure_available()?;
            let parent = self.namespace_parent(read.access())?;
            parent.validate_binding_chain(read.access(), None)?;
            let key = self.name_key(read.access(), spelling)?;
            if mutation {
                self.check_transaction_slot(key.as_str())?;
            }
            let policy = self.ops.namespace_lookup_policy(key.as_str());
            if policy != NamespaceLookupPolicy::Permanent {
                return Err(VfsError::OperationNotSupported);
            }
            let (entry, generation) = self.lookup_transaction_cache(key.as_str(), true)?;
            (
                CanonicalSlot {
                    directory: self,
                    parent,
                    spelling,
                    key,
                    policy,
                    entry,
                },
                generation,
            )
        };
        if slot.entry.is_none() {
            let loaded = self.ops.lookup_async(&slot.key).await;
            let read = domain.read_if_epoch(epoch)?;
            // Another reader can win a cold lookup at the same epoch.
            let (winner, _) = self.lookup_transaction_cache(slot.key.as_str(), true)?;
            slot.entry = match (winner, loaded) {
                (Some(entry), loaded) => {
                    read.access().defer_drop(loaded);
                    Some(entry)
                }
                (None, Ok(entry)) if slot.is_fresh_binding(&entry) => {
                    self.publish_transaction_lookup(slot.key.as_str(), &entry, generation);
                    Some(entry)
                }
                (None, Ok(entry)) => {
                    read.access().defer_drop(entry);
                    return Err(VfsError::Io);
                }
                (None, Err(VfsError::NotFound)) => None,
                (None, Err(error)) => return Err(error),
            };
        }
        if mutation
            && slot
                .entry()
                .is_some_and(|entry| !entry.is_linked_at(slot.parent(), slot.key().as_str()))
        {
            return Err(VfsError::OperationNotSupported);
        }
        Ok(slot)
    }
}

impl Location {
    /// Resolves one component, including mount crossings, without following links.
    pub async fn lookup_no_follow_async(&self, name: &str) -> VfsResult<Self> {
        if matches!(name, DOT | DOTDOT)
            || !self.entry().as_dir()?.inner().supports_async_namespace()
        {
            return self.lookup_no_follow(name);
        }
        self.entry().as_dir()?.prepare_async(name).await?;
        let domain = self.mountpoint().domain();
        loop {
            let (epoch, slot) = self.entry().as_dir()?.select_current(name, false).await?;
            let Ok(read) = domain.read_if_epoch(epoch) else {
                continue;
            };
            self.validate_namespace_origin_in(read.access())?;
            return Ok(self
                .wrap(slot.entry.ok_or(VfsError::NotFound)?)
                .resolve_mountpoint());
        }
    }

    /// Creates a child using the caller's access policy.
    pub async fn create_checked_async(
        &self,
        name: &str,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Self> {
        self.install_async(name, Installation::Create(spec, attr), policy)
            .await
    }

    /// Creates a child for trusted callers.
    pub async fn create_async(
        &self,
        name: &str,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<Self> {
        self.create_checked_async(name, spec, attr, &AllowAllPolicy)
            .await
    }

    /// Adds a link for a trusted caller.
    pub async fn link_async(&self, name: &str, source: &Self) -> VfsResult<Self> {
        self.link_checked_async(name, source, &AllowAllPolicy).await
    }

    /// Removes a child for a trusted caller.
    pub async fn unlink_async(&self, name: &str, is_dir: bool) -> VfsResult<()> {
        self.unlink_checked_async(name, is_dir, false, &AllowAllPolicy)
            .await
    }

    /// Renames a child for a trusted caller, replacing an eligible target.
    pub async fn rename_async(&self, name: &str, other: &Self, new_name: &str) -> VfsResult<()> {
        self.rename_checked_async(
            name,
            (other, new_name),
            RenameOptions::REPLACE,
            &AllowAllPolicy,
        )
        .await
    }

    /// Adds a hard link to a held source.
    pub async fn link_checked_async(
        &self,
        name: &str,
        source: &Self,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Self> {
        self.install_async(name, Installation::Link(source), policy)
            .await
    }

    async fn install_async(
        &self,
        name: &str,
        install: Installation<'_>,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<Self> {
        self.entry().as_dir()?.prepare_async(name).await?;
        let domain = self.mountpoint().domain();
        let dir = self.entry().as_dir()?;
        if !dir.inner().supports_async_namespace() {
            let mut txn = domain.write_namespace();
            let outcome = match install {
                Installation::Create(spec, attr) => {
                    self.create_checked_in(&mut txn, name, spec, attr, policy)?
                }
                Installation::Link(source) => {
                    self.link_checked_in(&mut txn, name, source, policy)?
                }
            };
            return outcome.into_result().map(|entry| self.wrap(entry));
        }
        policy.check_access(self, NodePermission::OTHER_EXEC)?;
        let (epoch, slot) = dir.select_current(name, true).await?;
        let ops = dir.inner().namespace_mut_ops()?;
        let (_lease, commit) = {
            let txn = domain.write_if_epoch(epoch)?;
            self.validate_namespace_origin_in(txn.access())?;
            if slot.entry.is_some() {
                return Err(VfsError::AlreadyExists);
            }
            if let Installation::Link(source) = &install {
                if !Arc::ptr_eq(self.mountpoint(), source.mountpoint()) {
                    return Err(VfsError::CrossesDevices);
                }
                if source.is_dir() {
                    return Err(VfsError::OperationNotPermitted);
                }
                policy.check_hard_link(source)?;
            }
            policy.check_access(self, NodePermission::OTHER_WRITE)?;
            (
                self.mountpoint().reserve_namespace_write()?,
                Commit::begin(&slot, None, &txn)?,
            )
        };
        let mut outcome = match install {
            Installation::Create(spec, attr) => ops.create_async(&slot, spec, attr).await,
            Installation::Link(source) => ops.link_async(&slot, source.entry()).await,
        };
        let mut txn = domain.write_namespace();
        if let Installation::Link(source) = install
            && let InstallEffect::Installed(entry) = &outcome.effect
            && !entry.ptr_eq(source.entry())
            && entry.0.node.inode_user_data().is_none()
        {
            let shared = source.entry().user_data().clone();
            let retired = mem::replace(&mut *entry.user_data(), shared);
            txn.defer(move || drop(retired));
        }
        publish_install(&mut txn, &slot, &mut outcome);
        commit.finish(&mut txn);
        drop(txn);
        outcome.into_result().map(|entry| self.wrap(entry))
    }

    /// Removes one binding with type and sticky-directory checks.
    pub async fn unlink_checked_async(
        &self,
        name: &str,
        is_dir: bool,
        trailing_slash: bool,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        self.entry().as_dir()?.prepare_async(name).await?;
        let domain = self.mountpoint().domain();
        let dir = self.entry().as_dir()?;
        if !dir.inner().supports_async_namespace() {
            return self
                .unlink_checked_in(
                    &mut domain.write_namespace(),
                    name,
                    is_dir,
                    trailing_slash,
                    policy,
                    |_| {},
                )?
                .status;
        }
        policy.check_access(self, NodePermission::OTHER_EXEC)?;
        let (epoch, slot) = dir.select_current(name, true).await?;
        let entry = slot.entry().ok_or(VfsError::NotFound)?;
        let ops = dir.inner().namespace_mut_ops()?;
        let (_lease, change, commit) = {
            let txn = domain.write_if_epoch(epoch)?;
            self.validate_namespace_origin_in(txn.access())?;
            if (trailing_slash || is_dir) && !entry.is_dir() {
                return Err(VfsError::NotADirectory);
            }
            if !is_dir && entry.is_dir() {
                return Err(VfsError::IsADirectory);
            }
            policy.check_access(self, NodePermission::OTHER_WRITE)?;
            policy.check_sticky_delete(self, &self.wrap(entry.clone()))?;
            (
                self.mountpoint().reserve_namespace_write()?,
                entry.begin_name_change()?,
                Commit::begin(&slot, None, &txn)?,
            )
        };
        let mut outcome = ops.unlink_async(&slot).await;
        let mut txn = domain.write_namespace();
        publish_remove(&mut txn, &slot, entry, &mut outcome);
        drop(change);
        commit.finish(&mut txn);
        outcome.status
    }
}

enum Installation<'a> {
    Create(CreateSpec<'a>, CreateAttr),
    Link(&'a Location),
}

async fn has_children(dir: &DirNode) -> VfsResult<bool> {
    let mut found = false;
    dir.read_dir_async(
        crate::DirectoryCursor::START,
        &mut |name: &[u8], _, _, _| {
            found = name != DOT.as_bytes() && name != DOTDOT.as_bytes();
            !found
        },
    )
    .await?;
    Ok(found)
}

impl Location {
    /// Moves or exchanges bindings after checking both parents and victims.
    pub async fn rename_checked_async(
        &self,
        name: &str,
        destination: (&Self, &str),
        options: RenameOptions,
        policy: &dyn AccessPolicy,
    ) -> VfsResult<()> {
        let (other, new_name) = destination;
        if !Arc::ptr_eq(self.mountpoint(), other.mountpoint()) {
            return Err(VfsError::CrossesDevices);
        }
        self.entry().as_dir()?.prepare_async(name).await?;
        other.entry().as_dir()?.prepare_async(new_name).await?;
        let domain = self.mountpoint().domain();
        let dir = self.entry().as_dir()?;
        if !dir.inner().supports_async_namespace() {
            return self
                .rename_checked_in(
                    &mut domain.write_namespace(),
                    name,
                    destination,
                    options,
                    policy,
                )?
                .status;
        }
        policy.check_access(self, NodePermission::OTHER_EXEC)?;
        policy.check_access(other, NodePermission::OTHER_EXEC)?;
        let other_dir = other.entry().as_dir()?;
        let (epoch, source, target) = loop {
            other_dir.wait_available().await?;
            let (epoch, source) = dir.select_current(name, true).await?;
            let target = other_dir.select_async(new_name, epoch, true).await;
            if matches!(target, Err(VfsError::WouldBlock))
                && (!domain.confirms_epoch(epoch) || other_dir.pending.active())
            {
                continue;
            }
            break (epoch, source, target?);
        };
        let no_op = check_rename(&source, &target, options)?;
        let from = source.entry().ok_or(VfsError::NotFound)?;
        let to = target.entry();
        let ops = dir.inner().namespace_mut_ops()?;
        let lease = {
            let read = domain.read_if_epoch(epoch)?;
            self.validate_namespace_origin_in(read.access())?;
            other.validate_namespace_origin_in(read.access())?;
            policy.check_access(self, NodePermission::OTHER_WRITE)?;
            policy.check_access(other, NodePermission::OTHER_WRITE)?;
            let lease = self.mountpoint().reserve_namespace_write()?;
            if no_op {
                return Ok(());
            }
            policy.check_sticky_delete(self, &self.wrap(from.clone()))?;
            if let Some(to) = to {
                policy.check_sticky_delete(other, &other.wrap(to.clone()))?;
            }
            lease
        };
        if !options.exchange()
            && let Some(to) = to
            && !from.ptr_eq(to)
        {
            match (from.is_dir(), to.is_dir()) {
                (true, false) => return Err(VfsError::NotADirectory),
                (false, true) => return Err(VfsError::IsADirectory),
                (true, true) if has_children(to.as_dir()?).await? => {
                    return Err(VfsError::DirectoryNotEmpty);
                }
                _ => {}
            }
        }

        let (source_change, target_change, commit) = {
            let txn = domain.write_if_epoch(epoch)?;
            if from.is_dir() && from.is_ancestor_of(&target.parent)?
                || (options.exchange()
                    && to
                        .filter(|to| to.is_dir())
                        .map(|to| to.is_ancestor_of(&source.parent))
                        .transpose()?
                        .unwrap_or(false))
            {
                return Err(VfsError::InvalidInput);
            }
            let source_change = from.begin_name_change()?;
            let target_change = to
                .filter(|to| !from.ptr_eq(to))
                .map(DirEntry::begin_name_change)
                .transpose()?;

            (
                source_change,
                target_change,
                Commit::begin(&source, Some(&target), &txn)?,
            )
        };
        let mut outcome = ops.rename_async(&source, &target, options).await;
        let mut txn = domain.write_namespace();
        publish_rename(&mut txn, &source, &target, &mut outcome);
        drop((source_change, target_change));
        commit.finish(&mut txn);
        drop(lease);
        outcome.status
    }
}
