use alloc::{collections::BTreeMap, sync::Arc};

use ax_fs_ng::vfs::OpenedFileIo;
use axfs_ng_vfs::{DeviceId, Location, NodeFlags, SpecialNodeKind, VfsError, VfsResult};
use axpoll::Pollable;
use inherit_methods_macro::inherit_methods;

use crate::{pseudofs::DeviceOps, sync::Mutex};

pub(crate) struct ScopedDriver(pub(crate) Arc<dyn DeviceOps>);

#[inherit_methods(from = "self.0")]
impl Pollable for ScopedDriver {
    fn poll(&self) -> axpoll::IoEvents;
    unsafe fn register_shared(
        &self,
        sink: &mut dyn axpoll::SharedRegistrationSink,
        events: axpoll::IoEvents,
    );
    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        events: axpoll::IoEvents,
    );
}

/// Registry of character-device drivers with a system-wide device number.
static CHAR_DEVICES: Mutex<BTreeMap<u64, Arc<dyn DeviceOps>>> = Mutex::new(BTreeMap::new());
static BLOCK_DEVICES: Mutex<BTreeMap<u64, Arc<dyn BlockDeviceDriver>>> =
    Mutex::new(BTreeMap::new());

pub(crate) fn register_char(id: DeviceId, driver: Arc<dyn DeviceOps>) -> VfsResult<()> {
    insert_driver(&CHAR_DEVICES, id, driver)
}

pub(crate) trait BlockDeviceDriver: DeviceOps {
    #[cfg(any(feature = "ext4", feature = "fat"))]
    fn mount(
        self: Arc<Self>,
        source: Location,
        kind: ax_fs_ng::BlockFilesystemType,
        readonly: bool,
    ) -> VfsResult<axfs_ng_vfs::Filesystem>;
}

pub(crate) fn register_block(id: DeviceId, driver: Arc<dyn BlockDeviceDriver>) -> VfsResult<()> {
    insert_driver(&BLOCK_DEVICES, id, driver)
}

fn insert_driver<T: ?Sized>(
    registry: &Mutex<BTreeMap<u64, Arc<T>>>,
    id: DeviceId,
    driver: Arc<T>,
) -> VfsResult<()> {
    use alloc::collections::btree_map::Entry;
    let mut devices = registry.lock();
    let Entry::Vacant(entry) = devices.entry(id.0) else {
        return Err(VfsError::AlreadyExists);
    };
    entry.insert(driver);
    Ok(())
}

#[cfg(any(feature = "ext4", feature = "fat"))]
pub(crate) fn lookup_block(id: DeviceId) -> VfsResult<Arc<dyn BlockDeviceDriver>> {
    BLOCK_DEVICES
        .lock()
        .get(&id.0)
        .cloned()
        .ok_or(VfsError::NoSuchDevice)
}

/// Resolves a driver for the opened inode. Devices created by a kernel
/// filesystem can carry instance-local state, such as a private devpts.
pub(crate) fn driver_at(location: &Location) -> VfsResult<Arc<dyn DeviceOps>> {
    if let Some(driver) = location.user_data().get::<ScopedDriver>() {
        return Ok(driver.0.clone());
    }
    let metadata = location.metadata()?;
    let driver = match location.entry().special_kind() {
        Some(SpecialNodeKind::CharacterDevice) => {
            CHAR_DEVICES.lock().get(&metadata.rdev.0).cloned()
        }
        Some(SpecialNodeKind::BlockDevice) => BLOCK_DEVICES
            .lock()
            .get(&metadata.rdev.0)
            .cloned()
            .map(|driver| driver as Arc<dyn DeviceOps>),
        _ => None,
    };
    driver.ok_or(VfsError::NoSuchDeviceOrAddress)
}

/// An open driver reference, shared by descriptor duplicates and I/O owners.
pub(crate) struct DeviceOpen {
    pub(crate) driver: Arc<dyn DeviceOps>,
    exclusive: bool,
}

impl DeviceOpen {
    pub(crate) fn new(driver: Arc<dyn DeviceOps>, exclusive: bool) -> VfsResult<Arc<Self>> {
        driver.open(exclusive)?;
        Ok(Arc::new(Self { driver, exclusive }))
    }
}

impl Drop for DeviceOpen {
    fn drop(&mut self) {
        self.driver.close(self.exclusive);
    }
}

#[inherit_methods(from = "self.driver")]
impl OpenedFileIo for DeviceOpen {
    fn len(&self) -> VfsResult<u64>;
    fn flags(&self) -> NodeFlags;
    fn read_at(&self, buf: &mut [u8], offset: u64) -> VfsResult<usize>;
    fn write_at(&self, buf: &[u8], offset: u64) -> VfsResult<usize>;
    fn sync(&self, data_only: bool) -> VfsResult<()>;
}

#[inherit_methods(from = "self.driver")]
impl Pollable for DeviceOpen {
    fn poll(&self) -> axpoll::IoEvents;
    unsafe fn register_shared(
        &self,
        sink: &mut dyn axpoll::SharedRegistrationSink,
        events: axpoll::IoEvents,
    );
    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn axpoll::ExclusiveRegistrationSink,
        events: axpoll::IoEvents,
    );
}
