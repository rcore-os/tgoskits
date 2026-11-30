use alloc::{boxed::Box, collections::BTreeMap};

use ax_sync::Mutex;

use crate::{Filesystem, VfsError, VfsResult};

/// A parameter supplied while configuring one filesystem instance.
pub enum MountParameter<'a> {
    Flag(&'a str),
    Value { key: &'a str, value: &'a str },
}

/// Backend-owned configuration for one filesystem creation.
pub trait MountConfigContext: Send {
    fn configure(&mut self, parameter: MountParameter<'_>) -> VfsResult<()>;

    /// Consumes configuration and returns a fully initialized instance.
    fn create(self: Box<Self>) -> VfsResult<Filesystem>;
}

/// A registered factory for filesystem configuration contexts.
pub trait FilesystemType: Send + Sync {
    fn name(&self) -> &'static str;

    fn create_context(&self) -> Box<dyn MountConfigContext>;
}

/// Filesystem factories available within a VFS domain.
pub struct FilesystemRegistry {
    types: Mutex<BTreeMap<&'static str, &'static dyn FilesystemType>>,
}

impl FilesystemRegistry {
    pub(crate) fn new() -> Self {
        Self {
            types: Mutex::new(BTreeMap::new()),
        }
    }

    /// Registers a factory without replacing an existing registration.
    pub fn register(&self, filesystem: &'static dyn FilesystemType) -> VfsResult<()> {
        use alloc::collections::btree_map::Entry;

        let name = filesystem.name();
        if name.is_empty() {
            return Err(VfsError::InvalidInput);
        }
        let mut types = self.types.lock();
        let Entry::Vacant(entry) = types.entry(name) else {
            return Err(VfsError::AlreadyExists);
        };
        entry.insert(filesystem);
        Ok(())
    }

    /// Looks up a factory whose configuration runs outside the registry lock.
    pub fn find(&self, name: &str) -> Option<&'static dyn FilesystemType> {
        self.types.lock().get(name).copied()
    }
}
