use ax_plat::boot::Initramfs;

/// Root filesystem selection made by a kernel before starting the runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RootPolicy {
    /// Probe all enabled filesystems.
    Automatic,
    /// Prefer rdinit or /init in the boot archive, probing ext4 for disk roots.
    EarlyUserspace,
    /// Leave disk root selection to the kernel after loading its boot resources.
    Deferred,
}

cfg_if::cfg_if! {
    if #[cfg(feature = "fs")] {
        mod block;

        pub(crate) fn init(policy: RootPolicy, bootargs: Option<&str>, archive: Option<Initramfs>) {
            block::init(policy, bootargs, archive);
        }

        #[cfg(all(feature = "smp", feature = "ipi"))]
        pub(crate) fn online_smp() {
            block::online_smp();
        }
    } else {
        pub(crate) fn init(_policy: RootPolicy, _bootargs: Option<&str>, archive: Option<Initramfs>) {
            if let Some(owner) = archive {
                release_archive_pages(owner);
            }
        }

        #[cfg(all(feature = "smp", feature = "ipi"))]
        pub(crate) fn online_smp() {}
    }
}

/// Attempts archive page reclamation once during boot.
///
/// Allocator acceptance commits the transfer by consuming the pending
/// credential. Rejection records a terminal retained state instead of
/// retrying; the inherited resource-pool record stays live as ownership
/// traceability and is not a retry credential for this stage. A retirement
/// failure after allocator acceptance is an unrecoverable internal invariant
/// violation and stops boot instead of leaving duplicate ownership.
fn release_archive_pages(archive: Initramfs) {
    let Some(reclaim) = archive.finish() else {
        return;
    };
    let range = reclaim.range();
    // SAFETY: finish consumed the only archive owner. These complete pages
    // remain mapped RAM, excluded from the seed and all retained resources.
    match unsafe { crate::boot_memory::add_boot_memory(range.start, range.size()) } {
        Ok(Some(managed)) => {
            // SAFETY: compact insertion accepted this exact section above.
            if let Err(error) = unsafe { reclaim.complete(managed) } {
                panic!(
                    "host initramfs transferred to allocator but failed to retire inherited \
                     allocation: {error}"
                );
            }
        }
        Ok(None) => {
            warn!("host initramfs pages retained: compact allocator metadata does not fit");
            reclaim.retain();
        }
        Err(error) => {
            warn!("host initramfs pages retained: {error}");
            reclaim.retain();
        }
    }
}
