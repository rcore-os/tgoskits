//! Dynamic `/dev/videoX` entries backed by the current usbfs device snapshots.

use alloc::{borrow::Cow, boxed::Box, format, sync::Arc, vec::Vec};

use axfs_ng_vfs::{DeviceId, DirEntry, NamespaceAccess, SpecialNodeKind, VfsError, VfsResult};

use super::{uvc_camera, video};
use crate::{
    device::DeviceNode,
    pseudofs::{
        DirSchema, NodeOpsMux, SimpleDirOps, SimpleFs,
        usbfs::{UsbDeviceSnapshotInfo, usb_snapshot_is_current},
    },
};

/// Keep the static `/dev` entries stable for nested mounts while resolving
/// camera entries against the current USB topology.
pub(super) struct UvcDevRoot {
    static_entries: DirSchema,
    cameras: UvcVideoDir,
}

impl UvcDevRoot {
    pub(super) fn new(static_entries: DirSchema, fs: Arc<SimpleFs>) -> Self {
        Self {
            static_entries,
            cameras: UvcVideoDir::new(fs),
        }
    }
}

impl SimpleDirOps for UvcDevRoot {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        Box::new(
            self.static_entries
                .child_names()
                .chain(self.cameras.child_names()),
        )
    }

    fn prepare_namespace_lookup(&self, name: &str) -> VfsResult<()> {
        if self.static_entries.contains(name) {
            return Ok(());
        }
        if let Some(index) = video_index(name) {
            self.cameras.prepare(index)?;
        }
        Ok(())
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        match self.static_entries.lookup_child(name) {
            Err(VfsError::NotFound) => self.cameras.lookup_prepared(name),
            result => result,
        }
    }

    fn revalidate_child_in(
        &self,
        _access: NamespaceAccess<'_>,
        name: &str,
        expected: &DirEntry,
    ) -> VfsResult<bool> {
        self.cameras.revalidate(name, expected)
    }

    fn is_cacheable(&self) -> bool {
        false
    }

    fn is_cacheable_child(&self, name: &str) -> bool {
        self.static_entries.contains(name)
    }
}

struct CameraSlot {
    snapshot: Arc<UsbDeviceSnapshotInfo>,
    device: Option<Arc<DeviceNode>>,
}

fn video_index(name: &str) -> Option<usize> {
    name.strip_prefix("video")?.parse().ok()
}

struct UvcVideoDir {
    fs: Arc<SimpleFs>,
    // Lock order: preparation -> slots. A transaction only takes `slots`,
    // then briefly consults the USB snapshot lock; it never waits on preparation.
    prepare_lock: ax_sync::Mutex<()>,
    slots: ax_sync::Mutex<Option<Vec<Option<CameraSlot>>>>,
}

impl UvcVideoDir {
    fn new(fs: Arc<SimpleFs>) -> Self {
        Self {
            fs,
            prepare_lock: ax_sync::Mutex::new(()),
            slots: ax_sync::Mutex::new(None),
        }
    }

    // Only the preparer can take or replace the table. Temporarily leaving
    // it unavailable makes concurrent readers retry rather than wait for
    // slot reassignment. The existing index order and first-hole reuse stay intact.
    fn with_refreshed_slots<T>(&self, action: impl FnOnce() -> T) -> T {
        let retired;
        let prepare = self.prepare_lock.lock();
        let snapshots = uvc_camera::collect_uvc_snapshots();
        let mut slots = self.slots.lock().take().unwrap_or_default();
        retired = Self::refresh_slots(&mut slots, snapshots);
        *self.slots.lock() = Some(slots);
        let result = action();
        drop(prepare);
        drop(retired);
        result
    }

    fn refresh_slots(
        slots: &mut Vec<Option<CameraSlot>>,
        snapshots: Vec<UsbDeviceSnapshotInfo>,
    ) -> Vec<CameraSlot> {
        let mut retired = Vec::new();
        for slot in slots.iter_mut() {
            if slot
                .as_ref()
                .is_some_and(|slot| !snapshots.contains(slot.snapshot.as_ref()))
            {
                retired.extend(slot.take());
            }
        }
        for snapshot in snapshots {
            if slots
                .iter()
                .flatten()
                .any(|slot| *slot.snapshot == snapshot)
            {
                continue;
            }
            let new_slot = Some(CameraSlot {
                snapshot: Arc::new(snapshot),
                device: None,
            });
            if let Some(index) = slots.iter().position(Option::is_none) {
                slots[index] = new_slot;
            } else {
                slots.push(new_slot);
            }
        }
        retired
    }

    fn child_names(&self) -> impl Iterator<Item = Cow<'_, str>> {
        let names = self.with_refreshed_slots(|| {
            let slots = self.slots.lock();
            slots
                .iter()
                .flatten()
                .enumerate()
                .filter_map(|(index, slot)| slot.as_ref().map(|_| index))
                .collect::<Vec<_>>()
        });
        names
            .into_iter()
            .map(|index| Cow::Owned(format!("video{index}")))
    }

    fn prepare(&self, index: usize) -> VfsResult<()> {
        self.with_refreshed_slots(|| {
            let snapshot = {
                let slots = self.slots.lock();
                let Some(slot) = Self::slot_at(&slots, index)? else {
                    // The published table has no owner for this index.
                    return Ok(());
                };
                if slot.device.is_some() {
                    return Ok(());
                }
                slot.snapshot.clone()
            };
            let device = self.create_device(index, &snapshot)?;
            if !usb_snapshot_is_current(&snapshot) {
                return Err(VfsError::WouldBlock);
            }
            // No other preparer can change the slot during construction.
            let mut slots = self.slots.lock();
            let slot = slots
                .as_mut()
                .and_then(|slots| slots.get_mut(index))
                .and_then(Option::as_mut)
                .ok_or(VfsError::BadState)?;
            slot.device = Some(device);
            Ok(())
        })
    }

    fn create_device(
        &self,
        index: usize,
        snapshot: &UsbDeviceSnapshotInfo,
    ) -> VfsResult<Arc<DeviceNode>> {
        let camera = uvc_camera::create_camera_driver(snapshot).map_err(VfsError::from)?;
        let events = camera.event_source();
        let driver: Arc<ax_sync::Mutex<dyn ax_media::V4L2DriverOps>> =
            Arc::new(ax_sync::Mutex::new(camera));
        let video = ax_media::VideoDevice::new(driver, "uvc");
        Ok(DeviceNode::new(
            self.fs.clone(),
            SpecialNodeKind::CharacterDevice,
            DeviceId::new(81, index as u32),
            Arc::new(video::V4l2DevNode::from_input(video, events)),
        ))
    }

    fn slot_at(
        slots: &Option<Vec<Option<CameraSlot>>>,
        index: usize,
    ) -> VfsResult<Option<&CameraSlot>> {
        let slots = slots.as_ref().ok_or(VfsError::WouldBlock)?;
        Ok(slots.get(index).and_then(Option::as_ref))
    }

    fn lookup_prepared(&self, name: &str) -> VfsResult<NodeOpsMux> {
        let index = video_index(name).ok_or(VfsError::NotFound)?;
        let slots = self.slots.lock();
        let slot = Self::slot_at(&slots, index)?.ok_or(VfsError::NotFound)?;
        if let Some(device) = &slot.device
            && usb_snapshot_is_current(&slot.snapshot)
        {
            return Ok(device.clone().into_ops());
        }
        Err(VfsError::WouldBlock)
    }

    fn revalidate(&self, name: &str, expected: &DirEntry) -> VfsResult<bool> {
        let Some(index) = video_index(name) else {
            return Ok(false);
        };
        let expected = expected.downcast::<DeviceNode>()?;
        let slots = self.slots.lock();
        Ok(Self::slot_at(&slots, index)?.is_some_and(|slot| {
            slot.device
                .as_ref()
                .is_some_and(|device| Arc::ptr_eq(device, &expected))
                && usb_snapshot_is_current(&slot.snapshot)
        }))
    }
}
