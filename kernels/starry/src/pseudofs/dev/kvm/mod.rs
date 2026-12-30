use alloc::sync::Arc;

use ax_lazyinit::LazyInit;
use axfs_ng_vfs::{DeviceId, MetadataUpdate, NodeOps, NodePermission, SpecialNodeKind, VfsError};

use crate::{
    device::DeviceNode,
    pseudofs::{DirSchema, SimpleFs},
};

mod abi;
mod cpuid_msr;
mod decode;
mod irqchip;
mod mem;
mod percpu;
mod vcpu;
mod vm;

pub(crate) const KVM_DEVICE_ID: DeviceId = DeviceId::new(10, 232);

static KVM_DRIVER: LazyInit<Arc<vm::KvmDevice>> = LazyInit::new();

pub(crate) fn register_dev_node(fs: &Arc<SimpleFs>, root: &mut DirSchema) {
    if !percpu::is_vmx_supported() {
        return;
    }
    if !KVM_DRIVER.is_inited() {
        KVM_DRIVER.init_once(Arc::new(vm::KvmDevice::new()));
    }
    let Some(driver) = KVM_DRIVER.get().cloned() else {
        return;
    };
    match crate::device::register_char(KVM_DEVICE_ID, driver.clone()) {
        Ok(()) | Err(VfsError::AlreadyExists) => {}
        Err(err) => {
            warn!("kvm: failed to register char driver: {err:?}");
            return;
        }
    }
    let node = DeviceNode::new(
        fs.clone(),
        SpecialNodeKind::CharacterDevice,
        KVM_DEVICE_ID,
        driver,
    );
    node.update_metadata(MetadataUpdate {
        mode: Some(NodePermission::from_bits_truncate(0o660)),
        ..Default::default()
    })
    .expect("kvm device metadata");
    root.add("kvm", node.into_ops());
}
