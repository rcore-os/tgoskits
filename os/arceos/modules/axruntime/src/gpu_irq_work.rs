//! Task-context service for GPU interrupts and display events.

use alloc::{string::String, vec::Vec};
use core::time::Duration;

use ax_lazyinit::OnceLock;

use crate::irq::FixedIrqWorkerSignal;

static GPU_IRQ_WORK: FixedIrqWorkerSignal = FixedIrqWorkerSignal::new();
static GPU_IRQ_HANDLES: OnceLock<Vec<ax_hal::irq::IrqHandle>> = OnceLock::new();

pub(crate) fn start() {
    let sources = ax_graphics::irq_sources();
    if !ax_graphics::has_graphics_device() {
        return;
    }
    if let Err(error) = crate::thread::builder(String::from("gpu-irq-work")).spawn(|| {
        let mut boot_stop_pending = true;
        loop {
            // Reset readback need not generate an interrupt. Wait on a timer
            // only while a backing is retained and never under a device lock.
            boot_stop_pending = boot_stop_pending && ax_graphics::retry_boot_scanout_stop();
            let native_pending = ax_graphics::service_native_display();
            let wait = if boot_stop_pending || native_pending {
                GPU_IRQ_WORK
                    .wait_timeout(Duration::from_millis(if native_pending { 1 } else { 10 }))
                    .map(|_| ())
            } else {
                GPU_IRQ_WORK.wait()
            };
            wait.unwrap_or_else(|error| panic!("GPU IRQ worker could not wait: {error}"));
            for attempt in 0..3 {
                match ax_graphics::service_irq_work() {
                    Ok(()) => break,
                    Err(_) if attempt < 2 => {
                        crate::task::thread::current::sleep(Duration::from_millis(1));
                    }
                    Err(error) => {
                        warn!("GPU IRQ work failed: {error}");
                        break;
                    }
                }
            }
        }
    }) {
        warn!("failed to start GPU IRQ worker: {error:?}");
        return;
    }
    ax_graphics::set_irq_work_notifier(notify);
    let mut handles = Vec::with_capacity(sources.len());
    for (irq, owner) in sources {
        let endpoint = owner.clone();
        let request = ax_hal::irq::IrqRequest::new(move |_| {
            if endpoint.handle_irq() {
                ax_hal::irq::IrqReturn::Handled
            } else {
                ax_hal::irq::IrqReturn::Unhandled
            }
        })
        .share_mode(ax_hal::irq::ShareMode::Shared)
        .auto_enable(ax_hal::irq::AutoEnable::No);
        let handle = match ax_hal::irq::request_irq(irq, request) {
            Ok(handle) => handle,
            Err(error) => {
                warn!("failed to register GPU IRQ handler for {irq:?}: {error:?}");
                continue;
            }
        };
        if let Err(error) = ax_hal::irq::enable_irq(handle) {
            if let Err(free_error) = ax_hal::irq::free_irq(handle) {
                warn!("failed to release GPU IRQ after enable failure: {free_error:?}");
            }
            warn!("failed to enable GPU IRQ handler for {irq:?}: {error:?}");
            continue;
        }
        owner.enable_irq_source();
        handles.push(handle);
    }
    GPU_IRQ_HANDLES.call_once(|| handles);
}

fn notify() {
    GPU_IRQ_WORK.notify();
}
