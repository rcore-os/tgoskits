//! Name-cache ownership and publication across lock-free backend calls.

use alloc::{
    borrow::ToOwned, boxed::Box, collections::BTreeMap, string::String, sync::Arc, vec::Vec,
};
use core::{mem, ops::Bound};

use hashbrown::{HashMap, HashSet};

use super::{DirEntry, DirNode, ValidatedName, VfsError, VfsResult};
use crate::{CreateAttr, CreateSpec, InstalledEntry, Location, TerminalSlotError, WeakDirEntry};

// Bound attacker-controlled missing names without evicting live positive
// entries, whose user_data may own the only dirty file-page cache.
const MAX_NEGATIVE_ENTRIES: usize = 128;

#[derive(Default)]
pub(super) struct DirectoryCache {
    entries: HashMap<String, DirEntry>,
    // Ordered mount recovery may shadow a non-directory, but it never
    // takes ownership of that slot's backing identity or strong cache.
    transient_mounts: HashMap<String, DirEntry>,
    identities: BTreeMap<Arc<str>, WeakDirEntry>,
    reservations: Option<Box<ReservedName>>,
    sweep_after: Option<Arc<str>>,
    missing: HashSet<String>,
    // A cache purge is not authority to revalidate an uncertain native slot.
    indeterminate: HashSet<String>,
    missing_version: Option<u64>,
    generation: u64,
}

struct ReservedName {
    name: String,
    next: Option<Box<Self>>,
}

/// A short-lived claim on one backing slot. The borrowed directory stays
/// alive until the claim is released, including on policy rejection.
pub(crate) struct SlotReservation<'a> {
    directory: &'a DirNode,
    name: ValidatedName<'a>,
    native: Option<crate::NativeNameLease>,
}

impl Drop for SlotReservation<'_> {
    fn drop(&mut self) {
        if self.native.is_some() {
            return;
        }
        self.directory
            .release_native_missing_cache(self.name.as_str());
    }
}

impl SlotReservation<'_> {
    pub(crate) fn create_regular(
        &self,
        parent: &Location,
        attr: CreateAttr,
    ) -> Result<InstalledEntry, TerminalSlotError> {
        if let Some(native) = &self.native {
            let (location, status) = native.create_regular(attr)?;
            return Ok(InstalledEntry {
                entry: location.entry().clone(),
                status,
            });
        }
        let names = self.directory.lock_names();
        // The native gate orders name publication. The reservation excludes
        // policy changes without holding a policy lock across backend I/O.
        let write = parent
            .mountpoint()
            .reserve_terminal_write()
            .map_err(TerminalSlotError::Rejected)?;
        let (installed, retired) =
            self.directory
                .create_committed(self.name, CreateSpec::Regular, attr);
        drop(write);
        drop(names);
        drop(retired);
        installed
    }
}

impl DirNode {
    /// Mirrors an already-held native claim into the existing cache protocol.
    /// It does not look up a name or confer native ownership. Borrowed merged
    /// directories remain non-cacheable and get no synthetic cache evidence.
    pub(crate) fn reserve_native_missing_cache(
        &self,
        name: &str,
    ) -> Result<bool, TerminalSlotError> {
        if !self.has_ordered_names() || !self.ops.is_cacheable_child(name) {
            return Ok(false);
        }
        let mut reservation = Box::new(ReservedName {
            name: name.to_owned(),
            next: None,
        });
        let _names = self.lock_names();
        self.check_unreserved(name)
            .map_err(TerminalSlotError::Rejected)?;
        let mut cache = self.cache.lock();
        if cache.transient_mounts.contains_key(name) {
            // The provider already supplied a native observation. A shadow
            // invalidates that visible selection; it is not missing capability.
            return Err(TerminalSlotError::Reobserve);
        }
        reservation.next = cache.reservations.take();
        cache.reservations = Some(reservation);
        Ok(true)
    }

    pub(crate) fn release_native_missing_cache(&self, name: &str) {
        let retired = self.cache.lock().release_reservation(name);
        drop(retired);
    }

    pub(crate) fn reserve_native_slot<'a>(
        &'a self,
        name: ValidatedName<'a>,
        native: crate::NativeNameLease,
    ) -> Result<SlotReservation<'a>, TerminalSlotError> {
        Ok(SlotReservation {
            directory: self,
            name,
            native: Some(native),
        })
    }

    /// Reserves the existing slots of a cross-mount walk. Keep logical
    /// reservations, not gate guards, while visiting gates in first-visited
    /// order. A competing reservation fails immediately instead of waiting.
    pub(crate) fn reserve_path_slots<'a>(
        edges: impl Iterator<Item = (&'a DirEntry, ValidatedName<'a>, &'a DirEntry)>,
    ) -> Result<Vec<SlotReservation<'a>>, TerminalSlotError> {
        let mut groups: Vec<(&DirNode, Vec<_>)> = Vec::new();
        for binding @ (parent, ..) in edges {
            let directory = parent.as_dir().map_err(TerminalSlotError::Rejected)?;
            if !directory.has_ordered_names() {
                return Err(TerminalSlotError::Unsupported);
            }
            if let Some((_, slots)) = groups
                .iter_mut()
                .find(|(owner, _)| owner.shares_ordered_gate(directory))
            {
                slots.push(binding);
            } else {
                groups.push((directory, alloc::vec![binding]));
            }
        }
        let mut reserved = Vec::new();
        for (directory, bindings) in groups {
            reserved.extend(directory.reserve_ancestor_slots(bindings.into_iter())?);
        }
        Ok(reserved)
    }

    /// Validates the positive ancestor edges under this terminal parent's
    /// ordered gate. The observed entries keep the weak identities alive, so
    /// this step needs neither a backend lookup nor a strong cache owner.
    pub(crate) fn reserve_ancestor_slots<'a>(
        &self,
        edges: impl Iterator<Item = (&'a DirEntry, ValidatedName<'a>, &'a DirEntry)>,
    ) -> Result<Vec<SlotReservation<'a>>, TerminalSlotError> {
        let gate = self
            .ordered_names
            .as_ref()
            .ok_or(TerminalSlotError::Unsupported)?;
        let mut prepared = Vec::with_capacity(edges.size_hint().0);
        let mut seen_slots = HashSet::new();
        for (parent, name, child) in edges {
            let directory = parent.as_dir().map_err(TerminalSlotError::Rejected)?;
            if !directory
                .ordered_names
                .as_ref()
                .is_some_and(|other| Arc::ptr_eq(gate, other))
                || !directory.ops.is_cacheable_child(name.as_str())
            {
                return Err(TerminalSlotError::Unsupported);
            }
            // Keep each observation for the validation pass; only the
            // logical reservation is shared between repeated visits.
            let reservation = seen_slots.insert((parent.id(), name)).then(|| {
                Box::new(ReservedName {
                    name: name.as_str().to_owned(),
                    next: None,
                })
            });
            prepared.push((directory, parent, name, child, reservation));
        }

        let mut reservations = Vec::with_capacity(prepared.len());
        let names = gate.lock();
        for (directory, parent, name, child, _) in &prepared {
            let name = name.as_str();
            if !parent.is_linked() || !child.is_linked_at(parent, name) {
                return Err(TerminalSlotError::Reobserve);
            }
            let cache = directory.cache.lock();
            if let Some(shadow) = cache.transient_mounts.get(name) {
                return Err(if shadow.ptr_eq(child) {
                    TerminalSlotError::Unsupported
                } else {
                    TerminalSlotError::Reobserve
                });
            }
            if !cache
                .identities
                .get(name)
                .is_some_and(|weak| weak.points_to(child))
            {
                return Err(TerminalSlotError::Reobserve);
            }
            if cache.is_reserved(name) {
                return Err(TerminalSlotError::Rejected(VfsError::ResourceBusy));
            }
        }
        for (directory, _, name, _, reservation) in prepared {
            if let Some(mut reservation) = reservation {
                let mut cache = directory.cache.lock();
                reservation.next = cache.reservations.take();
                cache.reservations = Some(reservation);
                reservations.push(SlotReservation {
                    directory,
                    name,
                    native: None,
                });
            }
        }
        drop(names);
        Ok(reservations)
    }

    pub(crate) fn reserve_slot<'a>(
        &'a self,
        parent: &DirEntry,
        name: ValidatedName<'a>,
        expected: Option<&DirEntry>,
    ) -> Result<SlotReservation<'a>, TerminalSlotError> {
        if !self.has_ordered_names() || !self.ops.is_cacheable_child(name.as_str()) {
            return Err(TerminalSlotError::Unsupported);
        }
        let mut reservation = Box::new(ReservedName {
            name: name.as_str().to_owned(),
            next: None,
        });
        let current;
        let _names = self.lock_names();
        if !parent.is_linked() {
            return Err(TerminalSlotError::Reobserve);
        }
        self.check_unreserved(name.as_str())
            .map_err(TerminalSlotError::Rejected)?;
        current = match self.lookup_and_cache(name) {
            Ok(entry) => Some(entry),
            Err(VfsError::NotFound) => None,
            Err(error) => return Err(TerminalSlotError::Rejected(error)),
        };
        let matches = match (expected, current.as_ref()) {
            (Some(expected), Some(current)) => current.ptr_eq(expected),
            (None, None) => true,
            _ => false,
        };
        if !matches {
            return Err(TerminalSlotError::Reobserve);
        }
        let mut cache = self.cache.lock();
        let slot = name.as_str();
        // A shadow cannot certify a backing slot. Compare weak identity
        // without taking a strong reference that would be dropped under locks.
        if cache.transient_mounts.contains_key(slot)
            || current.as_ref().is_some_and(|current| {
                !cache
                    .identities
                    .get(slot)
                    .is_some_and(|weak| weak.points_to(current))
            })
        {
            return Err(TerminalSlotError::Unsupported);
        }
        reservation.next = cache.reservations.take();
        cache.reservations = Some(reservation);
        Ok(SlotReservation {
            directory: self,
            name,
            native: None,
        })
    }

    pub(in crate::node) fn has_reserved_slots(&self) -> bool {
        self.cache.lock().reservations.is_some()
    }

    pub(super) fn check_unreserved(&self, name: &str) -> VfsResult<()> {
        if self.has_ordered_names() && self.cache.lock().is_reserved(name) {
            return Err(VfsError::ResourceBusy);
        }
        Ok(())
    }

    // Called under the ordered gate after selecting the visible entry.
    pub(super) fn is_backing_entry(&self, name: &str, entry: &DirEntry) -> bool {
        let cache = self.cache.lock();
        !cache.transient_mounts.contains_key(name)
            && cache
                .identities
                .get(name)
                .is_some_and(|weak| weak.points_to(entry))
    }

    pub(super) fn lookup_and_cache(&self, validated: ValidatedName<'_>) -> VfsResult<DirEntry> {
        let name = validated.as_str();
        if !self.ops.is_cacheable_child(name) {
            return self.ops.lookup(validated);
        }

        let ordered = self.has_ordered_names();
        let generation = {
            let cache = self.cache.lock();
            if let Some(entry) = cache.visible_entry(name) {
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
        cache.invalidate_missing();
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

    /// Looks up a positive directory entry in the cache.
    pub fn lookup_cache(&self, name: &str) -> Option<DirEntry> {
        if self.ops.is_cacheable_child(name)
            && (self.namespace_domain().is_none()
                || self.ops.namespace_lookup_policy(name)
                    == super::NamespaceLookupPolicy::Permanent)
        {
            self.cache.lock().visible_entry(name).cloned()
        } else {
            None
        }
    }

    /// Caches an entry without changing the backing filesystem.
    ///
    /// An ordered slot only accepts its exact current entry, never an
    /// alternate wrapper or an arbitrary cache-only name. Returns the
    /// previous strong cache owner if it was replaced.
    pub fn insert_cache(&self, name: String, entry: DirEntry) -> Option<DirEntry> {
        if self.namespace_domain().is_some() || !self.ops.is_cacheable_child(&name) {
            return None;
        }
        let current;
        let names = self.lock_names();
        if names.is_some() {
            self.check_unreserved(&name).ok()?;
            let validated = ValidatedName::parse(&name).ok()?;
            current = self.lookup_and_cache(validated).ok()?;
            if !entry.ptr_eq(&current) {
                return None;
            }
        }
        let mut cache = self.cache.lock();
        if cache.transient_mounts.contains_key(&name) {
            return None;
        }
        if names.is_none() {
            cache.invalidate_missing();
        }
        cache.entries.insert(name, entry)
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
        let txn = self
            .namespace_domain()
            .map(|domain| domain.write_namespace());
        let names = if txn.is_some() {
            None
        } else {
            self.lock_names()
        };
        if !parent.is_readonly() {
            return Err(VfsError::InvalidInput);
        }
        let lookup = if let Some(txn) = &txn {
            parent.validate_namespace_origin_in(txn.access())?;
            if self.ops.namespace_lookup_policy(name.as_str())
                != super::NamespaceLookupPolicy::Permanent
            {
                return Err(VfsError::OperationNotSupported);
            }
            if self.ops.name_key(txn.access(), name)?.as_str() != name.as_str() {
                return Err(VfsError::InvalidInput);
            }
            self.lookup_in(txn.access(), name.as_str())
        } else {
            self.lookup_and_cache(name)
        };
        current = match lookup {
            Ok(entry) if entry.is_dir() => return Ok(Some(entry)),
            Ok(entry) => Some(entry),
            Err(VfsError::NotFound) => None,
            Err(error) => return Err(error),
        };
        let name = name.as_str();
        self.check_unreserved(name)?;
        if !self.ops.is_cacheable_child(name) {
            return if names.is_some() || txn.is_some() {
                Err(VfsError::OperationNotSupported)
            } else {
                Ok(None)
            };
        }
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
            retired = if names.is_some() || txn.is_some() {
                // A directory winner would already have returned above.
                // Leave the canonical cache, weak index and backing misses intact.
                cache
                    .transient_mounts
                    .insert(name.to_owned(), placeholder.clone())
            } else {
                cache.invalidate_missing();
                cache.entries.insert(name.to_owned(), placeholder.clone())
            };
        }
        drop(shadow);
        drop(names);
        drop(txn);
        drop(retired);
        Ok(None)
    }

    pub(super) fn check_mutation_slot(&self, name: &str) -> VfsResult<()> {
        if self.has_ordered_names() {
            let cache = self.cache.lock();
            if cache.is_reserved(name) || cache.transient_mounts.contains_key(name) {
                return Err(VfsError::ResourceBusy);
            }
        }
        Ok(())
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

    // A rename retires the old entries before installing the new slots.
    // The outer filesystem gate excludes all other pathname publishers.
    pub(super) fn install_renamed(&self, name: String, entry: DirEntry) {
        let mut cache = self.cache.lock();
        cache.remember_identity(name.as_str().into(), &entry);
        cache.entries.insert(name, entry);
    }

    /// Clears cached names and user data without unlinking backing entries.
    ///
    /// Open locations remain valid. In-flight lookups cannot republish entries
    /// observed before this clear and recreate parent/child reference cycles.
    /// A mount anchor retains its ordered shadow in the name cache.
    pub fn clear_cached_entries(&self) {
        let (children, transient_mounts, identities) = {
            let mut cache = self.cache.lock();
            cache.invalidate_missing();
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
        drop(transient_mounts);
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
    fn visible_entry(&self, name: &str) -> Option<&DirEntry> {
        self.transient_mounts
            .get(name)
            .or_else(|| self.entries.get(name))
    }

    fn is_reserved(&self, name: &str) -> bool {
        core::iter::successors(self.reservations.as_deref(), |item| item.next.as_deref())
            .any(|item| item.name == name)
    }

    fn release_reservation(&mut self, name: &str) -> Option<Box<ReservedName>> {
        let mut link = &mut self.reservations;
        loop {
            if link.as_ref()?.name == name {
                let mut retired = link.take()?;
                *link = retired.next.take();
                return Some(retired);
            }
            link = &mut link.as_mut()?.next;
        }
    }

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
