//! Writable device names backed by the common RAM filesystem.

use alloc::{sync::Arc, vec::Vec};

#[cfg(feature = "usb")]
use ax_lazyinit::OnceLock;
use axfs_backends::memory::{MemoryFs, devtmpfs_with_handle};
use axfs_ng_vfs::{
    CreateAttr, CreateSpec, DirEntry, DirectoryCursor, Filesystem, NodeType, VfsError, VfsResult,
};

use super::{DirMaker, SimpleFs, seed_devfs};
#[cfg(feature = "usb")]
use crate::pseudofs::usbfs;

#[cfg(feature = "usb")]
struct DeviceNamespace {
    filesystem: Filesystem,
    memory: Arc<MemoryFs>,
    usb: Option<usbfs::DevNamespace>,
    #[cfg(feature = "uvc")]
    cameras: super::video_dir::UvcVideoDir,
}

#[cfg(feature = "usb")]
static NAMESPACE: OnceLock<DeviceNamespace> = OnceLock::new();

pub(super) fn create(builder: impl FnOnce(Arc<SimpleFs>) -> DirMaker) -> VfsResult<Filesystem> {
    #[cfg(feature = "usb")]
    let mut usb = None;
    #[cfg(feature = "uvc")]
    let mut cameras = None;
    let seed = seed_devfs(|fs| {
        #[cfg(feature = "usb")]
        {
            usb = usbfs::devtmpfs_namespace(fs.clone());
        }
        #[cfg(feature = "uvc")]
        {
            cameras = Some(super::video_dir::UvcVideoDir::new(fs.clone()));
        }
        builder(fs)
    });
    let (filesystem, memory) = devtmpfs_with_handle();
    install_entries(&memory, &filesystem.root_dir(), &seed.root_dir())?;
    #[cfg(feature = "usb")]
    {
        NAMESPACE.call_once(|| DeviceNamespace {
            filesystem: filesystem.clone(),
            memory,
            usb,
            #[cfg(feature = "uvc")]
            cameras: cameras.expect("device seed creates camera registry"),
        });
        sync();
    }
    Ok(filesystem)
}

#[cfg(feature = "usb")]
pub(super) fn sync() {
    let Some(namespace) = NAMESPACE.get() else {
        return;
    };
    let root = namespace.filesystem.root_dir();
    if let Some(usb) = &namespace.usb {
        usb.sync(&namespace.memory, &root);
    }
    #[cfg(feature = "uvc")]
    namespace.cameras.sync(&namespace.memory, &root);
}

fn install_entries(memory: &MemoryFs, target: &DirEntry, source: &DirEntry) -> VfsResult<()> {
    let source = source.as_dir()?;
    let target_dir = target.as_dir()?;
    let mut names = Vec::new();
    source.read_dir(DirectoryCursor::START, &mut |name: &[u8], _, _, _| {
        if name != b"." && name != b".." {
            names.push(name.to_vec());
        }
        true
    })?;
    for name in names {
        let name = core::str::from_utf8(&name).map_err(|_| VfsError::InvalidData)?;
        let entry = source.lookup(name)?;
        let metadata = entry.metadata()?;
        if entry.special_kind().is_some() {
            memory.install_special_node(target, name, &entry)?;
            continue;
        }
        let attr = CreateAttr::new(metadata.mode, metadata.uid, metadata.gid);
        match metadata.node_type {
            NodeType::Directory => {
                let child = target_dir.create(name, CreateSpec::Directory, attr)?;
                install_entries(memory, &child, &entry)?;
            }
            NodeType::Symlink => {
                target_dir.create(
                    name,
                    CreateSpec::Symlink {
                        target: &entry.read_link()?,
                    },
                    attr,
                )?;
            }
            _ => return Err(VfsError::OperationNotSupported),
        }
    }
    Ok(())
}
