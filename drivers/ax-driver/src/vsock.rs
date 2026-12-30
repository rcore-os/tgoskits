use alloc::{boxed::Box, format, string::String};

use rdif_vsock::{Interface, VsockIrqEndpoints};
use rdrive::{DriverGeneric, probe::OnProbeError};

use crate::{
    BindingInfo, Error,
    registration::{BoundDevice, TakeRegistered, register_bound_device, take_registered_device},
};

struct PlatformVsockDevice {
    name: String,
    info: BindingInfo,
    vsock: Option<Box<dyn Interface>>,
}

impl PlatformVsockDevice {
    fn new(name: String, vsock: Box<dyn Interface>, info: BindingInfo) -> Self {
        Self {
            name,
            info,
            vsock: Some(vsock),
        }
    }
}

impl DriverGeneric for PlatformVsockDevice {
    fn name(&self) -> &str {
        &self.name
    }
}

impl BoundDevice for PlatformVsockDevice {
    fn binding_info(&self) -> &BindingInfo {
        &self.info
    }
}

impl TakeRegistered for PlatformVsockDevice {
    type Output = TakenVsockDevice;

    fn take_registered(&mut self) -> Option<Self::Output> {
        let [binding] = self.info.irq_sources() else {
            return None;
        };
        let irq = binding.irq.clone();
        let endpoints = self.vsock.as_mut()?.take_irq_endpoints().ok()?;
        Some(TakenVsockDevice {
            device: self.vsock.take()?,
            irq,
            endpoints,
        })
    }
}

/// A vsock device transferred with its single IRQ binding and capabilities.
pub struct TakenVsockDevice {
    pub device: Box<dyn Interface>,
    pub irq: crate::BindingIrq,
    pub endpoints: VsockIrqEndpoints,
}

/// Bind exactly one interrupt and transfer the device to the platform registry.
pub fn register_vsock_with_info<T>(
    plat_dev: rdrive::PlatformDevice,
    dev: T,
    info: BindingInfo,
) -> Result<(), OnProbeError>
where
    T: Interface + 'static,
{
    let name = dev.name().into();
    if info.irq_sources().len() != 1 {
        return Err(OnProbeError::other(format!(
            "vsock device {name} requires exactly one IRQ binding"
        )));
    }
    register_bound_device(
        plat_dev,
        PlatformVsockDevice::new(name, Box::new(dev), info),
    );
    Ok(())
}

/// Claim the host's single stream transport. Reject ambiguous topology
/// before taking any device or moving either of its interrupt endpoints.
pub fn take_vsock_device() -> crate::Result<Option<TakenVsockDevice>> {
    let mut devices = rdrive::get_list::<PlatformVsockDevice>();
    if devices.len() > 1 {
        return Err(Error::DeviceUnavailable);
    }
    devices
        .pop()
        .map(|device| take_registered_device(device).ok_or(Error::DeviceUnavailable))
        .transpose()
}

#[cfg(test)]
mod tests {
    extern crate std;

    use rdif_vsock::{
        VsockConnId, VsockError, VsockEvent, VsockHardIrqResult, VsockPollIrqControl,
        VsockRearmResult,
    };

    use super::*;
    use crate::BindingInfo;

    struct TestIrqControl;

    impl VsockPollIrqControl for TestIrqControl {
        fn quiesce(&mut self) -> Result<(), VsockError> {
            Ok(())
        }

        fn rearm_and_check(&mut self) -> Result<VsockRearmResult, VsockError> {
            Ok(VsockRearmResult::Idle)
        }

        fn shutdown(&mut self) -> Result<(), VsockError> {
            Ok(())
        }
    }

    struct TestVsock {
        irq_endpoints: Option<VsockIrqEndpoints>,
    }

    impl TestVsock {
        fn new() -> Self {
            Self {
                irq_endpoints: Some(VsockIrqEndpoints {
                    hard_irq: Box::new(|| VsockHardIrqResult::Spurious),
                    control: Box::new(TestIrqControl),
                }),
            }
        }
    }

    impl DriverGeneric for TestVsock {
        fn name(&self) -> &str {
            "test-vsock"
        }
    }

    impl Interface for TestVsock {
        fn guest_cid(&self) -> u64 {
            3
        }

        fn listen(&mut self, _port: u32) -> Result<(), VsockError> {
            Ok(())
        }

        fn unlisten(&mut self, _port: u32) {}

        fn connect(&mut self, _id: VsockConnId) -> Result<(), VsockError> {
            Ok(())
        }

        fn send_capacity(&mut self, _id: VsockConnId) -> Result<usize, VsockError> {
            Ok(usize::MAX)
        }

        fn send(&mut self, _id: VsockConnId, buf: &[u8]) -> Result<usize, VsockError> {
            Ok(buf.len())
        }

        fn recv(&mut self, _id: VsockConnId, _buf: &mut [u8]) -> Result<usize, VsockError> {
            Ok(0)
        }

        fn recv_avail(&mut self, _id: VsockConnId) -> Result<usize, VsockError> {
            Ok(0)
        }

        fn disconnect(&mut self, _id: VsockConnId) -> Result<(), VsockError> {
            Ok(())
        }

        fn abort(&mut self, _id: VsockConnId) -> Result<(), VsockError> {
            Ok(())
        }

        fn poll_event(&mut self) -> Result<Option<VsockEvent>, VsockError> {
            Ok(None)
        }

        fn take_irq_endpoints(&mut self) -> Result<VsockIrqEndpoints, VsockError> {
            self.irq_endpoints.take().ok_or(VsockError::NotAvailable)
        }
    }

    #[test]
    fn platform_vsock_device_without_irq_cannot_transfer_runtime_ownership() {
        let mut device = PlatformVsockDevice::new(
            "test-vsock".into(),
            Box::new(TestVsock::new()),
            BindingInfo::empty(),
        );

        assert_eq!(device.binding_info().irq_num(), None);
        assert!(
            device.take_registered().is_none(),
            "a vsock device without an IRQ binding must never reach the runtime"
        );
    }
}
