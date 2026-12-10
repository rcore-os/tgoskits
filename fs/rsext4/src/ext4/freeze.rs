//! Leaving a mounted volume clean between writes.
//!
//! A freeze drains the journal and clears `RECOVER`, so the medium reads as
//! cleanly unmounted while the mount stays open. The next change publishes
//! `RECOVER` again before anything reaches the log. The order is the one
//! unmount and remount already follow: `RECOVER` is cleared only after every
//! transaction has checkpointed and the journal start is zero, and it is set
//! with a Force Unit Access write before the log holds anything to replay.

use super::{
    sync::{clean_superblock, write_superblock_home},
    *,
};

impl Ext4FileSystem {
    /// Commits every transaction, checkpoints it home and writes a clean
    /// superblock. Returns `false` when the volume can only be committed:
    /// without a journal, or while an orphan is live, since an orphan list
    /// under a clean superblock would not be reaped at the next mount.
    ///
    /// Once the clean write is attempted the journal refuses commits even if
    /// the write fails, because a failed write may still reach the medium.
    /// The next change then publishes `RECOVER` first, whatever the medium
    /// holds. A freeze while commits are refused writes the clean superblock
    /// again unless its last write succeeded, since a failed write, or a
    /// failed write of `RECOVER` by a change, may have left `RECOVER` there.
    pub(crate) fn freeze<B: BlockIo>(&mut self, block_dev: &mut Jbd2Dev<B>) -> Ext4Result<bool> {
        if block_dev.recovery_withdrawn() {
            self.sync_filesystem(block_dev)?;
            if !block_dev.clean_superblock_written() {
                let clean = clean_superblock(self.superblock);
                self.superblock = clean;
                self.superblock_dirty = false;
                write_superblock_home(block_dev, &clean)?;
                block_dev.set_clean_superblock_written(true);
            }
            return Ok(true);
        }
        if !self.superblock.has_journal()
            || !block_dev.is_use_journal()
            || self.superblock.s_last_orphan != 0
        {
            self.sync_filesystem(block_dev)?;
            return Ok(false);
        }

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

        let clean = clean_superblock(self.superblock);
        block_dev.set_recovery_withdrawn(true);
        self.superblock = clean;
        self.superblock_dirty = false;
        write_superblock_home(block_dev, &clean)?;
        block_dev.set_clean_superblock_written(true);
        Ok(true)
    }

    /// Publishes `RECOVER` again, with the state a writable mount keeps,
    /// before a change after a freeze. On failure the change is refused and
    /// the journal still refuses commits, but the volume no longer counts as
    /// frozen, since the write may have reached the medium; the next change
    /// tries again.
    pub(crate) fn thaw<B: BlockIo>(&mut self, block_dev: &mut Jbd2Dev<B>) -> Ext4Result<()> {
        if !block_dev.recovery_withdrawn() {
            return Ok(());
        }
        let mut dirty = self.superblock;
        dirty.s_state &= !Ext4Superblock::EXT4_VALID_FS;
        dirty.s_feature_incompat |= Ext4Superblock::EXT4_FEATURE_INCOMPAT_RECOVER;
        dirty.update_checksum();
        block_dev.set_clean_superblock_written(false);
        write_superblock_home(block_dev, &dirty)?;
        self.superblock = dirty;
        block_dev.set_recovery_withdrawn(false);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BLOCK_SIZE, DeviceCapabilities, DeviceGeometry, Ext4Timestamp, SectorId, mkfs,
        runtime::Clock,
    };

    struct MemoryDevice {
        bytes: Vec<u8>,
    }

    impl BlockIo for MemoryDevice {
        fn write(&mut self, buffer: &[u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
            let start = sector.as_usize()? * BLOCK_SIZE;
            self.bytes
                .get_mut(start..start + buffer.len())
                .ok_or_else(Ext4Error::io)?
                .copy_from_slice(buffer);
            Ok(())
        }

        fn read(&mut self, buffer: &mut [u8], sector: SectorId, _count: u32) -> Ext4Result<()> {
            let start = sector.as_usize()? * BLOCK_SIZE;
            buffer.copy_from_slice(
                self.bytes
                    .get(start..start + buffer.len())
                    .ok_or_else(Ext4Error::io)?,
            );
            Ok(())
        }

        fn geometry(&self) -> DeviceGeometry {
            DeviceGeometry::new(BLOCK_SIZE as u32, (self.bytes.len() / BLOCK_SIZE) as u64)
        }

        fn capabilities(&self) -> DeviceCapabilities {
            DeviceCapabilities {
                flush: true,
                ..DeviceCapabilities::default()
            }
        }

        fn flush(&mut self) -> Ext4Result<()> {
            Ok(())
        }
    }

    impl Clock for MemoryDevice {
        fn now(&self) -> Ext4Result<Ext4Timestamp> {
            Ok(Ext4Timestamp::new(1_700_000_000, 0))
        }
    }

    /// A volume that has a journal, on a device that is not using it, has
    /// nothing to drain: a freeze only commits and the volume stays unfrozen,
    /// whichever of the two conditions holds alone.
    #[test]
    fn a_journal_the_device_is_not_using_is_only_committed() {
        let device = MemoryDevice {
            bytes: vec![0; 16 * 1024 * BLOCK_SIZE],
        };
        let mut journal = Jbd2Dev::initial_jbd2dev(0, device, true);
        mkfs(&mut journal).expect("mkfs");
        let mut filesystem = Ext4FileSystem::mount(&mut journal).expect("mount");
        assert!(filesystem.superblock.has_journal());
        journal.set_journal_use(false).expect("direct writes");

        assert!(!filesystem.freeze(&mut journal).expect("freeze"));
        assert!(!journal.recovery_withdrawn());
    }
}
