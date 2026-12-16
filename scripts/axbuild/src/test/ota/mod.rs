//! Persistent-image OTA scenarios for axloader.
use crate::axloader::{DEFAULT_UEFI_TARGET, LOONGARCH64_UEFI_TARGET};

mod ota_qemu;
pub(crate) use ota_qemu::test_direct_ota;
