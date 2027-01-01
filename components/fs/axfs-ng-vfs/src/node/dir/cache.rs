//! Name-cache ownership and publication across lock-free backend calls.

use alloc::{borrow::ToOwned, collections::BTreeMap, string::String, sync::Arc};
use core::{mem, ops::Bound};

use hashbrown::{HashMap, HashSet};

use super::{DirEntry, DirNode, ValidatedName, VfsError, VfsResult};
use crate::{Location, WeakDirEntry};

#[derive(Default)]
pub(super) struct DirectoryCache {
    entries: HashMap<String, DirEntry>,
    // Ordered mount recovery may shadow a non-directory, but it never
    // takes ownership of that slot's backing identity or strong cache.
    transient_mounts: HashMap<String, DirEntry>,
    identities: BTreeMap<Arc<str>, WeakDirEntry>,
    sweep_after: Option<Arc<str>>,
    // A cache purge is not authority to revalidate an uncertain native slot.
    indeterminate: HashSet<String>,
    generation: u64,
}

impl DirNode {
    // These operations require the domain gate; only residency purges can
    // interleave. Purges preserve both weak identity and uncertain slots.
    pub(super) fn lookup_transaction_cache(
        &self,
        key: &str,
        cacheable: bool,
    ) -> VfsResult<(Option<DirEntry>, u64)> {
        let cache = self.cache.lock();
        if cache.indeterminate.contains(key) {
            return Err(VfsError::Io);
        }
        let hit = cache.transient_mounts.get(key).cloned().or_else(|| {
            if cacheable {
                cache
                    .entries
                    .get(key)
                    .cloned()
                    .or_else(|| cache.identity(key))
            } else {
                None
            }
        });
        Ok((hit, cache.generation))
    }

    pub(super) fn check_known_transaction_slot(&self, key: &str) -> VfsResult<()> {
        if self.cache.lock().indeterminate.contains(key) {
            Err(VfsError::Io)
        } else {
            Ok(())
        }
    }

    // An old held dentry must not evict a newer winner for the same name.
    pub(super) fn remove_transaction_identity(
        &self,
        key: &str,
        expected: &DirEntry,
    ) -> Option<DirEntry> {
        let mut cache = self.cache.lock();
        if cache
            .identities
            .get(key)
            .is_some_and(|weak| weak.points_to(expected))
        {
            cache.identities.remove(key);
        }
        if cache
            .entries
            .get(key)
            .is_some_and(|entry| entry.ptr_eq(expected))
        {
            return cache.entries.remove(key);
        }
        None
    }

    pub(super) fn check_transaction_slot(&self, key: &str) -> VfsResult<()> {
        let cache = self.cache.lock();
        if cache.indeterminate.contains(key) {
            return Err(VfsError::Io);
        }
        if cache.transient_mounts.contains_key(key) {
            return Err(VfsError::ResourceBusy);
        }
        Ok(())
    }

    pub(super) fn publish_transaction_lookup(&self, key: &str, entry: &DirEntry, generation: u64) {
        let identity = key.into();
        let name = key.to_owned();
        let mut cache = self.cache.lock();
        cache.remember_identity(identity, entry);
        // A concurrent purge cannot invalidate the selected identity, but it
        // can revoke strong residency for this lookup.
        if cache.generation == generation {
            let retired = cache.entries.insert(name, entry.clone());
            drop(cache);
            debug_assert!(retired.is_none());
        }
    }

    pub(super) fn publish_transaction_slot(
        &self,
        key: &str,
        entry: Option<DirEntry>,
        indeterminate: bool,
    ) -> Option<DirEntry> {
        let identity = key.into();
        let name = key.to_owned();
        let mut cache = self.cache.lock();
        cache.generation = cache.generation.wrapping_add(1);
        cache.identities.remove(key);
        let retired = cache.entries.remove(key);
        if let Some(entry) = entry {
            cache.remember_identity(identity, &entry);
            cache.entries.insert(name, entry);
        } else if indeterminate {
            cache.indeterminate.insert(name);
        }
        retired
    }

    /// Returns a resident positive entry for an exact, stable name. A miss
    /// cannot establish absence. Native aliases, shadows and uncertain slots
    /// require a transaction, even if the requested spelling is resident.
    pub fn lookup_cache(&self, name: &str) -> Option<DirEntry> {
        self.ensure_available().ok()?;
        if self.ops.name_resolver().is_some()
            || self.ops.namespace_lookup_policy(name) != super::NamespaceLookupPolicy::Permanent
        {
            return None;
        }
        let cache = self.cache.lock();
        if cache.indeterminate.contains(name) || cache.transient_mounts.contains_key(name) {
            return None;
        }
        cache.entries.get(name).cloned()
    }

    /// Selects the current directory, or publishes a cache-only mount target.
    /// `None` means the supplied placeholder itself should be used.
    pub(crate) fn publish_transient_mount_dir(
        &self,
        parent: &Location,
        name: ValidatedName<'_>,
        placeholder: &DirEntry,
    ) -> VfsResult<Option<DirEntry>> {
        let (current, retired);
        self.prepare_namespace_lookup(name.as_str())?;
        let txn = self.filesystem().domain().write_namespace();
        if !parent.is_readonly() {
            return Err(VfsError::InvalidInput);
        }
        let lookup = {
            parent.validate_namespace_origin_in(txn.access())?;
            if self.ops.namespace_lookup_policy(name.as_str())
                != super::NamespaceLookupPolicy::Permanent
            {
                return Err(VfsError::OperationNotSupported);
            }
            if self.name_key(txn.access(), name)?.as_str() != name.as_str() {
                return Err(VfsError::InvalidInput);
            }
            self.lookup_in(txn.access(), name.as_str())
        };
        current = match lookup {
            Ok(entry) if entry.is_dir() => return Ok(Some(entry)),
            Ok(entry) => Some(entry),
            Err(VfsError::NotFound) => None,
            Err(error) => return Err(error),
        };
        let name = name.as_str();
        // Do not obscure an already attached stable entry. This only
        // arbitrates publication against mount attach, not backend mutation.
        let shadow = current
            .as_ref()
            .map(DirEntry::begin_name_change)
            .transpose()?;
        if !parent.is_readonly() {
            return Err(VfsError::InvalidInput);
        }
        {
            let mut cache = self.cache.lock();
            retired = cache
                .transient_mounts
                .insert(name.to_owned(), placeholder.clone());
        }
        drop(shadow);

        drop(txn);
        drop(retired);
        Ok(None)
    }

    /// Clears cached names and user data without unlinking backing entries.
    ///
    /// Open locations remain valid. In-flight lookups cannot republish entries
    /// observed before this clear and recreate parent/child reference cycles.
    /// A mount anchor retains its ordered shadow in the name cache.
    pub fn clear_cached_entries(&self) {
        for entry in self.take_cached_entries() {
            if let Ok(dir) = entry.as_dir() {
                dir.clear_cached_entries();
            }
        }
    }

    /// Retire one generation without dropping descendant owners under the cache lock.
    pub(crate) fn take_cached_entries(&self) -> impl Iterator<Item = DirEntry> + use<> {
        let (children, transient_mounts, identities) = {
            let mut cache = self.cache.lock();
            cache.generation = cache.generation.wrapping_add(1);
            (
                mem::take(&mut cache.entries),
                cache
                    .transient_mounts
                    .extract_if(|_, shadow| shadow.try_retire_mount_shadow())
                    .collect::<alloc::vec::Vec<_>>(),
                cache
                    .identities
                    .values()
                    .cloned()
                    .collect::<alloc::vec::Vec<_>>(),
            )
        };
        let mut retired: alloc::vec::Vec<_> = identities
            .into_iter()
            .filter_map(|weak| weak.upgrade())
            .filter(|child| {
                !children
                    .get(child.name().as_ref())
                    .is_some_and(|entry| entry.ptr_eq(child))
            })
            .collect();
        retired.extend(children.into_values());
        retired.extend(transient_mounts.into_iter().map(|(_, shadow)| shadow));
        retired.into_iter()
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
}
