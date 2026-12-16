//! RISC-V EFI boot protocol.

use uefi::{Status, StatusExt, proto::unsafe_protocol};

use crate::FirmwareBootContext;

#[derive(Debug)]
#[repr(C)]
#[unsafe_protocol("ccd15fec-6f73-4eec-8395-3e69e4b940bf")]
struct RiscvBootProtocol {
    revision: u64,
    get_boot_hart_id: unsafe extern "efiapi" fn(*mut Self, *mut usize) -> Status,
}

/// Reads the boot hart from the standard RISC-V EFI boot protocol.
pub fn boot_hart_id(boot: &FirmwareBootContext) -> uefi::Result<usize> {
    let handle = boot.get_handle_for_protocol::<RiscvBootProtocol>()?;
    let mut protocol = boot.open_protocol_exclusive::<RiscvBootProtocol>(handle)?;
    if protocol.revision < 0x0001_0000 {
        return Err(Status::UNSUPPORTED.into());
    }
    let mut hart_id = 0;
    // SAFETY: the exclusive guard supplies the protocol with its specified
    // layout, the output is aligned and live for the call, and firmware does
    // not retain that pointer. The guard closes before leaving this function.
    unsafe { (protocol.get_boot_hart_id)(&mut *protocol, &mut hart_id) }.to_result()?;
    Ok(hart_id)
}
