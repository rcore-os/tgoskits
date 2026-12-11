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

use alloc::{
    boxed::Box,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use core::{
    any::Any,
    sync::atomic::{AtomicU64, Ordering},
};

use ax_fs_ng::file::{File, FileBackend, FileDataHandle, FileFlags, OpenOptions};
use ax_sync::{Mutex, RawSpinLock};
use axfs_ng_vfs::{
    CreateAttr, CreateSpec, DentryPosition, DeviceId, DirEntry, DirEntrySink, DirMutOps, DirNode,
    DirNodeOps, DirectoryCursor, FileNode, FileRangeOperation, Filesystem, FilesystemMountLease,
    FilesystemOps, Location, Metadata, MetadataUpdate, MountConfigContext, MountParameter,
    MountRequest, NamespaceMutex, NodeFlags, NodeOps, NodePermission, NodeType,
    ObservedUnlinkError, Reference, RegularFileOps, RenameCommit, RenameOptions, RenameReport,
    RenameSlotEffect, StatFs, UnlinkOutcome, VfsDomain, VfsError, VfsResult, WeakDirEntry,
    XattrOps, XattrSetMode, tree::dummy_stat_fs,
};

mod backing;
use backing::{BackingState, CopyTicket, RootBindings, ordered_dir, ordered_regular_binding};
mod layers;
mod native_names;
use layers::LayerSet;

const COPY_BUF_SIZE: usize = 4096;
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
fn new_overlayfs(domain: &Arc<VfsDomain>, options: OverlayOptions) -> VfsResult<Filesystem> {
    build_overlayfs(domain, options, None)
}

/// Creates a flat, opaque overlay on privately owned tmpfs layers.
///
/// Inputs seed ordinary files, not externally owned layer handles. The
/// fixed opaque upper root hides the single lower tree, and no native
/// backing handles are returned. This mode is not selected by mount options.
#[cfg(feature = "memory")]
pub fn private_opaque_tmpfs(
    lower_files: &[(&str, &[u8])],
    upper_files: &[(&str, &[u8])],
) -> VfsResult<Filesystem> {
    new_private_tmpfs(lower_files, upper_files, true)
}

/// Creates a flat, private tmpfs overlay whose single lower is visible.
///
/// Unlink can hide a lower binding with an atomic upper whiteout. Hard links
/// and rename involving a lower name are not supported in this mode. This
/// constructor is independent of the path-based mount configuration.
#[cfg(feature = "memory")]
pub fn private_tmpfs(
    lower_files: &[(&str, &[u8])],
    upper_files: &[(&str, &[u8])],
) -> VfsResult<Filesystem> {
    new_private_tmpfs(lower_files, upper_files, false)
}

#[cfg(feature = "memory")]
fn new_private_tmpfs(
    lower_files: &[(&str, &[u8])],
    upper_files: &[(&str, &[u8])],
    opaque: bool,
) -> VfsResult<Filesystem> {
    let layers = LayerSet::private_tmpfs(lower_files, upper_files, opaque)?;
    let domain = layers.upper.mountpoint().domain().clone();
    let options = OverlayOptions {
        lower_dirs: alloc::vec![layers.lower.clone()],
        upper_dir: Some(layers.upper.clone()),
        work_dir: Some(layers.work.clone()),
    };
    build_overlayfs(&domain, options, Some(layers))
}

fn build_overlayfs(
    domain: &Arc<VfsDomain>,
    options: OverlayOptions,
    private: Option<LayerSet>,
) -> VfsResult<Filesystem> {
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
    let share_root = private.as_ref().is_none_or(|layers| !layers.opaque)
        && options.lower_dirs.len() == 1
        && ordered_dir(&options.lower_dirs[0])
        && options.upper_dir.as_ref().is_some_and(ordered_dir)
        && options.work_dir.as_ref().is_some_and(ordered_dir);
    let fs = Arc::new(OverlayFs {
        domain: domain.clone(),
        lower_dirs: options.lower_dirs,
        upper_dir: options.upper_dir,
        work_dir: options.work_dir,
        root: RawSpinLock::new(None),
        copy_up: Mutex::new(()),
        private,
        share_root,
        root_bindings: Mutex::new(RootBindings::default()),
    });
    let root = OverlayDir::entry(
        fs.clone(),
        fs.upper_dir.clone(),
        fs.lower_dirs.clone(),
        None,
        Reference::root(),
    );
    *fs.root.lock_irqsave() = Some(root.downgrade());
    let owner = Arc::new(OverlayMountLease { _root: root });
    Ok(Filesystem::new_with_mount_lease(domain, fs, Some(owner)))
}

#[derive(Debug)]
struct OverlayMountLease {
    _root: DirEntry,
}

impl FilesystemMountLease for OverlayMountLease {}

/// Returns the backing entry for a caller that needs an OS-specific open capability.
pub fn backing_entry(entry: &DirEntry) -> Option<DirEntry> {
    let overlay = entry.downcast::<OverlayFile>().ok()?;
    if overlay.fs.private.is_some() {
        return None;
    }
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
    lower_dirs: Vec<Location>,
    upper_dir: Option<Location>,
    work_dir: Option<Location>,
    // root_dir() may be called from VFS mount paths with preemption disabled.
    root: RawSpinLock<Option<WeakDirEntry>>,
    copy_up: Mutex<()>,
    private: Option<LayerSet>,
    share_root: bool,
    root_bindings: Mutex<RootBindings>,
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

fn is_whiteout(loc: &Location) -> VfsResult<bool> {
    if loc.node_type() != NodeType::CharacterDevice {
        return Ok(false);
    }
    Ok(loc.metadata()?.rdev == WHITEOUT_DEVICE)
}

/// Check whether an upper directory hides all lower entries under the same dir.
fn is_opaque(dir: &Location) -> VfsResult<bool> {
    match dir.lookup_no_follow(OPAQUE_MARKER_NAME) {
        Ok(_) => Ok(true),
        Err(VfsError::NotFound) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Create the Linux overlayfs whiteout marker: char device with rdev 0:0.
fn create_whiteout(dir: &Location, name: &str) -> VfsResult<()> {
    dir.create(
        name,
        CreateSpec::CharacterDevice(WHITEOUT_DEVICE),
        CreateAttr::new(NodePermission::empty(), 0, 0),
    )?;
    Ok(())
}

/// Mark an upper directory as opaque by creating the `.wh..wh..opq` marker.
fn mark_opaque(dir: &Location) -> VfsResult<()> {
    match dir.lookup_no_follow(OPAQUE_MARKER_NAME) {
        Ok(_) => Ok(()),
        Err(VfsError::NotFound) => {
            dir.create(
                OPAQUE_MARKER_NAME,
                CreateSpec::Regular,
                CreateAttr::new(NodePermission::empty(), 0, 0),
            )?;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

enum UpperLookup {
    /// A normal visible upper entry exists.
    Present(Location),
    /// A whiteout exists and must hide any lower entry with the same name.
    Whiteout,
    /// Upper has no entry for this name.
    Missing,
}

/// Lookup in upper without collapsing whiteout and missing into one state.
fn lookup_upper(dir: &Location, name: &str) -> VfsResult<UpperLookup> {
    if name == OPAQUE_MARKER_NAME {
        return Ok(UpperLookup::Whiteout);
    }
    match dir.lookup_no_follow(name) {
        Ok(loc) if is_whiteout(&loc)? => Ok(UpperLookup::Whiteout),
        Ok(loc) => Ok(UpperLookup::Present(loc)),
        Err(VfsError::NotFound) => Ok(UpperLookup::Missing),
        Err(err) => Err(err),
    }
}

/// Lookup a visible upper entry, hiding whiteouts from callers that only need
/// a normal entry or no entry.
fn lookup_visible_upper(dir: &Location, name: &str) -> VfsResult<Option<Location>> {
    match lookup_upper(dir, name)? {
        UpperLookup::Present(loc) => Ok(Some(loc)),
        UpperLookup::Whiteout | UpperLookup::Missing => Ok(None),
    }
}

/// Lookup raw upper entries, including whiteout markers.
fn lookup_any_upper(dir: &Location, name: &str) -> VfsResult<Option<Location>> {
    match dir.lookup_no_follow(name) {
        Ok(loc) => Ok(Some(loc)),
        Err(VfsError::NotFound) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Lookup lower layers from topmost to bottommost.
fn lookup_lower(dirs: &[Location], name: &str) -> VfsResult<Option<Location>> {
    for dir in dirs {
        match dir.lookup_no_follow(name) {
            Ok(loc) if is_whiteout(&loc)? => return Ok(None),
            Ok(loc) => return Ok(Some(loc)),
            Err(VfsError::NotFound) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(None)
}

/// Merge one directory's names into a read_dir map.
///
/// Whiteouts remove earlier lower names from the merged view, while opaque
/// markers are hidden from users.
fn read_names(dir: &Location, names: &mut BTreeMap<String, DirentInfo>) -> VfsResult<()> {
    dir.read_dir(
        DirectoryCursor::START,
        &mut |name: &[u8], ino, node_type, _| {
            let Ok(name) = core::str::from_utf8(name) else {
                return true;
            };
            if name == "." || name == ".." || name == OPAQUE_MARKER_NAME {
                return true;
            }
            let Ok(loc) = dir.lookup_no_follow(name) else {
                return true;
            };
            if is_whiteout(&loc).unwrap_or(false) {
                names.remove(name);
            } else {
                names.insert(name.to_string(), DirentInfo { ino, node_type });
            }
            true
        },
    )?;
    Ok(())
}

/// Copy regular file contents from lower to a newly-created upper file.
fn copy_file_contents(src: &Location, dst: &Location) -> VfsResult<()> {
    let src_file = open_read(src.clone())?;
    let dst_file = open_write(dst.clone())?;

    let mut offset = 0;
    let mut buf = [0u8; COPY_BUF_SIZE];
    loop {
        let read = src_file.read_at(&mut buf[..], offset)?;
        if read == 0 {
            break;
        }
        let mut written = 0;
        while written < read {
            let n = dst_file.write_at(&buf[written..read], offset + written as u64)?;
            if n == 0 {
                return Err(VfsError::InvalidData);
            }
            written += n;
        }
        offset += read as u64;
    }
    dst_file.backend()?.set_len(src.len()?)?;
    Ok(())
}

fn open_read(loc: Location) -> VfsResult<File> {
    OpenOptions::new().read(true).open_loc(loc)?.into_file()
}

fn open_write(loc: Location) -> VfsResult<File> {
    OpenOptions::new().write(true).open_loc(loc)?.into_file()
}

/// Copy metadata that should survive copy-up.
fn copy_metadata(src: &Location, dst: &Location) -> VfsResult<()> {
    let meta = src.metadata()?;
    dst.update_metadata(MetadataUpdate {
        mode: Some(meta.mode),
        owner: Some((meta.uid, meta.gid)),
        atime: Some(meta.atime),
        mtime: Some(meta.mtime),
    })
}

/// Copies attributes before making the new upper entry available to another copy-up.
fn copy_xattrs(src: &Location, dst: &Location) -> VfsResult<()> {
    let names = match src.list_xattrs() {
        Ok(names) => names,
        Err(VfsError::OperationNotSupported | VfsError::Unsupported) => return Ok(()),
        Err(error) => return Err(error),
    };
    for name in names {
        let value = src.get_xattr(&name)?;
        let result = dst.set_xattr(&name, &value, XattrSetMode::Upsert);
        match result {
            // Linux permits dropping user attributes on an upper without xattr support.
            Err(VfsError::OperationNotSupported | VfsError::Unsupported)
                if name.starts_with(b"user.") => {}
            result => result?,
        }
    }
    Ok(())
}

fn discard_copy_temporary(work: &Location, name: &str, temporary: &Location) -> VfsResult<()> {
    let is_dir = temporary.is_dir();
    if work.entry().as_dir()?.inner().ordered_namespace().is_none() {
        // Preserve cleanup on legacy upper filesystems without an ordered
        // slot. This path cannot certify the temporary's identity.
        return work.unlink(name, is_dir);
    }
    match work.unlink_observed(name, temporary.entry(), is_dir) {
        Ok(UnlinkOutcome::Removed(status)) => status,
        Ok(UnlinkOutcome::Unchanged(error) | UnlinkOutcome::Unreported(error))
        | Err(ObservedUnlinkError::Rejected(error)) => Err(error),
        // The name no longer identifies our temporary. Never fall back to
        // name-only removal on a failed ordered-slot check.
        Err(ObservedUnlinkError::Reobserve) => Ok(()),
        Err(ObservedUnlinkError::Unsupported) => Err(VfsError::OperationNotSupported),
    }
}

fn create_work_temporary(
    work: &Location,
    spec: CreateSpec<'_>,
    attr: CreateAttr,
) -> VfsResult<(String, Location)> {
    static NEXT_WORK_NAME: AtomicU64 = AtomicU64::new(1);
    loop {
        let index = NEXT_WORK_NAME.fetch_add(1, Ordering::Relaxed);
        let name = format!(".overlay-copy-{index:016x}");
        match work.create(&name, spec, attr) {
            Ok(entry) => return Ok((name, entry)),
            Err(VfsError::AlreadyExists) => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Copy into an object retained only by the handle, not either namespace.
fn copy_detached(fs: &OverlayFs, lower: &Location) -> VfsResult<Location> {
    let work = fs.work_dir.as_ref().ok_or(VfsError::ReadOnlyFilesystem)?;
    let meta = lower.metadata()?;
    let (name, temporary) = create_work_temporary(
        work,
        CreateSpec::Regular,
        CreateAttr::new(meta.mode, meta.uid, meta.gid),
    )?;
    let (unlink, removed) = match work.unlink_observed(&name, temporary.entry(), false) {
        Ok(UnlinkOutcome::Removed(status)) => (status, true),
        Ok(UnlinkOutcome::Unchanged(error) | UnlinkOutcome::Unreported(error))
        | Err(ObservedUnlinkError::Rejected(error)) => (Err(error), false),
        Err(ObservedUnlinkError::Reobserve) => (Err(VfsError::NotFound), false),
        Err(ObservedUnlinkError::Unsupported) => (Err(VfsError::OperationNotSupported), false),
    };
    if let Err(error) = unlink {
        if !removed && let Err(cleanup) = discard_copy_temporary(work, &name, &temporary) {
            log::warn!("cannot remove incomplete detached overlay copy: {cleanup:?}");
        }
        return Err(error);
    }
    // Do not fill or hand off the file until removal is known to have
    // committed. The exact held Location keeps the unlinked inode alive.
    copy_file_contents(lower, &temporary)?;
    copy_xattrs(lower, &temporary)?;
    copy_metadata(lower, &temporary)?;
    Ok(temporary)
}

/// Copy a lower entry into an upper directory.
fn copy_entry(
    fs: &OverlayFs,
    src: &Location,
    dst_dir: &Location,
    name: &str,
) -> VfsResult<Location> {
    copy_entry_with_publish(fs, src, dst_dir, name, None, Location::rename_with_report)
}

fn copy_entry_with_publish(
    fs: &OverlayFs,
    src: &Location,
    dst_dir: &Location,
    name: &str,
    copied_upper: Option<&Mutex<OverlayBacking>>,
    publish: impl FnOnce(
        &Location,
        &str,
        &Location,
        &str,
        RenameOptions,
    ) -> VfsResult<RenameReport<Location>>,
) -> VfsResult<Location> {
    let _copy_up = fs.copy_up.lock();
    if let Some(upper) = copied_upper.and_then(|slot| slot.lock().upper()) {
        return Ok(upper);
    }
    copy_entry_inner(
        fs,
        src,
        dst_dir,
        name,
        CopyHandoff::Local(copied_upper),
        publish,
    )
}

type PublishCopy<'a> = Box<
    dyn FnOnce(&Location, &str, &Location, &str, RenameOptions) -> VfsResult<RenameReport<Location>>
        + 'a,
>;

enum CopyHandoff<'a> {
    Local(Option<&'a Mutex<OverlayBacking>>),
    Shared(&'a CopyTicket<'a>),
}

fn copy_entry_inner(
    fs: &OverlayFs,
    src: &Location,
    dst_dir: &Location,
    name: &str,
    handoff: CopyHandoff<'_>,
    publish: impl FnOnce(
        &Location,
        &str,
        &Location,
        &str,
        RenameOptions,
    ) -> VfsResult<RenameReport<Location>>,
) -> VfsResult<Location> {
    if let Some(upper) = lookup_visible_upper(dst_dir, name)? {
        if matches!(
            handoff,
            CopyHandoff::Shared(_) | CopyHandoff::Local(Some(_))
        ) {
            // This is not a copy published by this object. It could be a
            // replacement installed by a direct upper user.
            return Err(VfsError::AlreadyExists);
        }
        return Ok(upper);
    }
    let meta = src.metadata()?;
    let target;
    let spec = match meta.node_type {
        NodeType::Symlink => {
            target = src.read_link()?;
            CreateSpec::Symlink { target: &target }
        }
        NodeType::RegularFile => CreateSpec::Regular,
        NodeType::Directory => CreateSpec::Directory,
        NodeType::Fifo => CreateSpec::Fifo,
        NodeType::Socket => CreateSpec::Socket,
        NodeType::CharacterDevice => CreateSpec::CharacterDevice(meta.rdev),
        NodeType::BlockDevice => CreateSpec::BlockDevice(meta.rdev),
        NodeType::Unknown => return Err(VfsError::InvalidData),
    };
    let work = fs.work_dir.as_ref().ok_or(VfsError::ReadOnlyFilesystem)?;
    let (temporary_name, temporary) =
        create_work_temporary(work, spec, CreateAttr::new(meta.mode, meta.uid, meta.gid))?;
    let publication = (|| {
        if meta.node_type == NodeType::RegularFile {
            copy_file_contents(src, &temporary)?;
        }
        copy_xattrs(src, &temporary)?;
        copy_metadata(src, &temporary)?;
        publish(
            work,
            &temporary_name,
            dst_dir,
            name,
            RenameOptions::NO_REPLACE,
        )
    })();
    let (status, moved_out_of_work, installed) = match publication {
        Ok(report) => match report.slots {
            [
                RenameSlotEffect::Vacated { previous },
                RenameSlotEffect::Rebound {
                    previous: None,
                    current,
                },
            ] if previous.ptr_eq(&temporary) && current.ptr_eq(&temporary) => {
                (report.status, true, Some(current))
            }
            // A backend with a native commit report may still lack stable
            // dentry publication. A confirmed move of the retained work
            // inode selects its held native object, not a target dentry.
            // In particular, sibling names may change after native commit:
            // never replace the retained owner with a new lookup of `name`.
            [RenameSlotEffect::Unknown, RenameSlotEffect::Unknown] => match report.commit {
                Some(RenameCommit::Moved {
                    source,
                    replaced: None,
                }) if source == temporary.inode() => (report.status, true, Some(temporary.clone())),
                commit => (
                    report.status,
                    matches!(commit, Some(RenameCommit::Moved { .. })),
                    None,
                ),
            },
            // A known result for a different object cannot install our copy.
            // Keep any actual completion error and never clean a changed slot.
            [source, _] => (
                report.status.and(Err(VfsError::BadState)),
                matches!(
                    source,
                    RenameSlotEffect::Vacated { .. } | RenameSlotEffect::Rebound { .. }
                ),
                None,
            ),
        },
        Err(error) => (Err(error), false, None),
    };
    if let Some(installed) = &installed {
        // The exact object is visible to its readers before the original
        // completion error can leave the operation.
        match &handoff {
            CopyHandoff::Local(Some(slot)) => slot.lock().install_upper(installed.clone()),
            CopyHandoff::Shared(ticket) => ticket.install(installed.clone()),
            CopyHandoff::Local(None) => {}
        }
    }
    if let Err(error) = status {
        // An upper move can be committed even if completion failed. The work
        // name is then no longer ours, and cleanup is not a rollback.
        if !moved_out_of_work
            && let Err(cleanup) = discard_copy_temporary(work, &temporary_name, &temporary)
        {
            log::warn!("cannot remove incomplete overlay copy-up of {name}: {cleanup:?}");
        }
        return Err(error);
    }
    if let Some(installed) = installed {
        return Ok(installed);
    }
    if matches!(
        handoff,
        CopyHandoff::Shared(_) | CopyHandoff::Local(Some(_))
    ) {
        return Err(VfsError::BadState);
    }
    // Select the current upper object for compatibility. This lookup does
    // not determine the rename's effect or certify a merged binding.
    dst_dir.lookup_no_follow(name)
}

/// Return an existing upper entry or copy the lower entry up.
fn ensure_upper_from_lower(
    fs: &OverlayFs,
    upper_dir: &Location,
    lower: &Location,
    name: &str,
) -> VfsResult<Location> {
    if let Some(upper) = lookup_visible_upper(upper_dir, name)? {
        return Ok(upper);
    }
    copy_entry(fs, lower, upper_dir, name)
}

#[derive(Clone)]
struct DirentInfo {
    ino: u64,
    node_type: NodeType,
}

struct OverlayDir {
    fs: Arc<OverlayFs>,
    selection: Option<Arc<native_names::Selection>>,
    inode: u64,
    backing: Mutex<OverlayBacking>,
    this: WeakDirEntry,
}

impl OverlayDir {
    fn is_root(&self) -> bool {
        self.this
            .upgrade()
            .is_some_and(|entry| matches!(entry.position(), DentryPosition::Root))
    }

    fn root_name<'a>(&self, name: &'a str) -> Option<&'a str> {
        (self.fs.share_root && self.is_root()).then_some(name)
    }

    fn retire_root(&self, name: &str) {
        if let Some(name) = self.root_name(name) {
            self.fs.retire_root(name);
        }
    }

    /// Build an overlay directory entry with its held upper/lower candidates.
    fn entry(
        fs: Arc<OverlayFs>,
        upper: Option<Location>,
        lowers: Vec<Location>,
        selection: Option<Arc<native_names::Selection>>,
        reference: Reference,
    ) -> DirEntry {
        let inode = upper
            .as_ref()
            .or_else(|| lowers.first())
            .map_or(0, Location::inode);
        DirEntry::new_dir(
            |this| {
                DirNode::new(Arc::new(Self {
                    fs,
                    selection,
                    inode,
                    backing: Mutex::new(OverlayBacking::Directory {
                        upper,
                        lowers: lowers.into(),
                    }),
                    this,
                }))
            },
            reference,
        )
    }

    fn child_reference(&self, name: &str) -> Reference {
        Reference::new(self.this.upgrade(), name.to_string())
    }

    /// Collect lower child directories that should be visible below `name`.
    ///
    /// The list is used when constructing an overlay child directory. A lower
    /// whiteout stops the search because it hides lower layers beneath it.
    fn lower_dirs_for_child_in(dirs: &[Location], name: &str) -> Vec<Location> {
        let mut result = Vec::new();
        for lower_dir in dirs {
            if let Ok(child) = lower_dir.lookup_no_follow(name) {
                if is_whiteout(&child).unwrap_or(false) {
                    break;
                }
                if child.node_type() == NodeType::Directory {
                    result.push(child);
                }
            }
        }
        result
    }

    fn lower_dirs_for_child(&self, name: &str) -> Vec<Location> {
        Self::lower_dirs_for_child_in(&self.lower_dirs(), name)
    }

    fn lower_dirs(&self) -> Arc<[Location]> {
        let backing = self.backing.lock();
        let OverlayBacking::Directory { lowers, .. } = &*backing else {
            unreachable!("directory has directory backing");
        };
        lowers.clone()
    }

    fn existing_upper_dir(&self) -> Option<Location> {
        self.backing.lock().upper()
    }

    /// Ensure this overlay directory has a real upper directory.
    ///
    /// Lower-only lookups should not create upper state. This is called only by
    /// operations that must write into upper or need an upper parent for a
    /// copied-up child.
    fn materialize_upper_dir(&self) -> VfsResult<Location> {
        if let Some(upper) = self.selected_upper_dir() {
            return Ok(upper);
        }
        let entry = self.this.upgrade().ok_or(VfsError::BadState)?;
        let mut directory = entry.downcast::<Self>()?;
        let mut pending = Vec::new();
        let mut upper = loop {
            if let Some(upper) = directory.selected_upper_dir() {
                break upper;
            }
            let entry = directory.this.upgrade().ok_or(VfsError::BadState)?;
            let (parent, name) = match entry.position() {
                DentryPosition::Root => return Err(VfsError::ReadOnlyFilesystem),
                DentryPosition::Linked { parent, name } => (parent, name),
                _ => return Err(VfsError::NotFound),
            };
            let next = parent.downcast::<Self>()?;
            pending.push((directory, name, next.clone()));
            directory = next;
        };

        for (child, name, parent) in pending.into_iter().rev() {
            if let Some(selected) = child.selected_upper_dir() {
                upper = selected;
                continue;
            }
            let lower = child.backing.lock().current().ok_or(VfsError::NotFound)?;
            if !parent.selects_lower(&name, &lower)? {
                return Err(VfsError::NotFound);
            }
            upper = copy_entry_with_publish(
                &self.fs,
                &lower,
                &upper,
                &name,
                Some(&child.backing),
                Location::rename_with_report,
            )?;
        }
        Ok(upper)
    }

    fn current_dir(&self) -> VfsResult<Location> {
        self.selected_upper_dir()
            .or_else(|| self.lower_dirs().first().cloned())
            .ok_or(VfsError::NotFound)
    }

    fn selects_lower(&self, name: &str, selected: &Location) -> VfsResult<bool> {
        if let Some(upper) = self.selected_upper_dir()
            && (is_opaque(&upper)? || !matches!(lookup_upper(&upper, name)?, UpperLookup::Missing))
        {
            return Ok(false);
        }
        Ok(lookup_lower(&self.lower_dirs(), name)?.is_some_and(|current| current.ptr_eq(selected)))
    }

    fn lookup_visible_upper_child(&self, name: &str) -> VfsResult<Option<Location>> {
        match self.observed_upper_dir()? {
            Some(upper_dir) => lookup_visible_upper(&upper_dir, name),
            None => Ok(None),
        }
    }

    fn lookup_upper_child(&self, name: &str) -> VfsResult<UpperLookup> {
        match self.observed_upper_dir()? {
            Some(upper_dir) => lookup_upper(&upper_dir, name),
            None => Ok(UpperLookup::Missing),
        }
    }

    fn lookup_any_upper_child(&self, name: &str) -> VfsResult<Option<Location>> {
        match self.observed_upper_dir()? {
            Some(upper_dir) => lookup_any_upper(&upper_dir, name),
            None => Ok(None),
        }
    }

    /// Build the overlay child direntry that users see.
    ///
    /// Directory children keep both their upper and lower candidates. File
    /// children store the current upper/lower locations and copy up lazily on
    /// writes or metadata changes.
    fn build_entry(
        &self,
        name: &str,
        upper: Option<(&Location, Location)>,
        lower: Option<Location>,
    ) -> VfsResult<DirEntry> {
        self.build_entry_selected(name, upper, lower, None, None)
    }

    fn build_entry_selected(
        &self,
        name: &str,
        upper: Option<(&Location, Location)>,
        lower: Option<Location>,
        selected_lower_dirs: Option<Vec<Location>>,
        selection: Option<Arc<native_names::Selection>>,
    ) -> VfsResult<DirEntry> {
        let source = upper
            .as_ref()
            .map(|(_, child)| child)
            .or(lower.as_ref())
            .ok_or(VfsError::NotFound)?;
        let node_type = source.node_type();
        let inode = source.inode();
        let reference = self.child_reference(name);
        let selected_link = (selection.is_some()
            && source
                .entry()
                .as_symlink()
                .is_ok_and(|link| link.has_immutable_target()))
        .then(|| source.clone());
        if node_type == NodeType::Directory {
            let upper = upper.map(|(_, child)| child);
            if let Some(upper) = &upper {
                upper.check_is_dir()?;
            }
            let lower_dirs = selected_lower_dirs.unwrap_or_else(|| self.lower_dirs_for_child(name));
            Ok(Self::entry(
                self.fs.clone(),
                upper,
                lower_dirs,
                selection,
                reference,
            ))
        } else {
            let shared = self
                .root_name(name)
                .and_then(|name| match (&upper, &lower) {
                    (None, Some(lower))
                        if ordered_regular_binding(&self.lower_dirs()[0], name, lower) =>
                    {
                        Some(self.fs.share_lower(name, lower))
                    }
                    (Some((_, upper)), _) => self.fs.active_backing(name).filter(|state| {
                        state
                            .upper()
                            .is_some_and(|published| published.ptr_eq(upper))
                    }),
                    _ => None,
                });
            let ordered_upper = upper
                .as_ref()
                .is_some_and(|(parent, child)| ordered_regular_binding(parent, name, child));
            let backing = match upper {
                Some((_, selected)) => OverlayBacking::Upper { selected },
                None => OverlayBacking::Lower {
                    selected: lower.ok_or(VfsError::NotFound)?,
                },
            };
            let node = |this| {
                Arc::new(OverlayFile {
                    fs: self.fs.clone(),
                    this,
                    inode,
                    selection,
                    immutable_target: selected_link.is_some(),
                    ordered_upper,
                    backing: Mutex::new(backing),
                    shared,
                })
            };
            Ok(match node_type {
                NodeType::Symlink => DirEntry::new_symlink_cyclic(|this| node(this), reference),
                NodeType::RegularFile => {
                    DirEntry::new_file_cyclic(|this| FileNode::new(node(this)), reference)
                }
                special => {
                    DirEntry::new_special_cyclic(|this| node(this), special.try_into()?, reference)
                }
            })
        }
    }

    fn ensure_no_visible_entry(&self, name: &str) -> VfsResult<()> {
        if self.fs.private.is_some() && name == OPAQUE_MARKER_NAME {
            return Err(VfsError::OperationNotSupported);
        }
        match self.lookup_upper_child(name)? {
            UpperLookup::Present(_) => Err(VfsError::AlreadyExists),
            UpperLookup::Whiteout => Ok(()),
            UpperLookup::Missing => {
                if self.fs.private.as_ref().is_none_or(|layers| !layers.opaque)
                    && lookup_lower(&self.lower_dirs(), name)?.is_some()
                {
                    return Err(VfsError::AlreadyExists);
                }
                Ok(())
            }
        }
    }

    /// Remove an old whiteout before creating a fresh upper entry of the same
    /// name.
    fn remove_existing_whiteout(&self, name: &str) -> VfsResult<()> {
        if let Some(upper) = self.lookup_any_upper_child(name)?
            && is_whiteout(&upper)?
            && let Some(upper_dir) = self.observed_upper_dir()?
        {
            upper_dir.unlink(name, upper.is_dir())?;
        }
        Ok(())
    }

    /// Looks up one merged name under the caller's logical reservation, if
    /// this root uses shared backing state.
    fn lookup_merged(&self, name: &str) -> VfsResult<DirEntry> {
        if self.fs.private.is_none() && self.fs.lower_dirs.len() == 1 {
            return self.lookup_selected(name);
        }
        let upper_dir = self.observed_upper_dir()?;
        if let Some(upper_dir) = &upper_dir {
            match lookup_upper(upper_dir, name)? {
                UpperLookup::Present(upper) => {
                    return self.build_entry(name, Some((upper_dir, upper)), None);
                }
                UpperLookup::Whiteout => return Err(VfsError::NotFound),
                UpperLookup::Missing if is_opaque(upper_dir)? => {
                    return Err(VfsError::NotFound);
                }
                UpperLookup::Missing => {}
            }
        }
        let lower = lookup_lower(&self.lower_dirs(), name)?.ok_or(VfsError::NotFound)?;
        self.build_entry(name, None, Some(lower))
    }

    fn unlink_private(&self, layers: &LayerSet, name: &str, is_dir: bool) -> UnlinkOutcome {
        if name == OPAQUE_MARKER_NAME {
            return UnlinkOutcome::Unchanged(VfsError::NotFound);
        }
        let _claim = match self.fs.claim_root([self.root_name(name), None]) {
            Ok(claim) => claim,
            Err(error) => return UnlinkOutcome::Unchanged(error),
        };
        let upper = match lookup_upper(&layers.upper, name) {
            Ok(UpperLookup::Present(entry)) => Some(entry),
            Ok(UpperLookup::Missing) => None,
            Ok(UpperLookup::Whiteout) => return UnlinkOutcome::Unchanged(VfsError::NotFound),
            Err(error) => return UnlinkOutcome::Unchanged(error),
        };
        if !layers.opaque {
            match lookup_any_upper(&layers.lower, name) {
                Ok(Some(_)) if is_dir => return UnlinkOutcome::Unchanged(VfsError::NotADirectory),
                Ok(Some(_)) => {
                    let outcome = layers.hide_lower(name, upper.as_ref());
                    if !matches!(&outcome, UnlinkOutcome::Unchanged(_)) {
                        self.retire_root(name);
                    }
                    return outcome;
                }
                Ok(None) => {}
                Err(error) => return UnlinkOutcome::Unchanged(error),
            }
        }
        let Some(upper) = upper else {
            return UnlinkOutcome::Unchanged(VfsError::NotFound);
        };
        match layers.upper.unlink_observed(name, upper.entry(), is_dir) {
            Ok(outcome) => outcome,
            Err(ObservedUnlinkError::Rejected(error)) => UnlinkOutcome::Unchanged(error),
            Err(ObservedUnlinkError::Unsupported | ObservedUnlinkError::Reobserve) => {
                UnlinkOutcome::Unchanged(VfsError::BadState)
            }
        }
    }

    fn rename_private(
        &self,
        layers: &LayerSet,
        from: &str,
        dst: &DirNode,
        to: &str,
        options: RenameOptions,
        publish: &mut dyn FnMut(RenameCommit),
    ) -> VfsResult<()> {
        let dst = dst.downcast::<Self>()?;
        if !Arc::ptr_eq(&self.fs, &dst.fs) {
            return Err(VfsError::CrossesDevices);
        }
        layers.rename(from, to, options, publish)
    }
}

impl NodeOps for OverlayDir {
    fn inode(&self) -> u64 {
        self.inode
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        let mut metadata = self.current_dir()?.metadata()?;
        metadata.inode = self.inode;
        Ok(metadata)
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        self.materialize_upper_dir()?.update_metadata(update)
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        self.fs.as_ref()
    }

    fn sync(&self, data_only: bool) -> VfsResult<()> {
        if let Some(upper_dir) = self.selected_upper_dir() {
            upper_dir.sync(data_only)?;
        }
        Ok(())
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE
    }
    fn xattr_ops(&self) -> Option<&dyn XattrOps> {
        Some(self)
    }
}

impl XattrOps for OverlayDir {
    fn get_xattr(&self, name: &[u8]) -> VfsResult<Vec<u8>> {
        self.current_dir()?.get_xattr(name)
    }

    fn list_xattrs(&self) -> VfsResult<Vec<Vec<u8>>> {
        self.current_dir()?.list_xattrs()
    }

    fn set_xattr(&self, name: &[u8], value: &[u8], mode: XattrSetMode) -> VfsResult<()> {
        self.materialize_upper_dir()?.set_xattr(name, value, mode)
    }

    fn remove_xattr(&self, name: &[u8]) -> VfsResult<()> {
        self.current_dir()?.get_xattr(name)?;
        self.materialize_upper_dir()?.remove_xattr(name)
    }
}

impl DirNodeOps for OverlayDir {
    fn observe_native_name(
        &self,
        name: axfs_ng_vfs::path::ValidatedName<'_>,
        expected: Option<&DirEntry>,
    ) -> Result<
        Option<Box<dyn axfs_ng_vfs::NativeNameObservationOps>>,
        axfs_ng_vfs::TerminalSlotError,
    > {
        self.observe_borrowed_name(name.as_str(), expected)
    }

    fn ordered_namespace(&self) -> Option<&Arc<NamespaceMutex<()>>> {
        // The private flat overlay calls only its owned, non-reentrant tmpfs
        // while this filesystem-local gate is held.
        self.fs.private.as_ref().map(|layers| &layers.order)
    }

    fn map_extents(
        &self,
        offset: u64,
        len: u64,
        target: axfs_ng_vfs::FileExtentTarget,
        extent_limit: usize,
    ) -> VfsResult<axfs_ng_vfs::FileExtentMap> {
        self.current_dir()?
            .entry()
            .as_dir()?
            .inner()
            .map_extents(offset, len, target, extent_limit)
    }

    /// Return the merged directory view.
    ///
    /// Lower layers are merged first from bottom to top, then upper entries
    /// override them. Whiteouts delete lower names, and opaque upper dirs skip
    /// lower merging entirely.
    fn read_dir(&self, cursor: DirectoryCursor, sink: &mut dyn DirEntrySink) -> VfsResult<usize> {
        let ordered = self.fs.private.as_ref().map(|layers| layers.order.lock());
        let mut entries = BTreeMap::new();
        let upper_dir = self.observed_upper_dir()?;
        let is_opaque = match &upper_dir {
            Some(upper_dir) => is_opaque(upper_dir)?,
            None => false,
        };
        if !is_opaque {
            for lower in self.lower_dirs().iter().rev() {
                read_names(lower, &mut entries)?;
            }
        }
        if let Some(upper_dir) = upper_dir {
            read_names(&upper_dir, &mut entries)?;
        }
        if self.fs.private.is_some() && self.fs.share_root {
            for (name, info) in &mut entries {
                if let Some(state) = self.fs.active_backing(name) {
                    info.ino = state.inode();
                }
            }
        }
        // Report the completed snapshot without running a consumer callback
        // under the overlay publication gate.
        drop(ordered);

        let mut emitted = 0;
        for (idx, (name, info)) in entries
            .into_iter()
            .enumerate()
            .skip(cursor.offset() as usize)
        {
            if !sink.accept(
                name.as_bytes(),
                info.ino,
                info.node_type,
                DirectoryCursor::new(idx as u64 + 1),
            ) {
                break;
            }
            emitted += 1;
        }
        Ok(emitted)
    }

    /// Lookup one merged child name.
    ///
    /// Unlike read_dir, lookup must explicitly distinguish upper whiteout from
    /// upper missing so path lookup cannot re-expose lower files hidden by
    /// unlink or opaque directory semantics.
    fn lookup(&self, name: axfs_ng_vfs::path::ValidatedName<'_>) -> VfsResult<DirEntry> {
        let name = name.as_str();
        let _claim = self.fs.claim_root([self.root_name(name), None])?;
        self.lookup_merged(name)
    }

    fn is_cacheable(&self) -> bool {
        // Only owned layers rule out independent name changes. A borrowed
        // layer's report is not a merged effect.
        self.fs.private.is_some()
    }

    fn mut_ops(&self) -> VfsResult<&dyn DirMutOps> {
        Ok(self)
    }
}

impl DirMutOps for OverlayDir {
    fn create(
        &self,
        name: axfs_ng_vfs::path::ValidatedName<'_>,
        spec: CreateSpec<'_>,
        attr: CreateAttr,
    ) -> VfsResult<DirEntry> {
        let name = name.as_str();
        if self.fs.private.is_some() && !matches!(spec, CreateSpec::Regular) {
            return Err(VfsError::OperationNotSupported);
        }
        let _claim = self.fs.claim_root([self.root_name(name), None])?;
        self.ensure_no_visible_entry(name)?;
        self.retire_root(name);
        self.remove_existing_whiteout(name)?;
        let upper_dir = self.materialize_upper_dir()?;
        let upper = upper_dir.create(name, spec, attr)?;
        self.build_entry(name, Some((&upper_dir, upper)), None)
    }

    /// Create a hard link by first ensuring the source lives in upper.
    fn link(&self, name: &str, node: &DirEntry) -> VfsResult<DirEntry> {
        if self
            .fs
            .private
            .as_ref()
            .is_some_and(|layers| !layers.opaque)
        {
            return Err(VfsError::OperationNotSupported);
        }
        let _claim = self.fs.claim_root([self.root_name(name), None])?;
        self.ensure_no_visible_entry(name)?;
        self.retire_root(name);
        self.remove_existing_whiteout(name)?;

        let target = node.downcast::<OverlayFile>()?.ensure_upper()?;
        let upper_dir = self.materialize_upper_dir()?;
        let linked = upper_dir.link(name, &target)?;
        self.build_entry(name, Some((&upper_dir, linked)), None)
    }

    /// Unlink a visible upper entry and create a whiteout when a lower entry
    /// with the same name exists.
    fn unlink(&self, name: &str, is_dir: bool) -> VfsResult<()> {
        if let Some(layers) = &self.fs.private {
            return match self.unlink_private(layers, name, is_dir) {
                UnlinkOutcome::Removed(status) => status,
                UnlinkOutcome::Unchanged(error) | UnlinkOutcome::Unreported(error) => Err(error),
            };
        }
        let _claim = self.fs.claim_root([self.root_name(name), None])?;
        if let Some(upper) = self.lookup_visible_upper_child(name)?
            && let Some(upper_dir) = self.observed_upper_dir()?
        {
            if self.root_name(name).is_some() && ordered_regular_binding(&upper_dir, name, &upper) {
                match upper_dir.unlink_observed(name, upper.entry(), false) {
                    Ok(UnlinkOutcome::Removed(status)) => {
                        self.retire_root(name);
                        status?;
                    }
                    Ok(outcome) => outcome.into_result()?,
                    Err(ObservedUnlinkError::Rejected(error)) => return Err(error),
                    Err(ObservedUnlinkError::Reobserve) => return Err(VfsError::NotFound),
                    Err(ObservedUnlinkError::Unsupported) => {
                        return Err(VfsError::OperationNotSupported);
                    }
                }
            } else {
                upper_dir.unlink(name, upper.is_dir())?;
                self.retire_root(name);
            }
        }
        if lookup_lower(&self.lower_dirs(), name)?.is_some() {
            let upper = self.materialize_upper_dir()?;
            let status = create_whiteout(&upper, name);
            // An error can precede installation (e.g. exhausted inode
            // quota) or follow it. Observe a marker only to disassociate
            // the old binding, not to certify an atomic merged unlink.
            if status.is_ok()
                || (self.root_name(name).is_some()
                    && matches!(lookup_upper(&upper, name), Ok(UpperLookup::Whiteout)))
            {
                self.retire_root(name);
            }
            return status;
        }
        Ok(())
    }

    fn unlink_with_outcome(&self, name: &str, is_dir: bool) -> UnlinkOutcome {
        if let Some(layers) = &self.fs.private {
            return self.unlink_private(layers, name, is_dir);
        }
        match self.unlink(name, is_dir) {
            Ok(()) => UnlinkOutcome::Removed(Ok(())),
            Err(error) => UnlinkOutcome::Unreported(error),
        }
    }

    /// Rename overlay entries with conservative lower-backed directory rules.
    ///
    /// Lower-backed files are copied up before rename. Lower-backed
    /// directories are rejected because full redirect_dir/index semantics are
    /// not implemented.
    fn rename(
        &self,
        src_name: &str,
        dst_dir: &DirNode,
        dst_name: &str,
        options: RenameOptions,
    ) -> VfsResult<()> {
        if let Some(layers) = &self.fs.private {
            return self.rename_private(layers, src_name, dst_dir, dst_name, options, &mut |_| {});
        }
        if options.exchange() || options.whiteout() {
            return Err(VfsError::OperationNotSupported);
        }
        let dst = dst_dir.downcast::<Self>()?;
        let _claim = self
            .fs
            .claim_root([self.root_name(src_name), dst.root_name(dst_name)])?;
        if options.no_replace() {
            axfs_ng_vfs::path::ValidatedName::parse(dst_name)?;
            match dst.lookup_merged(dst_name) {
                Ok(_) => return Err(VfsError::AlreadyExists),
                Err(VfsError::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        let src = match self.lookup_visible_upper_child(src_name)? {
            Some(upper) => upper,
            None => {
                let lower =
                    lookup_lower(&self.lower_dirs(), src_name)?.ok_or(VfsError::NotFound)?;
                if lower.is_dir() {
                    return Err(VfsError::CrossesDevices);
                }
                if let Some(state) = self
                    .root_name(src_name)
                    .and_then(|name| self.fs.active_backing(name))
                    && state.matches_lower(&lower)
                {
                    state.promote_claimed(&self.fs, Box::new(Location::rename_with_report))?
                } else {
                    ensure_upper_from_lower(
                        &self.fs,
                        &self.materialize_upper_dir()?,
                        &lower,
                        src_name,
                    )?
                }
            }
        };
        dst.remove_existing_whiteout(dst_name)?;
        let upper = self.materialize_upper_dir()?;
        let dst_upper = dst.materialize_upper_dir()?;
        if self.root_name(src_name).is_some() || dst.root_name(dst_name).is_some() {
            let report = upper.rename_with_report(src_name, &dst_upper, dst_name, options)?;
            if report.commit == Some(RenameCommit::Unchanged) {
                return report.status;
            }
            // Retire only after the move, including a reported move with a
            // completion error. This describes native slots, not a merged
            // rename: the source whiteout has yet to be created.
            if matches!(report.commit, Some(RenameCommit::Moved { .. })) || report.status.is_ok() {
                self.retire_root(src_name);
                dst.retire_root(dst_name);
            }
            report.status?;
        } else {
            upper.rename_with_options(src_name, &dst_upper, dst_name, options)?;
        }
        if lookup_lower(&self.lower_dirs(), src_name)?.is_some() {
            create_whiteout(&self.materialize_upper_dir()?, src_name)?;
        }
        if src.is_dir()
            && let Some(moved) = dst.lookup_visible_upper_child(dst_name)?
        {
            mark_opaque(&moved)?;
        }
        Ok(())
    }

    fn rename_with_publication(
        &self,
        src_name: &str,
        dst_dir: &DirNode,
        dst_name: &str,
        options: RenameOptions,
        publish: &mut dyn FnMut(RenameCommit),
    ) -> VfsResult<Option<RenameCommit>> {
        if let Some(layers) = &self.fs.private {
            return self
                .rename_private(layers, src_name, dst_dir, dst_name, options, publish)
                .map(|()| None);
        }
        self.rename(src_name, dst_dir, dst_name, options)
            .map(|()| None)
    }
}

/// Native objects retained by a merged entry, separate from its position.
enum OverlayBacking {
    Lower {
        selected: Location,
    },
    Upper {
        selected: Location,
    },
    Directory {
        upper: Option<Location>,
        lowers: Arc<[Location]>,
    },
}

impl OverlayBacking {
    fn current(&self) -> Option<Location> {
        match self {
            Self::Lower { selected } | Self::Upper { selected } => Some(selected.clone()),
            Self::Directory { upper, lowers } => upper.as_ref().or_else(|| lowers.first()).cloned(),
        }
    }

    fn upper(&self) -> Option<Location> {
        match self {
            Self::Lower { .. } => None,
            Self::Upper { selected } => Some(selected.clone()),
            Self::Directory { upper, .. } => upper.clone(),
        }
    }

    fn install_upper(&mut self, selected: Location) {
        match self {
            Self::Directory { upper, .. } => *upper = Some(selected),
            _ => *self = Self::Upper { selected },
        }
    }
}

struct OverlayFile {
    fs: Arc<OverlayFs>,
    this: WeakDirEntry,
    inode: u64,
    selection: Option<Arc<native_names::Selection>>,
    immutable_target: bool,
    // Used only by the existing native-name admission protocol.
    ordered_upper: bool,
    backing: Mutex<OverlayBacking>,
    shared: Option<Arc<BackingState>>,
}

impl OverlayFile {
    fn current(&self) -> Location {
        match &self.shared {
            Some(state) => state.current(),
            None => self
                .backing
                .lock()
                .current()
                .expect("leaf has a selected backing"),
        }
    }

    /// Ensure this file has a writable upper backing file.
    fn ensure_upper(&self) -> VfsResult<Location> {
        self.ensure_upper_with_publish(Location::rename_with_report)
    }

    fn ensure_upper_with_publish(
        &self,
        publish: impl FnOnce(
            &Location,
            &str,
            &Location,
            &str,
            RenameOptions,
        ) -> VfsResult<RenameReport<Location>>,
    ) -> VfsResult<Location> {
        if let Some(state) = &self.shared {
            return state.promote(&self.fs, Box::new(publish));
        }
        let lower = {
            let backing = self.backing.lock();
            if let Some(upper) = backing.upper() {
                return Ok(upper);
            }
            backing.current().expect("leaf has a selected backing")
        };
        let entry = self.this.upgrade().ok_or(VfsError::BadState)?;
        let DentryPosition::Linked { parent, name } = entry.position() else {
            return Err(VfsError::OperationNotSupported);
        };
        let parent = parent.downcast::<OverlayDir>()?;

        // A held lower object is not permission to modify a replacement at
        // its former name. Until the namespace writer can make these checks
        // atomic, never adopt an existing upper at that slot.
        if !parent.selects_lower(&name, &lower)? {
            return Err(VfsError::OperationNotSupported);
        }
        let upper_dir = parent.materialize_upper_dir()?;
        if !parent.selects_lower(&name, &lower)? {
            return Err(VfsError::OperationNotSupported);
        }
        copy_entry_with_publish(
            &self.fs,
            &lower,
            &upper_dir,
            &name,
            Some(&self.backing),
            publish,
        )
    }
}

impl NodeOps for OverlayFile {
    fn inode(&self) -> u64 {
        if self.fs.private.is_some()
            && let Some(state) = &self.shared
        {
            return state.inode();
        }
        self.inode
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        let mut metadata = self.current().metadata()?;
        metadata.inode = self.inode();
        Ok(metadata)
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        self.ensure_upper()?.update_metadata(update)
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        self.fs.as_ref()
    }

    fn sync(&self, data_only: bool) -> VfsResult<()> {
        self.current().sync(data_only)
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn flags(&self) -> NodeFlags {
        (self.current().flags() & !NodeFlags::ALWAYS_CACHE) | NodeFlags::NON_CACHEABLE
    }
    fn xattr_ops(&self) -> Option<&dyn XattrOps> {
        Some(self)
    }
}

impl XattrOps for OverlayFile {
    fn get_xattr(&self, name: &[u8]) -> VfsResult<Vec<u8>> {
        self.current().get_xattr(name)
    }

    fn list_xattrs(&self) -> VfsResult<Vec<Vec<u8>>> {
        self.current().list_xattrs()
    }

    fn set_xattr(&self, name: &[u8], value: &[u8], mode: XattrSetMode) -> VfsResult<()> {
        self.ensure_upper()?.set_xattr(name, value, mode)
    }

    fn remove_xattr(&self, name: &[u8]) -> VfsResult<()> {
        self.current().get_xattr(name)?;
        self.ensure_upper()?.remove_xattr(name)
    }
}

impl axfs_ng_vfs::SymlinkOps for OverlayFile {
    fn read_link(&self) -> VfsResult<String> {
        self.current().read_link()
    }

    fn has_immutable_target(&self) -> bool {
        self.immutable_target
    }
}

impl RegularFileOps for OverlayFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        open_read(self.current())?.read_at(buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        open_write(self.ensure_upper()?)?.write_at(buf, offset)
    }

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        let upper = self.ensure_upper()?;
        let len = upper.len()?;
        open_write(upper)?
            .write_at(buf, len)
            .map(|written| (written, len + written as u64))
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        open_write(self.ensure_upper()?)?.backend()?.set_len(len)
    }

    fn operate_range(&self, offset: u64, len: u64, operation: FileRangeOperation) -> VfsResult<()> {
        open_write(self.ensure_upper()?)?
            .backend()?
            .operate_range(offset, len, operation)
    }

    fn map_extents(
        &self,
        offset: u64,
        len: u64,
        target: axfs_ng_vfs::FileExtentTarget,
        extent_limit: usize,
    ) -> VfsResult<axfs_ng_vfs::FileExtentMap> {
        self.current()
            .entry()
            .as_file()?
            .map_extents(offset, len, target, extent_limit)
    }
}

#[cfg(all(test, feature = "host-test"))]
pub(crate) use tests::assert_copy_up_after_publish_failure;
#[cfg(all(test, feature = "host-test"))]
mod tests;
