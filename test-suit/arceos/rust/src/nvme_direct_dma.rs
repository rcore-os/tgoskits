//! Direct PCI DMA for the QEMU `virt` NVMe fixture.
//!
//! The machine describes this requester only through the two facts its firmware
//! view states: the tagged root `dma-ranges` of the enumerating controller and the
//! function's configuration space `reg` identity. This test requires the published
//! binding to be scoped to exactly that window, so it can tell a requester bound
//! from its own tagged root windows apart from one that kept the platform binding,
//! and it then drives real NVMe I/O through it.

use dma_api::{DmaCoherency, DmaConstraints, DmaDomainId};
use rdrive::probe::pci::PciAddress;

use crate::TestResult;

/// Device address window the fixture's root `dma-ranges` proves: the emulated RAM
/// aperture of the machine, identity mapped.
const WINDOW_START: u64 = 0x4000_0000;
const WINDOW_LEN: u64 = 0x2000_0000;

/// Inclusive highest device address that window can produce, rounded up to an
/// all-ones mask. This is the ceiling the published binding carries.
const WINDOW_CEILING: u64 = 0x7fff_ffff;

pub fn run() -> TestResult {
    let address = verify_direct_binding()?;
    verify_window_scope(address)?;
    crate::nvme::verify_nvme_io()?;
    println!("NVME_DIRECT_DMA_OK address={address}");
    Ok(())
}

/// The function this machine enumerates for `-device nvme` with `-nic none`.
fn enumerated_nvme() -> PciAddress {
    PciAddress::new(0, 0, 1, 0)
}

/// Requires the enumerated NVMe function to be the requester bound from the
/// fixture's tagged root window set.
fn verify_direct_binding() -> Result<PciAddress, &'static str> {
    let bindings = ax_driver::pci::bound_direct_endpoints();
    if bindings.len() != 1 {
        return Err("the fixture must publish exactly one direct PCI binding");
    }
    let (address, windows) = &bindings[0];
    if *address != enumerated_nvme() {
        return Err("the direct PCI binding did not name the enumerated NVMe function");
    }
    if windows.as_slice() != [(WINDOW_START, WINDOW_LEN)] {
        return Err("the direct PCI binding was not proven for the fixture's own window");
    }
    println!("PCI_DIRECT_BINDING address={address} windows={windows:?}");
    Ok(*address)
}

/// Requires the published capability to stay inside that window.
fn verify_window_scope(address: PciAddress) -> TestResult {
    let dma = ax_driver::pci::bound_direct_dma(address)
        .ok_or("the NVMe requester has no published direct capability")?;
    let info = dma.info();
    if info.domain() != DmaDomainId::Direct {
        return Err("the published capability is not a direct binding");
    }
    if info.coherency() != DmaCoherency::Coherent {
        return Err("the published capability is not the coherent binding the chain declares");
    }
    if info.constraints().addr_mask != WINDOW_CEILING {
        return Err("the published ceiling is not the proven window's ceiling");
    }
    // A mask entirely below the window leaves no address this binding can serve,
    // so the request must be refused instead of escaping the proven window.
    let outside = dma.with_constraints(DmaConstraints::new(WINDOW_START - 1));
    if outside
        .coherent_array_zero_with_align::<u8>(4096, 4096)
        .is_ok()
    {
        return Err("a direct binding handed out an address outside its proven window");
    }
    // A requester that was never probed must not inherit a direct binding.
    if ax_driver::pci::bound_direct_dma(PciAddress::new(0, 0, 0x1f, 7)).is_some() {
        return Err("an unprobed PCI function has a direct binding");
    }
    println!("PCI_DIRECT_WINDOW ceiling={WINDOW_CEILING:#x} outside_window_refused=true");
    Ok(())
}
