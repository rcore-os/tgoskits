//! `/dev/net`, holding the `tun` clone device.

mod tun;

use alloc::sync::Arc;

use axfs_ng_vfs::{DeviceId, SpecialNodeKind};

use self::tun::TunDevice;
use crate::{
    device::DeviceNode,
    pseudofs::{DirSchema, SimpleFs},
};

/// Linux `TUN_MINOR` on the misc major.
const TUN_DEVICE_ID: DeviceId = DeviceId::new(10, 200);

pub(super) fn net_dir(fs: Arc<SimpleFs>) -> DirSchema {
    let mut dir = DirSchema::new();
    dir.add(
        "tun",
        DeviceNode::new(
            fs,
            SpecialNodeKind::CharacterDevice,
            TUN_DEVICE_ID,
            Arc::new(TunDevice),
        )
        .into_ops(),
    );
    dir
}
