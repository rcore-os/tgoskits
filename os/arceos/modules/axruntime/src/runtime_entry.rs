//! Primary runtime entry shared by the normal and experimental boot paths.

/// The primary ArceOS runtime entry, called by the platform bootstrap.
///
/// `cpu_id` identifies the primary CPU and `arg` is the bootloader argument.
#[cfg_attr(not(test), ax_plat::main)]
#[inline(never)]
pub fn rust_main(cpu_id: usize, arg: usize) -> ! {
    #[cfg(feature = "esp32p4-early-marker")]
    {
        let _ = (cpu_id, arg);
        unsafe extern "C" {
            fn __arceos_esp32p4_runtime_marker() -> !;
        }
        // SAFETY: the experimental board image provides this early callback.
        unsafe { __arceos_esp32p4_runtime_marker() }
    }
    #[cfg(not(feature = "esp32p4-early-marker"))]
    crate::bootstrap::rust_main_initialized_path(cpu_id, arg)
}
