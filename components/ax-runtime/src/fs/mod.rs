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

        pub(crate) fn init(policy: RootPolicy, bootargs: Option<&str>) {
            block::init(policy, bootargs);
        }

        #[cfg(all(feature = "smp", feature = "ipi"))]
        pub(crate) fn online_smp() {
            block::online_smp();
        }
    } else {
        pub(crate) fn init(_policy: RootPolicy, _bootargs: Option<&str>) {}

        #[cfg(all(feature = "smp", feature = "ipi"))]
        pub(crate) fn online_smp() {}
    }
}
