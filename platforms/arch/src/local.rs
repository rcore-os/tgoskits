use core::{num::NonZeroUsize, ptr::NonNull};

#[cfg(all(feature = "tls", not(feature = "uspace")))]
use ax_plat::arch::KernelTlsBase;
use ax_plat::arch::local::{CpuLocalRegisterError, CurrentContextSource};

#[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
mod entry;

core::cfg_select! {
    target_arch = "aarch64" => {
        mod aarch64;
        use aarch64 as current;
    }
    target_arch = "loongarch64" => {
        mod loongarch64;
        use loongarch64 as current;
    }
    target_arch = "riscv64" => {
        mod riscv;
        use riscv as current;
    }
    target_arch = "x86_64" => {
        mod x86_64;
        use x86_64 as current;
    }
}

struct OfficialRegisters;

// SAFETY: the target-selected implementation uses the same registers as its
// trap entry and task switch. Those establish the area on every processor
// before the runtime is allowed to access it.
ax_plat::arch::local::cpu_local_registers::impl_trait! {
    unsafe impl CpuLocalRegisters for OfficialRegisters {
        fn current_context_source() -> CurrentContextSource {
            current::CURRENT_SOURCE
        }

        unsafe fn install_cpu_base(
            area_base: NonZeroUsize,
            boot_context: NonNull<()>,
        ) -> Result<(), CpuLocalRegisterError> {
            current::validate_environment()?;
            // SAFETY: forwarded from the offline CPU installation contract.
            unsafe { current::install_cpu_base(area_base.get(), boot_context.as_ptr() as usize) };
            Ok(())
        }

        unsafe fn read_cpu_base() -> Result<usize, CpuLocalRegisterError> {
            // SAFETY: the caller provides the initialized kernel environment.
            unsafe { current::read_cpu_base() }
        }

        unsafe fn read_current_context() -> usize {
            // SAFETY: the caller retains the selected execution context.
            unsafe { current::read_current_context() }
        }

        unsafe fn write_current_context(context: NonNull<()>) {
            // SAFETY: the caller owns the register-backed bootstrap boundary.
            unsafe { current::write_current_context(context.as_ptr() as usize) };
        }

        unsafe fn read_cpu_index() -> Option<u32> {
            #[cfg(target_arch = "x86_64")]
            {
                // SAFETY: the caller retains an installed, pinned CPU area.
                Some(unsafe { current::read_cpu_index() })
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                None
            }
        }
    }
}

#[cfg(all(feature = "tls", not(feature = "uspace")))]
ax_plat::arch::local::kernel_tls_registers::impl_trait! {
    // SAFETY: each backend uses the thread-pointer register saved and restored
    // by its task context switch.
    unsafe impl KernelTlsRegisters for OfficialRegisters {
        fn read_kernel_tls() -> KernelTlsBase {
            KernelTlsBase::new(ax_cpu::registers::read_thread_pointer().as_usize())
        }

        unsafe fn write_kernel_tls(base: KernelTlsBase) {
            // SAFETY: the caller owns the execution context that uses this TLS.
            unsafe {
                ax_cpu::registers::write_thread_pointer(
                    ax_cpu::context::KernelTlsBase::new(base.as_usize()),
                );
            }
        }
    }
}

#[cfg(all(feature = "tls", not(feature = "uspace")))]
ax_plat::arch::local::kernel_tls_block::impl_trait! {
    // SAFETY: these layouts match the ELF TLS model used by the official
    // linked kernels; their linker scripts align the static image to 16 bytes.
    unsafe impl KernelTlsBlock for OfficialRegisters {
        fn layout(image_size: usize) -> Option<ax_plat::arch::local::KernelTlsBlockLayout> {
            const ALIGN: usize = 16;
            let image_size = image_size.checked_next_multiple_of(ALIGN)?;
            let (image_offset, thread_pointer_offset, size) = core::cfg_select! {
                target_arch = "x86_64" => {
                    (0, image_size, image_size.checked_add(core::mem::size_of::<usize>())?)
                }
                target_arch = "aarch64" => {
                    (ALIGN, 0, image_size.checked_add(ALIGN)?)
                }
                any(target_arch = "riscv64", target_arch = "loongarch64") => {
                    (0, 0, image_size)
                }
            };
            let allocation = core::alloc::Layout::from_size_align(size.max(1), ALIGN).ok()?;
            Some(ax_plat::arch::local::KernelTlsBlockLayout {
                allocation,
                image_offset,
                thread_pointer_offset,
            })
        }

        unsafe fn initialize_thread_control_block(
            base: NonNull<u8>,
            layout: ax_plat::arch::local::KernelTlsBlockLayout,
        ) {
            #[cfg(target_arch = "x86_64")]
            {
                // SAFETY: this ABI reserves an aligned word for the self pointer.
                let thread_pointer = unsafe { base.as_ptr().add(layout.thread_pointer_offset) };
                unsafe { thread_pointer.cast::<usize>().write(thread_pointer as usize) };
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                // An all-zero prefix (or no prefix) completes these TLS ABIs.
                let _ = (base, layout);
            }
        }
    }
}
