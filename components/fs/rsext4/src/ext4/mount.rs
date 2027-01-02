use ::alloc::collections::BTreeSet;

use super::{mkfs::read_superblock, *};

/// Options controlling how an ext4 filesystem is mounted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MountOptions {
    /// Disallow ordinary filesystem mutations and MMP ownership acquisition.
    /// Explicitly enabled journal replay may still write recovery data.
    pub readonly: bool,
    /// Replay a pending journal before exposing filesystem metadata.
    pub replay_journal: bool,
    /// Track metadata system zones and reject mappings into them.
    pub block_validity: bool,
}

impl MountOptions {
    /// Returns default read-write options with journal replay and block
    /// validity enabled.
    pub const fn read_write() -> Self {
        Self {
            readonly: false,
            replay_journal: true,
            block_validity: true,
        }
    }

    /// Returns read-only options that skip journal replay while retaining block
    /// validity checks.
    pub const fn read_only_no_journal_replay() -> Self {
        Self {
            readonly: true,
            replay_journal: false,
            block_validity: true,
        }
    }

    /// Returns a copy of these options with block-validity tracking enabled or
    /// disabled.
    pub const fn with_block_validity(mut self, enabled: bool) -> Self {
        self.block_validity = enabled;
        self
    }
}

fn validate_recovered_journal_mapping(
    expected_inode: InodeNumber,
    expected_blocks: &[AbsoluteBN],
    recovered_inode: InodeNumber,
    recovered_blocks: &[AbsoluteBN],
) -> Ext4Result<()> {
    if expected_inode != recovered_inode || expected_blocks != recovered_blocks {
        return Err(Ext4Error::corrupted().with_operation("journal:mapping_changed_during_replay"));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JournalBootstrap {
    ExistingOnly,
    CreateDefaultForMkfs,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MountPolicy {
    Standard,
    StrictReadOnly,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MountSpec {
    options: MountOptions,
    policy: MountPolicy,
    journal_bootstrap: JournalBootstrap,
}

impl Ext4FileSystem {
    /// Returns whether the on-disk superblock has the filesystem-error state bit
    /// set.
    ///
    /// The superblock checksum and geometry are validated before the state bit
    /// is inspected; read, checksum, and geometry errors are returned.
    pub fn device_has_error_state<B: BlockIo>(block_dev: &mut Jbd2Dev<B>) -> Ext4Result<bool> {
        let superblock = read_superblock(block_dev)?;
        superblock
            .verify_superblock()
            .map_err(|error| error.with_operation("mount:superblock_checksum"))?;
        superblock.validate_geometry()?;
        Ok(superblock.s_state & Ext4Superblock::EXT4_ERROR_FS != 0)
    }

    /// Creates the root directory tree during bootstrap.
    fn create_root_dir<B: BlockIo>(&mut self, block_dev: &mut Jbd2Dev<B>) -> Ext4Result<()> {
        // The actual on-disk initialization lives in the dedicated directory
        // bootstrap helper.
        create_root_directory_entry(self, block_dev)
    }

    fn dirty_for_mount(superblock: &mut Ext4Superblock) {
        superblock.s_state &= !Ext4Superblock::EXT4_VALID_FS;
        superblock.s_mnt_count = superblock.s_mnt_count.saturating_add(1);
    }

    fn initialize_directory_hash_policy(superblock: &mut Ext4Superblock, read_only: bool) {
        let hash_policy =
            Ext4Superblock::EXT4_FLAGS_SIGNED_HASH | Ext4Superblock::EXT4_FLAGS_UNSIGNED_HASH;
        if !read_only
            && superblock.has_feature_compat(Ext4Superblock::EXT4_FEATURE_COMPAT_DIR_INDEX)
            && superblock.s_flags & hash_policy == 0
        {
            // Rust byte semantics are architecture-independent. Persist the signed policy used
            // by Linux on the reference architecture instead of leaving future lookup dependent
            // on the mounting compiler's plain-char signedness.
            superblock.s_flags |= Ext4Superblock::EXT4_FLAGS_SIGNED_HASH;
        }
    }

    /// Resolves the on-disk inode record size advertised by `superblock`.
    ///
    /// `s_inode_size == 0` keeps the legacy fallback to `GOOD_OLD_INODE_SIZE` (128)
    /// used by rev-0 superblocks; any other value must be a power of two, at least
    /// `GOOD_OLD_INODE_SIZE`, and no larger than the filesystem block size (the
    /// Linux ext4 mount checks). Rejecting impossible sizes here stops `InodeCache`
    /// from ever sizing a 1-byte inode buffer, which previously panicked in
    /// `disk_format.rs` `to_disk_bytes` with "range end index 2 out of range for
    /// slice of length 1".
    fn inode_cache_size(superblock: &Ext4Superblock) -> Ext4Result<usize> {
        let inode_size = match superblock.s_inode_size {
            0 => GOOD_OLD_INODE_SIZE as usize,
            n => n as usize,
        };
        let block_size = superblock.checked_block_size()? as usize;
        if inode_size < GOOD_OLD_INODE_SIZE as usize
            || !inode_size.is_power_of_two()
            || inode_size > block_size
        {
            return Err(Ext4Error::bad_superblock().with_operation("superblock:inode_size"));
        }
        Ok(inode_size)
    }

    /// Reloads descriptors from `block_dev` using this mount's current superblock
    /// and replaces all geometry-dependent allocators/caches. `block_validity`
    /// requests a rebuilt metadata protection map; callers must reapply journal
    /// ownership afterward. Invalid descriptors or device reads abort the reset.
    pub(super) fn reset_runtime_from_superblock<B: BlockIo>(
        &mut self,
        block_dev: &mut Jbd2Dev<B>,
        block_validity: bool,
    ) -> Ext4Result<()> {
        self.group_count = self.superblock.checked_block_groups_count()?;
        self.group_descs =
            Self::load_group_descriptors(block_dev, &self.superblock, self.group_count)?;
        self.dirty_group_descs = ::alloc::vec![false; self.group_descs.len()];
        self.system_zones = if block_validity {
            SystemZoneMap::from_layout(&self.superblock, &self.group_descs)?
        } else {
            SystemZoneMap::default()
        };
        self.block_allocator = BlockAllocator::new(&self.superblock);
        self.inode_allocator = InodeAllocator::new(&self.superblock);
        self.bitmap_cache = BitmapCache::create_default();
        self.inodetable_cache =
            InodeCache::new(INODE_CACHE_MAX, Self::inode_cache_size(&self.superblock)?);
        self.datablock_cache = DataBlockCache::new(DATABLOCK_CACHE_MAX, self.block_size());
        Ok(())
    }

    /// Reads and validates recovered geometry from `block_dev`, then rebuilds
    /// runtime state. `read_only` controls feature admission and mount dirtiness;
    /// `block_validity` controls metadata protection during the rebuild. Recovery
    /// may change counts but cannot exceed the supplied partition capacity.
    fn reload_after_journal_replay<B: BlockIo>(
        &mut self,
        block_dev: &mut Jbd2Dev<B>,
        read_only: bool,
        block_validity: bool,
    ) -> Ext4Result<()> {
        self.superblock = read_superblock(block_dev)?;
        self.superblock
            .verify_superblock()
            .map_err(|error| error.with_operation("mount:superblock_checksum"))?;
        self.superblock.validate_geometry()?;
        if self.superblock.blocks_count() > block_dev.total_blocks() {
            return Err(Ext4Error::bad_superblock().with_operation("recovery:device_capacity"));
        }
        self.superblock.check_features(read_only)?;
        Self::validate_journal_source(&self.superblock)?;
        Self::initialize_directory_hash_policy(&mut self.superblock, read_only);
        if !read_only {
            Self::dirty_for_mount(&mut self.superblock);
        }
        self.superblock_dirty = !read_only;
        self.reset_runtime_from_superblock(block_dev, block_validity)
    }

    fn check_strict_read_only_superblock<O: crate::runtime::Observer>(
        superblock: &Ext4Superblock,
        observer: &mut O,
    ) -> Ext4Result<()> {
        use crate::runtime::{Event, IntegrityEvent, RecoveryEvent};

        if superblock.s_state & Ext4Superblock::EXT4_ERROR_FS != 0 {
            observer.event(Event::Integrity(IntegrityEvent::CorruptionDetected));
            return Err(Ext4Error::corrupted().with_operation("mount:error_state"));
        }
        if superblock.s_state & Ext4Superblock::EXT4_VALID_FS == 0 {
            return Err(Ext4Error::corrupted().with_operation("mount:unclean_state"));
        }
        if superblock.has_feature_incompat(Ext4Superblock::EXT4_FEATURE_INCOMPAT_RECOVER) {
            observer.event(Event::Recovery(RecoveryEvent::Required));
            return Err(Ext4Error::corrupted().with_operation("mount:journal_recovery_required"));
        }
        if superblock.s_last_orphan != 0 {
            return Err(Ext4Error::corrupted().with_operation("mount:live_orphans"));
        }
        Ok(())
    }

    fn check_strict_read_only_journal<O: crate::runtime::Observer>(
        journal_sb: &JournalSuperBlock,
        observer: &mut O,
    ) -> Ext4Result<()> {
        use crate::runtime::{Event, IntegrityEvent, RecoveryEvent};

        if journal_sb.s_errno != 0 {
            observer.event(Event::Integrity(IntegrityEvent::CorruptionDetected));
            return Err(Ext4Error::corrupted().with_operation("mount:journal_error"));
        }
        if journal_sb.s_start != 0 {
            observer.event(Event::Recovery(RecoveryEvent::Required));
            return Err(Ext4Error::corrupted().with_operation("mount:journal_recovery_required"));
        }
        Ok(())
    }

    fn check_mount_features<O: crate::runtime::Observer>(
        superblock: &Ext4Superblock,
        read_only: bool,
        observer: &mut O,
    ) -> Ext4Result<()> {
        use crate::runtime::{Event, FeatureEvent};

        let unsupported_incompat = superblock.unsupported_incompat_features(read_only);
        if unsupported_incompat != 0 {
            observer.event(Event::Feature(FeatureEvent::UnsupportedIncompat(
                unsupported_incompat,
            )));
        }

        let unsupported_ro_compat = superblock.unsupported_ro_compat_features();
        if unsupported_ro_compat != 0 {
            observer.event(Event::Feature(FeatureEvent::ReadOnlyCompat(
                unsupported_ro_compat,
            )));
        }

        superblock.check_features(read_only)
    }

    fn validate_journal_source(superblock: &Ext4Superblock) -> Ext4Result<()> {
        if !superblock.has_journal() {
            return Ok(());
        }

        match (
            superblock.s_journal_inum != 0,
            superblock.s_journal_dev != 0,
        ) {
            (true, false) => Ok(()),
            (false, true) => Err(Ext4Error::unsupported_capability(
                "block_io:external_journal",
            )),
            (true, true) => {
                Err(Ext4Error::invalid_input().with_operation("journal:ambiguous_source"))
            }
            (false, false) => Err(Ext4Error::corrupted().with_operation("journal:missing_source")),
        }
    }

    fn clear_recovery_state(&mut self) {
        self.superblock.s_feature_incompat &= !Ext4Superblock::EXT4_FEATURE_INCOMPAT_RECOVER;
        self.mark_superblock_dirty();
    }

    /// Sets `RECOVER` and publishes it at the superblock's home location with
    /// a Force Unit Access (FUA) write before the journal holds anything to
    /// replay. Sent through the journal instead, the flag would reach the
    /// home location only at the checkpoint, after the journal start and the
    /// commit block, and a power cut between them would leave a log that
    /// Linux wipes instead of replaying.
    fn set_recovery_state<B: BlockIo>(&mut self, block_dev: &mut Jbd2Dev<B>) -> Ext4Result<()> {
        self.superblock.s_feature_incompat |= Ext4Superblock::EXT4_FEATURE_INCOMPAT_RECOVER;
        self.mark_superblock_dirty();
        let mut published = self.superblock;
        published.update_checksum();
        super::sync::write_superblock_home(block_dev, &published)
    }

    fn transfer_recorded_journal_error<B: BlockIo, O: crate::runtime::Observer>(
        &mut self,
        block_dev: &mut Jbd2Dev<B>,
        observer: &mut O,
    ) -> Ext4Result<()> {
        use crate::runtime::{Event, IntegrityEvent};

        if !block_dev.has_recorded_journal_error() {
            return Ok(());
        }

        observer.event(Event::Integrity(IntegrityEvent::CorruptionDetected));
        self.superblock.s_state |= Ext4Superblock::EXT4_ERROR_FS;
        self.mark_superblock_dirty();

        // Linux first preserves the historical error in the main ext4
        // superblock. Only after that home block is durable may JBD2 clear its
        // errno with FUA, so a failure at either boundary still requests fsck.
        self.sync_superblock(block_dev)?;
        block_dev.flush()?;
        block_dev.clear_recorded_journal_error()
    }

    fn valid_lost_found_hint<B: BlockIo>(
        &mut self,
        block_dev: &mut Jbd2Dev<B>,
    ) -> Ext4Result<bool> {
        let ino = self.superblock.s_lpf_ino;
        if ino == 0 {
            return Ok(false);
        }

        let inode = self.get_inode_by_num(block_dev, InodeNumber::new(ino)?)?;
        Ok(inode.i_mode != 0 && inode.is_dir())
    }

    /// Resolves every logical block of `journal_inode` on `block_dev`, identified
    /// by `journal_inode_num`, into an ordered absolute-block mapping. Rejects
    /// holes and duplicate destinations so replay cannot alias journal payloads.
    fn journal_blocks<B: BlockIo>(
        &mut self,
        block_dev: &mut Jbd2Dev<B>,
        journal_inode_num: InodeNumber,
        journal_inode: &mut Ext4Inode,
    ) -> Ext4Result<Vec<AbsoluteBN>> {
        let journal_block_count = journal_inode.size().div_ceil(self.block_size() as u64);
        let journal_block_map =
            resolve_inode_blocks(self, block_dev, journal_inode_num, journal_inode)?;
        let mut journal_blocks = Vec::new();
        let mut physical_blocks = ::alloc::collections::BTreeSet::new();
        for logical in 0..journal_block_count {
            let logical = u32::try_from(logical).map_err(|_| Ext4Error::corrupted())?;
            let phys = journal_block_map
                .get(&logical)
                .copied()
                .ok_or_else(Ext4Error::corrupted)?;
            if !physical_blocks.insert(phys) {
                return Err(Ext4Error::corrupted().with_operation("journal:duplicate_block"));
            }
            journal_blocks.push(phys);
        }
        Ok(journal_blocks)
    }

    /// Resolves `journal_inode_num` through `block_dev` and adds its blocks to an
    /// enabled system-zone map as inode-owned extents. Returns the ordered journal
    /// mapping; invalid resolution or conflicting metadata ownership is an error.
    pub(super) fn protect_journal_blocks<B: BlockIo>(
        &mut self,
        block_dev: &mut Jbd2Dev<B>,
        journal_inode_num: InodeNumber,
    ) -> Ext4Result<Vec<AbsoluteBN>> {
        let mut journal_inode = self.get_inode_by_num(block_dev, journal_inode_num)?;
        let journal_blocks =
            self.journal_blocks(block_dev, journal_inode_num, &mut journal_inode)?;
        if !self.system_zones.is_empty() {
            self.system_zones = self.system_zones.with_owned_blocks(
                &self.superblock,
                journal_inode_num,
                &journal_blocks,
            )?;
        }
        Ok(journal_blocks)
    }

    pub(crate) fn set_block_validity<B: BlockIo>(
        &mut self,
        block_dev: &mut Jbd2Dev<B>,
        enabled: bool,
    ) -> Ext4Result<()> {
        if !enabled {
            self.system_zones = SystemZoneMap::default();
            return Ok(());
        }

        let mut system_zones = SystemZoneMap::from_layout(&self.superblock, &self.group_descs)?;
        if self.superblock.has_journal() {
            let journal_inode_num = InodeNumber::new(self.superblock.s_journal_inum)
                .map_err(|_| Ext4Error::corrupted().with_operation("journal:inode_number"))?;
            let mut journal_inode = self.get_inode_by_num(block_dev, journal_inode_num)?;
            let journal_blocks =
                self.journal_blocks(block_dev, journal_inode_num, &mut journal_inode)?;
            system_zones = system_zones.with_owned_blocks(
                &self.superblock,
                journal_inode_num,
                &journal_blocks,
            )?;
        }
        self.system_zones = system_zones;
        Ok(())
    }

    pub(crate) fn remount_read_only<B: BlockIo>(
        &mut self,
        block_dev: &mut Jbd2Dev<B>,
    ) -> Ext4Result<()> {
        if self.superblock.s_last_orphan != 0 {
            return Err(Ext4Error::busy().with_operation("remount:live_orphans"));
        }

        // As at unmount, RECOVER stays set until every transaction has
        // checkpointed and the journal start is zero; only then is the clean
        // superblock written directly. A later read-write remount can then
        // publish RECOVER again before its first journal write.
        let previous_superblock = self.superblock;
        let previous_superblock_dirty = self.superblock_dirty;
        let drained = self
            .sync_filesystem(block_dev)
            .and_then(|()| block_dev.umount_commit());
        if let Err(error) = drained {
            self.superblock = previous_superblock;
            self.superblock_dirty = previous_superblock_dirty;
            return Err(error);
        }

        // From the first attempt to write the clean superblock, this mount is
        // terminal, as at unmount. A failed write may still have reached the
        // medium, and a later transaction would then sit in a journal under a
        // superblock without RECOVER. Linux does not end the mount: it
        // finishes the remount, and the mount is read-only even though the
        // volume was not marked clean. Here a failed remount keeps its
        // previous options, so the mount would stay writable; ending it stops
        // every later write instead.
        let clean = super::sync::clean_superblock(self.superblock);
        if let Err(error) = super::sync::write_superblock_home(block_dev, &clean) {
            self.mounted = false;
            self.mmp.mark_failed(error);
            return Err(error);
        }
        self.superblock = clean;
        self.superblock_dirty = false;
        Ok(())
    }

    pub(crate) fn remount_read_write<B: BlockIo, O: crate::runtime::Observer>(
        &mut self,
        block_dev: &mut Jbd2Dev<B>,
        observer: &mut O,
    ) -> Ext4Result<()> {
        if block_dev.device_is_read_only() {
            return Err(Ext4Error::read_only().with_operation("remount:device_read_only"));
        }
        Self::check_mount_features(&self.superblock, false, observer)?;
        if self
            .superblock
            .has_feature_incompat(Ext4Superblock::EXT4_FEATURE_INCOMPAT_RECOVER)
        {
            return Err(Ext4Error::busy().with_operation("remount:recovery_required"));
        }
        if self.superblock.s_last_orphan != 0 {
            return Err(Ext4Error::busy().with_operation("remount:live_orphans"));
        }
        if self.superblock.has_journal() && !block_dev.is_use_journal() {
            return Err(Ext4Error::unsupported().with_operation("remount:journal_disabled"));
        }

        let previous_superblock = self.superblock;
        let previous_superblock_dirty = self.superblock_dirty;
        Self::dirty_for_mount(&mut self.superblock);
        self.mark_superblock_dirty();
        let result = if self.superblock.has_journal() {
            self.set_recovery_state(block_dev)
        } else {
            Ok(())
        };
        if let Err(error) = result.and_then(|()| self.sync_filesystem(block_dev)) {
            self.superblock = previous_superblock;
            self.superblock_dirty = previous_superblock_dirty;
            return Err(error);
        }
        Ok(())
    }

    /// Mounts and grows an exclusively owned filesystem before publication.
    /// On error, discard the journal wrapper and reopen the durable device
    /// before retrying recovery; the failed mount is never reusable.
    /// `block_dev` must exclusively own the final partition view; growth uses
    /// its capacity and filesystem block size. Returns a mounted filesystem only
    /// after all steps succeed; unsupported geometry and I/O errors propagate.
    pub fn mount_growing<B: BlockIo>(block_dev: &mut Jbd2Dev<B>) -> Ext4Result<Self> {
        let mut filesystem = Self::mount(block_dev)?;
        filesystem.grow_before_publish(block_dev, &mut crate::runtime::NoopObserver)?;
        Ok(filesystem)
    }

    /// Mounts an ext4 filesystem from the given block device.
    pub fn mount<B: BlockIo>(block_dev: &mut Jbd2Dev<B>) -> Result<Self, Ext4Error> {
        Self::mount_with_options(block_dev, MountOptions::read_write())
    }

    /// Mounts with explicit [`MountOptions`] and a no-op event observer.
    pub fn mount_with_options<B: BlockIo>(
        block_dev: &mut Jbd2Dev<B>,
        options: MountOptions,
    ) -> Result<Self, Ext4Error> {
        let mut observer = crate::runtime::NoopObserver;
        Self::mount_with_options_and_observer(block_dev, options, &mut observer)
    }

    /// Mounts with explicit [`MountOptions`] and an observer for mount,
    /// feature, journal, recovery, integrity, and repair events.
    pub fn mount_with_options_and_observer<B: BlockIo, O: crate::runtime::Observer>(
        block_dev: &mut Jbd2Dev<B>,
        options: MountOptions,
        observer: &mut O,
    ) -> Result<Self, Ext4Error> {
        let mut entropy = ();
        let mut delay = ();
        Self::mount_with_services(
            block_dev,
            options,
            observer,
            &mut entropy,
            &mut delay,
            crate::runtime::MmpIdentity::default(),
        )
    }

    pub(crate) fn mount_with_services<B, O, E, W>(
        block_dev: &mut Jbd2Dev<B>,
        options: MountOptions,
        observer: &mut O,
        entropy: &mut E,
        delay: &mut W,
        mmp_identity: crate::runtime::MmpIdentity,
    ) -> Result<Self, Ext4Error>
    where
        B: BlockIo,
        O: crate::runtime::Observer,
        E: crate::runtime::EntropySource,
        W: crate::runtime::Delay,
    {
        Self::mount_with_services_and_policy(
            block_dev,
            MountSpec {
                options,
                policy: MountPolicy::Standard,
                journal_bootstrap: JournalBootstrap::ExistingOnly,
            },
            observer,
            entropy,
            delay,
            mmp_identity,
        )
    }

    pub(crate) fn mount_strict_read_only_with_services<B, O, E, W>(
        block_dev: &mut Jbd2Dev<B>,
        observer: &mut O,
        entropy: &mut E,
        delay: &mut W,
        mmp_identity: crate::runtime::MmpIdentity,
    ) -> Result<Self, Ext4Error>
    where
        B: BlockIo,
        O: crate::runtime::Observer,
        E: crate::runtime::EntropySource,
        W: crate::runtime::Delay,
    {
        Self::mount_with_services_and_policy(
            block_dev,
            MountSpec {
                options: MountOptions::read_only_no_journal_replay(),
                policy: MountPolicy::StrictReadOnly,
                journal_bootstrap: JournalBootstrap::ExistingOnly,
            },
            observer,
            entropy,
            delay,
            mmp_identity,
        )
    }

    pub(super) fn mount_for_mkfs<B: BlockIo>(
        block_dev: &mut Jbd2Dev<B>,
    ) -> Result<Self, Ext4Error> {
        let mut observer = crate::runtime::NoopObserver;
        let mut entropy = ();
        let mut delay = ();
        Self::mount_with_services_and_policy(
            block_dev,
            MountSpec {
                options: MountOptions::read_write(),
                policy: MountPolicy::Standard,
                journal_bootstrap: JournalBootstrap::CreateDefaultForMkfs,
            },
            &mut observer,
            &mut entropy,
            &mut delay,
            crate::runtime::MmpIdentity::default(),
        )
    }

    fn mount_with_services_and_policy<B, O, E, W>(
        block_dev: &mut Jbd2Dev<B>,
        spec: MountSpec,
        observer: &mut O,
        entropy: &mut E,
        delay: &mut W,
        mmp_identity: crate::runtime::MmpIdentity,
    ) -> Result<Self, Ext4Error>
    where
        B: BlockIo,
        O: crate::runtime::Observer,
        E: crate::runtime::EntropySource,
        W: crate::runtime::Delay,
    {
        use crate::runtime::{Event, MountEvent};

        observer.event(Event::Mount(MountEvent::Started));
        match Self::mount_inner(block_dev, spec, observer, entropy, delay, mmp_identity) {
            Ok(fs) => {
                observer.event(Event::Mount(MountEvent::Succeeded));
                Ok(fs)
            }
            Err(error) => {
                observer.event(Event::Mount(MountEvent::Failed));
                Err(error)
            }
        }
    }

    fn mount_inner<B, O, E, W>(
        block_dev: &mut Jbd2Dev<B>,
        spec: MountSpec,
        observer: &mut O,
        entropy: &mut E,
        delay: &mut W,
        mmp_identity: crate::runtime::MmpIdentity,
    ) -> Result<Self, Ext4Error>
    where
        B: BlockIo,
        O: crate::runtime::Observer,
        E: crate::runtime::EntropySource,
        W: crate::runtime::Delay,
    {
        use crate::runtime::{Event, IntegrityEvent, JournalEvent, RecoveryEvent, RepairEvent};

        let MountSpec {
            options,
            policy,
            journal_bootstrap,
        } = spec;

        // Mount flow:
        // 1. read and verify the superblock,
        // 2. load only enough metadata to locate/replay the journal,
        // 3. reload metadata from the recovered home blocks,
        // 4. repair bootstrap directories if they are missing.
        let mut superblock = read_superblock(block_dev)?;
        superblock
            .verify_superblock()
            .map_err(|error| error.with_operation("mount:superblock_checksum"))?;
        superblock.validate_geometry()?;
        if superblock.blocks_count() > block_dev.total_blocks() {
            return Err(Ext4Error::bad_superblock().with_operation("superblock:device_capacity"));
        }
        Self::check_mount_features(&superblock, options.readonly, observer)?;
        Self::validate_journal_source(&superblock)?;
        Self::initialize_directory_hash_policy(&mut superblock, options.readonly);

        if policy == MountPolicy::StrictReadOnly {
            Self::check_strict_read_only_superblock(&superblock, observer)?;
        } else if superblock.s_state & Ext4Superblock::EXT4_ERROR_FS != 0 {
            observer.event(Event::Integrity(IntegrityEvent::CorruptionDetected));
        }

        let group_count = superblock.checked_block_groups_count()?;

        // An interrupted growth checkpoint may expose the new superblock before
        // all new descriptors. Bootstrap only enough trusted layout to locate
        // the unchanged journal, then validate its recovered view before writes.
        let recovering = options.replay_journal
            && superblock.has_journal()
            && superblock.has_feature_incompat(Ext4Superblock::EXT4_FEATURE_INCOMPAT_RECOVER);
        let (group_descs, system_zones) = if recovering {
            Self::load_journal_bootstrap_layout(block_dev, &superblock, group_count)?
        } else {
            let descriptors = Self::load_group_descriptors(block_dev, &superblock, group_count)?;
            let zones = if options.block_validity {
                SystemZoneMap::from_layout(&superblock, &descriptors)?
            } else {
                SystemZoneMap::default()
            };
            (descriptors, zones)
        };

        let block_allocator = BlockAllocator::new(&superblock);
        let inode_allocator = InodeAllocator::new(&superblock);

        let bitmap_cache = BitmapCache::create_default();

        // NOTE: inode size is a filesystem property (superblock.s_inode_size), not a fixed constant.
        // Using a wrong inode size will make inode table offsets incorrect and may read zeroed inodes
        // (e.g. /dev becomes mode=0, then VFS mount fails with ENOTDIR).
        let inode_cache = InodeCache::new(INODE_CACHE_MAX, Self::inode_cache_size(&superblock)?);

        let filesystem_block_size = superblock.checked_block_size()? as usize;
        let datablock_cache = DataBlockCache::new(DATABLOCK_CACHE_MAX, filesystem_block_size);

        let mut fs = Self {
            superblock,
            superblock_dirty: false,
            dirty_group_descs: ::alloc::vec![false; group_descs.len()],
            group_descs,
            block_allocator,
            inode_allocator,
            bitmap_cache,
            root_inode: InodeNumber::new(2)?,
            inodetable_cache: inode_cache,
            datablock_cache,
            group_count,
            mounted: true,
            mmp: super::mmp::MmpState::Disabled,
            journal_sb_block_start: None,
            system_zones,
            pending_shrinks: BTreeSet::new(),
        };

        if !options.readonly {
            fs.mmp = super::mmp::MmpState::claim(block_dev, &fs.superblock, entropy, delay)?;
            // Mark the filesystem as not cleanly unmounted only after MMP has
            // established this writer's exclusive ownership.
            Self::dirty_for_mount(&mut fs.superblock);
            fs.superblock_dirty = true;
        }

        let mount_result = (|| -> Ext4Result<()> {
            let mut journal_mapping: Option<(InodeNumber, Vec<AbsoluteBN>)> = None;
            // A normal mount only accepts an existing valid journal. The private
            // mkfs bootstrap path creates the default journal before loading it.
            {
                let needs_recovery = fs
                    .superblock
                    .has_feature_incompat(Ext4Superblock::EXT4_FEATURE_INCOMPAT_RECOVER);
                if needs_recovery {
                    observer.event(Event::Recovery(RecoveryEvent::Required));
                }

                if fs.superblock.has_journal() {
                    let journal_inode_num = InodeNumber::new(fs.superblock.s_journal_inum)
                        .map_err(|_| {
                            Ext4Error::corrupted().with_operation("journal:inode_number")
                        })?;
                    let (mut journal_inode, raw_journal_inode) =
                        fs.get_inode_record(block_dev, journal_inode_num)?;
                    let journal_exists = journal_inode.i_mode != 0;
                    if !journal_exists {
                        if needs_recovery
                            || journal_bootstrap != JournalBootstrap::CreateDefaultForMkfs
                        {
                            observer.event(Event::Recovery(RecoveryEvent::JournalMissing));
                            return Err(
                                Ext4Error::corrupted().with_operation("journal:missing_inode")
                            );
                        }
                        if journal_inode_num.raw() != JOURNAL_FILE_INODE as u32 {
                            return Err(Ext4Error::corrupted()
                                .with_operation("journal:missing_custom_inode"));
                        }
                        create_journal_entry(&mut fs, block_dev)?;
                        journal_inode = fs.get_inode_by_num(block_dev, journal_inode_num)?;
                    }
                    if journal_exists {
                        verify_raw_inode_checksum(
                            &fs.superblock,
                            journal_inode_num,
                            &journal_inode,
                            &raw_journal_inode,
                        )?;
                    }
                    if !journal_inode.is_file()
                        || journal_inode.i_links_count == 0
                        || journal_inode.i_flags & Ext4Inode::EXT4_ENCRYPT_FL != 0
                    {
                        observer.event(Event::Recovery(RecoveryEvent::JournalMissing));
                        return Err(Ext4Error::corrupted().with_operation("journal:invalid_inode"));
                    }

                    let journal_blocks = fs.protect_journal_blocks(block_dev, journal_inode_num)?;
                    journal_mapping = Some((journal_inode_num, journal_blocks));
                }
                if needs_recovery && options.replay_journal && !fs.superblock.has_journal() {
                    observer.event(Event::Recovery(RecoveryEvent::JournalMissing));
                    return Err(Ext4Error::corrupted());
                }
                if policy == MountPolicy::StrictReadOnly && fs.superblock.has_journal() {
                    let (_, journal_blocks) = journal_mapping
                        .as_ref()
                        .ok_or_else(|| Ext4Error::corrupted().with_operation("journal:mapping"))?;
                    let journal_first_block = journal_blocks
                        .first()
                        .copied()
                        .ok_or_else(Ext4Error::corrupted)?;
                    let journal_data = fs
                        .datablock_cache
                        .get_or_load(block_dev, journal_first_block)?
                        .data
                        .clone();
                    let journal_sb = JournalSuperBlock::decode_checked(&journal_data)?;
                    Self::check_strict_read_only_journal(&journal_sb, observer)?;
                }
                if (block_dev.is_use_journal() || (needs_recovery && options.replay_journal))
                    && fs.superblock.has_journal()
                {
                    // By this point the journal inode must exist, so resolve its
                    // first data block and hand the loaded journal superblock to
                    // `Jbd2Dev`.
                    let (expected_journal_ino, journal_blocks) = journal_mapping
                        .as_ref()
                        .ok_or_else(|| Ext4Error::corrupted().with_operation("journal:mapping"))?;
                    let journal_first_block = journal_blocks
                        .first()
                        .copied()
                        .ok_or_else(Ext4Error::corrupted)?;

                    fs.journal_sb_block_start = Some(journal_first_block);
                    let journal_data = fs
                        .datablock_cache
                        .get_or_load(block_dev, journal_first_block)?
                        .data
                        .clone();

                    let j_sb = JournalSuperBlock::decode_checked(&journal_data)?;

                    block_dev.set_journal_superblock_with_mapping(j_sb, journal_blocks.clone())?;

                    if needs_recovery && options.replay_journal {
                        observer.event(Event::Journal(JournalEvent::ReplayRequested));
                        // Replay before touching ordinary filesystem metadata.
                        // Until this completes, home blocks may be stale. A clean
                        // filesystem with journaling enabled still needs JBD2
                        // state initialized for future metadata writes, but it
                        // must not force replay without the ext4 recovery bit.
                        let original_journal_use = block_dev.is_use_journal();
                        if !original_journal_use {
                            block_dev.set_journal_use(true)?;
                        }
                        // Validate the complete recovered layout through a read-only
                        // overlay before replay is allowed to modify home blocks.
                        // Growth changes counts, not the coordinate system or
                        // journal ownership used to decode this very replay.
                        let original_geometry = fs.superblock;
                        block_dev.validate_replay(|device| {
                            let mut raw = [0; SUPERBLOCK_SIZE];
                            device.read_device_bytes(SUPERBLOCK_OFFSET, &mut raw)?;
                            let recovered = Ext4Superblock::from_disk_bytes(&raw);
                            if recovered.checked_block_size()?
                                != original_geometry.checked_block_size()?
                                || recovered.s_uuid != original_geometry.s_uuid
                                || recovered.s_blocks_per_group
                                    != original_geometry.s_blocks_per_group
                                || recovered.s_inodes_per_group
                                    != original_geometry.s_inodes_per_group
                                || recovered.s_inode_size != original_geometry.s_inode_size
                                || recovered.get_desc_size() != original_geometry.get_desc_size()
                                || recovered.s_first_data_block
                                    != original_geometry.s_first_data_block
                            {
                                return Err(Ext4Error::corrupted()
                                    .with_operation("journal:geometry_changed_during_replay"));
                            }
                            fs.reload_after_journal_replay(device, true, true)?;
                            Self::check_mount_features(&fs.superblock, options.readonly, observer)?;
                            let recovered = InodeNumber::new(fs.superblock.s_journal_inum)?;
                            let (inode, raw) = fs.get_inode_record(device, recovered)?;
                            verify_raw_inode_checksum(&fs.superblock, recovered, &inode, &raw)?;
                            let blocks = fs.protect_journal_blocks(device, recovered)?;
                            validate_recovered_journal_mapping(
                                *expected_journal_ino,
                                journal_blocks,
                                recovered,
                                &blocks,
                            )
                        })?;
                        match block_dev.journal_replay_checked() {
                            ReplayStatus::Complete => {}
                            ReplayStatus::Incomplete(failure) => {
                                let cause = failure.cause();
                                observer.event(Event::Recovery(RecoveryEvent::ReplayFailed {
                                    phase: failure.phase(),
                                    cause,
                                    persistence_error: failure.persistence_error(),
                                }));
                                return Err(cause);
                            }
                        }
                        block_dev.set_journal_use(original_journal_use)?;

                        // Journal replay can update the superblock, group
                        // descriptors, bitmaps, inode table, and directory blocks.
                        // Drop all metadata read before replay and continue
                        // mounting from the recovered on-disk state.
                        fs.reload_after_journal_replay(
                            block_dev,
                            options.readonly,
                            options.block_validity,
                        )?;
                        Self::check_mount_features(&fs.superblock, options.readonly, observer)?;
                        let recovered_journal_ino = InodeNumber::new(fs.superblock.s_journal_inum)
                            .map_err(|_| {
                                Ext4Error::corrupted().with_operation("journal:inode_number")
                            })?;
                        let recovered_journal_blocks =
                            fs.protect_journal_blocks(block_dev, recovered_journal_ino)?;
                        validate_recovered_journal_mapping(
                            *expected_journal_ino,
                            journal_blocks,
                            recovered_journal_ino,
                            &recovered_journal_blocks,
                        )?;
                        fs.clear_recovery_state();
                    }
                    // Replay finishes the previous mount's recovery. A writable
                    // journal owner must advertise recovery again before it can
                    // commit new transactions, including on this replay path.
                    if !options.readonly && block_dev.is_use_journal() {
                        fs.set_recovery_state(block_dev)?;
                    }
                }
                // If the filesystem was created without a journal (e.g. small images
                // where mkfs.ext4 omits it), disable journal_use so that metadata
                // writes bypass the journal path instead of hitting the
                // "system uninitialized" guard on every write.
                if !fs.superblock.has_journal() {
                    block_dev.set_journal_use(false)?;
                }
            }

            if fs.superblock.has_journal() {
                if options.readonly && !options.replay_journal {
                    if block_dev.has_recorded_journal_error() {
                        observer.event(Event::Integrity(IntegrityEvent::CorruptionDetected));
                    }
                } else {
                    fs.transfer_recorded_journal_error(block_dev, observer)?;
                }
            }

            // Classic orphan-list recovery must observe metadata after JBD2 replay
            // and complete before ordinary namespace repair can allocate inodes or
            // blocks. Read-only mounts validate but never mutate the chain.
            if options.readonly {
                fs.validate_orphan_chain(block_dev)?;
            } else {
                fs.recover_orphans(block_dev)?;
            }

            // rootinode check !
            {
                let root_inode = fs.get_root(block_dev).map_err(|_| Ext4Error::io())?;
                if root_inode.i_mode == 0 || !root_inode.is_dir() {
                    if options.readonly {
                        return Err(Ext4Error::corrupted());
                    }

                    fs.create_root_dir(block_dev).map_err(|_| Ext4Error::io())?;
                    observer.event(Event::Repair(RepairEvent::RootRecreated));
                }
            }

            // Verify the recovery directory after the root directory is known good.
            {
                if !fs.valid_lost_found_hint(block_dev)? {
                    match get_file_inode(&mut fs, block_dev, "/lost+found") {
                        Ok(Some((ino, inode))) if inode.is_dir() => {
                            fs.superblock.s_lpf_ino = ino.raw();
                            fs.mark_superblock_dirty();
                            if !options.readonly {
                                fs.sync_superblock(block_dev)?;
                            }
                            observer.event(Event::Repair(RepairEvent::DirectoryIndexFallback));
                        }
                        Ok(Some((_ino, _inode))) => {
                            return Err(Ext4Error::corrupted());
                        }
                        Ok(None) => {
                            if !options.readonly {
                                create_lost_found_directory(&mut fs, block_dev)?;
                                observer.event(Event::Repair(RepairEvent::LostFoundRecreated));
                            }
                        }
                        Err(err) => {
                            return Err(err);
                        }
                    }
                }
            }

            // Emit a one-shot bitmap usage summary and verify bitmap checksums on
            // group 0 when metadata checksums are enabled.
            {
                let g0 = match fs.group_descs.first() {
                    Some(desc) => desc,
                    None => return Err(Ext4Error::bad_superblock()),
                };
                let inode_bitmap_blk = g0.inode_bitmap();
                let data_bitmap_blk = g0.block_bitmap();
                let inode_cache_key = CacheKey::new_inode(BGIndex::new(0));
                let data_cache_key = CacheKey::new_block(BGIndex::new(0));

                let inode_bitmap_data = fs
                    .bitmap_cache
                    .get_or_load(
                        block_dev,
                        inode_cache_key,
                        AbsoluteBN::new(inode_bitmap_blk),
                    )?
                    .clone();
                let blockbitmap_data = fs.bitmap_cache.get_or_load(
                    block_dev,
                    data_cache_key,
                    AbsoluteBN::new(data_bitmap_blk),
                )?;

                if ext4_superblock_has_metadata_csum(&fs.superblock) {
                    if !g0.is_inode_bitmap_uninit() {
                        let computed_inode =
                            ext4_inode_bitmap_csum32(&fs.superblock, &inode_bitmap_data.data);
                        let expected_inode = computed_inode;
                        if !g0.inode_bitmap_csum_matches(&fs.superblock, expected_inode) {
                            observer.event(Event::Integrity(IntegrityEvent::ChecksumMismatch));

                            return Err(Ext4Error::checksum());
                        }
                    }

                    if !g0.is_block_bitmap_uninit() {
                        let computed_block =
                            ext4_block_bitmap_csum32(&fs.superblock, &blockbitmap_data.data);
                        let expected_block = computed_block;
                        if !g0.block_bitmap_csum_matches(&fs.superblock, expected_block) {
                            observer.event(Event::Integrity(IntegrityEvent::ChecksumMismatch));

                            return Err(Ext4Error::checksum());
                        }
                    }
                }
            }

            // Flush metadata once at the end of mount so any replay state changes
            // or bootstrap repairs are persisted before normal operation begins.
            // The superblock is written with EXT4_VALID_FS cleared so a later mount
            // can distinguish an unclean shutdown from a real EXT4_ERROR_FS state.
            if !options.readonly {
                fs.mmp.refresh(
                    block_dev,
                    &fs.superblock,
                    mmp_identity,
                    core::time::Duration::ZERO,
                )?;
                fs.sync_filesystem_with_observer(block_dev, observer)?;
                block_dev.umount_commit()?;
                observer.event(Event::Journal(JournalEvent::Committed));
            }

            Ok(())
        })();

        match mount_result {
            Ok(()) => Ok(fs),
            Err(error) => {
                let superblock = fs.superblock;
                let cleanup = fs.mmp.release_clean(block_dev, &superblock);
                Err(crate::file::error_after_cleanup(error, cleanup))
            }
        }
    }

    /// Reads only validated metadata into the temporary journal view. Invalid
    /// descriptor records remain inaccessible until replay has repaired them.
    /// `device` is the unreplayed filesystem view; `superblock` supplies validated
    /// home geometry and `groups` its group count. Returns placeholder records
    /// for untrusted groups plus a conservative protection map. The journal's
    /// own group must be valid so recovery never reads through unknown ownership.
    fn load_journal_bootstrap_layout<B: BlockIo>(
        device: &mut Jbd2Dev<B>,
        superblock: &Ext4Superblock,
        groups: u32,
    ) -> Ext4Result<(Vec<Ext4GroupDesc>, SystemZoneMap)> {
        let journal = InodeNumber::new(superblock.s_journal_inum)?;
        let (journal_group, _) = journal.to_group(superblock.s_inodes_per_group)?;
        let size = superblock.get_desc_size() as usize;
        let block_size = u64::from(superblock.checked_block_size()?);
        let base_zones = SystemZoneMap::from_base_metadata(superblock)?;
        let mut valid = Vec::new();
        for group in 0..groups {
            let offset = superblock.primary_gdt_byte_offset()? + u64::from(group) * size as u64;
            device.read_block(AbsoluteBN::new(offset / block_size))?;
            let start = (offset % block_size) as usize;
            let record = device
                .buffer()
                .get(start..start + size)
                .ok_or_else(Ext4Error::corrupted)?;
            let descriptor = Ext4GroupDesc::decode_checked(record)?;
            let checked = descriptor.verify_checksum_in_bytes(superblock, group, record);
            if group == journal_group.raw() {
                checked
                    .map_err(|error| error.with_operation("journal:group_descriptor_checksum"))?;
                if descriptor.is_inode_bitmap_uninit() {
                    return Err(
                        Ext4Error::corrupted().with_operation("journal:uninitialized_group")
                    );
                }
            }
            // Legacy reserves contain nonzero inode-7 backup pointers, not just
            // zero records. After the new superblock reaches home, such bytes
            // must not masquerade as descriptors before journal replay repairs
            // the consumed GDT block. Fixed metadata locations remain protected.
            let initialized = checked.is_ok()
                && base_zones.accepts_recovery_descriptor(superblock, &descriptor)?;
            if group == journal_group.raw() && !initialized {
                return Err(
                    Ext4Error::corrupted().with_operation("journal:group_descriptor_layout")
                );
            }
            valid.push(initialized.then_some(descriptor));
        }
        let zones = SystemZoneMap::for_recovery(superblock, &valid)?;
        let descriptors = valid.into_iter().map(Option::unwrap_or_default).collect();
        Ok((descriptors, zones))
    }

    /// Loads all block-group descriptors in on-disk order.
    fn load_group_descriptors<B: BlockIo>(
        block_dev: &mut Jbd2Dev<B>,
        superblock: &Ext4Superblock,
        group_count: u32,
    ) -> Result<Vec<Ext4GroupDesc>, Ext4Error> {
        let mut group_descs = Vec::new();
        let gdt_base = superblock.primary_gdt_byte_offset()?;
        let block_size_u64 = u64::from(superblock.checked_block_size()?);

        // Cache the currently loaded GDT block to avoid rereading the same
        // block for neighboring descriptors.
        let mut current_block: Option<AbsoluteBN> = None;

        let desc_size = superblock.get_desc_size() as usize;

        for group_id in 0..group_count {
            let byte_offset = gdt_base + group_id as u64 * desc_size as u64;
            let block_num = AbsoluteBN::new(byte_offset / block_size_u64);
            let in_block = (byte_offset % block_size_u64) as usize;

            if current_block != Some(block_num) {
                block_dev
                    .read_block(block_num)
                    .map_err(|_| Ext4Error::io())?;
                current_block = Some(block_num);
            }

            let buffer = block_dev.buffer();
            let end = in_block + desc_size;
            if end > buffer.len() {
                return Err(Ext4Error::bad_superblock());
            }

            let raw_record = &buffer[in_block..end];
            let desc = Ext4GroupDesc::decode_checked(raw_record)?;
            desc.verify_checksum_in_bytes(superblock, group_id, raw_record)
                .map_err(|error| error.with_operation("mount:group_descriptor_checksum"))?;
            if group_id == 0 && (desc.is_block_bitmap_uninit() || desc.is_inode_bitmap_uninit()) {
                return Err(Ext4Error::corrupted().with_operation("group_descriptor:group0_uninit"));
            }
            group_descs.push(desc);
        }

        Ok(group_descs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inode_cache_size_rejects_impossible_superblock_values() {
        let mk = |inode_size: u16| Ext4Superblock {
            s_log_block_size: 2,
            s_inode_size: inode_size,
            ..Default::default()
        };

        // Regular and legacy-fallback sizes stay accepted.
        assert_eq!(Ext4FileSystem::inode_cache_size(&mk(256)).unwrap(), 256);
        assert_eq!(
            Ext4FileSystem::inode_cache_size(&mk(0)).unwrap(),
            GOOD_OLD_INODE_SIZE as usize
        );

        // A corrupt `s_inode_size` of 1 that produced "slice of length 1"
        // must be rejected at mount time instead of sizing a 1-byte inode
        // buffer; non-powers-of-two and sizes above the block size are out too.
        for size in [1u16, 300, 8192] {
            assert!(
                Ext4FileSystem::inode_cache_size(&mk(size)).is_err(),
                "s_inode_size={size} must be rejected"
            );
        }
    }

    #[test]
    fn journal_mapping_must_not_change_during_replay() {
        let journal_inode = InodeNumber::new(JOURNAL_FILE_INODE as u32).unwrap();
        let other_inode = InodeNumber::new(JOURNAL_FILE_INODE as u32 + 1).unwrap();
        let original = [AbsoluteBN::new(40), AbsoluteBN::new(41)];
        let moved = [AbsoluteBN::new(40), AbsoluteBN::new(42)];

        assert!(
            validate_recovered_journal_mapping(journal_inode, &original, other_inode, &original)
                .is_err()
        );
        assert!(
            validate_recovered_journal_mapping(journal_inode, &original, journal_inode, &moved)
                .is_err()
        );
        assert!(
            validate_recovered_journal_mapping(journal_inode, &original, journal_inode, &original,)
                .is_ok()
        );
    }

    #[test]
    fn writable_mount_persists_an_unambiguous_directory_hash_policy() {
        let mut superblock = Ext4Superblock {
            s_feature_compat: Ext4Superblock::EXT4_FEATURE_COMPAT_DIR_INDEX,
            s_flags: 0,
            ..Default::default()
        };

        Ext4FileSystem::initialize_directory_hash_policy(&mut superblock, true);
        assert_eq!(superblock.s_flags, 0);
        Ext4FileSystem::initialize_directory_hash_policy(&mut superblock, false);
        assert_eq!(superblock.s_flags, Ext4Superblock::EXT4_FLAGS_SIGNED_HASH);

        superblock.s_flags = Ext4Superblock::EXT4_FLAGS_UNSIGNED_HASH;
        Ext4FileSystem::initialize_directory_hash_policy(&mut superblock, false);
        assert_eq!(superblock.s_flags, Ext4Superblock::EXT4_FLAGS_UNSIGNED_HASH);
    }
}
