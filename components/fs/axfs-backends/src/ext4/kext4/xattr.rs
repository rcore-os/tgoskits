//! Translate the VFS namespace policy. The shared engine owns all encoding.
use alloc::vec::Vec;

use ::kext4::{Operation, Output};
use axfs_ng_vfs::{VfsError, VfsResult, XattrOps, XattrSetMode};

use super::Inode;

impl XattrOps for Inode {
    fn get_xattr(&self, name: &[u8]) -> VfsResult<Vec<u8>> {
        validate(name, true)?;
        let Output::Data(data) = self.fs().run(Operation::GetXattr {
            ino: self.number(),
            name: name.to_vec(),
        })?
        else {
            return Err(VfsError::Io);
        };
        Ok(data)
    }
    fn list_xattrs(&self) -> VfsResult<Vec<Vec<u8>>> {
        let Output::Data(data) = self.fs().run(Operation::ListXattr { ino: self.number() })? else {
            return Err(VfsError::Io);
        };
        Ok(data
            .split(|b| *b == 0)
            .filter(|name| name.starts_with(b"user."))
            .map(<[u8]>::to_vec)
            .collect())
    }

    fn set_xattr(&self, name: &[u8], value: &[u8], mode: XattrSetMode) -> VfsResult<()> {
        self.change_xattr(name, Some(value), mode)
    }

    fn remove_xattr(&self, name: &[u8]) -> VfsResult<()> {
        self.change_xattr(name, None, XattrSetMode::Replace)
    }
}

impl Inode {
    fn change_xattr(&self, name: &[u8], value: Option<&[u8]>, mode: XattrSetMode) -> VfsResult<()> {
        validate(name, false)?;
        super::wait(self.access_file(Operation::SetXattr {
            ino: self.number(),
            name: name.to_vec(),
            value: value.map(<[u8]>::to_vec),
            create: mode == XattrSetMode::Create,
            replace: mode == XattrSetMode::Replace,
        }))?;
        Ok(())
    }
}

fn validate(name: &[u8], read: bool) -> VfsResult<()> {
    let component = match name.strip_prefix(b"user.") {
        Some(key) => key,
        None if read => name
            .strip_prefix(b"security.")
            .ok_or(VfsError::OperationNotSupported)?,
        None => return Err(VfsError::OperationNotSupported),
    };
    if component.is_empty() || component.contains(&0) {
        return Err(VfsError::InvalidInput);
    }
    Ok(())
}
