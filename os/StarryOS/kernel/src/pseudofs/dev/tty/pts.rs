use alloc::{borrow::Cow, boxed::Box, string::ToString, sync::Arc, vec::Vec};
use core::sync::atomic::Ordering;

use axfs_ng_vfs::{
    DeviceId, DirEntry, Location, MetadataUpdate, NodeOps, NodePermission, Reference,
    SpecialNodeKind, VfsResult,
};
use flatten_objects::FlattenObjects;

use crate::{
    StarryError, StarryResult,
    device::{DeviceFamily, DeviceNode, RegisteredDeviceFamily},
    pseudofs::{
        NodeOpsMux, SimpleDirOps, SimpleFs,
        dev::tty::{Ptmx, pty::PtyDriver},
    },
    sync::RawSpinLock,
};

/// Per-mount devpts configuration.
#[derive(Clone, Copy)]
pub(crate) struct DevPtsOptions {
    pub(crate) slave_mode: NodePermission,
    /// Absent IDs follow the filesystem identity of each ptmx opener.
    pub(crate) slave_uid: Option<u32>,
    pub(crate) slave_gid: Option<u32>,
    pub(crate) ptmx_mode: NodePermission,
}

impl DevPtsOptions {
    /// Configuration used by the boot-time `/dev/pts` instance.
    pub(crate) const fn root() -> Self {
        Self {
            slave_mode: NodePermission::from_bits_truncate(0o666),
            slave_uid: None,
            slave_gid: None,
            ptmx_mode: NodePermission::from_bits_truncate(0o666),
        }
    }

    /// Linux-compatible defaults for a newly mounted devpts instance.
    pub(crate) const fn mounted() -> Self {
        Self {
            slave_mode: NodePermission::from_bits_truncate(0o600),
            slave_uid: None,
            slave_gid: None,
            ptmx_mode: NodePermission::empty(),
        }
    }
}

/// Indexes one devpts instance can hand out at the same time.
const PTY_SLOTS: usize = 16;

/// PTY index space and mount options owned by one devpts filesystem instance.
pub(crate) struct PtsInstance {
    options: DevPtsOptions,
    master_family: RegisteredDeviceFamily,
    slave_family: RegisteredDeviceFamily,
    ptmx_family: RegisteredDeviceFamily,
    table: RawSpinLock<FlattenObjects<Arc<DeviceNode>, PTY_SLOTS>>,
    /// Slaves that outlived their master: the node is gone, the index is not
    /// yet free.
    hidden: RawSpinLock<[bool; PTY_SLOTS]>,
}

impl PtsInstance {
    pub(crate) fn new(options: DevPtsOptions) -> Arc<Self> {
        Arc::new(Self {
            options,
            master_family: DeviceFamily::character(128, "ptm").register(),
            slave_family: DeviceFamily::character(136, "pts").register(),
            ptmx_family: super::super::PTMX_FAMILY.register(),
            table: RawSpinLock::new(FlattenObjects::new()),
            hidden: RawSpinLock::new([false; PTY_SLOTS]),
        })
    }

    /// Linux devpts_pty_kill() removes the node when the master closes, even
    /// while the slave is still open.
    pub(crate) fn hide_slave(&self, index: u32) {
        if let Some(hidden) = self.hidden.lock_irqsave().get_mut(index as usize) {
            *hidden = true;
        }
    }

    /// Frees the index once neither end of the pty is open.
    pub(crate) fn release_slave(&self, index: u32) {
        let removed = {
            let mut table = self.table.lock_irqsave();
            if let Some(hidden) = self.hidden.lock_irqsave().get_mut(index as usize) {
                *hidden = false;
            }
            table.remove(index as usize)
        };
        drop(removed);
    }

    pub(crate) fn add_slave(
        &self,
        fs: Arc<SimpleFs>,
        pty: Arc<PtyDriver>,
        owner: (u32, u32),
    ) -> StarryResult<u32> {
        let options = self.options;
        let terminal = pty.terminal.clone();
        let device = DeviceNode::new(
            fs,
            SpecialNodeKind::CharacterDevice,
            DeviceId::default(),
            pty,
        );
        device.update_metadata(MetadataUpdate {
            mode: Some(options.slave_mode),
            owner: Some((
                options.slave_uid.unwrap_or(owner.0),
                options.slave_gid.unwrap_or(owner.1),
            )),
            ..MetadataUpdate::default()
        })?;

        let mut table = self.table.lock_irqsave();
        let pty_number = table
            .add(device)
            .map_err(|_| StarryError::TooManyOpenFiles)? as u32;
        terminal.pty_number.store(pty_number, Ordering::Release);
        table
            .get(pty_number as usize)
            .unwrap()
            .set_device_id(self.slave_family.device_id(pty_number));
        Ok(pty_number)
    }

    fn ptmx(&self, fs: Arc<SimpleFs>) -> VfsResult<Arc<DeviceNode>> {
        let options = self.options;
        let device = DeviceNode::new(
            fs,
            SpecialNodeKind::CharacterDevice,
            self.ptmx_family.device_id(2),
            Arc::new(Ptmx::Devpts),
        );
        device.update_metadata(MetadataUpdate {
            mode: Some(options.ptmx_mode),
            ..MetadataUpdate::default()
        })?;
        Ok(device)
    }
}

/// /dev/pts directory
pub struct PtsDir {
    fs: Arc<SimpleFs>,
    instance: Arc<PtsInstance>,
}

impl PtsDir {
    pub(crate) fn new(fs: Arc<SimpleFs>, instance: Arc<PtsInstance>) -> Self {
        Self { fs, instance }
    }

    pub(super) fn open_pty(
        &self,
        location: &Location,
        owner: (u32, u32),
    ) -> StarryResult<Location> {
        let (master, slave, link) = super::pty::create_pty_pair();
        let number = self.instance.add_slave(self.fs.clone(), slave, owner)?;
        link.bind(&self.instance, number);
        let master = DeviceNode::new(
            self.fs.clone(),
            SpecialNodeKind::CharacterDevice,
            self.instance.master_family.device_id(number),
            master,
        );
        let entry = DirEntry::new_special(
            master,
            SpecialNodeKind::CharacterDevice,
            Reference::new(Some(location.entry().clone()), number.to_string()),
        );
        Ok(Location::new(location.mountpoint().clone(), entry))
    }
}

impl SimpleDirOps for PtsDir {
    fn child_names<'a>(&'a self) -> Box<dyn Iterator<Item = Cow<'a, str>> + 'a> {
        let mut names = Vec::from([Cow::Borrowed("ptmx")]);
        let hidden = *self.instance.hidden.lock_irqsave();
        names.extend(
            self.instance
                .table
                .lock_irqsave()
                .ids()
                .filter(|&id| !hidden[id])
                .map(|it| Cow::Owned(it.to_string())),
        );
        Box::new(names.into_iter())
    }

    fn is_cacheable(&self) -> bool {
        // A freed index is handed to the next pty, so a cached entry would
        // still name the previous pty's slave.
        false
    }

    fn lookup_child(&self, name: &str) -> VfsResult<NodeOpsMux> {
        if name == "ptmx" {
            return self
                .instance
                .ptmx(self.fs.clone())
                .map(DeviceNode::into_ops);
        }

        let id = name
            .parse::<usize>()
            .map_err(|_| StarryError::InvalidData)?;
        if self
            .instance
            .hidden
            .lock_irqsave()
            .get(id)
            .copied()
            .unwrap_or(false)
        {
            return Err(StarryError::NotFound.into());
        }
        let pty = self
            .instance
            .table
            .lock_irqsave()
            .get(id)
            .ok_or(StarryError::NotFound)?
            .clone();
        Ok(pty.into_ops())
    }
}
