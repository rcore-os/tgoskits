//! Keep directory traversal state with the open description. The public cursor
//! is still a logical entry number, including the synthetic dot entries.
use super::*;

#[derive(Clone, Copy)]
pub(in crate::squashfs) struct DirectoryReader {
    inode: u64,
    next: u64,
    position: Position,
    remaining: u64,
    group_left: u32,
    child_block: u64,
    base_inode: u32,
}

impl Image {
    pub(in crate::squashfs) fn directory_reader(
        &self,
        inode: &Inode,
    ) -> VfsResult<DirectoryReader> {
        let InodeData::Directory { block, offset, .. } = inode.data else {
            return Err(VfsError::NotADirectory);
        };
        let reference = u64::from(block) << 16 | u64::from(offset);
        Ok(DirectoryReader {
            inode: inode.metadata.inode,
            next: 0,
            position: Self::entry_position(self.directory_table, self.id_table, reference)?,
            remaining: inode.metadata.size.checked_sub(3).ok_or(CORRUPT)?,
            group_left: 0,
            child_block: 0,
            base_inode: 0,
        })
    }

    pub(in crate::squashfs) fn directory(
        &self,
        inode: &Inode,
        visit: impl FnMut(DirectoryEntry) -> bool,
    ) -> VfsResult<()> {
        self.directory_reader(inode)?.visit(self, inode, 0, visit)
    }
}

impl DirectoryReader {
    pub(in crate::squashfs) fn visit(
        &mut self,
        image: &Image,
        inode: &Inode,
        skip: u64,
        mut visit: impl FnMut(DirectoryEntry) -> bool,
    ) -> VfsResult<()> {
        if self.inode != inode.metadata.inode {
            return Err(VfsError::InvalidInput);
        }
        if skip < self.next {
            *self = image.directory_reader(inode)?;
        }
        while self.remaining != 0 || self.group_left != 0 {
            // A full sink or an I/O error must leave the next record available.
            let mut candidate = *self;
            let entry = candidate.read_entry(image)?;
            if self.next >= skip && !visit(entry) {
                break;
            }
            *self = candidate;
        }
        Ok(())
    }

    fn read_entry(&mut self, image: &Image) -> VfsResult<DirectoryEntry> {
        if self.group_left == 0 {
            self.read_group(image)?;
        }
        let mut entry = [0; 8];
        self.read(image, &mut entry)?;
        let name_len = usize::from(le16(&entry, 6)) + 1;
        if name_len > 256 {
            return Err(CORRUPT);
        }
        let mut name = vec![0; name_len];
        self.read(image, &mut name)?;
        if name.iter().any(|byte| matches!(byte, b'/' | 0))
            || matches!(name.as_slice(), b"." | b"..")
        {
            return Err(CORRUPT);
        }
        let delta = i32::from(le16(&entry, 2) as i16);
        let inode = self.base_inode.checked_add_signed(delta).ok_or(CORRUPT)?;
        if inode == 0 || inode > image.inode_count {
            return Err(CORRUPT);
        }
        self.group_left -= 1;
        self.next += 1;
        Ok(DirectoryEntry {
            name,
            reference: self.child_block | u64::from(le16(&entry, 0)),
            inode,
            kind: inode_kind(le16(&entry, 4))?,
        })
    }

    fn read_group(&mut self, image: &Image) -> VfsResult<()> {
        let mut header = [0; 12];
        self.read(image, &mut header)?;
        let count = le32(&header, 0);
        if count >= 256 {
            return Err(CORRUPT);
        }
        self.group_left = count + 1;
        self.child_block = u64::from(le32(&header, 4)) << 16;
        self.base_inode = le32(&header, 8);
        Ok(())
    }

    fn read(&mut self, image: &Image, out: &mut [u8]) -> VfsResult<()> {
        self.remaining = self
            .remaining
            .checked_sub(out.len() as u64)
            .ok_or(CORRUPT)?;
        image.metadata(&mut self.position, out)
    }
}
