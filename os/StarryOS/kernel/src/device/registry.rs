use alloc::{collections::BTreeMap, sync::Arc};

use axfs_ng_vfs::{DeviceId, Location, SpecialNodeKind, VfsError, VfsResult};

use super::{DeviceDriver, ScopedDriver};
use crate::sync::Mutex;

/// Registry of character-device drivers with a system-wide device number.
struct DeviceRegistry {
    character: Mutex<BTreeMap<DeviceId, Arc<dyn DeviceDriver>>>,
    block: Mutex<BTreeMap<DeviceId, Arc<dyn BlockDeviceDriver>>>,
}

static DEVICES: DeviceRegistry = DeviceRegistry {
    character: Mutex::new(BTreeMap::new()),
    block: Mutex::new(BTreeMap::new()),
};

pub(crate) fn register_char(id: DeviceId, driver: Arc<dyn DeviceDriver>) -> VfsResult<()> {
    insert_driver(&DEVICES.character, id, driver)
}

pub(crate) trait BlockDeviceDriver: DeviceDriver {
    #[cfg(any(feature = "ext4", feature = "fat"))]
    fn mount(
        self: Arc<Self>,
        source: Location,
        kind: ax_fs_ng::BlockFilesystemType,
        readonly: bool,
    ) -> VfsResult<axfs_ng_vfs::Filesystem>;
}

pub(crate) fn register_block(id: DeviceId, driver: Arc<dyn BlockDeviceDriver>) -> VfsResult<()> {
    insert_driver(&DEVICES.block, id, driver)
}

fn insert_driver<T: ?Sized>(
    registry: &Mutex<BTreeMap<DeviceId, Arc<T>>>,
    id: DeviceId,
    driver: Arc<T>,
) -> VfsResult<()> {
    use alloc::collections::btree_map::Entry;
    let mut devices = registry.lock();
    let Entry::Vacant(entry) = devices.entry(id) else {
        return Err(VfsError::AlreadyExists);
    };
    entry.insert(driver);
    Ok(())
}

#[cfg(any(feature = "ext4", feature = "fat"))]
pub(crate) fn lookup_block(id: DeviceId) -> VfsResult<Arc<dyn BlockDeviceDriver>> {
    DEVICES
        .block
        .lock()
        .get(&id)
        .cloned()
        .ok_or(VfsError::NoSuchDevice)
}

/// Resolves a driver for the opened inode. Devices created by a kernel
/// filesystem can carry instance-local state, such as a private devpts.
pub(crate) fn driver_at(location: &Location) -> VfsResult<Arc<dyn DeviceDriver>> {
    if let Some(driver) = location.user_data().get::<ScopedDriver>() {
        return Ok(driver.0.clone());
    }
    let metadata = location.metadata()?;
    let driver = match location.entry().special_kind() {
        Some(SpecialNodeKind::CharacterDevice) => {
            DEVICES.character.lock().get(&metadata.rdev).cloned()
        }
        Some(SpecialNodeKind::BlockDevice) => DEVICES
            .block
            .lock()
            .get(&metadata.rdev)
            .cloned()
            .map(|driver| driver as Arc<dyn DeviceDriver>),
        _ => None,
    };
    driver.ok_or(VfsError::NoSuchDeviceOrAddress)
}
