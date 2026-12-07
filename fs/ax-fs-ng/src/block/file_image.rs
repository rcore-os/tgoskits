//! Filesystem images served through an owned file backend.

use alloc::string::{String, ToString};

use axfs_ng_vfs::{VfsError, VfsResult};

use super::FsBlockDevice;
use crate::{BlockError, BlockResult, file::FileBackend};

const SECTOR_SIZE: usize = 512;

pub(crate) struct FileImageDevice {
    // An opened backend retains the source binding even after a lazy detach.
    backend: FileBackend,
    name: String,
    num_blocks: u64,
    read_only: bool,
}

impl FileImageDevice {
    pub(crate) fn new(backend: FileBackend, read_only: bool) -> VfsResult<Self> {
        let num_blocks = backend.len()? / SECTOR_SIZE as u64;
        if num_blocks == 0 {
            return Err(VfsError::InvalidInput);
        }
        let name = backend.location().absolute_path()?.to_string();
        let backend = backend.into_private_backing()?;
        Ok(Self {
            backend,
            name,
            num_blocks,
            read_only,
        })
    }

    fn byte_offset(&self, block: u64, len: usize) -> BlockResult<u64> {
        if !len.is_multiple_of(SECTOR_SIZE) {
            return Err(BlockError::InvalidRequest);
        }
        let blocks = (len / SECTOR_SIZE) as u64;
        let end = block
            .checked_add(blocks)
            .ok_or(BlockError::InvalidRequest)?;
        if end > self.num_blocks {
            return Err(BlockError::InvalidRequest);
        }
        block
            .checked_mul(SECTOR_SIZE as u64)
            .ok_or(BlockError::InvalidRequest)
    }
}

impl FsBlockDevice for FileImageDevice {
    fn name(&self) -> &str {
        &self.name
    }

    fn num_blocks(&self) -> u64 {
        self.num_blocks
    }

    fn block_size(&self) -> usize {
        SECTOR_SIZE
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn read_block(&mut self, block: u64, buf: &mut [u8]) -> BlockResult {
        let offset = self.byte_offset(block, buf.len())?;
        let len = buf.len();
        let read = self
            .backend
            .read_at(buf, offset)
            .map_err(|_| BlockError::Io)?;
        if read != len {
            return Err(BlockError::Io);
        }
        Ok(())
    }

    fn write_block(&mut self, block: u64, buf: &[u8]) -> BlockResult {
        if self.read_only {
            return Err(BlockError::Unsupported);
        }
        let offset = self.byte_offset(block, buf.len())?;
        let written = self
            .backend
            .write_at(buf, offset)
            .map_err(|_| BlockError::Io)?;
        if written != buf.len() {
            return Err(BlockError::Io);
        }
        Ok(())
    }

    fn flush(&mut self) -> BlockResult {
        self.backend.sync(false).map_err(|_| BlockError::Io)
    }
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;

    use axfs_ng_vfs::{CreateAttr, CreateSpec, Mountpoint, NodePermission};

    use super::*;
    use crate::{file::CachedFile, os::memory::test_support::with_test_page_provider};

    #[test]
    fn image_io_preserves_cache_while_releasing_its_source_mount_tree() {
        with_test_page_provider(true, |_| {
            let filesystem = crate::test_memory::tmpfs();
            let filesystem_owner = filesystem.downgrade();
            let source_mount = Mountpoint::new_root(&filesystem);
            let source_tree = Arc::downgrade(&source_mount);
            let root = source_mount.root_location();
            let directory = root
                .create(
                    "images",
                    CreateSpec::Directory,
                    CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0),
                )
                .unwrap();
            let location = directory
                .create(
                    "disk",
                    CreateSpec::Regular,
                    CreateAttr::new(NodePermission::from_bits_truncate(0o600), 0, 0),
                )
                .unwrap();
            let cached = CachedFile::get_or_create(location).unwrap();
            cached.write_at(&[0x31; SECTOR_SIZE][..], 0).unwrap();
            let peer = cached.clone();
            let mut image = FileImageDevice::new(FileBackend::Cached(cached), false).unwrap();
            assert_eq!(image.name(), "/images/disk");

            peer.write_at(&b"shared"[..], 7).unwrap();
            let mut bytes = [0; SECTOR_SIZE];
            image.read_block(0, &mut bytes).unwrap();
            assert_eq!(&bytes[7..13], b"shared");
            image.write_block(0, &[0x52; SECTOR_SIZE]).unwrap();
            peer.read_at(&mut bytes[..], 0).unwrap();
            assert_eq!(bytes, [0x52; SECTOR_SIZE]);

            drop(peer);
            drop(directory);
            drop(root);
            drop(source_mount);
            drop(filesystem);
            assert!(source_tree.upgrade().is_none());
            assert!(filesystem_owner.is_alive());

            image.read_block(0, &mut bytes).unwrap();
            assert_eq!(bytes, [0x52; SECTOR_SIZE]);
            drop(image);
            assert!(!filesystem_owner.is_alive());
        });
    }
}
