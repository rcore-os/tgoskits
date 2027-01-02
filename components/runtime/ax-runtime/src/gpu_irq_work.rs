//! Task-context service for GPU interrupts and display events.

use alloc::{string::String, vec::Vec};
use core::time::Duration;

use ax_lazyinit::OnceLock;

use crate::irq::FixedIrqWorkerSignal;

static GPU_IRQ_WORK: FixedIrqWorkerSignal = FixedIrqWorkerSignal::new();
static GPU_IRQ_HANDLES: OnceLock<Vec<ax_irq::IrqHandle>> = OnceLock::new();

pub(crate) fn start() -> bool {
    let sources = ax_graphics::irq_sources();
    if !ax_graphics::has_graphics_device() {
        return false;
    }
    if let Err(error) = crate::thread::builder(String::from("gpu-irq-work")).spawn(|| {
        loop {
            // Reset readback need not generate an interrupt. Wait on a timer
            // only while a backing is retained and never under a device lock.
            let wait = if ax_graphics::service_native_display() {
                GPU_IRQ_WORK
                    .wait_timeout(Duration::from_millis(1))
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
        return false;
    }
    ax_graphics::set_irq_work_notifier(notify);
    let mut handles = Vec::with_capacity(sources.len());
    for (irq, owner) in sources {
        let Some(mut acknowledge) = owner.take_irq_action() else {
            continue;
        };
        let request = ax_irq::IrqRequest::new(move |_| {
            if acknowledge() {
                ax_irq::IrqReturn::Handled
            } else {
                ax_irq::IrqReturn::Unhandled
            }
        })
        .share_mode(ax_irq::ShareMode::Shared)
        .auto_enable(ax_irq::AutoEnable::No);
        let handle = match ax_irq::request_irq(irq, request) {
            Ok(handle) => handle,
            Err(error) => {
                warn!("failed to register GPU IRQ handler for {irq:?}: {error:?}");
                continue;
            }
        };
        if let Err(error) = ax_irq::enable_irq(handle) {
            if let Err(free_error) = ax_irq::retire_irq(handle) {
                warn!("failed to release GPU IRQ after enable failure: {free_error:?}");
            }
            warn!("failed to enable GPU IRQ handler for {irq:?}: {error:?}");
            continue;
        }
        owner.enable_irq_source();
        handles.push(handle);
    }
    GPU_IRQ_HANDLES.call_once(|| handles);
    true
}

fn notify() {
    GPU_IRQ_WORK.notify();
}
