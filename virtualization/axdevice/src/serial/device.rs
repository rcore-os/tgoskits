//! Unified bus adapters for virtual UART cores.

use alloc::{boxed::Box, sync::Arc};

use axdevice_base::{
    AccessWidth, BusKind, Device, DeviceAccess, DeviceContext, DeviceError, DeviceId,
    InterruptTriggerMode, IrqLine, Resource,
};

use crate::{
    DeviceBundle, DeviceLifecycle, DeviceManagerResult, DeviceRegistration, PollableDeviceOps,
    WorkAccessPort,
    serial::{Pl011, SerialBackend, Uart16550},
};

struct Uart16550PortDevice {
    core: Uart16550,
    base: u16,
    resources: Box<[Resource]>,
}

impl Uart16550PortDevice {
    fn new(
        base: u16,
        length: u16,
        irq_id: usize,
        backend: Arc<dyn SerialBackend>,
        irq: IrqLine,
    ) -> Self {
        Self {
            core: Uart16550::new(backend, irq),
            base,
            resources: alloc::vec![
                Resource::PortRange { base, size: length },
                irq_resource(irq_id),
            ]
            .into_boxed_slice(),
        }
    }
}

impl Device for Uart16550PortDevice {
    fn name(&self) -> &str {
        "uart16550-port"
    }

    fn resources(&self) -> &[Resource] {
        &self.resources
    }

    fn read(
        &self,
        access: &DeviceAccess,
        _context: &mut dyn DeviceContext,
    ) -> Result<u64, DeviceError> {
        let offset = self.offset(access)?;
        self.core.read(offset, AccessWidth::Byte)
    }

    fn write(
        &self,
        access: &DeviceAccess,
        value: u64,
        _context: &mut dyn DeviceContext,
    ) -> Result<(), DeviceError> {
        let offset = self.offset(access)?;
        self.core.write(offset, AccessWidth::Byte, value)
    }
}

impl Uart16550PortDevice {
    fn offset(&self, access: &DeviceAccess) -> Result<usize, DeviceError> {
        if access.bus() != BusKind::Port {
            return Err(DeviceError::OutOfRange {
                addr: access.address(),
            });
        }
        let offset = u16::try_from(access.address())
            .ok()
            .and_then(|port| port.checked_sub(self.base))
            .ok_or(DeviceError::OutOfRange {
                addr: access.address(),
            })? as usize;
        if access.width() != AccessWidth::Byte {
            return Err(DeviceError::InvalidWidth {
                expected: AccessWidth::Byte,
                actual: access.width(),
            });
        }
        Ok(offset)
    }
}

impl PollableDeviceOps for Uart16550PortDevice {
    fn poll(&self, _now_ns: u64) -> DeviceManagerResult {
        self.core.poll().map_err(Into::into)
    }
}

struct Uart16550MmioDevice {
    core: Uart16550,
    base: u64,
    register_shift: u8,
    resources: Box<[Resource]>,
}

impl Uart16550MmioDevice {
    fn new(
        base: usize,
        length: usize,
        register_shift: u8,
        irq_id: usize,
        backend: Arc<dyn SerialBackend>,
        irq: IrqLine,
    ) -> Self {
        Self {
            core: Uart16550::new(backend, irq),
            base: base as u64,
            register_shift,
            resources: alloc::vec![
                Resource::MmioRange {
                    base: base as u64,
                    size: length as u64,
                },
                irq_resource(irq_id),
            ]
            .into_boxed_slice(),
        }
    }
}

impl Device for Uart16550MmioDevice {
    fn name(&self) -> &str {
        "uart16550-mmio"
    }

    fn resources(&self) -> &[Resource] {
        &self.resources
    }

    fn read(
        &self,
        access: &DeviceAccess,
        _context: &mut dyn DeviceContext,
    ) -> Result<u64, DeviceError> {
        self.core.read(self.register(access)?, AccessWidth::Byte)
    }

    fn write(
        &self,
        access: &DeviceAccess,
        value: u64,
        _context: &mut dyn DeviceContext,
    ) -> Result<(), DeviceError> {
        self.core
            .write(self.register(access)?, AccessWidth::Byte, value)
    }
}

impl Uart16550MmioDevice {
    fn register(&self, access: &DeviceAccess) -> Result<usize, DeviceError> {
        if access.bus() != BusKind::Mmio {
            return Err(DeviceError::OutOfRange {
                addr: access.address(),
            });
        }
        let offset = access
            .address()
            .checked_sub(self.base)
            .ok_or(DeviceError::OutOfRange {
                addr: access.address(),
            })?;
        usize::try_from(offset >> self.register_shift).map_err(|_| DeviceError::OutOfRange {
            addr: access.address(),
        })
    }
}

impl PollableDeviceOps for Uart16550MmioDevice {
    fn poll(&self, _now_ns: u64) -> DeviceManagerResult {
        self.core.poll().map_err(Into::into)
    }
}

struct Pl011MmioDevice {
    core: Pl011,
    base: u64,
    resources: Box<[Resource]>,
}

impl Pl011MmioDevice {
    fn new(
        base: usize,
        length: usize,
        irq_id: usize,
        backend: Arc<dyn SerialBackend>,
        irq: IrqLine,
    ) -> Self {
        Self {
            core: Pl011::new(backend, irq),
            base: base as u64,
            resources: alloc::vec![
                Resource::MmioRange {
                    base: base as u64,
                    size: length as u64,
                },
                irq_resource(irq_id),
            ]
            .into_boxed_slice(),
        }
    }
}

impl Device for Pl011MmioDevice {
    fn name(&self) -> &str {
        "pl011"
    }

    fn resources(&self) -> &[Resource] {
        &self.resources
    }

    fn read(
        &self,
        access: &DeviceAccess,
        _context: &mut dyn DeviceContext,
    ) -> Result<u64, DeviceError> {
        self.core.read(self.offset(access)?, access.width())
    }

    fn write(
        &self,
        access: &DeviceAccess,
        value: u64,
        _context: &mut dyn DeviceContext,
    ) -> Result<(), DeviceError> {
        self.core.write(self.offset(access)?, access.width(), value)
    }
}

impl Pl011MmioDevice {
    fn offset(&self, access: &DeviceAccess) -> Result<usize, DeviceError> {
        if access.bus() != BusKind::Mmio {
            return Err(DeviceError::OutOfRange {
                addr: access.address(),
            });
        }
        let offset = access
            .address()
            .checked_sub(self.base)
            .ok_or(DeviceError::OutOfRange {
                addr: access.address(),
            })?;
        usize::try_from(offset).map_err(|_| DeviceError::OutOfRange {
            addr: access.address(),
        })
    }
}

impl PollableDeviceOps for Pl011MmioDevice {
    fn poll(&self, _now_ns: u64) -> DeviceManagerResult {
        self.core.poll().map_err(Into::into)
    }
}

/// Builds a port-mapped 16550 UART bundle.
pub fn build_16550_port(
    base: u16,
    length: u16,
    irq_id: usize,
    backend: Arc<dyn SerialBackend>,
    irq: IrqLine,
    work: Option<(DeviceId, Arc<dyn WorkAccessPort>)>,
) -> DeviceBundle {
    let mut device = Uart16550PortDevice::new(base, length, irq_id, backend.clone(), irq);
    device.core.attach_work(work);
    bundle(Arc::new(device), &*backend)
}

/// Builds a memory-mapped 16550 UART bundle.
pub fn build_16550_mmio(
    base: usize,
    length: usize,
    register_shift: u8,
    irq_id: usize,
    backend: Arc<dyn SerialBackend>,
    irq: IrqLine,
    work: Option<(DeviceId, Arc<dyn WorkAccessPort>)>,
) -> DeviceBundle {
    let mut device =
        Uart16550MmioDevice::new(base, length, register_shift, irq_id, backend.clone(), irq);
    device.core.attach_work(work);
    bundle(Arc::new(device), &*backend)
}

/// Builds a memory-mapped PL011 UART bundle.
pub fn build_pl011_mmio(
    base: usize,
    length: usize,
    irq_id: usize,
    backend: Arc<dyn SerialBackend>,
    irq: IrqLine,
    work: Option<(DeviceId, Arc<dyn WorkAccessPort>)>,
) -> DeviceBundle {
    let mut device = Pl011MmioDevice::new(base, length, irq_id, backend.clone(), irq);
    device.core.attach_work(work);
    bundle(Arc::new(device), &*backend)
}

// All transports have the same lifecycle. The worker must be quiescent
// before the VM releases interrupt routes, including a poll already in flight.
macro_rules! impl_lifecycle {
    ($($device:ty),+ $(,)?) => {
        $(impl DeviceLifecycle for $device {
            fn reset(&self) -> DeviceManagerResult {
                self.core.reset().map_err(Into::into)
            }

            fn suspend(&self) -> DeviceManagerResult {
                self.core.suspend(false);
                Ok(())
            }

            fn resume(&self) -> DeviceManagerResult {
                self.core.resume().map_err(Into::into)
            }

            fn stop(&self) -> DeviceManagerResult {
                self.core.suspend(true);
                Ok(())
            }
        })+
    };
}
impl_lifecycle!(Uart16550PortDevice, Uart16550MmioDevice, Pl011MmioDevice);

fn bundle<D>(device: Arc<D>, backend: &dyn SerialBackend) -> DeviceBundle
where
    D: Device + PollableDeviceOps + DeviceLifecycle + 'static,
{
    let bundle = DeviceBundle::new()
        .with_registration(DeviceRegistration::Device(device.clone()))
        .with_lifecycle(device.clone());
    let poller: Arc<dyn PollableDeviceOps> = device;
    if backend.bind_poller(Arc::downgrade(&poller)) {
        bundle
    } else {
        bundle.with_registration(DeviceRegistration::Pollable(poller))
    }
}

fn irq_resource(irq_id: usize) -> Resource {
    Resource::IrqLine {
        line: u32::try_from(irq_id).expect("machine-profile IRQ must fit u32"),
        trigger: InterruptTriggerMode::LevelTriggered,
    }
}

#[allow(dead_code)]
fn _assert_access_width_is_exhaustive(width: AccessWidth) {
    match width {
        AccessWidth::Byte | AccessWidth::Word | AccessWidth::Dword | AccessWidth::Qword => {}
    }
}

#[cfg(test)]
mod tests {
    use alloc::{sync::Arc, vec::Vec};
    use std::sync::Mutex;

    use axdevice_base::{
        ControllerInputId, InterruptControllerId, IrqResult, WiredIrqInput, WiredIrqSink,
    };

    use super::*;

    #[derive(Debug, Default)]
    struct RecordingBackend {
        output: Mutex<Vec<u8>>,
    }

    impl SerialBackend for RecordingBackend {
        fn try_write(&self, bytes: &[u8]) -> usize {
            self.output.lock().unwrap().extend_from_slice(bytes);
            bytes.len()
        }

        fn try_read(&self, _buffer: &mut [u8]) -> usize {
            0
        }
    }

    struct NoopIrqSink;

    impl WiredIrqSink for NoopIrqSink {
        fn set_level(&self, _input: ControllerInputId, _asserted: bool) -> IrqResult {
            Ok(())
        }

        fn pulse(&self, _input: ControllerInputId) -> IrqResult {
            Ok(())
        }
    }

    fn level_irq(line: usize) -> IrqLine {
        WiredIrqInput::new(
            InterruptControllerId::new(0),
            ControllerInputId::new(line),
            InterruptTriggerMode::LevelTriggered,
            Arc::new(NoopIrqSink),
        )
        .connect()
        .unwrap()
    }

    #[test]
    fn mmio_16550_preserves_register_stride_and_bus_width_semantics() {
        const BASE: u64 = 0xfeb5_0000;

        let backend = Arc::new(RecordingBackend::default());
        let device = Uart16550MmioDevice::new(
            BASE as usize,
            0x100,
            2,
            365,
            backend.clone(),
            level_irq(365),
        );
        let source = axdevice_base::DeviceVcpuId::new(0);
        let mut context = axdevice_base::NoopDeviceContext::new(axdevice_base::DeviceId::new(0));

        for width in [
            AccessWidth::Byte,
            AccessWidth::Word,
            AccessWidth::Dword,
            AccessWidth::Qword,
        ] {
            device
                .write(
                    &DeviceAccess::new(source, BusKind::Mmio, BASE, width),
                    0xfeed_0000_0000_005a,
                    &mut context,
                )
                .unwrap();
            device.poll(0).unwrap();
        }
        assert_eq!(backend.output.lock().unwrap().as_slice(), b"ZZZZ");

        device
            .write(
                &DeviceAccess::new(source, BusKind::Mmio, BASE + 4, AccessWidth::Byte),
                1,
                &mut context,
            )
            .unwrap();
        assert_eq!(
            device
                .read(
                    &DeviceAccess::new(source, BusKind::Mmio, BASE + 4, AccessWidth::Byte),
                    &mut context,
                )
                .unwrap(),
            1
        );

        assert_eq!(
            device
                .read(
                    &DeviceAccess::new(source, BusKind::Mmio, BASE + 0x88, AccessWidth::Dword,),
                    &mut context,
                )
                .unwrap(),
            0
        );
    }
}
