//! `/dev/net`, holding the `tun` clone device.

mod tun;

use alloc::sync::Arc;

use axfs_ng_vfs::{DeviceId, SpecialNodeKind};

use self::tun::TunFile;
use crate::{
    device::DeviceNode,
    pseudofs::{DirSchema, SimpleFs},
};

/// Linux `TUN_MINOR` on the misc major.
const TUN_DEVICE_ID: DeviceId = DeviceId::new(10, 200);

pub(super) fn net_dir(fs: Arc<SimpleFs>) -> DirSchema {
    let mut dir = DirSchema::new();
    dir.add_dynamic("tun", move || {
        DeviceNode::new(
            fs.clone(),
            SpecialNodeKind::CharacterDevice,
            TUN_DEVICE_ID,
            Arc::new(TunFile::new()),
        )
        .into_ops()
    });
    // `tun_chr_open` gives every open its own file; a cached node would share
    // one attachment between unrelated opens.
    dir.set_cacheable(false);
    dir
}
