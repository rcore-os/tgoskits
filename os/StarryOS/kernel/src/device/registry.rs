use alloc::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    vec::Vec,
};

use axfs_ng_vfs::{DeviceId, Location, SpecialNodeKind, VfsError, VfsResult};

use super::{DeviceDriver, ScopedDriver};
use crate::sync::Mutex;

/// Builtin family registrations and drivers with system-wide device numbers.
struct DeviceRegistry {
    families: Mutex<BTreeSet<DeviceFamily>>,
    character: Mutex<BTreeMap<DeviceId, Arc<dyn DeviceDriver>>>,
    block: Mutex<BTreeMap<DeviceId, Arc<dyn BlockDeviceDriver>>>,
}

static DEVICES: DeviceRegistry = DeviceRegistry {
    families: Mutex::new(BTreeSet::new()),
    character: Mutex::new(BTreeMap::new()),
    block: Mutex::new(BTreeMap::new()),
};

/// A system-wide driver registration, independent of mount-local device nodes.
/// Builtin families live for the entire kernel lifetime; equal registrations
/// are idempotent. Different names may share a major, as with TTY auxiliary nodes.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct DeviceFamily {
    pub(crate) kind: DeviceFamilyKind,
    pub(crate) major: u32,
    pub(crate) name: &'static str,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum DeviceFamilyKind {
    Character,
    Block,
}

/// Proof that the builtin driver family was published in the device registry.
/// This does not install an instance driver or change scoped device dispatch.
#[derive(Clone, Copy)]
pub(crate) struct RegisteredDeviceFamily {
    major: u32,
}

impl DeviceFamily {
    pub(crate) const fn character(major: u32, name: &'static str) -> Self {
        Self {
            kind: DeviceFamilyKind::Character,
            major,
            name,
        }
    }

    pub(crate) const fn block(major: u32, name: &'static str) -> Self {
        Self {
            kind: DeviceFamilyKind::Block,
            major,
            name,
        }
    }

    /// Registers a system-lifetime builtin from task context, outside raw locks.
    pub(crate) fn register(self) -> RegisteredDeviceFamily {
        DEVICES.families.lock().insert(self);
        RegisteredDeviceFamily { major: self.major }
    }
}

impl RegisteredDeviceFamily {
    pub(crate) fn device_id(self, minor: u32) -> DeviceId {
        DeviceId::new(self.major, minor)
    }
}

/// Captures registrations without retaining a registry lock while formatting.
pub(crate) fn registered_families() -> Vec<DeviceFamily> {
    DEVICES.families.lock().iter().copied().collect()
}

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
