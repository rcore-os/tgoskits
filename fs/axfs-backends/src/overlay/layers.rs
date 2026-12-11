//! Private layer construction. Once mounted, these layers use the same
//! namespace, backing, and mutation machinery as borrowed layers.

use axfs_ng_vfs::{
    CreateAttr, CreateSpec, Filesystem, Location, Mountpoint, NodePermission, VfsError, VfsResult,
    path::ValidatedName,
};

use super::{OPAQUE_MARKER_NAME, OverlayOptions, build_overlayfs, copy_up::open_write};

/// Creates an overlay with privately owned tmpfs layers and an opaque upper.
pub fn private_opaque_tmpfs(
    lower_files: &[(&str, &[u8])],
    upper_files: &[(&str, &[u8])],
) -> VfsResult<Filesystem> {
    private_layers(lower_files, upper_files, true)
}

/// Creates an overlay with privately owned, seeded tmpfs layers.
pub fn private_tmpfs(
    lower_files: &[(&str, &[u8])],
    upper_files: &[(&str, &[u8])],
) -> VfsResult<Filesystem> {
    private_layers(lower_files, upper_files, false)
}

fn private_layers(
    lower_files: &[(&str, &[u8])],
    upper_files: &[(&str, &[u8])],
    opaque: bool,
) -> VfsResult<Filesystem> {
    let root = Mountpoint::new_root(&crate::memory::tmpfs()).root_location();
    let lower = Mountpoint::new_root(&crate::memory::tmpfs()).root_location();
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0);
    let upper = root.create("upper", CreateSpec::Directory, attr)?;
    let work = root.create("work", CreateSpec::Directory, attr)?;
    populate(&lower, lower_files)?;
    populate(&upper, upper_files)?;
    lower.mountpoint().set_readonly(true)?;
    if opaque {
        upper.create(OPAQUE_MARKER_NAME, CreateSpec::Regular, attr)?;
    }
    build_overlayfs(
        root.mountpoint().domain(),
        OverlayOptions {
            lower_dirs: alloc::vec![lower],
            upper_dir: Some(upper),
            work_dir: Some(work),
        },
        true,
    )
}

fn populate(dir: &Location, files: &[(&str, &[u8])]) -> VfsResult<()> {
    let attr = CreateAttr::new(NodePermission::from_bits_truncate(0o644), 0, 0);
    for &(name, mut bytes) in files {
        ValidatedName::parse(name)?;
        if name == OPAQUE_MARKER_NAME {
            return Err(VfsError::InvalidInput);
        }
        let file = open_write(dir.create(name, CreateSpec::Regular, attr)?)?;
        let mut offset = 0;
        while !bytes.is_empty() {
            let n = file.write_at(bytes, offset)?;
            if n == 0 {
                return Err(VfsError::Io);
            }
            bytes = &bytes[n..];
            offset += n as u64;
        }
    }
    Ok(())
}
