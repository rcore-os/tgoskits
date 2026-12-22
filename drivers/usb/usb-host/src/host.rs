use alloc::boxed::Box;
#[cfg(any(kmod, umod))]
use alloc::vec::Vec;

#[cfg(kmod)]
pub use super::backend::kmod::*;
#[cfg(umod)]
pub use super::backend::umod::*;
pub use crate::device::{
    Device, DeviceInfo, HubDeviceInfo, InterfaceSession, ProbeChanges, ProbedDevice,
};
use crate::{
    backend::{BackendOp, ty::*},
    err::Result,
};

/// USB 主机控制器
pub struct USBHost {
    pub(crate) backend: Box<dyn BackendOp>,
    pub(crate) initialized: bool,
}

impl USBHost {
    /// 初始化主机控制器
    pub async fn init(&mut self) -> Result<()> {
        if self.initialized {
            return Ok(());
        }
        self.backend.init().await?;
        self.initialized = true;
        Ok(())
    }

    #[cfg(any(kmod, umod))]
    /// Enumerates devices and hubs, returning newly connected and disconnected devices.
    ///
    /// Returns a backend error if the controller cannot perform device discovery.
    pub async fn probe_devices(&mut self) -> Result<ProbeChanges> {
        let changes = self.backend.device_list().await?;
        let mut connected = Vec::new();
        for dev in changes.connected {
            let dev_info = match dev {
                ProbedDeviceInfoOp::Device(inner) => ProbedDevice::Device(DeviceInfo { inner }),
                ProbedDeviceInfoOp::Hub(inner) => ProbedDevice::Hub(HubDeviceInfo { inner }),
            };
            connected.push(dev_info);
        }
        Ok(ProbeChanges {
            connected,
            disconnected: changes.disconnected,
        })
    }

    #[cfg(kmod)]
    /// Creates an event handler bound to this controller's interrupt source.
    pub fn create_event_handler(&mut self) -> EventHandler {
        let handler = self.backend.create_event_handler();
        EventHandler { handler }
    }

    /// Unmasks controller interrupts so completed transfers and port changes can be reported.
    ///
    /// Returns a backend error if the interrupt source cannot be enabled.
    pub fn enable_irq(&mut self) -> Result {
        self.backend.enable_irq()
    }

    /// Masks controller interrupts while preserving controller state.
    ///
    /// Returns a backend error if the interrupt source cannot be disabled.
    pub fn disable_irq(&mut self) -> Result {
        self.backend.disable_irq()
    }

    #[cfg(kmod)]
    /// Returns a snapshot of DWC2 transfer statistics, or `None` for other controllers.
    pub fn dwc2_transfer_stats(&self) -> Option<Dwc2TransferStats> {
        self.backend.dwc2_transfer_stats()
    }

    #[cfg(kmod)]
    /// Resets DWC2 transfer statistics; does nothing for non-DWC2 controllers.
    pub fn reset_dwc2_transfer_stats(&self) {
        self.backend.reset_dwc2_transfer_stats();
    }

    /// Opens and initializes a previously enumerated USB device.
    ///
    /// Returns a backend, initialization, or control-transfer error if the
    /// device cannot be opened or its initial metadata cannot be read.
    pub async fn open_device(&mut self, dev: &DeviceInfo) -> Result<Device> {
        let device = self.backend.open_device(dev.inner.as_ref()).await?;
        let mut device: Device = device.into();
        device.init().await?;
        Ok(device)
    }
}

/// Controller event handler that separates hard-IRQ acknowledgement from task-context draining.
pub struct EventHandler {
    handler: Box<dyn EventHandlerOp>,
}

impl EventHandler {
    /// Acknowledges one device IRQ without draining task-owned completions.
    pub fn acknowledge_irq(&self) -> bool {
        self.handler.acknowledge_irq()
    }

    /// Drains one event batch in task context.
    pub fn drain_event(&self) -> Event {
        self.handler.drain_event()
    }

    /// Rearms device interrupts after task-context event draining.
    pub fn rearm_irq(&self) {
        self.handler.rearm_irq()
    }

    /// 处理事件
    pub fn handle_event(&self) -> Event {
        self.handler.handle_event()
    }
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use core::{
        future::Future,
        pin::Pin,
        ptr,
        sync::atomic::{AtomicUsize, Ordering},
        task::{Context, Poll, RawWaker, RawWakerVTable, Waker},
    };

    use futures::{FutureExt, future::LocalBoxFuture};
    use usb_if::err::USBError;

    use super::*;
    use crate::backend::{
        BackendOp,
        ty::{DeviceOp, ProbeChangesOp},
    };

    #[derive(Default)]
    struct IrqCalls {
        init: AtomicUsize,
        enable: AtomicUsize,
        disable: AtomicUsize,
    }

    struct TestBackend {
        calls: Arc<IrqCalls>,
    }

    impl BackendOp for TestBackend {
        fn init<'a>(&'a mut self) -> futures::future::BoxFuture<'a, crate::err::Result> {
            self.calls.init.fetch_add(1, Ordering::Relaxed);
            async { Ok(()) }.boxed()
        }

        #[cfg(any(kmod, umod))]
        fn device_list<'a>(
            &'a mut self,
        ) -> futures::future::BoxFuture<'a, crate::err::Result<ProbeChangesOp>> {
            async {
                Ok(ProbeChangesOp {
                    connected: Vec::new(),
                    disconnected: Vec::new(),
                })
            }
            .boxed()
        }

        fn open_device<'a>(
            &'a mut self,
            _dev: &'a dyn crate::backend::ty::DeviceInfoOp,
        ) -> LocalBoxFuture<'a, crate::err::Result<Box<dyn DeviceOp>>> {
            async { Err(USBError::NotSupported) }.boxed_local()
        }

        #[cfg(kmod)]
        fn create_event_handler(&mut self) -> Box<dyn crate::backend::ty::EventHandlerOp> {
            Box::new(TestEventHandler)
        }

        fn enable_irq(&mut self) -> crate::err::Result {
            self.calls.enable.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn disable_irq(&mut self) -> crate::err::Result {
            self.calls.disable.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    #[cfg(kmod)]
    struct TestEventHandler;

    #[cfg(kmod)]
    impl crate::backend::ty::EventHandlerOp for TestEventHandler {
        fn acknowledge_irq(&self) -> bool {
            false
        }

        fn drain_event(&self) -> crate::backend::ty::Event {
            crate::backend::ty::Event::Nothing
        }

        fn rearm_irq(&self) {}
    }

    fn block_on_ready<F: Future>(mut future: F) -> F::Output {
        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);
        match unsafe { Pin::new_unchecked(&mut future) }.poll(&mut context) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("test future unexpectedly pending"),
        }
    }

    fn noop_waker() -> Waker {
        unsafe fn clone(_: *const ()) -> RawWaker {
            RawWaker::new(ptr::null(), &VTABLE)
        }
        unsafe fn wake(_: *const ()) {}
        unsafe fn wake_by_ref(_: *const ()) {}
        unsafe fn drop(_: *const ()) {}

        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop);

        unsafe { Waker::from_raw(RawWaker::new(ptr::null(), &VTABLE)) }
    }

    #[test]
    fn host_irq_control_forwards_to_backend() {
        let calls = Arc::new(IrqCalls::default());
        let mut host = USBHost {
            backend: Box::new(TestBackend {
                calls: calls.clone(),
            }),
            initialized: false,
        };

        host.enable_irq().unwrap();
        host.disable_irq().unwrap();

        assert_eq!(calls.enable.load(Ordering::Relaxed), 1);
        assert_eq!(calls.disable.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn host_init_is_idempotent() {
        let calls = Arc::new(IrqCalls::default());
        let mut host = USBHost {
            backend: Box::new(TestBackend {
                calls: calls.clone(),
            }),
            initialized: false,
        };

        block_on_ready(host.init()).unwrap();
        block_on_ready(host.init()).unwrap();

        assert_eq!(calls.init.load(Ordering::Relaxed), 1);
    }
}
