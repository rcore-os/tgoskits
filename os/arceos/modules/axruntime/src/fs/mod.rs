cfg_if::cfg_if! {
    if #[cfg(feature = "fs")] {
        mod block;

        pub(crate) fn init(bootargs: Option<&str>, archive: Option<ax_hal::boot::Initramfs>, skip:usize) {
            block::init(bootargs,archive,skip);
        }

        #[cfg(all(feature = "smp", feature = "ipi"))]
        pub(crate) fn online_smp() {
            block::online_smp();
        }
    } else {
        pub(crate) fn init(_bootargs: Option<&str>,archive: Option<ax_hal::boot::Initramfs>, _skip:usize) {
            if let Some(owner)=archive {release_archive_pages(owner);}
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
pub(crate) fn release_archive_pages(archive: ax_hal::boot::Initramfs) {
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
