use alloc::{collections::BTreeMap, sync::Arc};

use ax_fs_ng::vfs::OpenedFileIo;
use axfs_ng_vfs::{DeviceId, Location, NodeFlags, NodeType, VfsError, VfsResult};
use axpoll::Pollable;
use inherit_methods_macro::inherit_methods;

use crate::{pseudofs::DeviceOps, sync::Mutex};

pub(crate) struct ScopedDriver(pub(crate) Arc<dyn DeviceOps>);

/// Registry of character-device drivers with a system-wide device number.
static CHAR_DEVICES: Mutex<BTreeMap<u64, Arc<dyn DeviceOps>>> = Mutex::new(BTreeMap::new());

pub(crate) fn register_char(id: DeviceId, driver: Arc<dyn DeviceOps>) -> VfsResult<()> {
    use alloc::collections::btree_map::Entry;
    let mut devices = CHAR_DEVICES.lock();
    let Entry::Vacant(entry) = devices.entry(id.0) else {
        return Err(VfsError::AlreadyExists);
    };
    entry.insert(driver);
    Ok(())
}

/// Resolves a driver for the opened inode. Devices created by a kernel
/// filesystem can carry instance-local state, such as a private devpts.
pub(crate) fn driver_at(location: &Location) -> VfsResult<Arc<dyn DeviceOps>> {
    if let Some(driver) = location.user_data().get::<ScopedDriver>() {
        return Ok(driver.0.clone());
    }
    let metadata = location.metadata()?;
    if metadata.node_type == NodeType::CharacterDevice
        && let Some(driver) = CHAR_DEVICES.lock().get(&metadata.rdev.0).cloned()
    {
        return Ok(driver);
    }
    Err(VfsError::NoSuchDeviceOrAddress)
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
