//! Boot-only rendering. The final system selects its publication boundary.
use ax_boot_splash::{BootAssets, Product, Theme};
use ax_plat::boot::{self, Initramfs};

#[cfg(not(feature = "display"))]
pub(crate) type Scene = ();
#[cfg(feature = "display")]
#[derive(Clone, Copy)]
pub(crate) struct Scene {
    product: Product,
    theme: Theme,
    animated: bool,
}

fn assets(archive: Option<&Initramfs>) -> BootAssets<'_> {
    archive
        .and_then(|owner| BootAssets::open(owner.bytes()))
        .unwrap_or_default()
}

pub(crate) fn start(archive: Option<&Initramfs>) -> Option<Scene> {
    start_scene(assets(archive))
}

fn start_scene(data: BootAssets<'_>) -> Option<Scene> {
    let product = match option_env!("AX_BOOT_PRODUCT") {
        Some("ArceOS") => Product::ArceOS,
        Some("StarryOS") => Product::StarryOS,
        Some("Axvisor") => Product::Axvisor,
        _ => return None,
    };
    let mode = boot::bootargs()
        .unwrap_or("")
        .split_ascii_whitespace()
        .take_while(|arg| *arg != "--")
        .filter_map(|arg| arg.strip_prefix("splash="))
        .last();
    let animated = match mode {
        Some("off") => None,
        Some("logo") => Some(false),
        None | Some("auto") => Some(true),
        Some(_) => {
            warn!("Unknown splash mode, disabling boot artwork");
            None
        }
    }?;
    let brand = product;
    let theme = Theme::from_assets(data);
    if data.prefix_len() != 0 {
        ax_println!(
            "Boot display: external assets ({} bytes)",
            data.prefix_len()
        );
    }
    // Hypervisor displays need an explicit host assignment. Do not touch
    // firmware scanout while the guest device policy is still unknown.
    if !(cfg!(feature = "hv") || brand == Product::Axvisor) || cfg!(feature = "host-firmware") {
        // SAFETY: the primary CPU still owns the boot page tables. This call
        // ends before probing any controller or starting another CPU.
        unsafe {
            if boot::draw_early_display(&mut |layout, write| {
                let mut target = ax_boot_splash::Pixels::new(layout, write);
                let Ok(()) = brand.draw_assets(&mut target, data, theme);
            }) {
                ax_println!("Boot display: {brand:?} firmware frame");
            }
        }
    }
    #[cfg(not(feature = "display"))]
    {
        let _ = (animated, theme);
        Some(())
    }
    #[cfg(feature = "display")]
    Some(Scene {
        product,
        theme,
        animated,
    })
}

#[cfg(feature = "boot-splash-handoff")]
pub use native::finish_boot_display;
#[cfg(feature = "display")]
pub(crate) use native::{activate_display, finish};

#[cfg(feature = "display")]
mod native {
    use alloc::string::String;
    use core::time::Duration;

    use ax_boot_splash::{Extent, FourCc, Pixels, Scanout};
    use ax_graphics::{
        BootPixels, BootWriter,
        rdif_image::{Point, Rect},
    };
    use ax_plat::boot::FirmwareScanout;
    use ax_task::thread::ThreadHandle;

    use super::{BootAssets, Initramfs, Scene, assets};
    use crate::irq::FixedIrqWorkerSignal;

    static STOP: FixedIrqWorkerSignal = FixedIrqWorkerSignal::new();

    pub(crate) fn activate_display(
        scene: Option<Scene>,
        archive: Option<&Initramfs>,
        inherited: Option<FirmwareScanout>,
    ) -> Option<ThreadHandle> {
        let writer = match scene {
            Some(scene) => crate::devices::init_gpu(
                inherited,
                Some(&mut |pixels| {
                    paint(pixels, scene, Frame::Logo(assets(archive)));
                }),
            ),
            None => crate::devices::init_gpu(inherited, None),
        };
        if writer.is_some() {
            if ax_graphics::has_gpu() {
                info!("Boot display: native frame committed");
            } else {
                info!("Boot display: firmware frame committed");
            }
        }
        if !crate::gpu_irq_work::start() {
            return None;
        }
        let scene = scene.filter(|s| s.animated)?;
        let writer = writer?;
        match crate::thread::builder(String::from("boot-splash"))
            .spawn(move || animate(writer, scene))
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

    fn animate(mut writer: BootWriter, scene: Scene) {
        let start = ax_time::monotonic_time();
        let mut frames = 0;
        while let Ok(true) = STOP.wait_timeout(Duration::from_millis(scene.theme.interval_ms())) {
            let elapsed = ax_time::monotonic_time().saturating_sub(start).as_millis() as u64;
            match writer.paint(|pixels| paint(pixels, scene, Frame::Spinner(elapsed))) {
                Ok(true) => frames += 1,
                Ok(false) => return,
                Err(error) => {
                    warn!("Boot animation stopped: {error:?}");
                    return;
                }
            }
        }
        info!("Boot display: {frames} animation frames");
        if frames != 0
            && let Err(error) = writer.paint(|pixels| paint(pixels, scene, Frame::Clear))
        {
            warn!("Boot image restore failed: {error:?}");
        }
    }

    enum Frame<'a> {
        Logo(BootAssets<'a>),
        Spinner(u64),
        Clear,
    }

    fn paint(pixels: &mut BootPixels<'_>, scene: Scene, frame: Frame<'_>) -> Option<Rect> {
        let info = pixels.info();
        let layout = Scanout::new(
            Extent {
                width: info.width,
                height: info.height,
            },
            info.stride,
            FourCc::XRGB8888,
            info.fb_size,
        )?;
        let mut target = Pixels::new(layout, |offset, bytes| {
            if let Ok(pixel) = bytes.try_into() {
                pixels.write(offset, pixel);
            }
        });
        let Ok(area) = match frame {
            Frame::Logo(data) => {
                let Ok(()) = scene.product.draw_assets(&mut target, data, scene.theme);
                return None;
            }
            Frame::Spinner(ms) => scene.product.animate_themed(&mut target, ms, scene.theme),
            Frame::Clear => scene.theme.clear_animation(&mut target),
        };
        area.map(|r| Rect {
            origin: Point {
                x: r.top_left.x,
                y: r.top_left.y,
            },
            size: Extent {
                width: r.size.width,
                height: r.size.height,
            },
        })
    }
}
