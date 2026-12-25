//! Terminal runtime shutdown before transferring control to another kernel.
//!
//! Firmware context and target entry validation remain owned by someboot.

/// Checks the static prerequisites for terminal handoff: one runtime CPU, no
/// bound device that cannot shut down, supported block runtime, and no user
/// address-space feature. Call while the old system can still reject the
/// transition. This precheck does not replace the final drain, IRQ
/// synchronization, controller stop or queue termination performed by
/// `enter()`.
pub fn supported() -> bool {
    if cfg!(feature = "uspace") {
        return false;
    }
    #[cfg(feature = "fs")]
    if !ax_block::block::runtime::BlockRuntime::handoff_supported() {
        return false;
    }
    crate::hal::cpu_num() == 1 && crate::devices::supports_shutdown()
}

/// Stops runtime services and invokes `enter` with this CPU's IRQs and
/// preemption disabled. A shutdown failure or a returning target resets the
/// machine; the stopped runtime is never resumed.
///
/// This currently requires exactly one runtime CPU. Other initialized DMA
/// subsystems must be added to the shutdown sequence before they can be used
/// with this capability.
///
/// # Safety
/// The application must have stopped its other tasks and I/O producers, closed
/// network handles and committed persistent state. `enter` must only transfer
/// control to an independently owned image; it must not sleep, allocate or use
/// runtime services. That image must install its own exception/CPU-local state
/// and stack before enabling interrupts or freeing inherited runtime memory.
/// A returning entry must preserve the caller's stack, MMU mappings, CPU-local
/// state and interrupt mask, as required by its calling convention. A kernel
/// that has replaced that execution context must not return to this caller.
pub unsafe fn enter(enter: impl FnOnce(ax_hal::boot::ExecutionSnapshot)) -> ! {
    if !supported() {
        reset_with_error("unsupported runtime handoff configuration");
    }

    // ArceOS owns the mounts and must finish writeback while block I/O works.
    #[cfg(feature = "fs")]
    if let Err(error) = ax_fs_ng::shutdown_filesystems() {
        reset_with_error(format_args!("filesystem: {error}"));
    }

    // SAFETY: the configuration check excludes other CPUs and unsupported
    // devices. The application has stopped its producers and owns the target
    // under the entry contract above; filesystem shutdown is complete.
    unsafe { enter_terminal(|| enter(active_execution())) }
}

/// Quiesces devices and transfers control once. No failure after this point
/// can return to the caller.
///
/// # Safety
/// The caller must admit only a single CPU and devices covered by this
/// shutdown sequence. It must finish its filesystem policy and exclude new
/// work from application or user tasks throughout shutdown. IRQs and kernel
/// workers must remain available to drain outstanding device work. The target
/// and callback must satisfy the execution and return requirements of [`enter`].
unsafe fn enter_terminal(enter: impl FnOnce()) -> ! {
    #[cfg(feature = "fs")]
    if let Err(error) = ax_block::block::runtime::release_block_irqs_for_passthrough() {
        reset_with_error(format_args!("block: {error}"));
    }
    #[cfg(feature = "net")]
    if let Err(error) = ax_net::shutdown_network() {
        reset_with_error(format_args!("network: {error}"));
    }
    let console = crate::serial::active_console();
    for runtime in crate::serial::runtimes() {
        if console.is_some_and(|console| core::ptr::eq(console, runtime)) {
            continue;
        }
        if let Err(error) = runtime.shutdown() {
            reset_with_error(format_args!("serial: {error}"));
        }
    }

    // Report success only after every non-console serial worker has stopped.
    // The console still needs its worker and IRQs to flush the final output.
    if let Ok(output) = crate::console::output() {
        if let Err(error) = output.write_text_all(b"runtime_handoff_devices_stopped\n") {
            reset_with_error(format_args!("console write: {error}"));
        }
        if let Err(error) = output.drain() {
            reset_with_error(format_args!("console drain: {error}"));
        }
    }

    // With one CPU and no live device DMA, this prevents every old background
    // task and IRQ from accessing pages the target's allocator may reuse.
    // Keep this guard alive through entry and the terminal reset on return.
    let _guard = crate::task::sync::PreemptIrqSaveGuard::new();
    if let Some(console) = console {
        // Keep the selected UART configured for the final diagnostic. The
        // existing terminal transition masks its IRQs and permanently excludes
        // normal register access; ordinary shutdown would remove this route.
        // One CPU with IRQs/preemption disabled cannot hold a competing gate.
        console.fail_console_closed();
    }
    crate::clock_event_runtime::take_current_clock_event_offline();
    enter();
    crate::hal::power::system_reset()
}

fn active_execution() -> ax_hal::boot::ExecutionSnapshot {
    let mut context = ax_hal::boot::ExecutionSnapshot::new();
    if let Err(error) = crate::thread::snapshot_current_execution(&mut context) {
        reset_with_error(error);
    }
    #[cfg(feature = "paging")]
    match ax_mm::visit_active_table_frames(|frame, bytes| {
        context.protect(ax_hal::boot::PhysicalRange::new(
            frame.as_usize() as u64,
            bytes as u64,
        ))
    }) {
        Ok(Ok(())) => {}
        _ => reset_with_error("cannot snapshot active table frames"),
    }
    context
}

fn reset_with_error(error: impl core::fmt::Display) -> ! {
    crate::emergency_console::write_fmt(format_args!("runtime_handoff_failed: {error}\n"));
    crate::hal::power::system_reset()
}

/// Checks the single-CPU device profile before the caller commits to shutdown.
#[cfg(all(feature = "fs", feature = "uspace", target_arch = "x86_64"))]
pub fn userspace_handoff_supported() -> bool {
    crate::hal::cpu_num() == 1
        && crate::devices::supports_shutdown()
        && ax_block::block::runtime::BlockRuntime::handoff_supported()
}

/// Drains a synchronized, single-task guest using the common device sequence.
///
/// # Safety
/// The caller must establish the prerequisites of [`enter`], except that
/// userspace is allowed with only its initial task left. No other task may
/// publish new work. The callback owns a validated target and must not return.
#[cfg(all(feature = "fs", feature = "uspace", target_arch = "x86_64"))]
pub unsafe fn enter_userspace(transfer: impl FnOnce()) -> ! {
    if !userspace_handoff_supported() {
        reset_with_error("unsupported userspace handoff");
    }
    if let Err(error) = ax_fs_ng::shutdown_filesystems() {
        reset_with_error(format_args!("filesystem: {error}"));
    }
    // SAFETY: only the final init remains. Its filesystem users are quiesced
    // and the supported single-CPU device set was checked before the drain.
    unsafe { enter_terminal(transfer) }
}
