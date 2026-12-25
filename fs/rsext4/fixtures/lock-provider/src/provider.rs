#[cfg(any(feature = "lock-api-spin", feature = "lock-api-irqsave"))]
mod atomic_raw;
#[cfg(feature = "host-blocking")]
mod host_blocking;
#[cfg(feature = "native-provider")]
mod native;

#[cfg(feature = "lock-api-spin")]
type SelectedRawMutex = atomic_raw::FixtureRawMutex;
#[cfg(feature = "lock-api-irqsave")]
type SelectedRawMutex = atomic_raw::FixtureRawMutex;
#[cfg(feature = "host-blocking")]
type SelectedRawMutex = host_blocking::HostBlockingRawMutex;

#[cfg(any(
    feature = "lock-api-spin",
    feature = "lock-api-irqsave",
    feature = "host-blocking"
))]
// SAFETY: The selected raw provider is reviewed in its owning module. The
// fixture selects exactly one provider, and rsext4 uses one mutex interface.
rsext4::sync::bind_mutex!(unsafe SelectedRawMutex);

#[cfg(feature = "lock-api-irqsave")]
pub(crate) fn verify_irq_state_transitions() {
    atomic_raw::verify_irq_state_transitions();
}

#[cfg(not(feature = "lock-api-irqsave"))]
pub(crate) fn verify_irq_state_transitions() {}

#[cfg(any(
    all(feature = "lock-api-spin", feature = "lock-api-irqsave"),
    all(
        feature = "unbound-link-api",
        any(
            feature = "host-blocking",
            feature = "lock-api-spin",
            feature = "lock-api-irqsave",
            feature = "native-provider"
        )
    ),
    all(
        feature = "native-provider",
        any(
            feature = "host",
            feature = "host-blocking",
            feature = "lock-api-spin",
            feature = "lock-api-irqsave"
        )
    )
))]
compile_error!("select exactly one fixture backend feature");

#[cfg(not(any(
    feature = "host-blocking",
    feature = "lock-api-spin",
    feature = "lock-api-irqsave",
    feature = "native-provider",
    feature = "unbound-link-api"
)))]
compile_error!("select one fixture backend or `unbound-link-api`");

#[cfg(all(feature = "lock-api-irqsave", not(target_arch = "riscv64")))]
compile_error!("lock-api-irqsave requires the RISC-V bare-metal target");

#[cfg(all(
    not(feature = "host"),
    not(any(target_arch = "riscv64", target_arch = "x86_64"))
))]
compile_error!("bare-metal startup is provided only for RISC-V and x86_64");
