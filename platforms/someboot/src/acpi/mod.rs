#[cfg(efi)]
use core::ffi::c_void;
use core::ops::Range;
#[cfg(feature = "acpi")]
use core::{mem::offset_of, ptr::NonNull};

#[cfg(feature = "acpi")]
use acpi::{
    AcpiError, AcpiTables,
    rsdp::Rsdp,
    sdt::{SdtHeader, Signature, fadt::Fadt},
};

#[cfg(feature = "acpi")]
pub mod cpu;
#[cfg(all(
    feature = "acpi",
    not(any(target_arch = "riscv32", target_arch = "riscv64"))
))]
pub(crate) mod earlycon;
#[cfg(feature = "acpi")]
mod handle;
#[cfg(feature = "acpi")]
pub mod power;
// pub mod ram;

#[cfg(feature = "acpi")]
pub(crate) use handle::AcpiHandle;

#[cfg(feature = "acpi")]
use crate::mem::phys_to_virt;

/// RSDP存储
#[cfg(feature = "acpi")]
static mut RSDP: usize = 0;

/// 设置RSDP地址
#[cfg(efi)]
pub(crate) fn set_rsdp(addr: *const c_void) {
    #[cfg(feature = "acpi")]
    // SAFETY: boot firmware and the EFI handoff are the only writers.
    unsafe {
        RSDP = addr as usize;
    }
    #[cfg(not(feature = "acpi"))]
    let _ = addr;
}

/// Returns the physical address of the firmware RSDP, if one was recorded.
pub fn rsdp_addr_phys() -> Option<usize> {
    #[cfg(feature = "acpi")]
    {
        // SAFETY: the RSDP is published before ACPI discovery and never mutated
        // after boot.
        let rsdp = unsafe { RSDP };
        (rsdp != 0).then_some(rsdp)
    }
    #[cfg(not(feature = "acpi"))]
    {
        None
    }
}

#[cfg(feature = "acpi")]
pub fn tables() -> Result<AcpiTables<AcpiHandle>, AcpiError> {
    let address = rsdp_addr_phys().ok_or(AcpiError::NoValidRsdp)?;
    let pointer = NonNull::new(phys_to_virt(address)).ok_or(AcpiError::NoValidRsdp)?;
    // SAFETY: the firmware supplies the retained RSDP at this physical address.
    let rsdp = unsafe { read_rsdp(pointer, address, &(0..0)) }.ok_or(AcpiError::NoValidRsdp)?;
    let (root, entry_size) = rsdp_root(&rsdp)?;
    read_sdt(&(0..0), root).ok_or(AcpiError::NoValidRsdp)?;
    // SAFETY: firmware retains this root table throughout boot.
    unsafe { AcpiTables::from_rsdt(AcpiHandle, root, entry_size) }
}

/// Rejects UART pages that can overlap live ACPI storage.
pub(crate) fn console_shares_table_page(pages: &Range<usize>) -> bool {
    #[cfg(feature = "acpi")]
    {
        rsdp_addr_phys().is_some_and(|address| check_console_tables(address, pages).is_none())
    }
    #[cfg(not(feature = "acpi"))]
    {
        let _ = pages;
        false
    }
}

#[cfg(feature = "acpi")]
fn check_console_tables(address: usize, pages: &Range<usize>) -> Option<()> {
    let pointer = NonNull::new(phys_to_virt(address))?;
    // SAFETY: the firmware supplies the retained RSDP. The reader excludes
    // the candidate UART pages before accessing any part of the descriptor.
    let rsdp = unsafe { read_rsdp(pointer, address, pages) }?;
    if rsdp.revision() > 1 {
        let len = rsdp.length() as usize;
        if len < size_of::<Rsdp>() {
            return None;
        }
        console_table_ptr::<Rsdp>(pages, address, len)?;
    }
    let (root, entry_size) = rsdp_root(&rsdp).ok()?;
    let header = read_sdt(pages, root)?;
    let expected = if entry_size == 4 {
        Signature::RSDT
    } else {
        Signature::XSDT
    };
    if header.signature != expected
        || !(header.length() as usize - size_of::<SdtHeader>()).is_multiple_of(entry_size)
    {
        return None;
    }
    // SAFETY: the RSDP identifies the retained root, and its complete extent
    // was checked above before visiting any entries.
    let tables = unsafe { AcpiTables::from_rsdt(AcpiHandle, root, entry_size) }.ok()?;
    for address in tables.table_entries() {
        let header = read_sdt(pages, address)?;
        if header.signature == Signature::FADT {
            check_console_fadt(pages, address, header.length() as usize)?;
        }
    }
    Some(())
}

/// # Safety
/// `pointer` must map the firmware RSDP at `address` for the extent required
/// by its revision, except for any overlap with the excluded `pages`.
#[cfg(feature = "acpi")]
unsafe fn read_rsdp(pointer: NonNull<u8>, address: usize, pages: &Range<usize>) -> Option<Rsdp> {
    // ACPI 1.0 stops immediately before the extended Length field.
    const LEGACY_LEN: usize = offset_of!(Rsdp, length);
    let legacy_end = address.checked_add(LEGACY_LEN)?;
    if address == 0 || crate::mem::overlaps(pages, &(address..legacy_end)) {
        return None;
    }
    // SAFETY: this part exists for every RSDP revision and is outside the UART pages.
    let legacy = unsafe { pointer.cast::<[u8; LEGACY_LEN]>().as_ref() };
    if legacy[offset_of!(Rsdp, revision)] > 1 {
        let end = address.checked_add(size_of::<Rsdp>())?;
        if crate::mem::overlaps(pages, &(legacy_end..end)) {
            return None;
        }
        // SAFETY: the revision supplies the extended descriptor, and both
        // its prefix and extension are outside the UART pages.
        return Some(unsafe { pointer.cast::<Rsdp>().as_ptr().read_unaligned() });
    }
    let mut bytes = [0; size_of::<Rsdp>()];
    bytes[..LEGACY_LEN].copy_from_slice(legacy);
    // SAFETY: Rsdp is packed and all its fields accept every bit pattern.
    Some(unsafe { bytes.as_ptr().cast::<Rsdp>().read_unaligned() })
}

#[cfg(feature = "acpi")]
fn console_table_ptr<T>(pages: &Range<usize>, address: usize, len: usize) -> Option<NonNull<T>> {
    let end = address.checked_add(len)?;
    if address == 0 || crate::mem::overlaps(pages, &(address..end)) {
        return None;
    }
    NonNull::new(phys_to_virt(address).cast())
}

#[cfg(feature = "acpi")]
fn read_sdt(pages: &Range<usize>, address: usize) -> Option<SdtHeader> {
    let pointer = console_table_ptr::<SdtHeader>(pages, address, size_of::<SdtHeader>())?;
    // SAFETY: the validated ACPI root names this firmware-owned header, and
    // its address is outside the unchecked UART window.
    let header = unsafe { *pointer.as_ref() };
    let len = header.length() as usize;
    if len < size_of::<SdtHeader>() {
        return None;
    }
    console_table_ptr::<SdtHeader>(pages, address, len)?;
    Some(header)
}

#[cfg(feature = "acpi")]
fn check_console_fadt(pages: &Range<usize>, address: usize, len: usize) -> Option<()> {
    // SAFETY: read_sdt checked this firmware-owned FADT's whole extent.
    let bytes = unsafe { core::slice::from_raw_parts(phys_to_virt(address).cast_const(), len) };
    for (legacy, extended, signature) in [
        (
            offset_of!(Fadt, dsdt_address),
            offset_of!(Fadt, x_dsdt_address),
            Signature::DSDT,
        ),
        (
            offset_of!(Fadt, firmware_ctrl),
            offset_of!(Fadt, x_firmware_ctrl),
            Signature::FACS,
        ),
    ] {
        let legacy = u32::from_le_bytes(bytes.get(legacy..legacy + 4)?.try_into().ok()?) as usize;
        let extended = bytes
            .get(extended..extended + 8)
            .and_then(|field| field.try_into().ok())
            .map(u64::from_le_bytes)
            .unwrap_or(0) as usize;
        let address = if extended == 0 { legacy } else { extended };
        if signature == Signature::DSDT {
            if read_sdt(pages, address)?.signature != Signature::DSDT {
                return None;
            }
        } else if address != 0 {
            // FACS has a signature and length but is not an SDT.
            let prefix = console_table_ptr::<[u8; 8]>(pages, address, 8)?;
            // SAFETY: the FADT names the retained FACS, and its prefix does
            // not overlap the unchecked UART window.
            let bytes = unsafe { prefix.as_ref() };
            let len = u32::from_le_bytes(bytes[4..].try_into().ok()?) as usize;
            if bytes[..4] != *b"FACS" || len < bytes.len() {
                return None;
            }
            console_table_ptr::<u8>(pages, address, len)?;
        }
    }
    Some(())
}

#[cfg(feature = "acpi")]
fn rsdp_root(rsdp: &Rsdp) -> Result<(usize, usize), AcpiError> {
    // Match the library's firmware compatibility without invoking its logger
    // before the kernel has installed the runtime logging context.
    match rsdp.validate() {
        Ok(()) | Err(AcpiError::RsdpInvalidChecksum | AcpiError::RsdpInvalidOemId) => {}
        Err(error) => return Err(error),
    }
    if rsdp.revision() > 1 && rsdp.xsdt_address() != 0 {
        let address = usize::try_from(rsdp.xsdt_address()).map_err(|_| AcpiError::NoValidRsdp)?;
        Ok((address, 8))
    } else {
        Ok((rsdp.rsdt_address() as usize, 4))
    }
}

/// Returns enabled CPU identifiers discovered from ACPI MADT entries.
///
/// The parser selects the architecture-appropriate MADT entries:
/// - x86_64: `LocalApic` and `LocalX2Apic` entries.
/// - AArch64: `Gicc` entries.
/// - RISC-V 64: `RINTC` entries.
/// - LoongArch64: `CorePic` entries.
///
/// # Returns
/// - `Some(iterator)`: an iterator over enabled CPU identifiers.
/// - `None`: the MADT is unavailable or contains no enabled CPU.
#[cfg(feature = "acpi")]
pub fn cpu_id_list() -> Option<impl Iterator<Item = usize>> {
    cpu::cpu_id_list()
}

#[cfg(not(feature = "acpi"))]
pub fn cpu_id_list() -> Option<impl Iterator<Item = usize>> {
    None::<core::iter::Empty<usize>>
}

#[cfg(all(test, feature = "acpi"))]
mod tests {
    use super::*;

    #[test]
    fn legacy_rsdp_at_page_end_does_not_claim_the_next_page() {
        let mut legacy = [0u8; 20];
        legacy[..8].copy_from_slice(b"RSD PTR ");
        legacy[16..20].copy_from_slice(&0x3000u32.to_le_bytes());
        let address = 0xfe0;
        let uart_pages = 0x1000..0x2000;
        // SAFETY: the fixture backs exactly an ACPI 1.0 descriptor.
        let rsdp = unsafe { read_rsdp(NonNull::from(&legacy).cast(), address, &uart_pages) }
            .expect("the 20-byte legacy RSDP fits in its own page");
        assert_eq!(rsdp_root(&rsdp).unwrap(), (0x3000, 4));

        let mut extended = [0u8; size_of::<Rsdp>()];
        extended[..legacy.len()].copy_from_slice(&legacy);
        extended[15] = 2;
        // SAFETY: the fixture backs the full ACPI 2.0 descriptor.
        assert!(
            unsafe { read_rsdp(NonNull::from(&extended).cast(), address, &uart_pages) }.is_none()
        );
    }

    #[test]
    fn rsdp_keeps_legacy_firmware_compatibility() {
        let mut bytes = [0u8; core::mem::size_of::<Rsdp>()];
        bytes[..8].copy_from_slice(b"RSD PTR ");
        bytes[16..20].copy_from_slice(&0x1000u32.to_le_bytes());

        for oem_byte in [0, 0xff] {
            bytes[9] = oem_byte;
            // SAFETY: Rsdp is packed and contains only integer fields.
            let rsdp = unsafe { &*bytes.as_ptr().cast::<Rsdp>() };
            assert_eq!(rsdp_root(rsdp).unwrap(), (0x1000, 4));
        }

        bytes[0] = 0;
        // SAFETY: Rsdp is packed and contains only integer fields.
        let rsdp = unsafe { &*bytes.as_ptr().cast::<Rsdp>() };
        assert!(matches!(
            rsdp_root(rsdp),
            Err(AcpiError::RsdpIncorrectSignature)
        ));
    }
}
