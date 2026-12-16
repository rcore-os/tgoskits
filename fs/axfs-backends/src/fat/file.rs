use alloc::{sync::Arc, vec};
use core::{any::Any, mem, ops::Deref};

use axfs_ng_vfs::{
    FileNode, FilesystemOps, Metadata, MetadataUpdate, NodeFlags, NodeOps, NodeType,
    RegularFileOps, TimestampOps, VfsResult,
};
use fatfs::{Read, Seek, SeekFrom, Write};

use super::{
    FsRef, ff,
    fs::{FatFilesystem, FatFilesystemInner},
    util::{file_metadata, into_vfs_err, update_file_metadata},
};

pub struct FatFileNode {
    pub(super) fs: Arc<FatFilesystem>,
    pub(super) inner: FsRef<ff::File<'static>>,
    inode: u64,
}

impl FatFileNode {
    pub(super) fn into_file_node(fs: Arc<FatFilesystem>, file: ff::File, inode: u64) -> FileNode {
        FileNode::new(Arc::new(Self {
            fs,
            // SAFETY: The node owns the pinned filesystem through its Arc.
            // Drop clears the cursor under the filesystem lock before releasing that Arc.
            inner: FsRef::new(unsafe { mem::transmute::<ff::File, ff::File>(file) }),
            inode,
        }))
    }
}

fn grow_file(fs: &FatFilesystemInner, file: &mut ff::File<'static>, len: u64) -> VfsResult<()> {
    // rust-fatfs does not support growing files directly. We need to
    // pad with zeros manually.
    let mut pos = file.seek(SeekFrom::End(0)).map_err(into_vfs_err)?;
    let block_size = fs.inner.bytes_per_sector() as usize;
    let block = vec![0; block_size];

    while pos < len {
        let write = (block_size - (pos as usize & (block_size - 1))).min((len - pos) as usize);
        file.write(&block[0..write]).map_err(into_vfs_err)?;
        pos += write as u64;
    }
    Ok(())
}

// SAFETY: All cursor and disk operations, including drop, are serialized
// by the owning filesystem mutex. No cursor escapes that guard.
unsafe impl Send for FatFileNode {}

// SAFETY: Shared access follows the same filesystem lock protocol.
unsafe impl Sync for FatFileNode {}

impl NodeOps for FatFileNode {
    fn inode(&self) -> u64 {
        self.inode
    }

    fn metadata(&self) -> VfsResult<Metadata> {
        let fs = self.fs.lock();
        let file = self.inner.borrow(&fs)?;
        Ok(file_metadata(&fs, &file, NodeType::RegularFile, self.inode))
    }

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()> {
        self.apply_metadata_update(update)
    }

    fn filesystem(&self) -> &dyn FilesystemOps {
        self.fs.deref()
    }

    fn len(&self) -> VfsResult<u64> {
        let fs = self.fs.lock();
        let file = self.inner.borrow(&fs)?;
        Ok(file.size().unwrap_or(0) as u64)
    }

    fn sync(&self, _data_only: bool) -> VfsResult<()> {
        let fs = self.fs.lock();
        let mut file = self.inner.borrow_mut(&fs)?;
        file.flush().map_err(into_vfs_err)
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::BLOCKING
    }

    fn timestamp_ops(&self) -> Option<&dyn TimestampOps> {
        Some(self)
    }
}

impl TimestampOps for FatFileNode {
    fn touch_atime(&self, atime: core::time::Duration) -> VfsResult<()> {
        // FAT's accessed-date update leaves `created` (`ctime`) and `modified` (`mtime`) untouched.
        self.apply_metadata_update(MetadataUpdate {
            atime: Some(atime),
            ..Default::default()
        })
    }
}

impl FatFileNode {
    fn apply_metadata_update(&self, update: MetadataUpdate) -> VfsResult<()> {
        // FatFS has no ownership & permission
        let fs = self.fs.lock();
        let mut file = self.inner.borrow_mut(&fs)?;
        update_file_metadata(&mut file, update);
        file.flush().map_err(into_vfs_err)
    }
}

impl RegularFileOps for FatFileNode {
    fn read_at(&self, mut buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let fs = self.fs.lock();
        let mut file = self.inner.borrow_mut(&fs)?;
        file.seek(SeekFrom::Start(offset)).map_err(into_vfs_err)?;

        let mut read = 0;
        loop {
            let n = file.read(buf).map_err(into_vfs_err)?;
            if n == 0 {
                return Ok(read);
            }
            read += n;
            buf = &mut buf[n..];
        }
    }

    fn write_at(&self, mut buf: &[u8], offset: u64) -> VfsResult<usize> {
        let fs = self.fs.lock();
        let mut file = self.inner.borrow_mut(&fs)?;
        if offset > file.size().unwrap_or(0) as u64 {
            grow_file(&fs, &mut file, offset)?;
        }
        file.seek(SeekFrom::Start(offset)).map_err(into_vfs_err)?;

        let mut written = 0;
        loop {
            let n = file.write(buf).map_err(into_vfs_err)?;
            if n == 0 {
                break;
            }
            written += n;
            buf = &buf[n..];
        }
        if written > 0 {
            file.flush().map_err(into_vfs_err)?;
        }
        Ok(written)
    }

    fn append(&self, buf: &[u8]) -> VfsResult<(usize, u64)> {
        let fs = self.fs.lock();
        let mut file = self.inner.borrow_mut(&fs)?;
        file.seek(SeekFrom::End(0)).map_err(into_vfs_err)?;
        let written = file.write(buf).map_err(into_vfs_err)?;
        if written > 0 {
            file.flush().map_err(into_vfs_err)?;
        }
        Ok((written, file.size().unwrap_or(0) as u64))
    }

    fn set_len(&self, len: u64) -> VfsResult<()> {
        let fs = self.fs.lock();
        let mut file = self.inner.borrow_mut(&fs)?;
        if len <= file.size().unwrap_or(0) as u64 {
            file.seek(SeekFrom::Start(len)).map_err(into_vfs_err)?;
            file.truncate().map_err(into_vfs_err)?;
        } else {
            grow_file(&fs, &mut file, len)?;
        }
        file.flush().map_err(into_vfs_err)
    }
}

impl Drop for FatFileNode {
    fn drop(&mut self) {
        let mut filesystem = self.fs.lock();
        // fatfs can flush a file-backed cursor during drop. Keep the owner
        // alive and serialize the flush with all other FAT operations.
        self.inner.replace(&filesystem, None);
        filesystem.release_inode(self.inode);
    }
}
