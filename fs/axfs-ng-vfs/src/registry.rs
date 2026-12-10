use alloc::{boxed::Box, collections::BTreeMap, vec::Vec};

use ax_sync::Mutex;

use crate::{Filesystem, Location, VfsError, VfsResult};

/// Source and superblock flags supplied when creating a mount.
pub struct MountRequest<'a> {
    pub source: Option<&'a str>,
    pub readonly: bool,
}

/// A parameter supplied while configuring one filesystem instance.
pub enum MountParameter<'a> {
    Flag(&'a str),
    Value { key: &'a str, value: &'a str },
}

impl<'a> MountParameter<'a> {
    /// Splits a single legacy option into its name and optional value.
    pub fn from_legacy(option: &'a str) -> Self {
        match option.split_once('=') {
            Some((key, value)) => Self::Value { key, value },
            None => Self::Flag(option),
        }
    }
}

/// Backend-owned configuration for one filesystem creation.
pub trait MountConfigContext: Send {
    /// Grants creation to a caller authorized by this context's delegated owner.
    /// Other callers need the mounting OS's domain-wide mount capability.
    fn permits_delegated_create(&self) -> bool {
        false
    }

    fn configure(&mut self, parameter: MountParameter<'_>) -> VfsResult<()>;

    /// Parses the legacy mount data using this filesystem's option grammar.
    fn configure_legacy(&mut self, options: &str) -> VfsResult<()> {
        for option in options.split(',').filter(|option| !option.is_empty()) {
            self.configure(MountParameter::from_legacy(option))?;
        }
        Ok(())
    }

    /// Creates or acquires an instance. The backend applies superblock
    /// options according to its instance sharing rules.
    fn create(self: Box<Self>, request: MountRequest<'_>) -> VfsResult<Filesystem>;
}

/// Filesystem-specific parameters staged for an existing superblock.
pub trait MountReconfiguration: Send {
    fn configure(&mut self, parameter: MountParameter<'_>) -> VfsResult<()>;

    /// Commits pending options and resets them on success.
    fn apply(&mut self, root: &Location) -> VfsResult<()>;
}

/// A registered factory for filesystem configuration contexts.
pub trait FilesystemType: Send + Sync {
    fn name(&self) -> &'static str;

    /// Reports whether this filesystem requires a block device source.
    fn requires_block(&self) -> bool {
        false
    }

    fn create_context(&self) -> VfsResult<Box<dyn MountConfigContext>>;

    /// Filesystems without remount options only accept generic superblock flags.
    fn reconfigure_context(&self) -> Option<Box<dyn MountReconfiguration>> {
        None
    }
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

    /// Takes a snapshot of the registered filesystem types.
    pub fn list(&self) -> Vec<&'static dyn FilesystemType> {
        self.types.lock().values().copied().collect()
    }
}
