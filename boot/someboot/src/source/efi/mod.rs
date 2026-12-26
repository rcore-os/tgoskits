//! Shared kernel EFI handoff, after the entry in the architecture module.

pub(crate) mod console;
pub(crate) mod entry;
pub(crate) mod exit;
pub(crate) mod memmap;
pub(crate) mod payload;
pub(crate) mod runtime;
pub(crate) mod tables;

pub(crate) use runtime::system_table;
