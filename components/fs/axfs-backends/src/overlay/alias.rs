//! Lower-layer hardlink slot accounting for merged overlay files.
//!
//! Tracks consumed (copied-up or hidden/removed) lower namespace slots as a
//! union so metadata `nlink`, private backing creation, mount-retention
//! decisions, and terminal zero-link retirement all share one accounting model.

use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};

use axfs_ng_vfs::{FilesystemId, InodeIdentityToken, Location};

/// Pure metadata identifier for one lower-layer namespace slot.
///
/// Holds no `Location`, `DirEntry`, `Mountpoint`, or filesystem strong
/// references so retaining identity state never pins caches or mounts.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct LowerSlotKey {
    parent_filesystem: FilesystemId,
    parent_inode: u64,
    name: Arc<str>,
}

/// Lower namespace slot key paired with its parent's optional pure identity
/// reservation (for backends such as FAT whose parent inode numbers can be
/// reused after eviction).
pub(super) struct LowerSlotBinding {
    pub(super) key: LowerSlotKey,
    pub(super) parent_reservation: Option<InodeIdentityToken>,
}

impl LowerSlotBinding {
    pub(super) fn from_location(location: &Location) -> Option<Self> {
        let pos = location.position();
        let parent = pos.parent?;
        if pos.name.is_empty() {
            return None;
        }
        Some(Self {
            key: LowerSlotKey {
                parent_filesystem: parent.mountpoint().filesystem_id(),
                parent_inode: parent.inode(),
                name: pos.name,
            },
            parent_reservation: parent.entry().retain_inode_identity(),
        })
    }
}

/// Persistent lower hardlink accounting for one merged overlay identity.
#[derive(Default)]
pub(super) struct LowerAliasState {
    origin_is_lower: bool,
    initial_nlink: Option<u64>,
    copied_slots: BTreeMap<LowerSlotKey, Option<InodeIdentityToken>>,
    removed_slots: BTreeMap<LowerSlotKey, Option<InodeIdentityToken>>,
    last_known_upper_nlink: u64,
}

impl LowerAliasState {
    pub(super) fn new_for_file(origin_is_lower: bool, initial_nlink: Option<u64>) -> Self {
        Self {
            origin_is_lower,
            initial_nlink,
            copied_slots: BTreeMap::new(),
            removed_slots: BTreeMap::new(),
            last_known_upper_nlink: 0,
        }
    }

    pub(super) fn origin_is_lower(&self) -> bool {
        self.origin_is_lower
    }

    pub(super) fn initial_nlink(&self) -> Option<u64> {
        self.initial_nlink
    }

    pub(super) fn needs_initial_nlink(&self) -> bool {
        self.origin_is_lower && self.initial_nlink.is_none()
    }

    pub(super) fn set_initial_nlink(&mut self, nlink: u64) {
        self.initial_nlink = Some(nlink);
    }

    pub(super) fn last_known_upper_nlink(&self) -> u64 {
        self.last_known_upper_nlink
    }

    pub(super) fn set_last_known_upper_nlink(&mut self, visible_upper_nlink: u64) {
        self.last_known_upper_nlink = visible_upper_nlink;
    }

    pub(super) fn has_copied_slot(&self, key: &LowerSlotKey) -> bool {
        self.copied_slots.contains_key(key)
    }

    pub(super) fn record_copied(
        &mut self,
        slot: Option<LowerSlotBinding>,
        visible_upper_nlink: Option<u64>,
    ) -> Option<Option<InodeIdentityToken>> {
        if let Some(nlink) = visible_upper_nlink {
            self.last_known_upper_nlink = nlink;
        }
        slot.and_then(|slot| self.copied_slots.insert(slot.key, slot.parent_reservation))
    }

    /// Commits a pre-verified binding removal in memory without performing I/O.
    ///
    /// Returns any displaced lower-slot parent reservation (to drop outside
    /// locks) along with whether zero logical links now remain.
    pub(super) fn record_removal(
        &mut self,
        lower_slot: Option<LowerSlotBinding>,
        initial_lower_nlink: Option<u64>,
        post_visible_upper_nlink: u64,
    ) -> (Option<Option<InodeIdentityToken>>, bool) {
        if self.initial_nlink.is_none()
            && let Some(nlink) = initial_lower_nlink
        {
            self.initial_nlink = Some(nlink);
        }
        let displaced = lower_slot
            .and_then(|slot| self.removed_slots.insert(slot.key, slot.parent_reservation));
        self.last_known_upper_nlink = post_visible_upper_nlink;
        let zero_links = self
            .is_zero_links(post_visible_upper_nlink)
            .unwrap_or(false);
        (displaced, zero_links)
    }

    /// Returns the union cardinality of copied and removed lower slots.
    pub(super) fn consumed_lower_count(&self) -> u64 {
        let mut count = self.copied_slots.len() as u64;
        for key in self.removed_slots.keys() {
            if !self.copied_slots.contains_key(key) {
                count = count.saturating_add(1);
            }
        }
        count
    }

    /// Computes user-visible upper link count by excluding an existing
    /// overlay-owned private backing link in `work_dir`.
    pub(super) fn visible_upper_nlink(native_upper_nlink: u64, has_private_backing: bool) -> u64 {
        native_upper_nlink.saturating_sub(u64::from(has_private_backing))
    }

    /// Returns remaining unpromoted/unhidden lower hardlink aliases.
    pub(super) fn remaining_lower_count(&self, fallback_initial: Option<u64>) -> u64 {
        if !self.origin_is_lower {
            return 0;
        }
        let initial = self.initial_nlink.or(fallback_initial).unwrap_or(0);
        initial.saturating_sub(self.consumed_lower_count())
    }

    /// Computes externally visible logical `nlink` for a live merged file.
    pub(super) fn logical_nlink(
        &self,
        native_nlink: u64,
        has_upper: bool,
        has_private_backing: bool,
    ) -> u64 {
        if has_upper {
            Self::visible_upper_nlink(native_nlink, has_private_backing)
                .saturating_add(self.remaining_lower_count(None))
        } else if self.origin_is_lower {
            self.remaining_lower_count(Some(native_nlink))
        } else {
            native_nlink
        }
    }

    /// True when some lower slots have been consumed (copied or hidden) while
    /// unpromoted lower peers remain and still rely on this accounting across
    /// dentry/owner eviction.
    pub(super) fn has_pending_lower_accounting(&self) -> bool {
        if !self.origin_is_lower {
            return false;
        }
        let consumed = self.consumed_lower_count();
        if consumed == 0 {
            return false;
        }
        match self.initial_nlink {
            Some(initial) => consumed < initial,
            None => true,
        }
    }

    /// True when promoting `lower_slot` still leaves at least one unpromoted
    /// lower alias that will require a stable private upper backing link.
    pub(super) fn needs_private_backing(
        &self,
        initial_nlink: u64,
        lower_slot: Option<&LowerSlotKey>,
    ) -> bool {
        if !self.origin_is_lower {
            return false;
        }
        let consumed = self.consumed_lower_count();
        let additional = lower_slot.map_or(0, |key| {
            u64::from(!self.copied_slots.contains_key(key) && !self.removed_slots.contains_key(key))
        });
        consumed.saturating_add(additional) < initial_nlink
    }

    /// Evaluates whether zero merged logical links remain.
    ///
    /// Returns `None` when `origin_is_lower` and `initial_nlink` has not yet
    /// been determined, so callers never mistake missing metadata for zero.
    pub(super) fn is_zero_links(&self, visible_upper_nlink: u64) -> Option<bool> {
        if !self.origin_is_lower {
            return Some(visible_upper_nlink == 0);
        }
        let initial_nlink = self.initial_nlink?;
        Some(visible_upper_nlink == 0 && self.consumed_lower_count() >= initial_nlink)
    }

    pub(super) fn drain_tokens(&mut self, out: &mut Vec<Option<InodeIdentityToken>>) {
        for (_, token) in core::mem::take(&mut self.copied_slots) {
            out.push(token);
        }
        for (_, token) in core::mem::take(&mut self.removed_slots) {
            out.push(token);
        }
    }
}
