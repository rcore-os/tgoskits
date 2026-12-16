use alloc::sync::Arc;
use core::any::Any;

use axfs_ng_vfs::{
    DeviceId, FilesystemOps, Metadata, MetadataUpdate, NodeFlags, NodeOps, NodePermission,
    RawSpinLock, SpecialNodeKind, TimestampOps, TypeMap, VfsResult,
};
use inherit_methods_macro::inherit_methods;

use super::DeviceDriver;
use crate::pseudofs::{NodeOpsMux, SimpleFs, SimpleFsNode};

/// A device node in the filesystem.
pub struct DeviceNode {
    node: SimpleFsNode,
    ops: Arc<dyn DeviceDriver>,
    kind: SpecialNodeKind,
    inode_data: RawSpinLock<TypeMap>,
}

impl DeviceNode {
    /// Creates a new device.
    pub fn new(
        fs: Arc<SimpleFs>,
        kind: SpecialNodeKind,
        device_id: DeviceId,
        ops: Arc<dyn DeviceDriver>,
    ) -> Arc<Self> {
        let node = SimpleFsNode::new(fs, kind.into(), NodePermission::default());
        node.set_device_id(device_id);
        let mut inode_data = TypeMap::new();
        inode_data.insert(crate::device::ScopedDriver(ops.clone()));
        Arc::new(Self {
            node,
            ops,
            kind,
            inode_data: RawSpinLock::new(inode_data),
        })
    }

    pub fn into_ops(self: Arc<Self>) -> NodeOpsMux {
        let kind = self.kind;
        NodeOpsMux::Special(self, kind)
    }

    /// Updates the device ID.
    pub fn set_device_id(&self, device_id: DeviceId) {
        self.node.set_device_id(device_id);
    }
}

#[inherit_methods(from = "self.node")]
impl NodeOps for DeviceNode {
    fn inode(&self) -> u64;

    fn metadata(&self) -> VfsResult<Metadata>;

    fn update_metadata(&self, update: MetadataUpdate) -> VfsResult<()>;

    fn filesystem(&self) -> &dyn FilesystemOps;

    fn sync(&self, data_only: bool) -> VfsResult<()> {
        self.ops.sync(data_only)
    }

    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }

    fn len(&self) -> VfsResult<u64> {
        self.ops.len()
    }

    fn flags(&self) -> NodeFlags {
        self.ops.flags()
    }

    fn timestamp_ops(&self) -> Option<&dyn TimestampOps> {
        self.node.timestamp_ops()
    }

    fn inode_user_data(&self) -> Option<&RawSpinLock<TypeMap>> {
        Some(&self.inode_data)
    }
}
