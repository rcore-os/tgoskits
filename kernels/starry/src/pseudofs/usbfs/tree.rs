//! Publishes live USB device names without replacing user-owned entries.

use alloc::{string::String, sync::Arc, vec::Vec};

use axfs_backends::memory::MemoryFs;
use axfs_ng_vfs::{
    CreateAttr, CreateSpec, DirEntry, NodeFlags, NodePermission, Reference, SpecialNodeKind,
    VfsError, VfsResult,
};

use super::{
    descriptor::{
        USBDEVFS_CAP_BULK_CONTINUATION, USBDEVFS_CONNECTINFO, USBDEVFS_CONTROL,
        USBDEVFS_GET_CAPABILITIES, UsbdevfsConnectInfo, bus_name, device_name, usb_device_id,
    },
    manager::UsbFsManager,
};
use crate::{
    device::{DeviceDriver, DeviceNode},
    mm::VmMutPtr,
    pseudofs::SimpleFs,
};

struct RegisteredDevice {
    bus: u8,
    device: u8,
    generation: u64,
    parent: DirEntry,
    node: DirEntry,
    name: String,
}

/// Owns registrations created from the USB manager's authoritative snapshots.
pub(in crate::pseudofs) struct DevNamespace {
    fs: Arc<SimpleFs>,
    manager: Arc<UsbFsManager>,
    registered: ax_sync::Mutex<Vec<RegisteredDevice>>,
}

impl DevNamespace {
    pub(super) fn new(fs: Arc<SimpleFs>, manager: Arc<UsbFsManager>) -> Self {
        Self {
            fs,
            manager,
            registered: ax_sync::Mutex::new_initialized(Vec::new()),
        }
    }

    pub(in crate::pseudofs) fn sync(&self, memory: &MemoryFs, root: &DirEntry) {
        if let Err(error) = self.sync_nodes(memory, root) {
            warn!("unable to update USB device names: {error}");
        }
    }

    fn sync_nodes(&self, memory: &MemoryFs, root: &DirEntry) -> VfsResult<()> {
        let mut desired = Vec::new();
        let bus_root = ensure_directory(root, "bus")?;
        let usb_root = ensure_directory(&bus_root, "usb")?;
        for bus in self.manager.bus_numbers() {
            let parent = ensure_directory(&usb_root, &bus_name(bus))?;
            for device in self.manager.device_numbers(bus) {
                if let Some((_, generation)) =
                    self.manager.device_snapshot_with_generation(bus, device)
                {
                    desired.push((bus, device, generation, parent.clone()));
                }
            }
        }
        // This sleepable lock serializes refreshes only. Filesystem namespace
        // locks remain inside the RAM backend, and no USB manager lock is held.
        let mut registered = self.registered.lock();
        let mut index = 0;
        while index < registered.len() {
            let old = &registered[index];
            if desired.iter().any(|(bus, device, generation, parent)| {
                *bus == old.bus
                    && *device == old.device
                    && *generation == old.generation
                    && parent.inode() == old.parent.inode()
            }) {
                index += 1;
                continue;
            }
            let old = registered.swap_remove(index);
            match memory.retire_device_node(&old.parent, &old.name, &old.node) {
                Ok(()) | Err(VfsError::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        for (bus, device, generation, parent) in desired {
            if registered.iter().any(|old| {
                old.bus == bus
                    && old.device == device
                    && old.generation == generation
                    && old.parent.inode() == parent.inode()
            }) {
                continue;
            }
            let name = device_name(device);
            let driver = Arc::new(UsbDeviceOps {
                manager: self.manager.clone(),
                bus_num: bus,
                device_num: device,
                generation,
            });
            let source = DirEntry::new_special(
                DeviceNode::new(
                    self.fs.clone(),
                    SpecialNodeKind::CharacterDevice,
                    usb_device_id(bus, device),
                    driver,
                ),
                SpecialNodeKind::CharacterDevice,
                Reference::new(None, name.clone()),
            );
            match memory.install_special_node(&parent, &name, &source) {
                Ok(node) => registered.push(RegisteredDevice {
                    bus,
                    device,
                    generation,
                    parent,
                    node,
                    name,
                }),
                Err(VfsError::AlreadyExists) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

fn ensure_directory(parent: &DirEntry, name: &str) -> VfsResult<DirEntry> {
    let directory = parent.as_dir()?;
    let entry = match directory.create(
        name,
        CreateSpec::Directory,
        CreateAttr::new(NodePermission::from_bits_truncate(0o755), 0, 0),
    ) {
        Ok(entry) => entry,
        Err(VfsError::AlreadyExists) => directory.lookup(name)?,
        Err(error) => return Err(error),
    };
    entry.as_dir()?;
    Ok(entry)
}

pub(super) struct UsbDeviceOps {
    pub(super) manager: Arc<UsbFsManager>,
    pub(super) bus_num: u8,
    pub(super) device_num: u8,
    pub(super) generation: u64,
}

impl DeviceDriver for UsbDeviceOps {
    fn open_file(
        &self,
        _current: &crate::task::UserTaskRef,
        file: ax_fs_ng::File,
        flags: u32,
    ) -> crate::StarryResult<crate::device::DeviceOpenAction> {
        super::open_usbfs_file(self, file, flags).map(crate::device::DeviceOpenAction::Session)
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        let (snapshot, generation) = self
            .manager
            .device_snapshot_with_generation(self.bus_num, self.device_num)
            .ok_or(VfsError::NotFound)?;
        if generation != self.generation {
            return Err(VfsError::NotFound);
        }
        let offset = offset as usize;
        if offset >= snapshot.descriptor_blob.len() {
            return Ok(0);
        }
        let data = &snapshot.descriptor_blob[offset..];
        let len = data.len().min(buf.len());
        buf[..len].copy_from_slice(&data[..len]);
        Ok(len)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> VfsResult<usize> {
        Err(VfsError::InvalidInput)
    }

    fn ioctl(&self, current: &crate::task::UserTaskRef, cmd: u32, arg: usize) -> VfsResult<usize> {
        let (snapshot, generation) = self
            .manager
            .device_snapshot_with_generation(self.bus_num, self.device_num)
            .ok_or(VfsError::NotFound)?;
        if generation != self.generation {
            return Err(VfsError::NotFound);
        }
        match cmd {
            USBDEVFS_CONNECTINFO => {
                (arg as *mut UsbdevfsConnectInfo)
                    .vm_write(
                        current,
                        UsbdevfsConnectInfo {
                            devnum: snapshot.device_num as u32,
                            slow: 0,
                            _padding: [0; 3],
                        },
                    )
                    .map_err(|error| VfsError::from(crate::StarryError::from(error)))?;
                Ok(0)
            }
            USBDEVFS_GET_CAPABILITIES => {
                (arg as *mut u32)
                    .vm_write(current, USBDEVFS_CAP_BULK_CONTINUATION)
                    .map_err(|error| VfsError::from(crate::StarryError::from(error)))?;
                Ok(0)
            }
            USBDEVFS_CONTROL => self
                .manager
                .snapshot_device_ioctl(
                    current,
                    self.bus_num,
                    self.device_num,
                    self.generation,
                    cmd,
                    arg,
                )
                .map_err(Into::into),
            _ => Err(VfsError::Unsupported),
        }
    }

    fn flags(&self) -> NodeFlags {
        NodeFlags::NON_CACHEABLE | NodeFlags::STREAM
    }
}
