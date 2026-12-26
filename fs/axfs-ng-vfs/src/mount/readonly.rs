//! VFS read-only publication and namespace write admission.

use core::sync::atomic::Ordering;

use super::{MountFlags, MountOptions, Mountpoint, TopologyUpdate};
use crate::{VfsError, VfsResult, fs::FilesystemWritePolicy};

/// Held across backend create and publication, but not across policy callbacks.
/// It does not certify any mount edge or prevent lazy detachment.
pub(crate) struct NamespaceWriteGuard<'a>(&'a Mountpoint);

impl Drop for NamespaceWriteGuard<'_> {
    fn drop(&mut self) {
        let mut policy = self.0.filesystem_state.write_policy.lock();
        policy.namespace_writers -= 1;
        self.0
            .access
            .namespace_writers
            .fetch_sub(1, Ordering::Relaxed);
    }
}

impl Mountpoint {
    pub(crate) fn reserve_namespace_write(&self) -> VfsResult<NamespaceWriteGuard<'_>> {
        let mut policy = self.filesystem_state.write_policy.lock();
        if policy.reconfiguring {
            return Err(VfsError::ResourceBusy);
        }
        if policy.readonly || self.is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        if self.active_uses.lock().normally_unmounted {
            return Err(VfsError::NotFound);
        }
        policy.namespace_writers += 1;
        self.access
            .namespace_writers
            .fetch_add(1, Ordering::Relaxed);
        Ok(NamespaceWriteGuard(self))
    }

    /// Returns this mount's local write restriction.
    pub fn is_readonly(&self) -> bool {
        self.mount_options().flags.contains(MountFlags::READ_ONLY)
    }

    /// Returns the superblock write restriction shared across namespace copies.
    pub fn is_filesystem_readonly(&self) -> bool {
        self.filesystem_state.is_readonly()
    }

    pub(super) fn is_effectively_readonly(&self) -> bool {
        let policy = self.filesystem_state.write_policy.lock();
        policy.readonly || self.is_readonly()
    }

    /// Updates only the shared VFS restriction, without changing backend state.
    /// Returns `ResourceBusy` if the change would restrict a namespace writer.
    pub fn set_filesystem_readonly(&self, readonly: bool) -> VfsResult<()> {
        self.filesystem_state.set_readonly(readonly)
    }

    /// Updates only the local write restriction. Returns `ResourceBusy` if
    /// the change would restrict a namespace writer on this mount.
    pub fn set_readonly(&self, readonly: bool) -> VfsResult<()> {
        let mut policy = self.filesystem_state.write_policy.lock();
        let mut options = self.mount_options();
        options.flags.set(MountFlags::READ_ONLY, readonly);
        self.publish_options(&mut policy, options, None)
    }

    /// Reads one consistent snapshot of this mount's options.
    pub fn mount_options(&self) -> MountOptions {
        MountOptions::decode(self.access.options.load(Ordering::Acquire))
    }

    /// Replaces this mount's options, without changing the superblock.
    /// Returns `ResourceBusy` if a new restriction conflicts with a namespace writer.
    pub fn set_mount_options(&self, options: MountOptions) -> VfsResult<()> {
        let mut policy = self.filesystem_state.write_policy.lock();
        self.publish_options(&mut policy, options, None)
    }

    /// Updates only this mount's options. The closure runs outside VFS locks
    /// and may be retried. A conflicting new restriction returns `ResourceBusy`.
    pub fn update_mount_options(&self, update: impl Fn(&mut MountOptions)) -> VfsResult<()> {
        self.update_options(None, update, || true)
    }

    /// Remounts the filesystem and this mount with the same read-only setting.
    ///
    /// A conflicting write reservation rejects both flag updates without
    /// invoking the backend. A writable remount promotes the backend first,
    /// outside VFS locks. `update` adjusts the other mount options and may be
    /// retried; the combined publication owns the read-only bit.
    pub fn remount_filesystem(
        &self,
        readonly: bool,
        update: impl Fn(&mut MountOptions),
    ) -> VfsResult<()> {
        if !readonly {
            self.root.filesystem().remount_read_write()?;
        }
        self.update_options(
            Some(readonly),
            |options| {
                update(options);
                options.flags.set(MountFlags::READ_ONLY, readonly);
            },
            || true,
        )
    }

    pub(super) fn update_options(
        &self,
        filesystem_readonly: Option<bool>,
        update: impl Fn(&mut MountOptions),
        admitted: impl Fn() -> bool,
    ) -> VfsResult<()> {
        loop {
            let observed = self.mount_options();
            let mut options = observed;
            update(&mut options);
            let mut topology = TopologyUpdate::publication(self.domain());
            if !admitted() {
                return Err(VfsError::InvalidInput);
            }
            {
                let mut policy = self.filesystem_state.write_policy.lock();
                if observed != self.mount_options() {
                    continue;
                }
                self.publish_options(&mut policy, options, filesystem_readonly)?;
            }
            topology.changed_at(self);
            return Ok(());
        }
    }

    // Validate both restrictions before publishing either. Readers that
    // need effective write access also observe the pair under this lock.
    pub(super) fn publish_options(
        &self,
        policy: &mut FilesystemWritePolicy,
        options: MountOptions,
        filesystem_readonly: Option<bool>,
    ) -> VfsResult<()> {
        self.check_mount_options_locked(options)?;
        if options.flags.contains(MountFlags::READ_ONLY)
            && !self.is_readonly()
            && self.access.namespace_writers.load(Ordering::Relaxed) != 0
        {
            return Err(VfsError::ResourceBusy);
        }
        if let Some(readonly) = filesystem_readonly {
            policy.set_readonly(readonly)?;
        }
        self.access
            .options
            .store(options.encode(), Ordering::Release);
        Ok(())
    }
}
