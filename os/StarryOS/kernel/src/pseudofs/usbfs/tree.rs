use alloc::{borrow::Cow, boxed::Box, sync::Arc, vec::Vec};

use axfs_ng_vfs::{
    DirEntry, NamespaceAccess, NodeFlags, NodeOps, SpecialNodeKind, VfsError, VfsResult,
};

use super::{
    descriptor::{
        USBDEVFS_CAP_BULK_CONTINUATION, USBDEVFS_CONNECTINFO, USBDEVFS_CONTROL,
        USBDEVFS_GET_CAPABILITIES, UsbdevfsConnectInfo, bus_name, device_name,
        parse_numeric_component, usb_device_id,
    },
    manager::UsbFsManager,
};
use crate::{
    device::{DeviceDriver, DeviceNode},
    mm::VmMutPtr,
    pseudofs::{NodeOpsMux, SimpleDir, SimpleDirOps, SimpleFs},
};

pub(super) struct UsbRootDir {
    pub(super) fs: Arc<SimpleFs>,
    pub(super) manager: Arc<UsbFsManager>,
}

impl SimpleDirOps for UsbRootDir {
    fn revalidate_child_in(
        &self,
        _: NamespaceAccess<'_>,
        name: &str,
        expected: &DirEntry,
    ) -> VfsResult<bool> {
        let Ok(bus) = expected.downcast::<SimpleDir<UsbBusDir>>() else {
            return Ok(false);
        };
        let bus = bus.operations();
        // Bus numbers belong to the fixed host set of one manager.
        Ok(Arc::ptr_eq(&self.manager, &bus.manager)
            && parse_numeric_component(name) == Some(bus.bus_num)
            && self.manager.bus_numbers().contains(&bus.bus_num))
    }

    fn is_cacheable(&self) -> bool {
        false
    }

    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        let mut names = self
            .manager
            .bus_numbers()
            .into_iter()
            .map(bus_name)
            .collect::<Vec<_>>();
        names.sort();
        Box::new(names.into_iter().map(Cow::Owned))
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let Some(bus_num) = parse_numeric_component(name) else {
            return Err(VfsError::NotFound);
        };
        if !self.manager.bus_numbers().contains(&bus_num) {
            return Err(VfsError::NotFound);
        }

        let fs = self.fs.clone();
        let manager = self.manager.clone();
        Ok(NodeOpsMux::Dir(SimpleDir::new_maker(
            fs.clone(),
            Arc::new(UsbBusDir {
                fs,
                manager,
                bus_num,
            }),
        )))
    }
}

struct UsbBusDir {
    fs: Arc<SimpleFs>,
    manager: Arc<UsbFsManager>,
    bus_num: u8,
}

impl SimpleDirOps for UsbBusDir {
    fn revalidate_child_in(
        &self,
        _: NamespaceAccess<'_>,
        name: &str,
        expected: &DirEntry,
    ) -> VfsResult<bool> {
        let Some(binding) = expected.user_data().get::<super::UsbBinding>() else {
            return Ok(false);
        };
        Ok(binding.bus == self.bus_num
            && Some(binding.device) == parse_numeric_component(name)
            && binding.current(&self.manager).is_some())
    }

    fn is_cacheable(&self) -> bool {
        false
    }

    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        let mut names = self
            .manager
            .device_numbers(self.bus_num)
            .into_iter()
            .map(device_name)
            .collect::<Vec<_>>();
        names.sort();
        Box::new(names.into_iter().map(Cow::Owned))
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let Some(device_num) = parse_numeric_component(name) else {
            return Err(VfsError::NotFound);
        };
        let (snapshot, generation) = self
            .manager
            .device_snapshot_with_generation(self.bus_num, device_num)
            .ok_or(VfsError::NotFound)?;

        let node = DeviceNode::new(
            self.fs.clone(),
            SpecialNodeKind::CharacterDevice,
            usb_device_id(self.bus_num, device_num),
            Arc::new(UsbDeviceOps {
                manager: self.manager.clone(),
                bus_num: self.bus_num,
                device_num,
                generation,
            }),
        );
        node.inode_user_data()
            .expect("device owns inode data")
            .lock()
            .insert(super::UsbBinding::new(&snapshot, generation));
        Ok(node.into_ops())
    }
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
