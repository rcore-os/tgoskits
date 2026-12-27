//! ESP-Hosted flash window discovery for the ESP32-S31.
//!
//! The firmware maps the `rootfs` and `data` partitions into the flash cache
//! and publishes the window through the shared block. The caller mounts a
//! read-only filesystem from the returned physical range.

use super::BootRootImage;

const SHM_ADDR: usize = 0x2f05_0000;
const SHM_SIZE: usize = 0x1000;
const SHM_MAGIC: u32 = 0x4d48_5345; // "ESHM"
const SHM_FLASH: usize = 0x0300;
const SHM_FLASH_SIZE: usize = SHM_FLASH;
const SHM_FLASH_MAP: usize = SHM_FLASH + 0x14;
const WINDOW_BLOCK_SIZE: usize = 512;
const WINDOW_FILESYSTEM: &str = "ext4";

fn read32(base: usize, offset: usize) -> u32 {
    // SAFETY: the caller mapped the complete shared-memory page.
    unsafe { core::ptr::read_volatile((base + offset) as *const u32) }
}

/// Returns the mapped flash window when the firmware published a ready
/// window containing an ext2 superblock.
pub(super) fn boot_root_image() -> Option<BootRootImage> {
    let board = rdrive::with_fdt(|fdt| {
        fdt.node(fdt.root_id())
            .is_some_and(|node| node.compatibles().any(|name| name == "espressif,esp32s31"))
    })
    .unwrap_or(false);
    if !board {
        return None;
    }
    let shm = crate::mmio::iomap(SHM_ADDR, SHM_SIZE)
        .map_err(|error| log::warn!("ESP32-S31 flash window unavailable: {error:?}"))
        .ok()?;
    let shm = shm.as_ptr() as usize;
    if read32(shm, 0) != SHM_MAGIC {
        log::warn!("ESP32-S31 flash window unavailable: shared block has no ESP-Hosted magic");
        return None;
    }
    let size = read32(shm, SHM_FLASH_SIZE) as usize;
    let map = read32(shm, SHM_FLASH_MAP) as usize;
    if size == 0 || map == 0 {
        log::warn!("ESP32-S31 flash window unavailable: size={size:#x} map={map:#x}");
        return None;
    }
    let window = crate::mmio::iomap(map, size)
        .map_err(|error| log::warn!("ESP32-S31 flash window mapping failed: {error:?}"))
        .ok()?;
    if size < 0x438 {
        log::warn!("ESP32-S31 flash window too small: {size:#x}");
        return None;
    }
    // SAFETY: the mapped window is at least one block long.
    let ext2_magic =
        unsafe { core::ptr::read_unaligned((window.as_ptr() as usize + 0x438) as *const u16) };
    if ext2_magic != 0xef53 {
        log::warn!(
            "ESP32-S31 flash window has no ext2 superblock (magic={ext2_magic:#x}); keeping the \
             initramfs root"
        );
        return None;
    }
    log::info!("ESP32-S31 flash window: map={map:#x} size={size:#x} (read-only ext2)");
    Some(BootRootImage {
        name: "esp32s31-flash",
        base: window.as_ptr() as usize,
        len: size,
        block_size: WINDOW_BLOCK_SIZE,
        filesystem: WINDOW_FILESYSTEM,
    })
}
