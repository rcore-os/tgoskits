use alloc::sync::Arc;

use ax_fs_ng::vfs::OpenedFileIo;
use axfs_ng_vfs::{NodeFlags, VfsResult};
use axpoll::Pollable;
use inherit_methods_macro::inherit_methods;

mod driver;
mod node;
mod registry;
mod tty_gate;

pub use self::driver::{DeviceDriver, DeviceOpenAction, TtyReadPolicy};
pub use self::tty_gate::{TtyReadGuard, TtyTermiosGate, TtyUpdateGuard};
pub(crate) use self::{
    node::DeviceNode,
    registry::{
        BlockDeviceDriver, DeviceFamily, DeviceFamilyKind, RegisteredDeviceFamily, driver_at,
        lookup_block, register_block, register_char, registered_families,
    },
};

pub(crate) struct ScopedDriver(pub(crate) Arc<dyn DeviceDriver>);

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

/// An open driver reference, shared by descriptor duplicates and I/O owners.
pub(crate) struct DeviceOpen {
    pub(crate) driver: Arc<dyn DeviceDriver>,
    exclusive: bool,
}

impl DeviceOpen {
    pub(crate) fn new(driver: Arc<dyn DeviceDriver>, exclusive: bool) -> VfsResult<Arc<Self>> {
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
    fn prepare_data(self: Arc<Self>) -> VfsResult<ax_fs_ng::file::FileDataHandle> {
        let data = self.driver.prepare_data()?;
        Ok(data.with_open_lease(self))
    }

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
