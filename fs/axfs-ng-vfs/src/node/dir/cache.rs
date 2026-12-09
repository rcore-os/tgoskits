//! Name-cache ownership and publication across lock-free backend calls.

use alloc::{borrow::ToOwned, collections::BTreeMap, string::String, sync::Arc};
use core::{mem, ops::Bound};

use hashbrown::{HashMap, HashSet};

use super::{DirEntry, DirNode, ValidatedName, VfsError, VfsResult};
use crate::WeakDirEntry;

// Bound attacker-controlled missing names without evicting live positive
// entries, whose user_data may own the only dirty file-page cache.
const MAX_NEGATIVE_ENTRIES: usize = 128;

#[derive(Default)]
pub(super) struct DirectoryCache {
    entries: HashMap<String, DirEntry>,
    identities: BTreeMap<Arc<str>, WeakDirEntry>,
    sweep_after: Option<Arc<str>>,
    missing: HashSet<String>,
    missing_version: Option<u64>,
    generation: u64,
}

impl DirNode {
    pub(super) fn lookup_and_cache(&self, validated: ValidatedName<'_>) -> VfsResult<DirEntry> {
        let name = validated.as_str();
        if !self.ops.is_cacheable_child(name) {
            return self.ops.lookup(validated);
        }

        let ordered = self.has_ordered_names();
        let generation = {
            let cache = self.cache.lock();
            if let Some(entry) = cache.entries.get(name) {
                return Ok(entry.clone());
            }
            if ordered && let Some(entry) = cache.identity(name) {
                return Ok(entry);
            }
            cache.generation
        };

        let version = self.ops.negative_cache_generation()?;
        if let Some(version) = version {
            let cache = self.cache.lock();
            if cache.generation == generation
                && cache.missing_version == Some(version)
                && cache.missing.contains(name)
            {
                return Err(VfsError::NotFound);
            }
        }

        let result = self.ops.lookup(validated);
        // Recheck aliases and transaction visibility without a cache guard.
        // Unavailable versions cannot certify the namespace seen by lookup.
        let missing_version = if matches!(result, Err(VfsError::NotFound))
            && version.is_some()
            && self.ops.negative_cache_generation()? == version
        {
            version
        } else {
            None
        };
        let mut cache = self.cache.lock();
        if cache.generation != generation {
            // A purge invalidates residency, not identity. Ordered callers
            // cannot race a name mutation here; remember a live winner
            // without repopulating the cleared strong cache.
            if ordered && let Ok(entry) = &result {
                cache.remember_identity(name.into(), entry);
            }
            return result;
        }
        match &result {
            Ok(entry) => {
                // Preserve the winning lookup's shared user_data. Keep the
                // losing result alive until after the cache guard is dropped.
                let cached = cache
                    .entries
                    .entry(name.to_owned())
                    .or_insert_with(|| entry.clone())
                    .clone();
                if ordered {
                    cache.remember_identity(name.into(), &cached);
                }
                drop(cache);
                Ok(cached)
            }
            Err(VfsError::NotFound) if missing_version.is_some() => {
                cache.remember_missing(name, missing_version);
                result
            }
            Err(_) => result,
        }
    }

    /// Looks up a positive directory entry in the cache.
    pub fn lookup_cache(&self, name: &str) -> Option<DirEntry> {
        if self.ops.is_cacheable_child(name) {
            self.cache.lock().entries.get(name).cloned()
        } else {
            None
        }
    }

    /// Publishes an entry and invalidates observations preceding this mutation.
    ///
    /// The replaced entry is returned so its resources are released outside the
    /// cache lock. This does not change the backing filesystem.
    pub fn insert_cache(&self, name: String, entry: DirEntry) -> Option<DirEntry> {
        if self.ops.is_cacheable_child(&name) {
            let mut cache = self.cache.lock();
            cache.invalidate_missing();
            cache.identities.remove(name.as_str());
            cache.entries.insert(name, entry)
        } else {
            None
        }
    }

    pub(super) fn install_committed(&self, name: String, entry: DirEntry) -> Option<DirEntry> {
        let ordered = self.has_ordered_names();
        if self.ops.is_cacheable_child(&name) {
            let mut cache = self.cache.lock();
            cache.invalidate_missing();
            if ordered {
                cache.remember_identity(name.as_str().into(), &entry);
            }
            cache.entries.insert(name, entry)
        } else {
            None
        }
    }

    pub(super) fn remove_cache_after_mutation(&self, name: &str) -> Option<DirEntry> {
        let mut cache = self.cache.lock();
        cache.invalidate_missing();
        cache.identities.remove(name);
        cache.entries.remove(name)
    }

    // A backend may change the namespace and then fail during persistence.
    // Preserve existing positive owners, but never retain pre-operation misses.
    pub(super) fn invalidate_missing_entries(&self) {
        self.cache.lock().invalidate_missing();
    }

    /// Updates both slots while readers are excluded by the ordered-name
    /// guard. The caller still pins both objects during publication.
    pub(super) fn publish_stable_rename(
        &self,
        names: [String; 2],
        committed: [Option<&DirEntry>; 2],
    ) -> (Option<DirEntry>, Option<DirEntry>) {
        let mut cache = self.cache.lock();
        let retired = cache.remove_renamed(&names[0], &names[1]);
        for (name, entry) in names.into_iter().zip(committed) {
            if let Some(entry) = entry {
                cache.remember_identity(name.as_str().into(), entry);
                cache.entries.insert(name, entry.clone());
            }
        }
        retired
    }

    /// Clears cached names and user data without unlinking backing entries.
    ///
    /// Open locations remain valid. In-flight lookups cannot republish entries
    /// observed before this clear and recreate parent/child reference cycles.
    pub fn clear_cached_entries(&self) {
        let (children, identities) = {
            let mut cache = self.cache.lock();
            cache.invalidate_missing();
            (
                mem::take(&mut cache.entries),
                cache
                    .identities
                    .values()
                    .cloned()
                    .collect::<alloc::vec::Vec<_>>(),
            )
        };
        let weak_only = identities
            .into_iter()
            .filter_map(|weak| weak.upgrade())
            .filter(|child| {
                !children
                    .get(child.name().as_ref())
                    .is_some_and(|entry| entry.ptr_eq(child))
            });
        for child in weak_only.chain(children.values().cloned()) {
            if let Ok(dir) = child.as_dir() {
                dir.clear_cached_entries();
            }
        }
    }
}

impl DirectoryCache {
    fn identity(&self, name: &str) -> Option<DirEntry> {
        self.identities.get(name).and_then(WeakDirEntry::upgrade)
    }

    fn remember_identity(&mut self, name: Arc<str>, entry: &DirEntry) {
        self.identities.insert(name, entry.downgrade());
        // Incremental ordered scan. A prefix full of live names cannot hide
        // expired keys, and one installation does not scan the directory.
        for _ in 0..8 {
            let start = self
                .sweep_after
                .as_ref()
                .map_or(Bound::Unbounded, Bound::Excluded);
            let Some((name, weak)) = self
                .identities
                .range::<Arc<str>, _>((start, Bound::Unbounded))
                .next()
            else {
                self.sweep_after = None;
                break;
            };
            let name = name.clone();
            if !weak.is_alive() {
                self.identities.remove(&name);
            }
            self.sweep_after = Some(name);
        }
    }

    fn remember_missing(&mut self, name: &str, version: Option<u64>) {
        if self.missing.len() == MAX_NEGATIVE_ENTRIES || self.missing_version != version {
            self.missing.clear();
        }
        self.missing_version = version;
        self.missing.insert(name.to_owned());
    }

    fn invalidate_missing(&mut self) {
        self.missing.clear();
        self.missing_version = None;
        // Both the observed version and publication use the same mutex. A
        // lookup cannot span 2^64 completed namespace changes in practice.
        self.generation = self.generation.wrapping_add(1);
    }

    pub(super) fn remove_renamed(
        &mut self,
        source: &str,
        destination: &str,
    ) -> (Option<DirEntry>, Option<DirEntry>) {
        self.invalidate_missing();
        self.identities.remove(source);
        self.identities.remove(destination);
        let source_entry = self.entries.remove(source);
        let destination_entry = if source == destination {
            None
        } else {
            self.entries.remove(destination)
        };
        (source_entry, destination_entry)
    }
}
