//! Registers video device nodes as USB camera snapshots change.

use alloc::{format, sync::Arc, vec::Vec};

use axfs_backends::memory::MemoryFs;
use axfs_ng_vfs::{DeviceId, DirEntry, Reference, SpecialNodeKind, VfsError, VfsResult};

use super::{uvc_camera, video};
use crate::{
    device::DeviceNode,
    pseudofs::{
        SimpleFs,
        usbfs::{UsbDeviceSnapshotInfo, usb_snapshot_is_current},
    },
};

struct CameraSlot {
    snapshot: UsbDeviceSnapshotInfo,
    node: DirEntry,
}

pub(super) struct UvcVideoDir {
    fs: Arc<SimpleFs>,
    slots: ax_sync::Mutex<Vec<Option<CameraSlot>>>,
}

impl UvcVideoDir {
    pub(super) fn new(fs: Arc<SimpleFs>) -> Self {
        Self {
            fs,
            slots: ax_sync::Mutex::new_initialized(Vec::new()),
        }
    }

    pub(super) fn sync(&self, namespace: &MemoryFs, root: &DirEntry) {
        let snapshots = uvc_camera::collect_uvc_snapshots();
        let mut slots = self.slots.lock();
        for (index, slot) in slots.iter_mut().enumerate() {
            let removed = slot.as_ref().is_some_and(|slot| {
                !snapshots
                    .iter()
                    .any(|snapshot| same_camera(snapshot, &slot.snapshot))
            });
            if removed && let Some(slot) = slot.take() {
                let name = format!("video{index}");
                if let Err(error) = namespace.retire_device_node(root, &name, &slot.node)
                    && error != VfsError::NotFound
                {
                    warn!("unable to remove /dev/{name}: {error}");
                }
            }
        }
        for snapshot in snapshots {
            if !usb_snapshot_is_current(&snapshot)
                || slots
                    .iter()
                    .flatten()
                    .any(|slot| same_camera(&snapshot, &slot.snapshot))
            {
                continue;
            }
            let index = slots
                .iter()
                .position(Option::is_none)
                .unwrap_or(slots.len());
            let name = format!("video{index}");
            match self.register(namespace, root, &name, index as u32, &snapshot) {
                Ok(node) => {
                    let slot = Some(CameraSlot { snapshot, node });
                    if index == slots.len() {
                        slots.push(slot);
                    } else {
                        slots[index] = slot;
                    }
                }
                Err(VfsError::AlreadyExists) => {}
                Err(error) => warn!("unable to register /dev/{name}: {error}"),
            }
        }
    }

    fn register(
        &self,
        namespace: &MemoryFs,
        root: &DirEntry,
        name: &str,
        index: u32,
        snapshot: &UsbDeviceSnapshotInfo,
    ) -> VfsResult<DirEntry> {
        let camera = uvc_camera::create_camera_driver(snapshot).map_err(VfsError::from)?;
        let events = camera.event_source();
        let driver: Arc<ax_sync::Mutex<dyn ax_media::V4L2DriverOps>> =
            Arc::new(ax_sync::Mutex::new_initialized(camera));
        let video = ax_media::VideoDevice::new(driver, "uvc");
        let backing = DeviceNode::new(
            self.fs.clone(),
            SpecialNodeKind::CharacterDevice,
            DeviceId::new(81, index),
            Arc::new(video::V4l2DevNode::from_input(video, events)),
        );
        let source = DirEntry::new_special(
            backing,
            SpecialNodeKind::CharacterDevice,
            Reference::new(None, name.into()),
        );
        namespace.install_special_node(root, name, &source)
    }
}

fn same_camera(left: &UsbDeviceSnapshotInfo, right: &UsbDeviceSnapshotInfo) -> bool {
    left.bus_num == right.bus_num
        && left.device_num == right.device_num
        && left.generation == right.generation
        && left.descriptor_blob == right.descriptor_blob
}
