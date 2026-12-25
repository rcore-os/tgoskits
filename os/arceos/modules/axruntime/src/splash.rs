//! Boot-only rendering. The final system selects its publication boundary.
use ax_boot_splash::Product;

#[derive(Clone, Copy)]
pub(crate) enum Scene {
    Logo(Product),
    Animated(Product),
}

pub(crate) fn start() -> Option<Scene> {
    let product = match option_env!("AX_BOOT_PRODUCT") {
        Some("ArceOS") => Product::ArceOS,
        Some("StarryOS") => Product::StarryOS,
        Some("Axvisor") => Product::Axvisor,
        _ => return None,
    };
    let mode = ax_hal::boot::bootargs()
        .unwrap_or("")
        .split_ascii_whitespace()
        .take_while(|arg| *arg != "--")
        .filter_map(|arg| arg.strip_prefix("splash="))
        .last();
    let scene = match mode {
        Some("off") => None,
        Some("logo") => Some(Scene::Logo(product)),
        None | Some("auto") => Some(Scene::Animated(product)),
        Some(_) => {
            warn!("Unknown splash mode, disabling boot artwork");
            None
        }
    }?;
    let (Scene::Logo(brand) | Scene::Animated(brand)) = scene;
    // Hypervisor displays need an explicit host assignment. Do not touch
    // firmware scanout while the guest device policy is still unknown.
    if brand != Product::Axvisor {
        #[cfg(not(any(test, feature = "host-test")))]
        // SAFETY: the primary CPU still owns the boot page tables. This call
        // ends before probing any controller or starting another CPU.
        unsafe {
            if ax_hal::boot::draw_early_display(|layout, write| {
                let mut target = ax_boot_splash::Pixels::new(layout, write);
                let Ok(()) = brand.draw(&mut target);
            }) {
                ax_println!("Boot display: {brand:?} firmware frame");
            }
        }
    }
    Some(scene)
}

#[cfg(feature = "boot-splash-handoff")]
pub use native::finish_boot_display;
#[cfg(feature = "display")]
pub(crate) use native::{activate_display, finish};

#[cfg(feature = "display")]
mod native {
    use alloc::string::String;
    use core::time::Duration;

    use ax_boot_splash::{Extent, FourCc, Pixels, Product, Scanout};
    use ax_graphics::{BootPixels, BootWriter};
    use ax_task::thread::ThreadHandle;

    use super::Scene;
    use crate::irq::FixedIrqWorkerSignal;

    static STOP: FixedIrqWorkerSignal = FixedIrqWorkerSignal::new();

    pub(crate) fn activate_display(scene: Option<Scene>) -> Option<ThreadHandle> {
        let writer = match scene {
            Some(Scene::Logo(product) | Scene::Animated(product)) => {
                crate::devices::init_gpu(Some(&mut |pixels| paint(pixels, product, None)))
            }
            None => crate::devices::init_gpu(None),
        };
        if writer.is_some() {
            info!("Boot display: native frame committed");
        }
        if !crate::gpu_irq_work::start() {
            return None;
        }
        let Scene::Animated(product) = scene? else {
            return None;
        };
        let writer = writer?;
        match crate::thread::builder(String::from("boot-splash"))
            .spawn(move || animate(writer, product))
        {
            Ok(handle) => Some(handle),
            Err(error) => {
                warn!("Cannot animate boot image: {error:?}");
                None
            }
        }
    }

    #[cfg(feature = "boot-splash-handoff")]
    static HANDOFF: ax_sync::Mutex<Option<ThreadHandle>> = ax_sync::Mutex::new(None);

    pub(crate) fn finish(handle: Option<ThreadHandle>) {
        #[cfg(feature = "boot-splash-handoff")]
        {
            *HANDOFF.lock() = handle;
        }
        #[cfg(not(feature = "boot-splash-handoff"))]
        stop(handle);
    }

    /// Join the renderer before publishing DRM nodes or starting guests.
    #[cfg(feature = "boot-splash-handoff")]
    pub fn finish_boot_display() {
        let handle = HANDOFF.lock().take();
        stop(handle);
    }

    fn stop(handle: Option<ThreadHandle>) {
        if let Some(handle) = handle {
            STOP.notify();
            if let Err(error) = handle.join() {
                warn!("Boot display join failed: {error:?}");
            }
        }
    }

    fn animate(mut writer: BootWriter, product: Product) {
        let start = ax_hal::time::monotonic_time();
        let mut frames = 0;
        while let Ok(true) = STOP.wait_timeout(Duration::from_millis(75)) {
            let elapsed = ax_hal::time::monotonic_time()
                .saturating_sub(start)
                .as_millis() as u64;
            if writer
                .paint(|pixels| paint(pixels, product, Some(elapsed)))
                .is_err()
            {
                break;
            }
            if let Err(error) = writer.refresh() {
                warn!("Boot animation stopped: {error:?}");
                return;
            }
            frames += 1;
        }
        info!("Boot display: {frames} animation frames");
        if frames != 0
            && writer.paint(|pixels| paint(pixels, product, None)).is_ok()
            && let Err(error) = writer.refresh()
        {
            warn!("Boot image restore failed: {error:?}");
        }
    }

    fn paint(pixels: &mut BootPixels<'_>, product: Product, time: Option<u64>) {
        let info = pixels.info();
        let Some(layout) = Scanout::new(
            Extent {
                width: info.width,
                height: info.height,
            },
            info.stride,
            FourCc::XRGB8888,
            info.fb_size,
        ) else {
            return;
        };
        let mut target = Pixels::new(layout, |offset, bytes| {
            if let Ok(pixel) = bytes.try_into() {
                pixels.write(offset, pixel);
            }
        });
        if let Some(ms) = time {
            let Ok(_) = product.animate(&mut target, ms);
        } else {
            let Ok(()) = product.draw(&mut target);
        }
    }
}
