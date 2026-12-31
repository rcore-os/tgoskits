//! Verify GPU reset delivery, MCU boot and isolated command streams.
use alloc::sync::Arc;
use core::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use log::{info, warn};
use starry::irq::{self, IrqRequest, IrqReturn, ShareMode};

pub(super) fn check_reset() {
    let (mut gpu, mut endpoint, identity, binding) = match ax_driver::mali::take() {
        Ok(parts) => parts,
        Err(e) => {
            warn!("SE3588 GPU probe: {e:?}");
            return;
        }
    };
    info!(
        "Mali-G610 id={:#010x} shaders={:#x} AS={:#x} CSF={:#x}",
        identity.id, identity.shaders, identity.address_spaces, identity.csf
    );
    if identity.shaders.count_ones() != 4 || identity.address_spaces == 0 {
        warn!("Unexpected SE3588 GPU capabilities");
        return;
    }
    let Ok(id) = ax_runtime::irq::resolve_binding_irq(binding) else {
        warn!("GPU IRQ resolution failed");
        return;
    };
    let done = Arc::new(AtomicBool::new(false));
    let signal = done.clone();
    let request = IrqRequest::new(move |_| {
        if !endpoint.handle() {
            return IrqReturn::Unhandled;
        }
        // Publish only after the device acknowledged the completion.
        signal.store(true, Ordering::Release);
        IrqReturn::Handled
    })
    .hard_handler()
    .share_mode(ShareMode::Exclusive);
    let handle = match irq::request_irq(id, request) {
        Ok(handle) => handle,
        Err(e) => {
            warn!("GPU IRQ registration: {e:?}");
            return;
        }
    };
    let reset = gpu.start_reset();
    if reset.is_ok() {
        for _ in 0..100 {
            if done.load(Ordering::Acquire) {
                break;
            }
            ax_std::thread::sleep(Duration::from_millis(1));
        }
    }
    gpu.quiesce();
    if let Err(e) = irq::free_irq(handle) {
        warn!("GPU IRQ release: {e:?}");
        return;
    }
    let raw = gpu.raw_status();
    if reset.is_ok() && done.load(Ordering::Acquire) && raw == 0 {
        info!("SE3588 Mali-G610 soft reset IRQ OK {id:?}");
        let Some(dma) = ax_driver::mali::dma() else {
            warn!("GPU DMA unavailable");
            return;
        };
        let Ok(image) = ax_std::fs::read("/lib/firmware/mali_csffw.bin") else {
            warn!("CSF firmware unavailable");
            return;
        };
        // SAFETY: The platform binds this DMA domain to the same single
        // SE3588 GPU node. The reset IRQ has completed and been unregistered,
        // and the physical bus mapping is permanent for this boot.
        match unsafe {
            gpu.start_firmware(dma, &image, ax_driver::mali::geometry(), || {
                ax_std::thread::sleep(Duration::from_millis(1))
            })
        } {
            Ok((fw, renderer)) => {
                info!("SE3588 CSF ping and stream OK {fw:#x?}");
                if let Some(mut renderer) = renderer {
                    let size = renderer.geometry();
                    info!(
                        "SE3588 Mali-G610 XRGB full and partial OK {}x{}",
                        size.width(),
                        size.height()
                    );
                    match renderer
                        .start_client(dma, || ax_std::thread::sleep(Duration::from_millis(1)))
                    {
                        Ok(()) => info!("SE3588 Mali-G610 application queues OK"),
                        Err(error) => {
                            warn!("SE3588 Mali application queues unavailable {error:#x?}")
                        }
                    }
                    ax_driver::mali::publish(renderer);
                }
            }
            Err(err) => warn!("SE3588 CSF failed {err:#x?}"),
        }
    } else {
        warn!("GPU reset failed {reset:?} irq={id:?} raw={raw:#x}");
    }
}
