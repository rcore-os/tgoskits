#![cfg_attr(not(feature = "host"), no_std)]
#![cfg_attr(not(feature = "host"), no_main)]
#![cfg_attr(not(feature = "host"), feature(alloc_error_handler))]

extern crate alloc;

#[cfg(feature = "host")]
fn main() {
    app::exercise_filesystem();
    println!("RSEXT4_LOCK_PROVIDER_MOUNT_AND_INODE_READ_PASSED");
}

#[cfg(not(feature = "host"))]
#[unsafe(no_mangle)]
pub extern "C" fn fixture_main() -> ! {
    app::exercise_filesystem();
    platform::uart_write(b"RSEXT4_LOCK_PROVIDER_MOUNT_AND_INODE_READ_PASSED\n");
    platform::qemu_exit(true)
}

#[cfg(not(feature = "host"))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    platform::uart_write(b"RSEXT4_LOCK_PROVIDER_MOUNT_AND_INODE_READ_FAILED\n");
    platform::qemu_exit(false)
}

#[cfg(not(feature = "host"))]
#[alloc_error_handler]
fn allocation_error(_: core::alloc::Layout) -> ! {
    platform::uart_write(b"RSEXT4_LOCK_PROVIDER_ALLOCATION_FAILED\n");
    platform::qemu_exit(false)
}

mod app;
mod block_device;
mod provider;

#[cfg(not(feature = "host"))]
mod allocator;
#[cfg(not(feature = "host"))]
mod platform;
#[cfg(not(feature = "host"))]
mod startup;
