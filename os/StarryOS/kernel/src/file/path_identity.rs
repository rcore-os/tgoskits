//! Current spellings for held dentries after VFS cache replacement on rename.

use alloc::{string::String, sync::Arc, vec::Vec};

use axfs_ng_vfs::{DirEntry, Location, VfsError, VfsResult, WeakDirEntry};

use crate::sync::Mutex;

struct Move {
    from: WeakDirEntry,
    to: Arc<Destination>,
}

struct Destination {
    entry: WeakDirEntry,
    parent: Option<WeakDirEntry>,
    name: String,
    last_path: Option<String>,
}

static MOVES: Mutex<Vec<Move>> = Mutex::new(Vec::new());

fn points_to(weak: &WeakDirEntry, entry: &DirEntry) -> bool {
    weak.upgrade().is_some_and(|held| held.ptr_eq(entry))
}

/// Publish replacement dentries by object identity, not by pathname. For an
/// exchange both mappings are applied against the original identities.
pub(crate) fn record_moves(moves: &[(&Location, &Location)]) {
    let replacements: Vec<_> = moves
        .iter()
        .filter(|(old, new)| !old.entry().ptr_eq(new.entry()))
        .map(|(old, new)| {
            (
                old.entry(),
                Arc::new(Destination {
                    entry: new.entry().downgrade(),
                    parent: new.entry().parent().map(|entry| entry.downgrade()),
                    name: String::from(new.entry().name().as_ref()),
                    last_path: new
                        .absolute_path()
                        .ok()
                        .map(|path| String::from(path.as_str())),
                }),
            )
        })
        .collect();
    if replacements.is_empty() {
        return;
    }
    let mut records = MOVES.lock();
    records.retain(|item| item.from.upgrade().is_some());
    for record in records.iter_mut() {
        if let Some((_, new)) = replacements
            .iter()
            .find(|(old, _)| points_to(&record.to.entry, old))
        {
            record.to = new.clone();
        }
    }
    records.extend(replacements.into_iter().map(|(old, to)| Move {
        from: old.downgrade(),
        to,
    }));
}

fn destination(entry: &DirEntry) -> Option<Arc<Destination>> {
    MOVES
        .lock()
        .iter()
        .find(|item| points_to(&item.from, entry))
        .map(|item| item.to.clone())
}

fn descend(mut entry: DirEntry, suffix: &[DirEntry]) -> Option<DirEntry> {
    for child in suffix.iter().rev() {
        entry = entry.as_dir().ok()?.lookup(&child.name()).ok()?;
        if entry.inode() != child.inode() {
            return None;
        }
    }
    Some(entry)
}

/// Capture aliases under previously moved ancestors before renaming a child.
/// An open file can still hold the old ancestor's cached child dentry even
/// though the rename itself uses a replacement dentry under the new ancestor.
pub(crate) fn prior_spellings(location: &Location) -> Vec<Location> {
    let mut entry = location.entry().clone();
    let mut suffix = Vec::new();
    let mut locations = alloc::vec![location.clone()];
    while let Some(parent) = entry.parent() {
        suffix.push(entry);
        entry = parent;
        let aliases: Vec<_> = MOVES
            .lock()
            .iter()
            .filter(|item| points_to(&item.to.entry, &entry))
            .filter_map(|item| item.from.upgrade())
            .collect();
        for alias in aliases {
            if let Some(alias) = descend(alias, &suffix)
                && !locations.iter().any(|loc| loc.entry().ptr_eq(&alias))
            {
                locations.push(Location::new(location.mountpoint().clone(), alias));
            }
        }
    }
    locations
}

/// Rebase a held dentry (or its renamed ancestor) without replacing it with a
/// different inode that happened to acquire the old spelling.
pub(crate) fn current_location(location: &Location) -> Location {
    let mut entry = location.entry().clone();
    let mut suffix = Vec::new();
    loop {
        let moved = destination(&entry).and_then(|dest| dest.entry.upgrade());
        if let Some(moved) = moved {
            return descend(moved, &suffix).map_or_else(
                || location.clone(),
                |moved| Location::new(location.mountpoint().clone(), moved),
            );
        }
        let Some(parent) = entry.parent() else {
            return location.clone();
        };
        suffix.push(entry);
        entry = parent;
    }
}

pub(crate) fn display_path(location: &Location) -> VfsResult<String> {
    if let Some(dest) = destination(location.entry())
        && dest.entry.upgrade().is_none()
    {
        // The renamed dentry may have been evicted after unlink. Keep its
        // last spelling for readlink, never as input to magic-link traversal.
        if let Some(parent) = dest.parent.as_ref().and_then(WeakDirEntry::upgrade) {
            let parent = current_location(&Location::new(location.mountpoint().clone(), parent));
            return display_child(location, &parent, &dest.name);
        }
        if let Some(path) = &dest.last_path {
            let mut path = path.clone();
            path.push_str(" (deleted)");
            return Ok(path);
        }
    }

    let location = current_location(location);
    if !location.is_root_of_mount()
        && let Some(parent) = location.parent()
    {
        return display_child(
            &location,
            &current_location(&parent),
            &location.entry().name(),
        );
    }
    Ok(String::from(location.absolute_path()?.as_str()))
}

fn display_child(location: &Location, parent: &Location, name: &str) -> VfsResult<String> {
    let mut path = String::from(parent.absolute_path()?.join(name).as_str());
    let detached = match parent.entry().as_dir().and_then(|dir| dir.lookup(name)) {
        Ok(entry) => entry.inode() != location.inode(),
        Err(VfsError::NotFound) => true,
        Err(_) => false,
    };
    if detached {
        path.push_str(" (deleted)");
    }
    Ok(path)
}
