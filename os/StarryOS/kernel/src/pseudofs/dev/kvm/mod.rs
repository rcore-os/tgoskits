//! Pure-Rust `/dev/kvm` character device (`10:232`) and virtual machine runtime
//! for `x86_64` hardware virtualization (AMD SVM + NPT and Intel VMX + EPT).

mod control_mem;
mod cpuid;
mod irqchip;
mod memory;
mod mmio;
mod percpu;
mod stats;
mod system;
mod vcpu;
mod vm;

use axfs_ng_vfs::DeviceId;
use kvm_uapi::{KVM_DEV_MAJOR, KVM_DEV_MINOR};
pub(crate) use system::KvmSystemDevice;

/// Linux `/dev/kvm` character device identifier (`10:232`).
pub(crate) const KVM_DEVICE_ID: DeviceId = DeviceId::new(KVM_DEV_MAJOR, KVM_DEV_MINOR);

/// Reports whether the running `x86_64` processor exposes an execution backend
/// supported by this `/dev/kvm` subsystem (currently AMD SVM + NPT).
///
/// On Intel VMX hosts, omitting `/dev/kvm` from `devtmpfs` allows outer StarryOS
/// to run at full hardware speed under host `kvm_intel` while inner VMMs
/// (`qemu-system-x86_64 -machine q35,accel=kvm:tcg` and `run-inner-starry`)
/// seamlessly fall back to software TCG without runtime `ioctl` errors.
pub(crate) fn is_hardware_supported() -> bool {
    matches!(
        ax_cpu::virtualization::Backend::detect(),
        Some(ax_cpu::virtualization::Backend::Svm)
    )
}
