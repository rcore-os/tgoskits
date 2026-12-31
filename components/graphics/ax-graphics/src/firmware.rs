//! A firmware scanout participates in the normal boot and session protocol.
use alloc::boxed::Box;
use core::sync::atomic::AtomicBool;

use ax_memory_addr::VirtAddr;
use ax_plat::mem::{DCacheOp, dcache_range};
use simple_display::{Scanout, SimpleDisplay};

use super::{
    BootPath, BootPixels, BootWriter, DisplayError, GRAPHICS, RegisteredGraphics, Registry,
    native_boot::NativeBoot, register_owner,
};

fn clean(address: usize, len: usize) {
    dcache_range(DCacheOp::Clean, VirtAddr::from_usize(address), len);
}

/// Register an inherited output after native discovery has finished.
///
/// # Safety
/// The caller transfers exclusive output ownership and a permanent aligned
/// mapping covering the entire layout. No device reset, guest or later probe
/// may invalidate it. Device mappings must allow natural-width volatile writes.
pub unsafe fn init_firmware_display(
    base: VirtAddr,
    layout: Scanout,
    device: bool,
    mut paint: Option<&mut dyn FnMut(&mut BootPixels<'_>)>,
) -> Result<Option<BootWriter>, DisplayError> {
    // SAFETY: the runtime has checked each page and sealed the aperture.
    // Once registered, the same owner lock serializes every output operation.
    let target =
        unsafe { SimpleDisplay::new(base.as_usize(), layout) }.ok_or(DisplayError::InvalidState)?;
    // SAFETY: The caller transfers exclusive ownership of the initialized,
    // permanently reserved aperture during bootstrap, before any other writer.
    let mut owner = unsafe {
        ax_driver::display::configure_firmware_output(target, (!device).then_some(clean))
    }
    .ok_or(DisplayError::InvalidState)?;
    let boot = NativeBoot::create(&mut owner, super::native_boot::BootStorage::Cpu, &mut paint)?;
    let writer = paint.map(|_| BootWriter {
        memory: boot.memory.clone(),
        info: boot.info,
        retained: false,
    });
    let path = BootPath::Native {
        boot: Some(Box::new(boot)),
        events: Default::default(),
    };
    let mut devices = Registry::new();
    let boot = register_owner(&mut devices, Box::new(owner), None, None, path);
    GRAPHICS.init_once(RegisteredGraphics {
        leased: AtomicBool::new(false),
        restore: AtomicBool::new(false),
        writing: AtomicBool::new(writer.is_some()),
        devices,
        boot,
        default_render: None,
    });
    log::info!(
        "Firmware framebuffer active: {}x{}, stride {}, {:?}",
        layout.size().width,
        layout.size().height,
        layout.stride(),
        layout.format()
    );
    Ok(writer)
}
