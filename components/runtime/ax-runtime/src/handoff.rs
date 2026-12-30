//! Terminal runtime shutdown before transferring control to another kernel.
//!
//! Firmware context and target entry validation remain owned by someboot.

/// Checks terminal handoff admission without closing I/O. Call in task context
/// before loading an image and again before committing the transition.
/// Userspace kernels require a fixed platform topology whose sole admitted
/// endpoint is the shutdown-capable physical root disk. Other kernels retain
/// the general bound-device policy. Actual shutdown must still drain requests
/// and confirm device quiescence.
pub fn supported() -> bool {
    ax_percpu::cpu_num() == 1 && crate::devices::supports_shutdown() && storage_supported()
}

fn storage_supported() -> bool {
    cfg_select! {
        all(feature = "uspace", feature = "fs") => ax_plat::boot::uspace_handoff_device()
            .is_some_and(ax_fs_ng::root::block_handoff_supported),
        feature = "uspace" => false,
        feature = "fs" => ax_block::block::runtime::BlockRuntime::handoff_supported(),
        _ => true,
    }
}

/// Protects the current task's actual stack/TLS backing and all frames of the
/// private terminal root before device shutdown. The same task must enter on
/// this root; neither worker activity nor IRQs can extend its frame set.
#[cfg(feature = "uspace")]
pub fn prepare_uspace(
    table: &ax_mm::HandoffPageTable,
) -> Result<ax_plat::boot::ExecutionSnapshot, ax_plat::boot::HandoffError> {
    let mut context = ax_plat::boot::ExecutionSnapshot::new();
    crate::thread::snapshot_current_execution(&mut context)?;
    table.visit_table_frames(|frame, bytes| {
        context.protect(ax_plat::boot::PhysicalRange::new(
            frame.as_usize() as u64,
            bytes as u64,
        ))
    })?;
    Ok(context)
}

/// Terminal handoff for a userspace runtime (`uspace`).
///
/// The userspace kernel reserves its mounts before sealing the receiver's
/// record. Both entry paths commit filesystem shutdown while all device
/// workers and interrupts are still available.
///
/// # Safety
/// The caller must hold the kernel's single kexec transaction, have verified the
/// machine capability and image validity, and run on the boot CPU. `enter` must
/// not sleep, allocate or use runtime services. A returning entry resets the
/// machine; the stopped runtime is never resumed. The caller must exclude
/// other user tasks and stop external I/O producers before entering. Use the
/// same task and table as [`prepare_uspace`], retaining every mapping used by
/// the terminal callback until it transfers control.
#[cfg(all(feature = "uspace", feature = "fs"))]
pub unsafe fn enter_uspace(
    table: ax_mm::HandoffPageTable,
    filesystems: ax_fs_ng::FilesystemShutdown<'_>,
    enter: impl FnOnce(),
) -> ! {
    if !supported() {
        reset_with_error("unsupported kexec runtime configuration");
    }
    // A final journal commit can still submit block I/O. Finish it before
    // the common device shutdown path closes block admission.
    if let Err(error) = filesystems.commit() {
        reset_with_error(format_args!("filesystem: {error}"));
    }

    // SAFETY: the caller has excluded other producers on the only CPU.
    // Filesystems are closed and the device workers and IRQs can still drain.
    unsafe {
        enter_terminal(|| {
            // SAFETY: the terminal guard excludes IRQs and preemption; the
            // caller retains the prepared task and its execution mappings.
            table.install();
            enter();
        })
    }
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
pub unsafe fn enter(enter: impl FnOnce(ax_plat::boot::ExecutionSnapshot)) -> ! {
    if cfg!(feature = "uspace") || !supported() {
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
    ax_plat::power::system_reset()
}

fn active_execution() -> ax_plat::boot::ExecutionSnapshot {
    let mut context = ax_plat::boot::ExecutionSnapshot::new();
    if let Err(error) = crate::thread::snapshot_current_execution(&mut context) {
        reset_with_error(error);
    }
    #[cfg(feature = "paging")]
    match ax_mm::visit_active_table_frames(|frame, bytes| {
        context.protect(ax_plat::boot::PhysicalRange::new(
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
    ax_plat::power::system_reset()
}
