//! SE3588 standalone shell policy for the RK806 power button.
use core::time::Duration;

use ax_driver::soc::PowerKey;
use ax_fs_ng::vfs::{current_fs_context, sync_all_cached_files};
use ax_std::thread;
use log::{info, warn};

pub(super) fn start() {
    let Some(mut key) = PowerKey::take() else {
        warn!("RK806 power key unavailable");
        return;
    };
    let root = current_fs_context().lock().root_dir().clone();
    let worker = thread::Builder::new()
        .name("rk806-key".into())
        .spawn(move || {
            let wake = KeyWake::install(&mut key);
            if wake.is_none() {
                warn!("RK806 GPIO interrupt unavailable, polling");
            }
            info!("RK806 power key armed");
            let mut failed = false;
            loop {
                if let Some(wake) = &wake {
                    wake.wait();
                } else {
                    thread::sleep(Duration::from_millis(100));
                }
                let Some(released) = key.poll_release() else {
                    if !failed {
                        warn!("RK806 power key read failed");
                    }
                    failed = true;
                    continue;
                };
                failed = false;
                if !released {
                    continue;
                }
                info!("RK806 power key released, syncing storage");
                // Keep the filesystem operational if a flush fails. The standalone
                // shell has no userspace shutdown manager to retry on our behalf.
                if sync_all_cached_files(false).is_err()
                    || root.sync(false).is_err()
                    || ax_block::block::sync_all_block_caches().is_err()
                {
                    warn!("RK806 storage sync failed, shutdown canceled");
                    continue;
                }
                info!("RK806 storage synced, requesting DEV_OFF");
                if key.request_power_off() {
                    thread::sleep(Duration::from_secs(2));
                }
                warn!("RK806 shutdown did not complete");
            }
        });
    if let Err(err) = worker {
        warn!("RK806 power key worker unavailable: {err:?}");
    }
}

use alloc::sync::Arc;

use ax_driver::soc::PowerKeyIrq;
use ax_runtime::task::{
    sync::irq::{IrqWaitCell, IrqWorkerWaiter},
    thread::current::current_thread_handle,
};
use starry::irq::{self, IrqPlacement, IrqRequest, IrqReturn, ShareMode};

struct KeyWake {
    line: Arc<PowerKeyIrq>,
    event: Arc<IrqWaitCell>,
    waiter: IrqWorkerWaiter,
    handle: Option<irq::IrqHandle>,
}

impl Drop for KeyWake {
    fn drop(&mut self) {
        self.line.mask();
        if let Some(handle) = self.handle.take()
            && let Err(err) = irq::free_irq(handle)
        {
            warn!("RK806 IRQ release failed: {err:?}");
        }
    }
}

impl KeyWake {
    fn install(key: &mut PowerKey) -> Option<Self> {
        let current = current_thread_handle()
            .inspect_err(|e| warn!("RK806 worker: {e:?}"))
            .ok()?;
        let (binding, pin) = key.interrupt()?;
        let id = ax_runtime::irq::resolve_binding_irq(binding)
            .inspect_err(|e| warn!("RK806 IRQ resolution: {e:?}"))
            .ok()?;
        let line = Arc::new(pin);
        let event = Arc::new(IrqWaitCell::new());
        let signal = event.clone();
        let pin = line.clone();
        let request = IrqRequest::new(move |_| {
            if !pin.handle() {
                return IrqReturn::Unhandled;
            }
            let _ = signal.notify();
            IrqReturn::Handled
        })
        .hard_handler()
        .placement(IrqPlacement::Fixed(irq::CpuId(0)))
        .share_mode(ShareMode::Shared);
        let wake = Self {
            line,
            event,
            waiter: IrqWorkerWaiter::new(current.wake_handle()),
            handle: Some(
                irq::request_irq(id, request)
                    .inspect_err(|e| warn!("RK806 IRQ registration: {e:?}"))
                    .ok()?,
            ),
        };
        key.enable_edges().or_else(|| {
            warn!("RK806 key unmask failed");
            None
        })?;
        info!("RK806 GPIO0_A7 IRQ bound: {id:?}");
        Some(wake)
    }

    fn wait(&self) {
        if !self.line.rearm() {
            // Another PMIC source may keep the shared pin low. Never
            // acknowledge it or unmask a permanently asserted level.
            thread::sleep(Duration::from_millis(100));
            return;
        }
        // A safety timeout preserves power-off if firmware loses the IRQ route.
        let result = self
            .waiter
            .wait_timeout(&self.event, Duration::from_secs(3));
        self.line.mask();
        match result {
            Ok(false) => info!("RK806 GPIO0_A7 IRQ wake"),
            Ok(true) => {}
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}
