//! Current spellings for held dentries after VFS cache replacement on rename.

use alloc::{string::String, sync::Arc, vec::Vec};

use axfs_ng_vfs::{DentryPosition, DirEntry, Location, VfsError, VfsResult, WeakDirEntry};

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

fn published_entry(entry: &DirEntry) -> Option<DirEntry> {
    destination(entry).and_then(|dest| dest.entry.upgrade())
}

fn same_dentry(a: &DirEntry, b: &DirEntry) -> bool {
    if a.ptr_eq(b) {
        return true;
    }
    let a_move = published_entry(a);
    let b_move = published_entry(b);
    a_move
        .as_ref()
        .unwrap_or(a)
        .ptr_eq(b_move.as_ref().unwrap_or(b))
}

fn descend(mut entry: DirEntry, suffix: &[DirEntry]) -> Option<DirEntry> {
    for child in suffix.iter().rev() {
        entry = entry.as_dir().ok()?.lookup(&child.name()).ok()?;
        // A published move for an ancestor does not prove that a name
        // beneath it still denotes the held child.
        if !same_dentry(&entry, child) {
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

/// Follow published replacements without treating another hard link or a
/// reused directory slot as the held dentry.
pub(crate) fn current_location(location: &Location) -> Location {
    let mut entry = location.entry().clone();
    let mut suffix = Vec::new();
    loop {
        let moved = published_entry(&entry);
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
        // Keep the last published spelling; a live lookup at that name
        // cannot prove the identity of a replacement that is gone.
        if let Some(parent) = dest.parent.as_ref().and_then(WeakDirEntry::upgrade) {
            let parent = Location::new(location.mountpoint().clone(), parent);
            if matches!(
                parent
                    .entry()
                    .as_dir()
                    .and_then(|dir| dir.lookup(&dest.name)),
                Err(VfsError::NotFound)
            ) {
                return display_spelling(&parent, &dest.name, true);
            }
        }
        if let Some(path) = &dest.last_path {
            return Ok(path.clone());
        }
    }

    let location = current_location(location);
    if !location.is_root_of_mount() {
        match location.entry().position() {
            DentryPosition::Indeterminate { .. } => return Err(VfsError::Io),
            DentryPosition::Disconnected { parent, name } => {
                let parent = Location::new(location.mountpoint().clone(), parent);
                return display_spelling(&parent, &name, true);
            }
            DentryPosition::Linked { parent, name } => {
                let held_parent = Location::new(location.mountpoint().clone(), parent);
                let parent = current_location(&held_parent);
                return match parent.entry().as_dir().and_then(|dir| dir.lookup(&name)) {
                    Ok(entry) if same_dentry(location.entry(), &entry) => {
                        display_spelling(&parent, &name, false)
                    }
                    Err(VfsError::NotFound) => display_spelling(&parent, &name, true),
                    // Legacy lookup can refresh an entry on eviction. A
                    // different pointer is not evidence of unlink, nor is
                    // it grounds to adopt a current spelling.
                    _ => display_spelling(&held_parent, &name, false),
                };
            }
            DentryPosition::Root | DentryPosition::Anonymous { .. } => {}
        }
    }
    Ok(String::from(location.absolute_path()?.as_str()))
}

fn display_spelling(parent: &Location, name: &str, deleted: bool) -> VfsResult<String> {
    let mut path = String::from(parent.absolute_path()?.join(name).as_str());
    if deleted {
        path.push_str(" (deleted)");
    }
    Ok(path)
}
