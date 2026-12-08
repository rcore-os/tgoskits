use crate::{
    ArchTrait, DCacheOp,
    arch::Arch,
    mem::{__kimage_va, dcache_range, virt_to_phys},
};

pub fn shutdown() -> ! {
    Arch::shutdown()
}
pub fn reset() -> ! {
    Arch::reset()
}

/// Calibrated TSC frequency for the delays between x86 startup IPIs.
#[cfg(target_arch = "x86_64")]
pub type SecondaryBootClock = core::num::NonZeroU64;

/// Architecture startup transports with no calibrated clock argument.
#[cfg(not(target_arch = "x86_64"))]
pub type SecondaryBootClock = ();

/// The immutable data used by the architecture's secondary CPU wake request.
pub struct SecondaryBootTarget {
    hardware_id: usize,
    metadata_paddr: usize,
}

/// Resolves the physical metadata of one CPU after primary platform setup.
pub fn secondary_boot_target(cpu_idx: usize) -> Option<SecondaryBootTarget> {
    let meta = crate::smp::cpu_meta(cpu_idx)?;
    Some(SecondaryBootTarget {
        hardware_id: meta.cpu_id,
        metadata_paddr: crate::smp::cpu_meta_addr(cpu_idx)?,
    })
}

impl SecondaryBootTarget {
    pub const fn hardware_id(&self) -> usize {
        self.hardware_id
    }

    /// Sends the architecture wake request using the prepared boot metadata.
    ///
    /// # Safety
    /// The caller must exclusively own the shared startup transport, have
    /// finalized the target's boot page tables, and published its startup
    /// state. The caller must retain that ownership until the target confirms
    /// it has left the shared trampoline, including if the wake request fails.
    pub unsafe fn kick(
        self,
        #[cfg(target_arch = "x86_64")] tsc_hz: core::num::NonZeroU64,
    ) -> Result<(), CpuOnError> {
        let entry = virt_to_phys(Arch::secondary_entry_fn_address().cast());
        let image = crate::mem::kimage_range();
        dcache_range(
            DCacheOp::Clean,
            __kimage_va(image.start),
            image.end - image.start,
        );
        // SAFETY: the caller owns the startup transport. The target bundles
        // validated metadata and the entry belongs to the mapped image.
        unsafe {
            Arch::kick_secondary_cpu(
                self.hardware_id,
                entry,
                self.metadata_paddr,
                cfg_select! {
                    target_arch = "x86_64" => tsc_hz,
                    _ => (),
                },
            )
        }
    }
}

/// Failure to start, observe, or release a secondary CPU.
#[derive(thiserror::Error, Debug)]
pub enum CpuOnError {
    /// The architecture or firmware does not implement secondary CPU startup.
    #[error("CPU on is not supported")]
    NotSupported,
    /// The target CPU is already running.
    #[error("CPU is already on")]
    AlreadyOn,
    /// The logical CPU index or architecture parameters are invalid.
    #[error("Invalid parameters")]
    InvalidParameters,
    /// Another CPU owns the serialized secondary startup lifecycle.
    #[error(
        "cannot start logical CPU {requested_logical_cpu}: logical CPU {active_logical_cpu} \
         already owns the secondary startup transport"
    )]
    StartupInProgress {
        requested_logical_cpu: usize,
        active_logical_cpu: usize,
    },
    /// Release was requested before the secondary reached the common entry.
    #[error(
        "logical CPU {logical_cpu} (hardware ID {hardware_id:#x}) has not reached the alive \
         synchronization point"
    )]
    NotAlive {
        logical_cpu: usize,
        hardware_id: usize,
    },
    /// The upper-layer wait policy expired before the secondary reported alive.
    #[error(
        "logical CPU {logical_cpu} (hardware ID {hardware_id:#x}) did not reach the alive \
         synchronization point"
    )]
    AliveTimeout {
        logical_cpu: usize,
        hardware_id: usize,
    },
    /// An architecture transport or internal lifecycle operation failed.
    #[error("Other error: {0}")]
    Other(#[from] anyhow::Error),
}
