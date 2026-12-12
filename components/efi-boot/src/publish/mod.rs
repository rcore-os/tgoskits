//! Protocol publication by an initialized UEFI application.

#[cfg(target_os = "uefi")]
mod config_table;
#[cfg(target_os = "uefi")]
mod exit;
mod initrd;
#[cfg(target_os = "uefi")]
mod options;
#[cfg(target_os = "uefi")]
mod payload;

#[cfg(target_os = "uefi")]
pub use self::{
    config_table::ConfigTablePublication, exit::ExitWatch, options::InstalledLoadOptions,
    payload::InitrdPublication,
};
