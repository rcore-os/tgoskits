//! Direct PCI DMA for the QEMU `virt` NVMe fixture.
//!
//! The machine describes this requester only through the two facts its firmware
//! view states: the tagged root `dma-ranges` of the enumerating controller and the
//! function's configuration space `reg` identity. This test requires the published
//! binding to be scoped to exactly that window, so it can tell a requester bound
//! from its own tagged root windows apart from one that kept the platform binding,
//! and it then drives real NVMe I/O through it.

use rdrive::probe::pci::PciAddress;

use crate::TestResult;

/// Device address window the fixture's root `dma-ranges` proves: the emulated RAM
/// aperture of the machine, identity mapped.
const WINDOW_START: u64 = 0x4000_0000;
const WINDOW_LEN: u64 = 0x2000_0000;

/// Inclusive last byte. Rounding up to a bit mask would incorrectly
/// advertise another 512 MiB beyond the end of the fixture's RAM.
const WINDOW_CEILING: u64 = WINDOW_START + WINDOW_LEN - 1;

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
    let binding = &bindings[0];
    let address = binding.address;
    if address != enumerated_nvme() {
        return Err("the direct PCI binding did not name the enumerated NVMe function");
    }
    // A window is `(device start, host start, length)`. This fixture is identity
    // mapped, so both sides name the same aperture, and the ceiling is derived from
    // that pair rather than from the device interval alone.
    if binding.windows != [(WINDOW_START, WINDOW_START, WINDOW_LEN)] {
        return Err("the direct PCI binding was not proven for the fixture's own window");
    }
    if binding.ceiling != WINDOW_CEILING {
        return Err("the direct PCI binding does not carry the window's ceiling");
    }
    println!(
        "PCI_DIRECT_BINDING address={address} windows={:?} ceiling={:#x}",
        binding.windows, binding.ceiling
    );
    Ok(address)
}

/// Requires the published binding to refuse an address outside that window.
fn verify_window_scope(address: PciAddress) -> TestResult {
    // A mask entirely below the window leaves no address this binding can serve,
    // so the request must be refused instead of escaping the proven window. The
    // check runs inside the binding owner, which never hands out its capability,
    // and it reports the address it served if it does not refuse.
    if let Err(served) = ax_driver::pci::require_direct_window_refusal(address, WINDOW_START - 1) {
        println!("PCI_DIRECT_WINDOW_ERROR {served}");
        return Err("a direct binding accepted an address outside its proven window");
    }
    // A requester that was never probed must not inherit a direct binding.
    if ax_driver::pci::bound_direct_endpoints()
        .iter()
        .any(|binding| binding.address == PciAddress::new(0, 0, 0x1f, 7))
    {
        return Err("an unprobed PCI function has a direct binding");
    }
    println!("PCI_DIRECT_WINDOW ceiling={WINDOW_CEILING:#x} outside_window_refused=true");
    Ok(())
}
