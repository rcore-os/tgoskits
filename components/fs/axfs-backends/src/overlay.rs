//! Overlay filesystem with deferred copy-up and merged directory views.
//!
//! The overlay view is built from an optional writable upper directory and one
//! or more read-only lower directories. Reads prefer upper entries and then
//! fall back to lower entries. Mutating operations materialize the relevant
//! upper path and copy lower-backed files up before applying changes.
//!
//! This implementation intentionally keeps some Linux overlayfs features
//! conservative: hard links are forced through upper, lower-backed directory
//! rename is rejected, and index/redirect_dir are handled by mount option
//! validation rather than by full semantic support here.
//!
//! # Identity Ownership, Retention, Retirement, and Lock Ordering
//!
//! - **Mount-scoped retention (`OverlayFs::retained_bindings`)**: keyed by
//!   merged overlay inode ID and storing either
//!   `RetainedBinding::Active(Arc<OverlayIdentity>)` or
//!   `RetainedBinding::CleanupPending(PrivateBackingLocator)`. An `Active`
//!   entry is retained *only* while an identity has a live private backing link
//!   in `work_dir` to recover after cache eviction, or has hidden/consumed some
//!   lower hardlink slots whose accounting surviving lower aliases still need.
//!   Plain lookups, unmodified files, and single-link copy-ups are never
//!   permanently cached. `OverlayIdentity` holds only `Weak<OverlayFs>` and
//!   never retains `InodeOwner`, `Location`, open handles, or mount leases.
//! - **Live owners (`InodeOwners`)**: keyed by merged inode ID with
//!   `Weak<InodeOwner>`. Cache eviction and file closes drop `InodeOwner`
//!   normally; lookup reconstructs a fresh `InodeOwner` from the retained
//!   `OverlayIdentity` (recovering the verified `work_dir` private backing
//!   outside table locks and double-checking before publication).
//! - **Optional external identity tokens (`InodeIdentityToken`)**: hold only
//!   `Arc<OverlayIdentity>` (and propagate native backend reservations) so
//!   callers such as `inotify` keep stable inode numbers across eviction.
//!   Tokens neither pin mounts/open handles nor delay terminal retirement.
//! - **Retirement and cleanup**: once logical links reach zero under a
//!   namespace write transaction, `OverlayIdentity` marks `retired`, detaches
//!   its pointer-verified native keys, and moves any `PrivateBackingLocator`
//!   from `Active` to `CleanupPending` (or removes the entry when none exists).
//!   Terminal `VfsDomain::notify_inode_retired` fires at most once when logical
//!   links are zero and the final live `InodeOwner` exits (`live_owners == 0`).
//!   Normal retirement and `OverlayMountLease::drop` share
//!   `remove_private_backing_in`, verifying `work_name` + `upper_key` before
//!   unlinking; transient errors keep `CleanupPending` for retry during mount
//!   lifetime, while final unmount drains both `Active` and `CleanupPending`
//!   outside locks and logs diagnostics if a private link still cannot be
//!   removed (no post-unmount automatic retry).
//! - **Lock ordering**: VFS `NamespaceWrite` / `NamespaceAccess` is outermost.
//!   When both spinlocks are needed, acquire `IdentityRegistry` before
//!   `OverlayIdentity::state`. `retained_bindings` and `InodeOwners` are never
//!   nested with those spinlocks (`publish_owner` pre-registers `live_owners`
//!   outside `InodeOwners` and rolls back outside `InodeOwners` if a racing
//!   lookup already published an owner). No VFS I/O, observer callbacks,
//!   waits, or final `Arc` drops happen while holding any table lock.

use alloc::{boxed::Box, collections::BTreeMap, string::String, sync::Arc, vec::Vec};
use core::{
    fmt,
    sync::atomic::{AtomicU64, Ordering},
};

use ax_fs_ng::file::{File, FileBackend, FileDataHandle, FileFlags, OpenOptions};
use ax_sync::RawSpinLock;
use axfs_ng_vfs::{
    DeviceId, DirEntry, Filesystem, FilesystemId, FilesystemMountLease, FilesystemOps, InodeId,
    Location, MountConfigContext, MountParameter, MountRequest, NamespaceAccess, NamespaceWrite,
    NodeType, StatFs, VfsDomain, VfsError, VfsResult, WeakDirEntry, tree::dummy_stat_fs,
};

mod alias;
mod backing;
mod copy_up;
mod directory;
mod identity;
mod mutation;
mod owner;

use backing::OverlayFile;
use directory::{OverlayDir, lookup_native};
use identity::{IdentityRegistry, NativeInode, OverlayIdentity, PrivateBackingLocator};
use owner::InodeOwners;

const OVERLAY_MAGIC: u32 = 0x794c7630;
const WHITEOUT_DEVICE: DeviceId = DeviceId::new(0, 0);
const OPAQUE_MARKER_NAME: &str = ".wh..wh..opq";

#[derive(Default)]
struct OverlayOptions {
    /// Lower layers ordered from topmost to bottommost.
    lower_dirs: Vec<Location>,
    /// Writable upper layer. `None` creates a read-only lower-only overlay.
    upper_dir: Option<Location>,
    /// Work directory required by the mount ABI when an upper layer exists.
    work_dir: Option<Location>,
}

/// Collects overlay mount options using the caller's path resolution policy.
pub struct OverlayMount {
    options: OverlayOptions,
    lowerdir_list: bool,
    domain: Arc<VfsDomain>,
    resolve: fn(&str) -> VfsResult<Location>,
}

impl OverlayMount {
    /// Creates an overlay mount-option collector in `domain`.
    ///
    /// The `resolve` callback converts each configured layer path into a VFS
    /// location; every resolved layer must be a directory.
    pub fn new(domain: Arc<VfsDomain>, resolve: fn(&str) -> VfsResult<Location>) -> Self {
        Self {
            options: OverlayOptions::default(),
            lowerdir_list: false,
            domain,
            resolve,
        }
    }

    fn resolve_layer(&self, path: &str) -> VfsResult<Location> {
        let location = (self.resolve)(path)?;
        location.check_is_dir()?;
        Ok(location)
    }
}

impl MountConfigContext for OverlayMount {
    fn configure(&mut self, parameter: MountParameter<'_>) -> VfsResult<()> {
        const MAX_LOWER_LAYERS: usize = 500;

        let MountParameter::Value { key, value } = parameter else {
            return Err(VfsError::InvalidInput);
        };
        match key {
            "lowerdir" => {
                let lower = if value.is_empty() {
                    Vec::new()
                } else {
                    let names = split_escaped(value, ':')?;
                    if names.first() == Some(&"") || names.last() == Some(&"") {
                        return Err(VfsError::InvalidInput);
                    }
                    if names.contains(&"") {
                        return Err(VfsError::OperationNotSupported);
                    }
                    if names.len() > MAX_LOWER_LAYERS {
                        return Err(VfsError::InvalidInput);
                    }
                    names
                        .into_iter()
                        .map(|name| self.resolve_layer(&unescape_layer(name)?))
                        .collect::<VfsResult<_>>()?
                };
                self.lowerdir_list = !lower.is_empty();
                self.options.lower_dirs = lower;
            }
            "lowerdir+" => {
                if self.lowerdir_list || self.options.lower_dirs.len() == MAX_LOWER_LAYERS {
                    return Err(VfsError::InvalidInput);
                }
                self.options.lower_dirs.push(self.resolve_layer(value)?);
            }
            "upperdir" => {
                self.options.upper_dir = Some(self.resolve_layer(&unescape_layer(value)?)?)
            }
            "workdir" => self.options.work_dir = Some(self.resolve_layer(&unescape_layer(value)?)?),
            "index" | "redirect_dir" if value == "off" => {}
            "index" | "redirect_dir" | "datadir+" => return Err(VfsError::OperationNotSupported),
            _ => return Err(VfsError::InvalidInput),
        }
        Ok(())
    }

    fn configure_legacy(&mut self, options: &str) -> VfsResult<()> {
        for option in split_escaped(options, ',')? {
            if !option.is_empty() {
                self.configure(MountParameter::from_legacy(option))?;
            }
        }
        Ok(())
    }

    fn create(self: Box<Self>, request: MountRequest<'_>) -> VfsResult<Filesystem> {
        let readonly = request.readonly || self.options.upper_dir.is_none();
        let filesystem = new_overlayfs(&self.domain, self.options)?;
        filesystem.set_readonly(readonly)?;
        Ok(filesystem)
    }
}

fn split_escaped(value: &str, delimiter: char) -> VfsResult<Vec<&str>> {
    let mut fields = Vec::new();
    let mut start = 0;
    let mut chars = value.char_indices();
    while let Some((index, ch)) = chars.next() {
        if ch == '\\' {
            chars.next().ok_or(VfsError::InvalidInput)?;
        } else if ch == delimiter {
            fields.push(&value[start..index]);
            start = index + ch.len_utf8();
        }
    }
    fields.push(&value[start..]);
    Ok(fields)
}

fn unescape_layer(value: &str) -> VfsResult<String> {
    let mut result = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        result.push(if ch == '\\' {
            chars.next().ok_or(VfsError::InvalidInput)?
        } else {
            ch
        });
    }
    Ok(result)
}

/// Build an overlay filesystem from resolved lower, upper, and work dirs.
fn new_overlayfs(domain: &Arc<VfsDomain>, mut options: OverlayOptions) -> VfsResult<Filesystem> {
    if options.lower_dirs.is_empty() {
        return Err(VfsError::InvalidInput);
    }
    if options
        .lower_dirs
        .iter()
        .chain(options.upper_dir.iter())
        .chain(options.work_dir.iter())
        .any(|location| !Arc::ptr_eq(domain, location.mountpoint().domain()))
    {
        return Err(VfsError::CrossesDevices);
    }
    match (&options.upper_dir, &options.work_dir) {
        (None, None) => {}
        (Some(upper), Some(work))
            if Arc::ptr_eq(upper.mountpoint(), work.mountpoint())
                && !upper.is_descendant_of(work)
                && !work.is_descendant_of(upper) => {}
        _ => return Err(VfsError::InvalidInput),
    }
    // Backing paths must not retain the namespace that will own this overlay.
    // Upper and work keep one private mount so their internal rename remains
    // within a single mount; validation above used their original identities.
    options.lower_dirs = options
        .lower_dirs
        .iter()
        .map(Location::clone_private_backing)
        .collect::<VfsResult<_>>()?;
    if let (Some(upper), Some(work)) = (&options.upper_dir, &options.work_dir) {
        let (private_upper, private_work) = upper.clone_private_backing_with(work)?;
        options.upper_dir = Some(private_upper);
        options.work_dir = Some(private_work);
    }
    Filesystem::try_new_with_mount_lease(domain, |id| {
        let fs = Arc::new(OverlayFs {
            domain: domain.clone(),
            id,
            work_dir: options.work_dir,
            root: RawSpinLock::new_initialized(None),
            next_inode: AtomicU64::new(1),
            owners: InodeOwners::default(),
            identities: IdentityRegistry::default(),
            retained_bindings: ax_sync::Mutex::new_initialized(BTreeMap::new()),
            #[cfg(all(test, feature = "host-test"))]
            fault: ax_sync::Mutex::new_initialized(None),
            #[cfg(all(test, feature = "host-test"))]
            identity_rejected_drop_hook: ax_sync::Mutex::new_initialized(None),
            #[cfg(all(test, feature = "host-test"))]
            private_backing_remove_fault: ax_sync::Mutex::new_initialized(None),
        });
        let root = OverlayDir::entry(
            fs.clone(),
            options.upper_dir,
            options.lower_dirs.into(),
            axfs_ng_vfs::Reference::root(),
        );
        *fs.root.lock_irqsave() = Some(root.downgrade());
        let owner: Arc<dyn FilesystemMountLease> = Arc::new(OverlayMountLease {
            fs: fs.clone(),
            _root: root,
        });
        Ok((fs, Some(owner)))
    })
}

struct OverlayMountLease {
    fs: Arc<OverlayFs>,
    _root: DirEntry,
}

impl fmt::Debug for OverlayMountLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OverlayMountLease")
            .field("id", &self.fs.id)
            .finish()
    }
}

impl Drop for OverlayMountLease {
    fn drop(&mut self) {
        self.fs.cleanup_private_backings();
    }
}

impl FilesystemMountLease for OverlayMountLease {}

/// Returns the backing entry for a caller that needs an OS-specific open capability.
pub fn backing_entry(entry: &DirEntry) -> Option<DirEntry> {
    let overlay = entry.downcast::<OverlayFile>().ok()?;
    let backing = overlay.current();
    Some(backing.entry().clone())
}

fn overlay_regular(entry: &DirEntry) -> Option<Arc<OverlayFile>> {
    if entry.node_type() != NodeType::RegularFile {
        return None;
    }
    entry.downcast::<OverlayFile>().ok()
}

/// Checks the actual node type without doing I/O or preparing writable backing.
pub fn is_overlay_file(entry: &DirEntry) -> bool {
    overlay_regular(entry).is_some()
}

/// Prepares the real backing of an admitted overlay regular file for block I/O.
///
/// Read-only preparation retains the selected object; writable preparation
/// completes copy-up at each layer before opening its actual upper object.
/// `direct` carries the original open's request; the native open can still
/// require resident I/O. No overlay I/O remains in the returned handle.
/// This can perform namespace work and must run outside a device binding lock.
pub fn prepare_file_data(file: &File, direct: bool) -> VfsResult<FileDataHandle> {
    let first = overlay_regular(file.location().entry()).ok_or(VfsError::OperationNotSupported)?;
    let mut backing = open_data_backing(file, &first, direct)?;
    let mut layers: Vec<(File, Arc<OverlayFile>)> = Vec::new();
    while let Some(next) = overlay_regular(backing.location().entry()) {
        // A repeated overlay filesystem would depend on its own data.
        if Arc::ptr_eq(&first.fs, &next.fs)
            || layers
                .iter()
                .any(|(_, layer)| Arc::ptr_eq(&layer.fs, &next.fs))
        {
            return Err(VfsError::TooManyLinks);
        }
        let selected = open_data_backing(&backing, &next, direct)?;
        layers.push((backing, next));
        backing = selected;
    }

    let mut data = FileDataHandle::from_prepared_backing(&backing)?;
    for (layer, _) in layers.iter().rev() {
        data = data.with_layer_origin(layer)?;
    }
    data.with_layer_origin(file)
}

fn open_data_backing(file: &File, overlay: &OverlayFile, direct: bool) -> VfsResult<File> {
    if matches!(file.backend()?, FileBackend::Opened { .. }) {
        // An overlay node does not prove that an arbitrary open provider uses
        // its regular-file I/O. Do not substitute a different provider.
        return Err(VfsError::OperationNotSupported);
    }
    let read = file.flags().contains(FileFlags::READ);
    let write = file.flags().contains(FileFlags::WRITE);
    if !(read || write) {
        return Err(VfsError::BadFileDescriptor);
    }
    let backing = if write {
        if file.location().is_readonly() {
            return Err(VfsError::ReadOnlyFilesystem);
        }
        overlay.ensure_upper()?
    } else {
        overlay.current()
    };
    OpenOptions::new()
        .read(read)
        .write(write)
        .direct(direct)
        .open_loc(backing)?
        .into_file()
}

/// Mount-scoped retention entry for an overlay merged inode.
///
/// - `Active`: retains a pure `OverlayIdentity` (no `InodeOwner`, `Location`,
///   `DirEntry`, or strong mount lease) only while a private backing link
///   exists or partially consumed lower hardlink accounting is still needed
///   across dentry/owner cache eviction.
/// - `CleanupPending`: retains only the pure `PrivateBackingLocator` after the
///   logical inode has retired (or an uninstalled copy-up rollback failed),
///   allowing verified cleanup and unmount retry without pinning any identity
///   or delaying retirement notifications.
enum RetainedBinding {
    Active(Arc<OverlayIdentity>),
    CleanupPending(PrivateBackingLocator),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PrivateBackingStatus {
    /// `work_dir/<work_name>` exists and its `NativeInode` matches
    /// `locator.upper_key`.
    Matching,
    /// `work_dir` is unavailable, or `work_dir/<work_name>` is absent or
    /// replaced by a different native inode.
    AbsentOrReplaced,
}

#[cfg(all(test, feature = "host-test"))]
enum PrivateBackingRemoveFault {
    VerifyLookup(VfsError),
    VerifyLookupAfter(usize, VfsError),
    Lookup(VfsError),
    Unlink(VfsError),
}

struct OverlayFs {
    domain: Arc<VfsDomain>,
    id: FilesystemId,
    work_dir: Option<Location>,
    // Mount topology readers can request the root with preemption disabled.
    root: RawSpinLock<Option<WeakDirEntry>>,
    next_inode: AtomicU64,
    owners: InodeOwners,
    identities: IdentityRegistry,
    retained_bindings: ax_sync::Mutex<BTreeMap<u64, RetainedBinding>>,
    #[cfg(all(test, feature = "host-test"))]
    fault: ax_sync::Mutex<Option<tests::RenameHook>>,
    #[cfg(all(test, feature = "host-test"))]
    identity_rejected_drop_hook: ax_sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(all(test, feature = "host-test"))]
    private_backing_remove_fault: ax_sync::Mutex<Option<PrivateBackingRemoveFault>>,
}

impl OverlayFs {
    fn notify_inode_retired(&self, inode: u64) {
        self.domain
            .notify_inode_retired(self.id, InodeId::new(inode));
    }

    pub(super) fn sync_retained_identity(&self, identity: &Arc<OverlayIdentity>) {
        if identity.needs_mount_retention() {
            let displaced = {
                let mut map = self.retained_bindings.lock();
                match map.get(&identity.inode()) {
                    Some(RetainedBinding::Active(existing)) if Arc::ptr_eq(existing, identity) => {
                        None
                    }
                    _ => map.insert(identity.inode(), RetainedBinding::Active(identity.clone())),
                }
            };
            drop(displaced);
        } else {
            let removed = {
                let mut map = self.retained_bindings.lock();
                match map.get(&identity.inode()) {
                    Some(RetainedBinding::Active(existing)) if Arc::ptr_eq(existing, identity) => {
                        map.remove(&identity.inode())
                    }
                    _ => None,
                }
            };
            drop(removed);
        }
    }

    pub(super) fn transition_retired_binding(
        &self,
        identity: &OverlayIdentity,
        locator: Option<PrivateBackingLocator>,
    ) {
        let displaced = {
            let mut map = self.retained_bindings.lock();
            match locator {
                Some(locator) => {
                    map.insert(identity.inode(), RetainedBinding::CleanupPending(locator))
                }
                None => match map.get(&identity.inode()) {
                    Some(RetainedBinding::Active(existing))
                        if core::ptr::eq(Arc::as_ptr(existing), identity) =>
                    {
                        map.remove(&identity.inode())
                    }
                    _ => None,
                },
            }
        };
        drop(displaced);
    }

    pub(super) fn register_cleanup_pending(&self, locator: PrivateBackingLocator) -> u64 {
        let key = self.allocate_inode();
        let displaced = self
            .retained_bindings
            .lock()
            .insert(key, RetainedBinding::CleanupPending(locator));
        drop(displaced);
        key
    }

    pub(super) fn lookup_private_backing_for_verify(
        &self,
        access: NamespaceAccess<'_>,
        work: &Location,
        name: &str,
    ) -> VfsResult<Option<Location>> {
        #[cfg(all(test, feature = "host-test"))]
        if let Some(err) = self.take_private_backing_verify_lookup_fault() {
            return Err(err);
        }
        lookup_native(access, work, name)
    }

    pub(super) fn inspect_private_backing_in(
        &self,
        access: NamespaceAccess<'_>,
        locator: &PrivateBackingLocator,
    ) -> VfsResult<PrivateBackingStatus> {
        let Some(work) = self.work_dir.as_ref() else {
            return Ok(PrivateBackingStatus::AbsentOrReplaced);
        };
        match self.lookup_private_backing_for_verify(access, work, &locator.work_name) {
            Ok(Some(found)) => {
                let matches = NativeInode::of(&found, true) == locator.upper_key;
                access.defer_drop(found);
                Ok(if matches {
                    PrivateBackingStatus::Matching
                } else {
                    PrivateBackingStatus::AbsentOrReplaced
                })
            }
            Ok(None) | Err(VfsError::NotFound) => Ok(PrivateBackingStatus::AbsentOrReplaced),
            Err(error) => {
                log::warn!(
                    "cannot verify overlay private backing {}: {error:?}",
                    locator.work_name
                );
                Err(error)
            }
        }
    }

    fn lookup_private_backing(
        &self,
        access: NamespaceAccess<'_>,
        work: &Location,
        name: &str,
    ) -> VfsResult<Option<Location>> {
        #[cfg(all(test, feature = "host-test"))]
        if let Some(err) = self.take_private_backing_lookup_fault() {
            return Err(err);
        }
        lookup_native(access, work, name)
    }

    fn unlink_private_backing_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        work: &Location,
        name: &str,
    ) -> VfsResult<()> {
        #[cfg(all(test, feature = "host-test"))]
        if let Some(err) = self.take_private_backing_unlink_fault() {
            return Err(err);
        }
        work.unlink_in(txn, name, false).status
    }

    /// Verifies and removes an overlay-owned private backing link inside `txn`.
    ///
    /// Both normal retirement and unmount cleanup share this identity check:
    /// the entry in `work_dir` is unlinked only when its current `NativeInode`
    /// still matches `locator.upper_key`. The pending registration is removed
    /// only when it still matches `(inode, locator)` and the entry is confirmed
    /// unlinked, already absent, or replaced by a different object; temporary
    /// lookup/unlink errors leave `CleanupPending` registered so unmount
    /// cleanup can retry. No filesystem operations run while holding
    /// `self.retained_bindings`.
    pub(super) fn remove_private_backing_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        inode: u64,
        locator: &PrivateBackingLocator,
    ) -> bool {
        let Some(work) = self.work_dir.as_ref() else {
            self.clear_matching_cleanup_pending(inode, locator);
            return true;
        };
        let resolved = match self.lookup_private_backing(txn.access(), work, &locator.work_name) {
            Ok(Some(found)) => {
                let matches = NativeInode::of(&found, true) == locator.upper_key;
                txn.access().defer_drop(found);
                if !matches {
                    true
                } else {
                    match self.unlink_private_backing_in(txn, work, &locator.work_name) {
                        Ok(()) | Err(VfsError::NotFound) => true,
                        Err(error) => {
                            log::warn!(
                                "cannot remove overlay private backing {}: {error:?}",
                                locator.work_name
                            );
                            false
                        }
                    }
                }
            }
            Ok(None) | Err(VfsError::NotFound) => true,
            Err(error) => {
                log::warn!(
                    "cannot inspect overlay private backing {}: {error:?}",
                    locator.work_name
                );
                false
            }
        };
        if resolved {
            self.clear_matching_cleanup_pending(inode, locator);
        }
        resolved
    }

    fn clear_matching_cleanup_pending(&self, inode: u64, locator: &PrivateBackingLocator) {
        let removed = {
            let mut map = self.retained_bindings.lock();
            if matches!(
                map.get(&inode),
                Some(RetainedBinding::CleanupPending(current)) if current == locator
            ) {
                map.remove(&inode)
            } else {
                None
            }
        };
        drop(removed);
    }

    pub(super) fn cleanup_private_backings(&self) {
        let entries: Vec<(u64, RetainedBinding)> = {
            let mut map = self.retained_bindings.lock();
            core::mem::take(&mut *map).into_iter().collect()
        };
        if entries.is_empty() {
            return;
        }
        let mut locators = Vec::new();
        for (inode, entry) in entries {
            match entry {
                RetainedBinding::Active(identity) => {
                    if let Some(locator) = identity.private_backing_locator() {
                        locators.push((inode, locator));
                    }
                    drop(identity);
                }
                RetainedBinding::CleanupPending(locator) => {
                    locators.push((inode, locator));
                }
            }
        }
        if locators.is_empty() || self.work_dir.is_none() {
            return;
        }
        let mut txn = self.domain.write_namespace();
        for (inode, locator) in &locators {
            if !self.remove_private_backing_in(&mut txn, *inode, locator) {
                log::warn!(
                    "overlay unmount left private backing {} unresolved after final cleanup \
                     attempt",
                    locator.work_name
                );
            }
        }
    }

    #[cfg(all(test, feature = "host-test"))]
    fn take_private_backing_verify_lookup_fault(&self) -> Option<VfsError> {
        let mut guard = self.private_backing_remove_fault.lock();
        match guard.as_mut() {
            Some(PrivateBackingRemoveFault::VerifyLookup(_)) => {
                if let Some(PrivateBackingRemoveFault::VerifyLookup(err)) = guard.take() {
                    return Some(err);
                }
            }
            Some(PrivateBackingRemoveFault::VerifyLookupAfter(skip, _)) => {
                if *skip == 0 {
                    if let Some(PrivateBackingRemoveFault::VerifyLookupAfter(_, err)) = guard.take()
                    {
                        return Some(err);
                    }
                } else {
                    *skip -= 1;
                }
            }
            _ => {}
        }
        None
    }

    #[cfg(all(test, feature = "host-test"))]
    fn take_private_backing_lookup_fault(&self) -> Option<VfsError> {
        let mut guard = self.private_backing_remove_fault.lock();
        if matches!(*guard, Some(PrivateBackingRemoveFault::Lookup(_)))
            && let Some(PrivateBackingRemoveFault::Lookup(err)) = guard.take()
        {
            return Some(err);
        }
        None
    }

    #[cfg(all(test, feature = "host-test"))]
    fn take_private_backing_unlink_fault(&self) -> Option<VfsError> {
        let mut guard = self.private_backing_remove_fault.lock();
        if matches!(*guard, Some(PrivateBackingRemoveFault::Unlink(_)))
            && let Some(PrivateBackingRemoveFault::Unlink(err)) = guard.take()
        {
            return Some(err);
        }
        None
    }

    #[cfg(all(test, feature = "host-test"))]
    fn take_rename_fault(&self) -> Option<tests::RenameHook> {
        self.fault.lock().take()
    }

    #[cfg(all(test, feature = "host-test"))]
    pub(super) fn run_identity_rejected_drop_hook(&self) {
        let hook = self.identity_rejected_drop_hook.lock().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    fn allocate_inode(&self) -> u64 {
        self.next_inode.fetch_add(1, Ordering::Relaxed)
    }
}

impl FilesystemOps for OverlayFs {
    fn domain(&self) -> &Arc<VfsDomain> {
        &self.domain
    }

    fn name(&self) -> &str {
        "overlay"
    }

    fn root_dir(&self) -> DirEntry {
        self.root
            .lock_irqsave()
            .as_ref()
            .and_then(WeakDirEntry::upgrade)
            .expect("mounted overlay root")
    }

    fn stat(&self) -> VfsResult<StatFs> {
        Ok(dummy_stat_fs(OVERLAY_MAGIC))
    }
}

#[cfg(all(test, feature = "host-test", not(feature = "kext4")))]
pub(crate) use tests::assert_copy_up_after_publish_failure;
#[cfg(all(test, feature = "host-test"))]
mod tests;
