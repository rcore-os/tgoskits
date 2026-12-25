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

use alloc::{boxed::Box, collections::BTreeSet, string::String, sync::Arc, vec::Vec};
use core::{
    fmt,
    sync::atomic::{AtomicU64, Ordering},
};

use ax_fs_ng::file::{File, FileBackend, FileDataHandle, FileFlags, OpenOptions};
use ax_sync::RawSpinLock;
use axfs_ng_vfs::{
    DeviceId, DirEntry, Filesystem, FilesystemId, FilesystemMountLease, FilesystemOps, InodeId,
    Location, MountConfigContext, MountParameter, MountRequest, NamespaceWrite, NodeType, StatFs,
    VfsDomain, VfsError, VfsResult, WeakDirEntry, tree::dummy_stat_fs,
};

mod backing;
mod copy_up;
mod directory;
mod mutation;

use backing::{IdentityRegistry, InodeOwners, NativeInode, OverlayFile, PrivateBackingLocator};
use directory::{OverlayDir, lookup_native};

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
            root: RawSpinLock::new(None),
            next_inode: AtomicU64::new(1),
            owners: InodeOwners::default(),
            identities: IdentityRegistry::default(),
            private_backings: ax_sync::Mutex::new(BTreeSet::new()),
            #[cfg(all(test, feature = "host-test"))]
            fault: ax_sync::Mutex::new(None),
            #[cfg(all(test, feature = "host-test"))]
            identity_rejected_drop_hook: ax_sync::Mutex::new(None),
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

struct OverlayFs {
    domain: Arc<VfsDomain>,
    id: FilesystemId,
    work_dir: Option<Location>,
    // Mount topology readers can request the root with preemption disabled.
    root: RawSpinLock<Option<WeakDirEntry>>,
    next_inode: AtomicU64,
    owners: InodeOwners,
    identities: IdentityRegistry,
    private_backings: ax_sync::Mutex<BTreeSet<Arc<str>>>,
    #[cfg(all(test, feature = "host-test"))]
    fault: ax_sync::Mutex<Option<tests::RenameHook>>,
    #[cfg(all(test, feature = "host-test"))]
    identity_rejected_drop_hook: ax_sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl OverlayFs {
    fn notify_inode_retired(&self, inode: u64) {
        self.domain
            .notify_inode_retired(self.id, InodeId::new(inode));
    }

    pub(super) fn register_private_backing(&self, work_name: Arc<str>) {
        self.private_backings.lock().insert(work_name);
    }

    pub(super) fn remove_private_backing_in(
        &self,
        txn: &mut NamespaceWrite<'_>,
        locator: &PrivateBackingLocator,
    ) {
        self.private_backings.lock().remove(&locator.work_name);
        let Some(work) = self.work_dir.as_ref() else {
            return;
        };
        match lookup_native(txn.access(), work, &locator.work_name) {
            Ok(Some(found)) => {
                let matches = NativeInode::of(&found, true) == locator.upper_key;
                txn.access().defer_drop(found);
                if matches {
                    let outcome = work.unlink_in(txn, &locator.work_name, false);
                    if let Err(error) = outcome.status
                        && error != VfsError::NotFound
                    {
                        log::warn!(
                            "cannot remove overlay private backing {}: {error:?}",
                            locator.work_name
                        );
                    }
                }
            }
            Ok(None) => {}
            Err(error) => {
                log::warn!(
                    "cannot inspect overlay private backing {}: {error:?}",
                    locator.work_name
                );
            }
        }
    }

    pub(super) fn cleanup_private_backings(&self) {
        let names: Vec<Arc<str>> = {
            let mut set = self.private_backings.lock();
            core::mem::take(&mut *set).into_iter().collect()
        };
        if names.is_empty() {
            return;
        }
        let Some(work) = self.work_dir.as_ref() else {
            return;
        };
        let mut txn = self.domain.write_namespace();
        for name in names {
            match lookup_native(txn.access(), work, &name) {
                Ok(Some(found)) => {
                    txn.access().defer_drop(found);
                    let outcome = work.unlink_in(&mut txn, &name, false);
                    if let Err(error) = outcome.status
                        && error != VfsError::NotFound
                    {
                        log::warn!("cannot cleanup overlay private backing {name}: {error:?}");
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    log::warn!("cannot lookup overlay private backing {name}: {error:?}");
                }
            }
        }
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

#[cfg(all(test, feature = "host-test"))]
pub(crate) use tests::assert_copy_up_after_publish_failure;
#[cfg(all(test, feature = "host-test"))]
mod tests;
