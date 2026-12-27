//! Adapters from firmware protocols to the shared kernel boot sequence.

#[cfg(efi)]
pub(crate) mod efi;

#[derive(Clone, Copy)]
pub(crate) enum BootSource {
    Direct,
    #[cfg(efi)]
    Efi,
    #[cfg(all(efi, target_arch = "loongarch64"))]
    Inherited,
}
