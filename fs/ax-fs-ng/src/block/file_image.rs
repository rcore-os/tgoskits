//! Filesystem images served through an owned file backend.

use alloc::string::{String, ToString};

use axfs_ng_vfs::{VfsError, VfsResult};

use super::FsBlockDevice;
use crate::{
    BlockError, BlockResult,
    file::{FileBackend, NativeLoopEndpoint},
};

const SECTOR_SIZE: usize = 512;

pub(crate) struct FileImageDevice {
    // An opened backend retains the source binding even after a lazy detach.
    backend: FileBackend,
    native: Option<NativeLoopEndpoint>,
    name: String,
    num_blocks: u64,
    read_only: bool,
}

impl FileImageDevice {
    pub(crate) fn new(backend: FileBackend, read_only: bool) -> VfsResult<Self> {
        Self::new_with_endpoint(backend, None, read_only)
    }

    /// The original opened backend retains DeviceOpen; only the producer-bound
    /// endpoint performs data I/O. The caller has matched it to the live binding.
    pub(crate) fn new_resident_loop(
        backend: FileBackend,
        endpoint: NativeLoopEndpoint,
        read_only: bool,
    ) -> VfsResult<Self> {
        Self::new_with_endpoint(backend, Some(endpoint), read_only)
    }

    fn new_with_endpoint(
        backend: FileBackend,
        native: Option<NativeLoopEndpoint>,
        read_only: bool,
    ) -> VfsResult<Self> {
        let num_blocks = native
            .as_ref()
            .map_or_else(|| backend.len(), NativeLoopEndpoint::len)?
            / SECTOR_SIZE as u64;
        if num_blocks == 0 {
            return Err(VfsError::InvalidInput);
        }
        let name = backend.location().absolute_path()?.to_string();
        Ok(Self {
            backend,
            native,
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
    fn namespace_independent_io(&self) -> bool {
        self.native.is_some()
    }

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
        let read = match &self.native {
            Some(endpoint) => endpoint.read_at(buf, offset),
            None => self.backend.read_at(buf, offset),
        }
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
        let written = match &self.native {
            Some(endpoint) => endpoint.write_at(buf, offset),
            None => self.backend.write_at(buf, offset),
        }
        .map_err(|_| BlockError::Io)?;
        if written != buf.len() {
            return Err(BlockError::Io);
        }
        Ok(())
    }

    fn flush(&mut self) -> BlockResult {
        match &self.native {
            Some(endpoint) => endpoint.sync(false),
            None => self.backend.sync(false),
        }
        .map_err(|_| BlockError::Io)
    }
}

#[cfg(all(test, feature = "native-resident", not(target_os = "none")))]
mod tests {
    use ax_runtime as _;
    use axfs_ng_vfs::{CreateAttr, CreateSpec, Mountpoint, NodePermission};
    use axfs_ramfs::{MemoryFs, MemoryKind};

    use super::*;
    use crate::file::{CachedFile, resident_file};

    #[test]
    fn only_the_proven_loop_route_is_independent_and_keeps_block_io_semantics() {
        let (fs, _) = MemoryFs::create_with_ordered_names(
            crate::filesystem_domain(),
            MemoryKind::Ramfs,
            resident_file,
        );
        let root = Mountpoint::new_root(&fs).root_location();
        let file = root
            .create(
                "image",
                CreateSpec::Regular,
                CreateAttr::new(NodePermission::from_bits_truncate(0o600), 0, 0),
            )
            .unwrap();
        let backend = FileBackend::Cached(CachedFile::get_or_create(file).unwrap());
        backend.set_len(4096).unwrap();
        let binding = backend.resident_loop_binding(false).unwrap();
        let ordinary = FileImageDevice::new(backend.clone(), false).unwrap();
        assert!(!ordinary.namespace_independent_io());
        let mut device =
            FileImageDevice::new_resident_loop(backend.clone(), binding.endpoint(), false).unwrap();
        assert!(device.namespace_independent_io());
        assert!(matches!(device.fork_io(), Err(BlockError::Unsupported)));
        let bytes = [0x5a; 512];
        device.write_block(0, &bytes).unwrap();
        let mut read = [0; 512];
        device.read_block(0, &mut read).unwrap();
        assert_eq!(read, bytes);
        backend.read_at(&mut read[..], 0).unwrap();
        assert_eq!(read, bytes);
        assert!(matches!(
            device.read_block(8, &mut read),
            Err(BlockError::InvalidRequest)
        ));
        device.flush().unwrap();

        let mut readonly =
            FileImageDevice::new_resident_loop(backend, binding.endpoint(), true).unwrap();
        assert!(matches!(
            readonly.write_block(0, &bytes),
            Err(BlockError::Unsupported)
        ));
        binding.publish_state(true, false);
        assert!(matches!(device.write_block(0, &bytes), Err(BlockError::Io)));
        device.read_block(0, &mut read).unwrap();
        assert_eq!(read, bytes);
        binding.publish_state(false, true);
        assert!(matches!(
            device.read_block(0, &mut read),
            Err(BlockError::Io)
        ));
        assert!(matches!(device.flush(), Err(BlockError::Io)));
    }
}
