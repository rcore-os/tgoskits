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
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    any::Any,
    sync::atomic::{AtomicU64, Ordering},
};

use ax_fs_ng::file::{File, OpenOptions};
use ax_sync::{Mutex, RawSpinLock};
use axfs_ng_vfs::{
    CreateAttr, CreateSpec, DeviceId, DirEntry, DirEntrySink, DirMutOps, DirNode, DirNodeOps,
    DirectoryCursor, FileNode, FileRangeOperation, Filesystem, FilesystemMountLease, FilesystemOps,
    InodeLock, InodeMetadataGuard, Location, Metadata, MetadataUpdate, MountConfigContext,
    MountParameter, MountRequest, NodeFlags, NodeOps, NodePermission, NodeType, Reference,
    RegularFileOps, RenameOptions, StatFs, VfsDomain, VfsError, VfsResult, WeakDirEntry, XattrOps,
    XattrSetMode, tree::dummy_stat_fs,
};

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
        filesystem.set_readonly(readonly);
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
    if options.lower_dirs.is_empty() {
        return Err(VfsError::InvalidInput);
    }
    match (&options.upper_dir, &options.work_dir) {
        (None, None) => {}
        (Some(upper), Some(work))
            if Arc::ptr_eq(upper.mountpoint(), work.mountpoint())
                && !upper.is_descendant_of(work)
                && !work.is_descendant_of(upper) => {}
        _ => return Err(VfsError::InvalidInput),
    }
    let fs = Arc::new(OverlayFs {
        lower_dirs: options.lower_dirs,
        upper_dir: options.upper_dir,
        work_dir: options.work_dir,
        root: RawSpinLock::new(None),
        copy_up: Mutex::new(()),
        inode_locks: Mutex::new(BTreeMap::new()),
    });
    let root = OverlayDir::entry(
        fs.clone(),
        fs.upper_dir.clone(),
        fs.lower_dirs.clone(),
        Vec::new(),
        None,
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
    let backing = overlay.upper.as_ref().or(overlay.lower.as_ref())?;
    Some(backing.entry().clone())
}

struct OverlayFs {
    lower_dirs: Vec<Location>,
    upper_dir: Option<Location>,
    work_dir: Option<Location>,
    // root_dir() may be called from VFS mount paths with preemption disabled.
    root: RawSpinLock<Option<WeakDirEntry>>,
    copy_up: Mutex<()>,
    // Path-keyed sleeping inode locks shared across independent lookups and
    // copy-up transitions. Uses a sleeping mutex so pruning dead entries on
    // cache miss never runs under a spinlock.
    inode_locks: Mutex<BTreeMap<Vec<String>, Weak<Mutex<()>>>>,
}

impl OverlayFs {
    fn shared_lock_for_path(&self, path: &[String]) -> InodeLock {
        const PRUNE_THRESHOLD: usize = 64;

        let mut locks = self.inode_locks.lock();
        if let Some(existing) = locks.get(path).and_then(Weak::upgrade) {
            return InodeLock::new(existing);
        }
        if locks.len() >= PRUNE_THRESHOLD {
            locks.retain(|_, weak| weak.strong_count() > 0);
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(path.to_vec(), Arc::downgrade(&lock));
        InodeLock::new(lock)
    }
}

impl FilesystemOps for OverlayFs {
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

/// Clears `S_ISUID` and executable `S_ISGID` on the upper regular file while
/// holding the upper inode's lock.
fn clear_upper_privs_locked(location: &Location, guard: &InodeMetadataGuard<'_>) -> VfsResult<()> {
    if location.entry().clear_privs_override()? || location.node_type() != NodeType::RegularFile {
        return Ok(());
    }
    let meta = location.metadata()?;
    let mut updated = meta.mode;
    updated.remove(NodePermission::SET_UID);
    if updated.contains(NodePermission::GROUP_EXEC) {
        updated.remove(NodePermission::SET_GID);
    }
    if updated.bits() != meta.mode.bits() {
        location.update_metadata_locked(
            guard,
            MetadataUpdate {
                mode: Some(updated),
                ..Default::default()
            },
        )?;
    }
    Ok(())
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

/// Copy a lower entry into an upper directory.
fn copy_entry(
    fs: &OverlayFs,
    src: &Location,
    dst_dir: &Location,
    name: &str,
) -> VfsResult<Location> {
    let _copy_up = fs.copy_up.lock();
    if let Some(upper) = lookup_visible_upper(dst_dir, name)? {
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
    static NEXT_WORK_NAME: AtomicU64 = AtomicU64::new(1);
    let (temporary_name, temporary) = loop {
        let index = NEXT_WORK_NAME.fetch_add(1, Ordering::Relaxed);
        let name = format!(".overlay-copy-{index:016x}");
        match work.create(&name, spec, CreateAttr::new(meta.mode, meta.uid, meta.gid)) {
            Ok(entry) => break (name, entry),
            Err(VfsError::AlreadyExists) => continue,
            Err(error) => return Err(error),
        }
    };
    let initialized = (|| {
        if meta.node_type == NodeType::RegularFile {
            copy_file_contents(src, &temporary)?;
        }
        copy_xattrs(src, &temporary)?;
        copy_metadata(src, &temporary)?;
        work.rename_with_options(&temporary_name, dst_dir, name, RenameOptions::NO_REPLACE)
    })();
    if let Err(error) = initialized {
        if let Err(cleanup) = work.unlink(&temporary_name, meta.node_type == NodeType::Directory) {
            log::warn!("cannot remove incomplete overlay copy-up of {name}: {cleanup:?}");
        }
        return Err(error);
    }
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
    /// Materialized upper directory for this overlay path, if it exists.
    upper_dir: Mutex<Option<Location>>,
    /// Lower directories that still participate in this overlay directory.
    lower_dirs: Vec<Location>,
    /// Path from overlay root to this directory, used for deferred copy-up.
    path: Vec<String>,
    this: Option<WeakDirEntry>,
}

impl OverlayDir {
    /// Build an overlay directory entry with the corresponding upper/lower set.
    fn entry(
        fs: Arc<OverlayFs>,
        upper_dir: Option<Location>,
        lower_dirs: Vec<Location>,
        path: Vec<String>,
        parent: Option<DirEntry>,
    ) -> DirEntry {
        DirEntry::new_dir(
            |this| {
                DirNode::new(Arc::new(Self {
                    fs,
                    upper_dir: Mutex::new(upper_dir),
                    lower_dirs,
                    path,
                    this: Some(this),
                }))
            },
            parent.map_or_else(Reference::root, |p| Reference::new(Some(p), String::new())),
        )
    }

    fn child_reference(&self, name: &str) -> Reference {
        Reference::new(
            self.this.as_ref().and_then(WeakDirEntry::upgrade),
            name.to_string(),
        )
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
        Self::lower_dirs_for_child_in(&self.lower_dirs, name)
    }

    fn child_path(&self, name: &str) -> Vec<String> {
        let mut path = self.path.clone();
        path.push(name.to_string());
        path
    }

    fn existing_upper_dir(&self) -> Option<Location> {
        self.upper_dir.lock().clone()
    }

    /// Ensure this overlay directory has a real upper directory.
    ///
    /// Lower-only lookups should not create upper state. This is called only by
    /// operations that must write into upper or need an upper parent for a
    /// copied-up child.
    fn materialize_upper_dir(&self) -> VfsResult<Location> {
        if let Some(upper_dir) = self.existing_upper_dir() {
            return Ok(upper_dir);
        }

        let mut upper_dir = self
            .fs
            .upper_dir
            .clone()
            .ok_or(VfsError::ReadOnlyFilesystem)?;
        let mut lower_dirs = self.fs.lower_dirs.clone();
        for name in &self.path {
            if let Some(existing) = lookup_visible_upper(&upper_dir, name)? {
                existing.check_is_dir()?;
                upper_dir = existing;
            } else {
                let lower = lookup_lower(&lower_dirs, name)?.ok_or(VfsError::NotFound)?;
                lower.check_is_dir()?;
                upper_dir = copy_entry(&self.fs, &lower, &upper_dir, name)?;
            }
            lower_dirs = Self::lower_dirs_for_child_in(&lower_dirs, name);
        }

        *self.upper_dir.lock() = Some(upper_dir.clone());
        Ok(upper_dir)
    }

    fn current_dir(&self) -> VfsResult<Location> {
        self.existing_upper_dir()
            .or_else(|| self.lower_dirs.first().cloned())
            .ok_or(VfsError::NotFound)
    }

    fn lookup_visible_upper_child(&self, name: &str) -> VfsResult<Option<Location>> {
        match self.existing_upper_dir() {
            Some(upper_dir) => lookup_visible_upper(&upper_dir, name),
            None => Ok(None),
        }
    }

    fn lookup_upper_child(&self, name: &str) -> VfsResult<UpperLookup> {
        match self.existing_upper_dir() {
            Some(upper_dir) => lookup_upper(&upper_dir, name),
            None => Ok(UpperLookup::Missing),
        }
    }

    fn lookup_any_upper_child(&self, name: &str) -> VfsResult<Option<Location>> {
        match self.existing_upper_dir() {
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
        upper: Option<Location>,
        lower: Option<Location>,
    ) -> VfsResult<DirEntry> {
        let source = upper
            .as_ref()
            .or(lower.as_ref())
            .ok_or(VfsError::NotFound)?;
        let node_type = source.node_type();
        let reference = self.child_reference(name);
        if node_type == NodeType::Directory {
            if let Some(upper) = &upper {
                upper.check_is_dir()?;
            }
            let lower_dirs = self.lower_dirs_for_child(name);
            let path = self.child_path(name);
            let fs = self.fs.clone();
            Ok(DirEntry::new_dir(
                |this| {
                    DirNode::new(Arc::new(Self {
                        fs,
                        upper_dir: Mutex::new(upper),
                        lower_dirs,
                        path,
                        this: Some(this),
                    }))
                },
                reference,
            ))
        } else {
            let node = Arc::new(OverlayFile {
                fs: self.fs.clone(),
                upper_dir: Mutex::new(self.existing_upper_dir()),
                parent_path: self.path.clone(),
                name: name.to_string(),
                upper,
                lower,
            });
            Ok(match node_type {
                NodeType::Symlink => DirEntry::new_symlink(node, reference),
                NodeType::RegularFile => DirEntry::new_file(FileNode::new(node), reference),
                special => DirEntry::new_special(node, special.try_into()?, reference),
            })
        }
    }

    fn ensure_no_visible_entry(&self, name: &str) -> VfsResult<()> {
        match self.lookup_upper_child(name)? {
            UpperLookup::Present(_) => Err(VfsError::AlreadyExists),
            UpperLookup::Whiteout => Ok(()),
            UpperLookup::Missing => {
                if lookup_lower(&self.lower_dirs, name)?.is_some() {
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
            && let Some(upper_dir) = self.existing_upper_dir()
        {
            upper_dir.unlink(name, upper.is_dir())?;
        }
        Ok(())
    }
}

impl NodeOps for OverlayDir {
    fn inode(&self) -> u64 {
        self.current_dir().map_or(0, |loc| loc.inode())
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        self.current_dir()?.metadata()
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        self.materialize_upper_dir()?.update_metadata(update)
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        self.fs.as_ref()
    }

    fn sync(&self, data_only: bool) -> VfsResult<()> {
        if let Some(upper_dir) = self.existing_upper_dir() {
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

    fn shared_inode_lock(&self) -> Option<InodeLock> {
        Some(self.fs.shared_lock_for_path(&self.path))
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
        let mut entries = BTreeMap::new();
        let is_opaque = match self.existing_upper_dir() {
            Some(upper_dir) => is_opaque(&upper_dir)?,
            None => false,
        };
        if !is_opaque {
            for lower in self.lower_dirs.iter().rev() {
                read_names(lower, &mut entries)?;
            }
        }
        if let Some(upper_dir) = self.existing_upper_dir() {
            read_names(&upper_dir, &mut entries)?;
        }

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
        match self.lookup_upper_child(name)? {
            UpperLookup::Present(upper) => self.build_entry(name, Some(upper), None),
            UpperLookup::Whiteout => Err(VfsError::NotFound),
            UpperLookup::Missing => {
                if let Some(upper_dir) = self.existing_upper_dir()
                    && is_opaque(&upper_dir)?
                {
                    return Err(VfsError::NotFound);
                }
                let lower = lookup_lower(&self.lower_dirs, name)?.ok_or(VfsError::NotFound)?;
                self.build_entry(name, None, Some(lower))
            }
        }
    }

    fn is_cacheable(&self) -> bool {
        false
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
        self.ensure_no_visible_entry(name)?;
        self.remove_existing_whiteout(name)?;
        let upper = self.materialize_upper_dir()?.create(name, spec, attr)?;
        self.build_entry(name, Some(upper), None)
    }

    /// Create a hard link by first ensuring the source lives in upper.
    fn link(&self, name: &str, node: &DirEntry) -> VfsResult<DirEntry> {
        self.ensure_no_visible_entry(name)?;
        self.remove_existing_whiteout(name)?;

        let target = node.downcast::<OverlayFile>()?.ensure_upper()?;
        let linked = self.materialize_upper_dir()?.link(name, &target)?;
        self.build_entry(name, Some(linked), None)
    }

    /// Unlink a visible upper entry and create a whiteout when a lower entry
    /// with the same name exists.
    fn unlink(&self, name: &str, _is_dir: bool) -> VfsResult<()> {
        if let Some(upper) = self.lookup_visible_upper_child(name)?
            && let Some(upper_dir) = self.existing_upper_dir()
        {
            upper_dir.unlink(name, upper.is_dir())?;
        }
        if lookup_lower(&self.lower_dirs, name)?.is_some() {
            create_whiteout(&self.materialize_upper_dir()?, name)?;
            return Ok(());
        }
        Ok(())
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
        if options.exchange() || options.whiteout() {
            return Err(VfsError::OperationNotSupported);
        }
        let dst = dst_dir.downcast::<Self>()?;
        if options.no_replace() {
            match dst.lookup(axfs_ng_vfs::path::ValidatedName::parse(dst_name)?) {
                Ok(_) => return Err(VfsError::AlreadyExists),
                Err(VfsError::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        let src = match self.lookup_visible_upper_child(src_name)? {
            Some(upper) => upper,
            None => {
                let lower = lookup_lower(&self.lower_dirs, src_name)?.ok_or(VfsError::NotFound)?;
                if lower.is_dir() {
                    return Err(VfsError::CrossesDevices);
                }
                ensure_upper_from_lower(&self.fs, &self.materialize_upper_dir()?, &lower, src_name)?
            }
        };
        dst.remove_existing_whiteout(dst_name)?;
        self.materialize_upper_dir()?.rename_with_options(
            src_name,
            &dst.materialize_upper_dir()?,
            dst_name,
            options,
        )?;
        if lookup_lower(&self.lower_dirs, src_name)?.is_some() {
            create_whiteout(&self.materialize_upper_dir()?, src_name)?;
        }
        if src.is_dir()
            && let Some(moved) = dst.lookup_visible_upper_child(dst_name)?
        {
            mark_opaque(&moved)?;
        }
        Ok(())
    }
}

struct OverlayFile {
    fs: Arc<OverlayFs>,
    /// Materialized upper parent directory, if one exists.
    upper_dir: Mutex<Option<Location>>,
    /// Parent path from overlay root, used to materialize the upper parent.
    parent_path: Vec<String>,
    name: String,
    /// Upper file captured when the entry was built.
    upper: Option<Location>,
    /// Lower file captured when the entry was built.
    lower: Option<Location>,
}

impl OverlayFile {
    fn existing_upper_dir(&self) -> Option<Location> {
        self.upper_dir.lock().clone()
    }

    /// Look up an already-materialized upper parent directory without
    /// triggering copy-up.
    fn lookup_existing_upper_dir(&self) -> Option<Location> {
        if let Some(upper_dir) = self.existing_upper_dir() {
            return Some(upper_dir);
        }
        let mut upper_dir = self.fs.upper_dir.clone()?;
        for name in &self.parent_path {
            let existing = lookup_visible_upper(&upper_dir, name).ok().flatten()?;
            if !existing.is_dir() {
                return None;
            }
            upper_dir = existing;
        }
        *self.upper_dir.lock() = Some(upper_dir.clone());
        Some(upper_dir)
    }

    /// Ensure the parent directory for this file exists in upper.
    fn materialize_upper_dir(&self) -> VfsResult<Location> {
        if let Some(upper_dir) = self.existing_upper_dir() {
            return Ok(upper_dir);
        }

        let mut upper_dir = self
            .fs
            .upper_dir
            .clone()
            .ok_or(VfsError::ReadOnlyFilesystem)?;
        let mut lower_dirs = self.fs.lower_dirs.clone();
        for name in &self.parent_path {
            if let Some(existing) = lookup_visible_upper(&upper_dir, name)? {
                existing.check_is_dir()?;
                upper_dir = existing;
            } else {
                let lower = lookup_lower(&lower_dirs, name)?.ok_or(VfsError::NotFound)?;
                lower.check_is_dir()?;
                upper_dir = copy_entry(&self.fs, &lower, &upper_dir, name)?;
            }
            lower_dirs = OverlayDir::lower_dirs_for_child_in(&lower_dirs, name);
        }

        *self.upper_dir.lock() = Some(upper_dir.clone());
        Ok(upper_dir)
    }

    /// Return the currently visible backing file.
    fn current(&self) -> VfsResult<Location> {
        if let Some(upper_dir) = self.existing_upper_dir()
            && let Some(upper) = lookup_visible_upper(&upper_dir, &self.name)?
        {
            return Ok(upper);
        }
        self.lower.clone().ok_or(VfsError::NotFound)
    }

    /// Ensure this file has a writable upper backing file.
    fn ensure_upper(&self) -> VfsResult<Location> {
        if let Some(upper_dir) = self.existing_upper_dir()
            && let Some(upper) = lookup_visible_upper(&upper_dir, &self.name)?
        {
            return Ok(upper);
        }
        let lower = self.lower.as_ref().ok_or(VfsError::NotFound)?;
        ensure_upper_from_lower(&self.fs, &self.materialize_upper_dir()?, lower, &self.name)
    }
}

impl NodeOps for OverlayFile {
    fn inode(&self) -> u64 {
        self.upper
            .as_ref()
            .or(self.lower.as_ref())
            .map_or(0, Location::inode)
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        self.current()?.metadata()
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        self.ensure_upper()?.update_metadata(update)
    }

    fn touch_atime(&self, atime: core::time::Duration) -> VfsResult<()> {
        if let Some(upper_dir) = self.existing_upper_dir()
            && let Some(upper) = lookup_visible_upper(&upper_dir, &self.name)?
        {
            return upper.touch_atime(atime);
        }
        Ok(())
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        self.fs.as_ref()
    }

    fn sync(&self, data_only: bool) -> VfsResult<()> {
        self.current()?.sync(data_only)
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn flags(&self) -> NodeFlags {
        self.current().map_or(NodeFlags::NON_CACHEABLE, |loc| {
            (loc.flags() & !NodeFlags::ALWAYS_CACHE) | NodeFlags::NON_CACHEABLE
        })
    }
    fn xattr_ops(&self) -> Option<&dyn XattrOps> {
        Some(self)
    }

    /// Every mutating entry point (`write_at`, `append`, `set_len`,
    /// `operate_range`, and `O_TRUNC` via `set_len`) routes through the upper
    /// inode's lock (`open_write(self.ensure_upper()?)`), clearing set-id bits
    /// atomically under the upper inode's lock. Skipping the outer RMW avoids
    /// racing with concurrent metadata updates on the upper inode.
    fn clear_privs_override(&self) -> VfsResult<bool> {
        Ok(true)
    }

    fn shared_inode_lock(&self) -> Option<InodeLock> {
        let mut path = Vec::with_capacity(self.parent_path.len() + 1);
        path.extend(self.parent_path.iter().cloned());
        path.push(self.name.clone());
        Some(self.fs.shared_lock_for_path(&path))
    }

    fn cache_backing_location(&self) -> Option<Location> {
        let upper_dir = self.lookup_existing_upper_dir()?;
        lookup_visible_upper(&upper_dir, &self.name).ok().flatten()
    }
}

impl XattrOps for OverlayFile {
    fn get_xattr(&self, name: &[u8]) -> VfsResult<Vec<u8>> {
        self.current()?.get_xattr(name)
    }

    fn list_xattrs(&self) -> VfsResult<Vec<Vec<u8>>> {
        self.current()?.list_xattrs()
    }

    fn set_xattr(&self, name: &[u8], value: &[u8], mode: XattrSetMode) -> VfsResult<()> {
        self.ensure_upper()?.set_xattr(name, value, mode)
    }

    fn remove_xattr(&self, name: &[u8]) -> VfsResult<()> {
        self.current()?.get_xattr(name)?;
        self.ensure_upper()?.remove_xattr(name)
    }
}

impl axfs_ng_vfs::SymlinkOps for OverlayFile {
    fn read_link(&self) -> VfsResult<String> {
        self.current()?.read_link()
    }
}

impl RegularFileOps for OverlayFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        self.read_without_atime(buf, offset)
    }

    fn read_without_atime(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        open_read(self.current()?)?.backend()?.read_at(buf, offset)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        open_write(self.ensure_upper()?)?.write_at(buf, offset)
    }

    fn write_at_preserving_privs(&self, buf: &[u8], offset: u64) -> VfsResult<usize> {
        open_write(self.ensure_upper()?)?.write_at_preserving_privs(buf, offset)
    }

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        let upper = self.ensure_upper()?;
        let file = open_write(upper.clone())?;
        let backend = file.backend()?;
        if buf.is_empty() {
            return backend.append(buf);
        }
        upper.with_inode_lock(|guard| {
            clear_upper_privs_locked(&upper, guard)?;
            backend.append(buf)
        })
    }

    fn append_preserving_privs(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        let upper = self.ensure_upper()?;
        let file = open_write(upper.clone())?;
        let backend = file.backend()?;
        if buf.is_empty() {
            return backend.append_preserving_privs(buf);
        }
        upper.with_inode_lock(|_guard| backend.append_preserving_privs(buf))
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        open_write(self.ensure_upper()?)?.set_len(len)
    }

    fn set_len_preserving_privs(&self, len: u64) -> VfsResult<()> {
        open_write(self.ensure_upper()?)?.set_len_preserving_privs(len)
    }

    fn operate_range(&self, offset: u64, len: u64, operation: FileRangeOperation) -> VfsResult<()> {
        open_write(self.ensure_upper()?)?.operate_range(offset, len, operation)
    }

    fn operate_range_preserving_privs(
        &self,
        offset: u64,
        len: u64,
        operation: FileRangeOperation,
    ) -> VfsResult<()> {
        open_write(self.ensure_upper()?)?.operate_range_preserving_privs(offset, len, operation)
    }

    fn map_extents(
        &self,
        offset: u64,
        len: u64,
        target: axfs_ng_vfs::FileExtentTarget,
        extent_limit: usize,
    ) -> VfsResult<axfs_ng_vfs::FileExtentMap> {
        self.current()?
            .entry()
            .as_file()?
            .map_extents(offset, len, target, extent_limit)
    }
}

#[cfg(all(test, feature = "memory", feature = "host-test"))]
mod tests {
    use core::time::Duration;
    use std::sync::mpsc;

    use ax_fs_ng::os::memory::test_support::with_test_page_provider;
    use axfs_ng_vfs::Mountpoint;

    use super::*;

    fn build_overlay_root() -> Location {
        let lower_fs = crate::memory::ramfs();
        let lower_root = Mountpoint::new_root(&lower_fs).root_location();
        let lower_file = lower_root
            .create(
                "target",
                CreateSpec::Regular,
                CreateAttr::new(NodePermission::from_bits_truncate(0o6755), 0, 0),
            )
            .unwrap();
        let initial = alloc::vec![b'x'; 4096];
        lower_file
            .entry()
            .as_file()
            .unwrap()
            .write_at(&initial, 0)
            .unwrap();
        lower_file
            .update_metadata(MetadataUpdate {
                mode: Some(NodePermission::from_bits_truncate(0o6755)),
                ..Default::default()
            })
            .unwrap();

        let upper_fs = crate::memory::tmpfs();
        let upper_mount = Mountpoint::new_root(&upper_fs).root_location();
        let upper_dir = upper_mount
            .create(
                "upper",
                CreateSpec::Directory,
                CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0),
            )
            .unwrap();
        let work_dir = upper_mount
            .create(
                "work",
                CreateSpec::Directory,
                CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0),
            )
            .unwrap();

        let overlay_fs = new_overlayfs(
            ax_fs_ng::filesystem_domain(),
            OverlayOptions {
                lower_dirs: alloc::vec![lower_root],
                upper_dir: Some(upper_dir),
                work_dir: Some(work_dir),
            },
        )
        .unwrap();
        Mountpoint::new_root(&overlay_fs).root_location()
    }

    #[test]
    fn overlay_set_len_operate_range_and_o_trunc_clear_setid() {
        with_test_page_provider(true, |_| {
            let root = build_overlay_root();
            let loc = root.lookup_no_follow("target").unwrap();
            let setid = NodePermission::from_bits_truncate(0o6755);
            let cleared = 0o0755;

            assert_eq!(loc.metadata().unwrap().mode.bits(), setid.bits());

            // set_len must route through upper File::set_len and clear set-id.
            open_write(loc.clone()).unwrap().set_len(2048).unwrap();
            assert_eq!(loc.metadata().unwrap().mode.bits(), cleared);

            // Re-arm and verify operate_range(PunchHole) clears set-id.
            loc.update_metadata(MetadataUpdate {
                mode: Some(setid),
                ..Default::default()
            })
            .unwrap();
            open_write(loc.clone())
                .unwrap()
                .operate_range(0, 512, FileRangeOperation::PunchHole)
                .unwrap();
            assert_eq!(loc.metadata().unwrap().mode.bits(), cleared);

            // Re-arm and verify O_TRUNC clears set-id.
            loc.update_metadata(MetadataUpdate {
                mode: Some(setid),
                ..Default::default()
            })
            .unwrap();
            OpenOptions::new()
                .write(true)
                .truncate(true)
                .open_loc(loc.clone())
                .unwrap();
            assert_eq!(loc.metadata().unwrap().mode.bits(), cleared);
        });
    }

    #[test]
    fn overlay_concurrent_mutations_and_independent_lookup_metadata_updates_do_not_deadlock() {
        with_test_page_provider(true, |_| {
            let root = build_overlay_root();
            let loc_mut = root.lookup_no_follow("target").unwrap();
            let loc_meta = root.lookup_no_follow("target").unwrap();

            let (done_tx, done_rx) = mpsc::channel();
            let tx1 = done_tx.clone();
            let writer = std::thread::spawn(move || {
                for i in 0..32u64 {
                    let file = open_write(loc_mut.clone()).unwrap();
                    file.write_at(&b"overlay-data"[..], 0).unwrap();
                    file.set_len(128 + i).unwrap();
                    file.operate_range(0, 64, FileRangeOperation::PunchHole)
                        .unwrap();
                    OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .open_loc(loc_mut.clone())
                        .unwrap();
                }
                tx1.send("writer").unwrap();
            });
            let metadata_updater = std::thread::spawn(move || {
                for _ in 0..64 {
                    loc_meta
                        .update_metadata(MetadataUpdate {
                            mode: Some(NodePermission::from_bits_truncate(0o6755)),
                            ..Default::default()
                        })
                        .unwrap();
                }
                done_tx.send("metadata").unwrap();
            });

            let first = done_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("overlay concurrent mutation/update_metadata deadlocked");
            let second = done_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("overlay concurrent mutation/update_metadata deadlocked");
            assert_ne!(first, second);
            writer.join().unwrap();
            metadata_updater.join().unwrap();
        });
    }

    #[test]
    fn overlay_concurrent_o_append_is_atomic_across_independent_opens() {
        use std::sync::Barrier;

        with_test_page_provider(true, |_| {
            const THREADS: usize = 4;
            const RECORDS_PER_THREAD: usize = 32;
            const RECORD_LEN: usize = 64;

            let root = build_overlay_root();
            let initial_len = root.lookup_no_follow("target").unwrap().len().unwrap() as usize;
            assert_eq!(initial_len, 4096);

            let run_wave =
                |wave: u8, expected_start_len: usize| -> Vec<([u8; RECORD_LEN], usize)> {
                    let barrier = Arc::new(Barrier::new(THREADS));
                    let mut handles = Vec::with_capacity(THREADS);
                    for tid in 0..THREADS {
                        let root = root.clone();
                        let barrier = barrier.clone();
                        handles.push(std::thread::spawn(move || {
                            let loc = root.lookup_no_follow("target").unwrap();
                            let file = OpenOptions::new()
                                .write(true)
                                .append(true)
                                .open_loc(loc)
                                .unwrap()
                                .into_file()
                                .unwrap();
                            let mut records = Vec::with_capacity(RECORDS_PER_THREAD);
                            barrier.wait();
                            for seq in 0..RECORDS_PER_THREAD {
                                let mut rec = [0u8; RECORD_LEN];
                                rec[0] = wave;
                                rec[1] = tid as u8;
                                rec[2] = seq as u8;
                                for (idx, byte) in rec[3..].iter_mut().enumerate() {
                                    *byte = ((wave as usize * 31 + tid * 17 + seq * 7 + idx) & 0xff)
                                        as u8;
                                }
                                let written = file.write(&rec[..]).unwrap();
                                assert_eq!(written, RECORD_LEN);
                                let new_pos = file.position().unwrap() as usize;
                                records.push((rec, new_pos));
                            }
                            records
                        }));
                    }

                    let mut all_records = Vec::with_capacity(THREADS * RECORDS_PER_THREAD);
                    for handle in handles {
                        all_records.extend(handle.join().unwrap());
                    }

                    let expected_end_len =
                        expected_start_len + THREADS * RECORDS_PER_THREAD * RECORD_LEN;
                    let mut offsets: Vec<usize> = all_records.iter().map(|(_, pos)| *pos).collect();
                    offsets.sort_unstable();
                    let expected_offsets: Vec<usize> = (1..=(THREADS * RECORDS_PER_THREAD))
                        .map(|idx| expected_start_len + idx * RECORD_LEN)
                        .collect();
                    assert_eq!(
                        offsets, expected_offsets,
                        "concurrent O_APPEND produced colliding or gapped offsets in wave {wave}"
                    );

                    let check_loc = root.lookup_no_follow("target").unwrap();
                    assert_eq!(check_loc.len().unwrap() as usize, expected_end_len);
                    all_records
                };

            // Wave 1: file starts in lower only, exercising concurrent copy-up + O_APPEND.
            let wave1 = run_wave(1, initial_len);
            let target_after_wave1 = root.lookup_no_follow("target").unwrap();
            assert_eq!(target_after_wave1.metadata().unwrap().mode.bits(), 0o0755);

            // Wave 2: file is already materialized in upper across fresh independent opens.
            let wave1_end = initial_len + THREADS * RECORDS_PER_THREAD * RECORD_LEN;
            let wave2 = run_wave(2, wave1_end);

            let total_len = wave1_end + THREADS * RECORDS_PER_THREAD * RECORD_LEN;
            let reader_loc = root.lookup_no_follow("target").unwrap();
            assert_eq!(reader_loc.len().unwrap() as usize, total_len);
            let reader = open_read(reader_loc).unwrap();
            let mut content = alloc::vec![0u8; total_len];
            let mut read_offset = 0;
            while read_offset < total_len {
                let n = reader
                    .read_at(&mut content[read_offset..], read_offset as u64)
                    .unwrap();
                assert!(n > 0);
                read_offset += n;
            }

            assert!(content[..initial_len].iter().all(|&b| b == b'x'));
            for (rec, end_pos) in wave1.into_iter().chain(wave2) {
                let start_pos = end_pos - RECORD_LEN;
                assert_eq!(
                    &content[start_pos..end_pos],
                    &rec[..],
                    "record at offset {start_pos} was overwritten or corrupted"
                );
            }
        });
    }

    #[test]
    fn overlay_stale_lower_handle_touches_upper_atime_after_copy_up() {
        with_test_page_provider(true, |_| {
            let lower_fs = crate::memory::ramfs();
            let lower_root = Mountpoint::new_root(&lower_fs).root_location();
            let lower_file = lower_root
                .create(
                    "target",
                    CreateSpec::Regular,
                    CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0),
                )
                .unwrap();
            lower_file
                .entry()
                .as_file()
                .unwrap()
                .write_at(b"lower-data", 0)
                .unwrap();
            let initial_atime = Duration::from_secs(1_111_000_000);
            lower_file
                .update_metadata(MetadataUpdate {
                    atime: Some(initial_atime),
                    ..Default::default()
                })
                .unwrap();

            let upper_fs = crate::memory::tmpfs();
            let upper_mount = Mountpoint::new_root(&upper_fs).root_location();
            let upper_dir = upper_mount
                .create(
                    "upper",
                    CreateSpec::Directory,
                    CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0),
                )
                .unwrap();
            let work_dir = upper_mount
                .create(
                    "work",
                    CreateSpec::Directory,
                    CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0),
                )
                .unwrap();

            let overlay_fs = new_overlayfs(
                ax_fs_ng::filesystem_domain(),
                OverlayOptions {
                    lower_dirs: alloc::vec![lower_root],
                    upper_dir: Some(upper_dir.clone()),
                    work_dir: Some(work_dir),
                },
            )
            .unwrap();
            let root = Mountpoint::new_root(&overlay_fs).root_location();

            // Open a handle while the file exists only in lower (upper == None).
            let stale_handle = root.lookup_no_follow("target").unwrap();
            assert!(upper_dir.lookup_no_follow("target").is_err());

            // Touching atime before copy-up must neither copy up nor modify lower.
            stale_handle
                .touch_atime(Duration::from_secs(1_222_000_000))
                .unwrap();
            assert!(upper_dir.lookup_no_follow("target").is_err());
            assert_eq!(lower_file.metadata().unwrap().atime, initial_atime);

            // Trigger copy-up through the overlay filesystem.
            let writer_loc = root.lookup_no_follow("target").unwrap();
            open_write(writer_loc)
                .unwrap()
                .write_at(&b"upper-data"[..], 0)
                .unwrap();
            let upper_file = upper_dir.lookup_no_follow("target").unwrap();

            // The original pre-copy-up handle must dynamically locate and update upper's atime.
            let new_atime = Duration::from_secs(1_700_000_000);
            stale_handle.touch_atime(new_atime).unwrap();
            assert_eq!(upper_file.metadata().unwrap().atime, new_atime);
            assert_eq!(stale_handle.metadata().unwrap().atime, new_atime);
            assert_eq!(lower_file.metadata().unwrap().atime, initial_atime);
        });
    }

    #[test]
    fn overlay_independent_lookups_share_inode_lock_and_serialize_metadata_rmw() {
        use core::sync::atomic::{AtomicBool, AtomicUsize};
        use std::sync::Barrier;

        with_test_page_provider(true, |_| {
            let root = build_overlay_root();
            let loc_a = root.lookup_no_follow("target").unwrap();
            let loc_b = root.lookup_no_follow("target").unwrap();

            // Two independent lower-only lookups must share the same InodeLock before copy-up.
            assert!(loc_a.inode_lock().ptr_eq(&loc_b.inode_lock()));

            // Phase 1: serialize concurrent metadata RMW across copy-up without stale mode overwrite.
            let active = Arc::new(AtomicUsize::new(0));
            let holder_entered = Arc::new(AtomicBool::new(false));
            let holder_released = Arc::new(AtomicBool::new(false));

            let loc_a_t1 = loc_a.clone();
            let active_t1 = active.clone();
            let entered_t1 = holder_entered.clone();
            let released_t1 = holder_released.clone();
            let t1 = std::thread::spawn(move || {
                loc_a_t1.with_inode_lock(|guard| {
                    assert_eq!(active_t1.fetch_add(1, Ordering::SeqCst), 0);
                    entered_t1.store(true, Ordering::Release);
                    let meta = loc_a_t1.metadata().unwrap();
                    std::thread::sleep(Duration::from_millis(25));
                    // Simulate fchownat RMW: update owner and clear set-id bits, triggering copy-up.
                    let cleared = NodePermission::from_bits_truncate(meta.mode.bits() & !0o6000);
                    loc_a_t1
                        .update_metadata_locked(
                            guard,
                            MetadataUpdate {
                                owner: Some((1001, 1002)),
                                mode: Some(cleared),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                    released_t1.store(true, Ordering::Release);
                    assert_eq!(active_t1.fetch_sub(1, Ordering::SeqCst), 1);
                });
            });

            let loc_b_t2 = loc_b.clone();
            let active_t2 = active.clone();
            let entered_t2 = holder_entered.clone();
            let released_t2 = holder_released.clone();
            let t2 = std::thread::spawn(move || {
                while !entered_t2.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                loc_b_t2.with_inode_lock(|guard| {
                    // Must wait until t1 finishes copy-up and releases the shared lock.
                    assert!(released_t2.load(Ordering::Acquire));
                    assert_eq!(active_t2.fetch_add(1, Ordering::SeqCst), 0);
                    let meta = loc_b_t2.metadata().unwrap();
                    // Must observe t1's updated owner and cleared set-id bits.
                    assert_eq!((meta.uid, meta.gid), (1001, 1002));
                    assert_eq!(meta.mode.bits(), 0o0755);
                    let with_sticky = NodePermission::from_bits_truncate(meta.mode.bits() | 0o1000);
                    loc_b_t2
                        .update_metadata_locked(
                            guard,
                            MetadataUpdate {
                                mode: Some(with_sticky),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                    assert_eq!(active_t2.fetch_sub(1, Ordering::SeqCst), 1);
                });
            });

            t1.join().unwrap();
            t2.join().unwrap();

            // Fresh post-copy-up lookup (backed by upper) must still share the same lock.
            let loc_c = root.lookup_no_follow("target").unwrap();
            assert!(loc_a.inode_lock().ptr_eq(&loc_c.inode_lock()));
            let after_phase1 = loc_c.metadata().unwrap();
            assert_eq!((after_phase1.uid, after_phase1.gid), (1001, 1002));
            assert_eq!(after_phase1.mode.bits(), 0o1755);

            // Phase 2: repeated concurrent RMW rounds on already-upper independent lookups
            // plus content writes must never lose chmod bits to a stale fchownat RMW (Window B).
            for round in 0..32u32 {
                loc_c
                    .update_metadata(MetadataUpdate {
                        owner: Some((0, 0)),
                        mode: Some(NodePermission::from_bits_truncate(0o0750)),
                        ..Default::default()
                    })
                    .unwrap();

                let barrier = Arc::new(Barrier::new(3));
                let active_round = Arc::new(AtomicUsize::new(0));

                let b1 = barrier.clone();
                let l1 = root.lookup_no_follow("target").unwrap();
                let a1 = active_round.clone();
                let chown_thread = std::thread::spawn(move || {
                    b1.wait();
                    l1.with_inode_lock(|guard| {
                        assert_eq!(a1.fetch_add(1, Ordering::SeqCst), 0);
                        let meta = l1.metadata().unwrap();
                        std::thread::yield_now();
                        l1.update_metadata_locked(
                            guard,
                            MetadataUpdate {
                                owner: Some((2000 + round, 3000 + round)),
                                mode: Some(meta.mode),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                        assert_eq!(a1.fetch_sub(1, Ordering::SeqCst), 1);
                    });
                });

                let b2 = barrier.clone();
                let l2 = root.lookup_no_follow("target").unwrap();
                let a2 = active_round.clone();
                let chmod_thread = std::thread::spawn(move || {
                    b2.wait();
                    l2.with_inode_lock(|guard| {
                        assert_eq!(a2.fetch_add(1, Ordering::SeqCst), 0);
                        let meta = l2.metadata().unwrap();
                        std::thread::yield_now();
                        let updated = NodePermission::from_bits_truncate(meta.mode.bits() | 0o1000);
                        l2.update_metadata_locked(
                            guard,
                            MetadataUpdate {
                                mode: Some(updated),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                        assert_eq!(a2.fetch_sub(1, Ordering::SeqCst), 1);
                    });
                });

                let b3 = barrier.clone();
                let l3 = root.lookup_no_follow("target").unwrap();
                let writer_thread = std::thread::spawn(move || {
                    b3.wait();
                    open_write(l3)
                        .unwrap()
                        .write_at(&b"rmw-test"[..], 0)
                        .unwrap();
                });

                chown_thread.join().unwrap();
                chmod_thread.join().unwrap();
                writer_thread.join().unwrap();

                let final_meta = loc_c.metadata().unwrap();
                assert_eq!(
                    (final_meta.uid, final_meta.gid),
                    (2000 + round, 3000 + round)
                );
                assert_eq!(
                    final_meta.mode.bits() & 0o1000,
                    0o1000,
                    "round {round} lost sticky bit to stale RMW overwrite"
                );
            }
        });
    }

    #[cfg(feature = "ext4")]
    #[test]
    fn overlay_writeback_location_flushes_ext4_upper_dirty_pages() {
        use std::sync::Mutex as StdMutex;

        use ax_block::{BlockDevice, BlockError, BlockResult, block::BlockRegion};
        use ax_fs_ng::file::CachedFile;
        use rsext4::{
            BlockIo, Clock, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, MkfsOptions,
            SectorId, WriteFlags,
            error::{Ext4Error, Ext4Result},
        };

        const DEVICE_BYTES: usize = 64 * 1024 * 1024;
        const SECTOR_BYTES: usize = 512;

        #[derive(Clone)]
        struct MemDisk {
            storage: Arc<StdMutex<Vec<u8>>>,
        }

        impl BlockDevice for MemDisk {
            fn fork_io(&self) -> BlockResult<Box<dyn BlockDevice>> {
                Ok(Box::new(self.clone()))
            }

            fn name(&self) -> &str {
                "overlay-ext4-upper-test"
            }

            fn num_blocks(&self) -> u64 {
                (self.storage.lock().unwrap().len() / SECTOR_BYTES) as u64
            }

            fn block_size(&self) -> usize {
                SECTOR_BYTES
            }

            fn physical_block_size(&self) -> usize {
                SECTOR_BYTES
            }

            fn is_read_only(&self) -> bool {
                false
            }

            fn supports_flush(&self) -> bool {
                true
            }

            fn supports_fua(&self) -> bool {
                false
            }

            fn read_block(&mut self, block_id: u64, buf: &mut [u8]) -> BlockResult {
                let start = usize::try_from(block_id)
                    .map_err(|_| BlockError::InvalidRequest)?
                    .checked_mul(SECTOR_BYTES)
                    .ok_or(BlockError::InvalidRequest)?;
                let end = start
                    .checked_add(buf.len())
                    .ok_or(BlockError::InvalidRequest)?;
                let storage = self.storage.lock().unwrap();
                let src = storage.get(start..end).ok_or(BlockError::InvalidRequest)?;
                buf.copy_from_slice(src);
                Ok(())
            }

            fn write_block(&mut self, block_id: u64, buf: &[u8]) -> BlockResult {
                let start = usize::try_from(block_id)
                    .map_err(|_| BlockError::InvalidRequest)?
                    .checked_mul(SECTOR_BYTES)
                    .ok_or(BlockError::InvalidRequest)?;
                let end = start
                    .checked_add(buf.len())
                    .ok_or(BlockError::InvalidRequest)?;
                let mut storage = self.storage.lock().unwrap();
                let dst = storage
                    .get_mut(start..end)
                    .ok_or(BlockError::InvalidRequest)?;
                dst.copy_from_slice(buf);
                Ok(())
            }

            fn write_block_fua(&mut self, _block_id: u64, _buf: &[u8]) -> BlockResult {
                Err(BlockError::Unsupported)
            }

            fn flush(&mut self) -> BlockResult {
                Ok(())
            }
        }

        impl BlockIo for MemDisk {
            fn write(&mut self, buffer: &[u8], sector: SectorId, count: u32) -> Ext4Result<()> {
                let len = SECTOR_BYTES
                    .checked_mul(count as usize)
                    .ok_or_else(Ext4Error::overflow)?;
                self.write_block(sector.raw(), &buffer[..len])
                    .map_err(|_| Ext4Error::io())
            }

            fn read(&mut self, buffer: &mut [u8], sector: SectorId, count: u32) -> Ext4Result<()> {
                let len = SECTOR_BYTES
                    .checked_mul(count as usize)
                    .ok_or_else(Ext4Error::overflow)?;
                self.read_block(sector.raw(), &mut buffer[..len])
                    .map_err(|_| Ext4Error::io())
            }

            fn write_with_flags(
                &mut self,
                buffer: &[u8],
                sector: SectorId,
                count: u32,
                _flags: WriteFlags,
            ) -> Ext4Result<()> {
                self.write(buffer, sector, count)
            }

            fn geometry(&self) -> DeviceGeometry {
                DeviceGeometry::new(SECTOR_BYTES as u32, self.num_blocks())
                    .with_physical_block_size(SECTOR_BYTES as u32)
            }

            fn capabilities(&self) -> DeviceCapabilities {
                DeviceCapabilities {
                    read_only: false,
                    flush: true,
                    barrier: true,
                    fua: false,
                    ..DeviceCapabilities::default()
                }
            }

            fn flush(&mut self) -> Ext4Result<()> {
                Ok(())
            }

            fn barrier(&mut self) -> Ext4Result<()> {
                Ok(())
            }
        }

        struct FixedClock;

        impl Clock for FixedClock {
            fn now(&self) -> Ext4Result<Ext4Timestamp> {
                Ok(Ext4Timestamp::new(1_700_000_000, 0))
            }
        }

        with_test_page_provider(true, |_| {
            let storage = Arc::new(StdMutex::new(alloc::vec![0u8; DEVICE_BYTES]));
            let blocks = (DEVICE_BYTES / SECTOR_BYTES) as u64;
            rsext4::format(
                MemDisk {
                    storage: Arc::clone(&storage),
                },
                FixedClock,
                MkfsOptions::default(),
            )
            .expect("format ext4 upper image");

            let upper_fs = crate::ext4::mount_test_volume(
                Box::new(MemDisk {
                    storage: Arc::clone(&storage),
                }),
                BlockRegion::from_num_blocks(blocks),
                false,
                None,
            )
            .expect("mount ext4 upper volume");
            let upper_mount = Mountpoint::new_root(&upper_fs).root_location();
            let upper_dir = upper_mount
                .create(
                    "upper",
                    CreateSpec::Directory,
                    CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0),
                )
                .unwrap();
            let work_dir = upper_mount
                .create(
                    "work",
                    CreateSpec::Directory,
                    CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0),
                )
                .unwrap();

            let lower_fs = crate::memory::ramfs();
            let lower_root = Mountpoint::new_root(&lower_fs).root_location();
            let lower_file = lower_root
                .create(
                    "target",
                    CreateSpec::Regular,
                    CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0),
                )
                .unwrap();
            lower_file
                .entry()
                .as_file()
                .unwrap()
                .write_at(b"lower-init!", 0)
                .unwrap();

            let overlay_fs = new_overlayfs(
                ax_fs_ng::filesystem_domain(),
                OverlayOptions {
                    lower_dirs: alloc::vec![lower_root],
                    upper_dir: Some(upper_dir.clone()),
                    work_dir: Some(work_dir),
                },
            )
            .unwrap();
            let overlay_root = Mountpoint::new_root(&overlay_fs).root_location();

            // Pre-copy-up: writeback_location must be a no-op and must not trigger copy-up.
            let overlay_loc = overlay_root.lookup_no_follow("target").unwrap();
            assert!(overlay_loc.cache_backing_location().is_none());
            CachedFile::writeback_location(&overlay_loc).unwrap();
            assert!(upper_dir.lookup_no_follow("target").is_err());

            // Copy up with an initial write and flush so the upper ext4 inode has baseline data.
            open_write(overlay_loc.clone())
                .unwrap()
                .write_at(&b"start-upper"[..], 0)
                .unwrap();
            let upper_file = upper_dir.lookup_no_follow("target").unwrap();
            let upper_cached = CachedFile::get_or_create(upper_file.clone()).unwrap();
            upper_cached.sync(false).unwrap();
            assert!(upper_cached.dirty_pages_in_range(0, 1).unwrap().is_empty());

            // Write new data through the overlay; dirty page stays in upper's page cache.
            open_write(overlay_loc.clone())
                .unwrap()
                .write_at(&b"dirty-upper"[..], 0)
                .unwrap();
            let backing = overlay_loc
                .cache_backing_location()
                .expect("copied-up overlay file exposes upper backing location");
            assert_eq!(backing.inode(), upper_file.inode());
            assert_eq!(upper_cached.dirty_pages_in_range(0, 1).unwrap(), [0]);

            let mut raw_before = [0u8; 11];
            assert_eq!(
                upper_file
                    .entry()
                    .as_file()
                    .unwrap()
                    .read_at(&mut raw_before, 0)
                    .unwrap(),
                11
            );
            assert_eq!(&raw_before, b"start-upper");

            // Calling CachedFile::writeback_location on the overlay Location must flush
            // upper's dirty page into the ext4 backing inode.
            CachedFile::writeback_location(&overlay_loc).unwrap();
            assert!(upper_cached.dirty_pages_in_range(0, 1).unwrap().is_empty());

            let mut raw_after = [0u8; 11];
            assert_eq!(
                upper_file
                    .entry()
                    .as_file()
                    .unwrap()
                    .read_at(&mut raw_after, 0)
                    .unwrap(),
                11
            );
            assert_eq!(&raw_after, b"dirty-upper");

            // Flush the ext4 upper volume and verify persistence via a fresh read-only mount.
            upper_file.sync(false).unwrap();
            let snapshot = Arc::new(StdMutex::new(storage.lock().unwrap().clone()));
            let recovered_fs = crate::ext4::mount_test_volume(
                Box::new(MemDisk { storage: snapshot }),
                BlockRegion::from_num_blocks(blocks),
                true,
                None,
            )
            .expect("remount snapshot read-only");
            let recovered_root = Mountpoint::new_root(&recovered_fs).root_location();
            let recovered_upper = recovered_root.lookup_no_follow("upper").unwrap();
            let recovered_file = recovered_upper.lookup_no_follow("target").unwrap();
            let mut persisted = [0u8; 11];
            assert_eq!(
                recovered_file
                    .entry()
                    .as_file()
                    .unwrap()
                    .read_at(&mut persisted, 0)
                    .unwrap(),
                11
            );
            assert_eq!(&persisted, b"dirty-upper");
        });
    }
}
