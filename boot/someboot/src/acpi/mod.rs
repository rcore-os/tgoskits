use core::{ffi::c_void, mem::offset_of, ops::Range, ptr::NonNull};

use acpi::{
    AcpiError, AcpiTables,
    rsdp::Rsdp,
    sdt::{SdtHeader, Signature, facs::Facs, fadt::Fadt},
};

pub mod cpu;
#[cfg(not(target_arch = "riscv64"))]
pub(crate) mod earlycon;
mod handle;
pub mod power;

pub(crate) use handle::AcpiHandle;

use crate::mem::phys_to_virt;

/// RSDP存储
static mut RSDP: usize = 0;

/// 设置RSDP地址
#[allow(unused)]
pub(crate) fn set_rsdp(addr: *const c_void) {
    unsafe {
        RSDP = addr as usize;
    }
}

/// Returns the physical address of the firmware RSDP, if one was recorded.
pub fn rsdp_addr_phys() -> Option<usize> {
    let rsdp = unsafe { RSDP };
    (rsdp != 0).then_some(rsdp)
}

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
    rsdp_addr_phys().is_some_and(|address| check_console_tables(address, pages).is_none())
}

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
        table_ptr_with::<Rsdp>(pages, address, len, phys_to_virt)?;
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

// ACPI 1.0 stops immediately before the extended Length field.
const LEGACY_RSDP_LEN: usize = offset_of!(Rsdp, length);

/// # Safety
/// `pointer` must map the firmware RSDP at `address` for the extent required
/// by its revision, except for any overlap with the excluded `pages`.
unsafe fn read_rsdp(pointer: NonNull<u8>, address: usize, pages: &Range<usize>) -> Option<Rsdp> {
    let legacy_end = address.checked_add(LEGACY_RSDP_LEN)?;
    if address == 0 || crate::mem::overlaps(pages, &(address..legacy_end)) {
        return None;
    }
    // SAFETY: this part exists for every RSDP revision and is outside the UART pages.
    let legacy = unsafe { pointer.cast::<[u8; LEGACY_RSDP_LEN]>().as_ref() };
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
    bytes[..LEGACY_RSDP_LEN].copy_from_slice(legacy);
    // SAFETY: Rsdp is packed and all its fields accept every bit pattern.
    Some(unsafe { bytes.as_ptr().cast::<Rsdp>().read_unaligned() })
}

cfg_select! {
    any(test, target_arch = "x86_64") => {
        /// Validates the ACPI 2.0 RSDP, XSDT, direct XSDT children, and
        /// FADT-referenced DSDT/FACS extents before warm boot publishes RSDP.
        ///
        /// # Safety
        /// `reserved` must accept only nonempty, non-wrapping RESERVED ranges
        /// at nonzero addresses that remain readable and immutable.
        #[cfg(target_arch = "x86_64")]
        pub(crate) unsafe fn validate_warm_acpi(
            rsdp: usize,
            reserved: impl Fn(usize, usize) -> bool,
        ) -> Option<()> {
            // SAFETY: phys_to_virt maps retained firmware tables across boot phases.
            unsafe { validate_warm_acpi_with(rsdp, reserved, phys_to_virt) }
        }

        /// # Safety
        /// `to_virt` must map every range accepted by `reserved` to readable,
        /// immutable bytes for its full length.
        pub(crate) unsafe fn validate_warm_acpi_with(
            rsdp: usize,
            reserved: impl Fn(usize, usize) -> bool,
            to_virt: impl Fn(usize) -> *mut u8,
        ) -> Option<()> {
            if rsdp == 0 || !reserved(rsdp, size_of::<Rsdp>()) {
                return None;
            }
            let pointer = NonNull::new(to_virt(rsdp))?;
            // SAFETY: the full RSDP lies in original RESERVED firmware memory and
            // the caller maps retained pages as readable and immutable.
            let rsdp = unsafe { read_rsdp(pointer, rsdp, &(0..0)) }?;
            if rsdp.revision() != 2 || rsdp.length() as usize != size_of::<Rsdp>() {
                return None;
            }
            // SAFETY: the full descriptor was checked above and remains mapped and
            // immutable under the warm boot contract.
            let bytes = unsafe { pointer.cast::<[u8; size_of::<Rsdp>()]>().as_ref() };
            // `acpi` only sums the 36-byte extended descriptor for revision 2,
            // while ACPI 6.5 Table 5.3 also requires the 20-byte legacy prefix.
            valid_checksum(&bytes[..LEGACY_RSDP_LEN])?;
            match rsdp.validate() {
                Ok(()) => {}
                // The library checks the signature first, then returns on invalid
                // OEM text before checking the full ACPI 2.0 descriptor checksum.
                Err(AcpiError::RsdpInvalidOemId) => valid_checksum(bytes)?,
                Err(_) => return None,
            }
            let xsdt = usize::try_from(rsdp.xsdt_address()).ok()?;
            if xsdt == 0 || !reserved(xsdt, size_of::<SdtHeader>()) {
                return None;
            }
            let header = read_sdt_with(&(0..0), xsdt, &to_virt)?;
            let len = header.length() as usize;
            if header.signature != Signature::XSDT
                || !(len - size_of::<SdtHeader>()).is_multiple_of(8)
            {
                return None;
            }
            if !reserved(xsdt, len) {
                return None;
            }
            // SAFETY: the reserved check and `read_sdt_with` cover the whole root
            // table, which the caller maps as readable and immutable.
            let bytes = unsafe { core::slice::from_raw_parts(to_virt(xsdt).cast_const(), len) };
            valid_checksum(bytes)?;
            let header_len = size_of::<SdtHeader>();
            for &address in bytes[header_len..].as_chunks::<8>().0 {
                let entry = usize::try_from(u64::from_le_bytes(address)).ok()?;
                if entry == 0 || !reserved(entry, header_len) {
                    return None;
                }
                let child = read_sdt_with(&(0..0), entry, &to_virt)?;
                let child_len = child.length() as usize;
                if !reserved(entry, child_len) {
                    return None;
                }
                if child.signature == Signature::FADT {
                    // SAFETY: `reserved` and `read_sdt_with` validated the FADT's
                    // whole extent before inspecting its DSDT/FACS pointers.
                    unsafe { check_fadt_with(entry, child_len, &reserved, &to_virt) }?;
                }
            }
            Some(())
        }

        fn valid_checksum(bytes: &[u8]) -> Option<()> {
            (bytes.iter().fold(0u8, |sum, &byte| sum.wrapping_add(byte)) == 0).then_some(())
        }
    }
    _ => {}
}

fn console_allowed(pages: &Range<usize>, address: usize, len: usize) -> bool {
    address != 0
        && address
            .checked_add(len)
            .is_some_and(|end| !crate::mem::overlaps(pages, &(address..end)))
}

fn table_ptr_with<T>(
    pages: &Range<usize>,
    address: usize,
    len: usize,
    to_virt: impl Fn(usize) -> *mut u8,
) -> Option<NonNull<T>> {
    if !console_allowed(pages, address, len) {
        return None;
    }
    NonNull::new(to_virt(address).cast())
}

fn read_sdt(pages: &Range<usize>, address: usize) -> Option<SdtHeader> {
    read_sdt_with(pages, address, phys_to_virt)
}

fn read_sdt_with(
    pages: &Range<usize>,
    address: usize,
    to_virt: impl Fn(usize) -> *mut u8,
) -> Option<SdtHeader> {
    let pointer = table_ptr_with::<SdtHeader>(pages, address, size_of::<SdtHeader>(), &to_virt)?;
    // SAFETY: the validated ACPI root names this firmware-owned header, and
    // its address is outside the unchecked UART window.
    let header = unsafe { pointer.as_ptr().read_unaligned() };
    let len = header.length() as usize;
    if len < size_of::<SdtHeader>() {
        return None;
    }
    table_ptr_with::<SdtHeader>(pages, address, len, to_virt)?;
    Some(header)
}

fn check_console_fadt(pages: &Range<usize>, address: usize, len: usize) -> Option<()> {
    // SAFETY: read_sdt checked this firmware-owned FADT's whole extent,
    // and `console_allowed` excludes the unchecked UART pages before each access.
    unsafe {
        check_fadt_with(
            address,
            len,
            |addr, size| console_allowed(pages, addr, size),
            phys_to_virt,
        )
    }
}

/// # Safety
/// `to_virt` must map `[address, address + len)` and every range accepted by
/// `allowed` to readable, immutable firmware table bytes for its full length.
unsafe fn check_fadt_with(
    address: usize,
    len: usize,
    allowed: impl Fn(usize, usize) -> bool,
    to_virt: impl Fn(usize) -> *mut u8,
) -> Option<()> {
    // SAFETY: the caller validated `[address, address + len)` before reading FADT.
    let bytes = unsafe { core::slice::from_raw_parts(to_virt(address).cast_const(), len) };
    let revision = *bytes.get(offset_of!(SdtHeader, revision))?;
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
        // Match `acpi::sdt::fadt::Fadt::{dsdt_address,facs_address}`: 64-bit
        // extended pointers are defined from FADT revision 2 onward and must
        // fall inside the declared table length when revision >= 2.
        let extended = if revision >= 2 {
            u64::from_le_bytes(bytes.get(extended..extended + 8)?.try_into().ok()?)
        } else {
            0
        };
        let target = if extended == 0 {
            legacy
        } else {
            usize::try_from(extended).ok()?
        };
        if signature == Signature::DSDT {
            if target == 0 || !allowed(target, size_of::<SdtHeader>()) {
                return None;
            }
            let header = read_sdt_with(&(0..0), target, &to_virt)?;
            if header.signature != Signature::DSDT || !allowed(target, header.length() as usize) {
                return None;
            }
        } else if target != 0 {
            // FACS has a signature and length but is not an SDT.
            if !allowed(target, 8) {
                return None;
            }
            let prefix = table_ptr_with::<[u8; 8]>(&(0..0), target, 8, &to_virt)?;
            // SAFETY: `allowed` checked the 8-byte FACS prefix before reading.
            let bytes = unsafe { prefix.as_ref() };
            let len = u32::from_le_bytes(bytes[4..].try_into().ok()?) as usize;
            if bytes[..4] != *b"FACS" || len < size_of::<Facs>() || !allowed(target, len) {
                return None;
            }
            table_ptr_with::<u8>(&(0..0), target, len, &to_virt)?;
        }
    }
    Some(())
}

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
pub fn cpu_id_list() -> Option<impl Iterator<Item = usize>> {
    cpu::cpu_id_list()
}

#[cfg(test)]
fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |sum, &byte| sum.wrapping_sub(byte))
}

#[cfg(test)]
pub(crate) fn init_test_rsdp_xsdt(
    rsdp: &mut [u8; 36],
    xsdt: &mut [u8; 44],
    xsdt_addr: u64,
    child_addr: u64,
) {
    xsdt.fill(0);
    xsdt[..4].copy_from_slice(b"XSDT");
    xsdt[4..8].copy_from_slice(&44u32.to_le_bytes());
    xsdt[36..].copy_from_slice(&child_addr.to_le_bytes());
    xsdt[9] = checksum(xsdt);

    rsdp.fill(0);
    rsdp[..8].copy_from_slice(b"RSD PTR ");
    rsdp[9..15].copy_from_slice(b"BOCHS ");
    rsdp[15] = 2;
    rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
    rsdp[24..32].copy_from_slice(&xsdt_addr.to_le_bytes());
    rsdp[8] = checksum(&rsdp[..20]);
    rsdp[32] = checksum(rsdp);
}

#[cfg(test)]
pub(crate) fn init_test_fadt(
    buf: &mut [u8],
    revision: u8,
    legacy_dsdt: u32,
    ext_dsdt: u64,
    legacy_facs: u32,
    ext_facs: u64,
) {
    let len = buf.len() as u32;
    buf.fill(0);
    buf[..4].copy_from_slice(b"FACP");
    buf[4..8].copy_from_slice(&len.to_le_bytes());
    buf[offset_of!(SdtHeader, revision)] = revision;
    let (ld, lf) = (
        offset_of!(Fadt, dsdt_address),
        offset_of!(Fadt, firmware_ctrl),
    );
    buf[ld..ld + 4].copy_from_slice(&legacy_dsdt.to_le_bytes());
    buf[lf..lf + 4].copy_from_slice(&legacy_facs.to_le_bytes());
    let (xd, xf) = (
        offset_of!(Fadt, x_dsdt_address),
        offset_of!(Fadt, x_firmware_ctrl),
    );
    if buf.len() >= xd + 8 {
        buf[xd..xd + 8].copy_from_slice(&ext_dsdt.to_le_bytes());
    }
    if buf.len() >= xf + 8 {
        buf[xf..xf + 8].copy_from_slice(&ext_facs.to_le_bytes());
    }
    buf[9] = checksum(buf);
}

#[cfg(test)]
pub(crate) fn init_test_tables(rsdp: &mut [u8; 36], xsdt: &mut [u8; 44], apic: &mut [u8; 44]) {
    apic[..4].copy_from_slice(b"APIC");
    apic[4..8].copy_from_slice(&44u32.to_le_bytes());
    apic[9] = checksum(apic);
    let xsdt_addr = xsdt.as_ptr() as u64;
    init_test_rsdp_xsdt(rsdp, xsdt, xsdt_addr, apic.as_ptr() as u64);
}

#[cfg(test)]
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

    #[test]
    fn warm_acpi_validates_reserved_rsdp_and_xsdt() {
        let mut xsdt = [0u8; 44];
        let mut rsdp = [0u8; 36];
        let mut apic = [0u8; 44];
        init_test_tables(&mut rsdp, &mut xsdt, &mut apic);

        let check_warm_acpi = |rsdp: &[u8], xsdt: &[u8], apic: &[u8]| {
            let reserved = |start: usize, len: usize| {
                [rsdp, xsdt, apic]
                    .iter()
                    .any(|table| start == table.as_ptr() as usize && len <= table.len())
            };
            // SAFETY: the stack fixtures back the complete tables and `reserved`
            // bounds direct reads to their extents on any host architecture.
            unsafe {
                validate_warm_acpi_with(rsdp.as_ptr() as usize, reserved, |addr| addr as *mut u8)
            }
        };
        assert!(check_warm_acpi(&rsdp, &xsdt, &apic).is_some());
        // Break only the legacy checksum while preserving the full byte sum,
        // and break only the extended checksum while keeping legacy valid.
        let mut broken = rsdp;
        broken[8] = broken[8].wrapping_add(1);
        broken[32] = broken[32].wrapping_sub(1);
        assert!(check_warm_acpi(&broken, &xsdt, &apic).is_none());
        let mut bad_ext = rsdp;
        bad_ext[32] ^= 1;
        assert!(check_warm_acpi(&bad_ext, &xsdt, &apic).is_none());
        assert!(check_warm_acpi(&rsdp, &xsdt[..43], &apic).is_none());
        // The OEM field need not be UTF-8. Repair the legacy checksum so
        // the full descriptor still has the same byte sum.
        rsdp[9] = 0xff;
        rsdp[8] = 0;
        rsdp[8] = checksum(&rsdp[..LEGACY_RSDP_LEN]);
        assert!(check_warm_acpi(&rsdp, &xsdt, &apic).is_some());
        let mut broken_oem = rsdp;
        broken_oem[8] = broken_oem[8].wrapping_add(1);
        broken_oem[32] = broken_oem[32].wrapping_sub(1);
        assert!(check_warm_acpi(&broken_oem, &xsdt, &apic).is_none());
        rsdp[32] ^= 1;
        assert!(check_warm_acpi(&rsdp, &xsdt, &apic).is_none());
        rsdp[32] ^= 1;

        assert!(check_warm_acpi(&rsdp, &xsdt, &apic[..35]).is_none());
        assert!(check_warm_acpi(&rsdp, &xsdt, &apic[..43]).is_none());
        xsdt[9] ^= 1;
        assert!(check_warm_acpi(&rsdp, &xsdt, &apic).is_none());
        xsdt[36..].fill(0);
        xsdt[9] = 0;
        xsdt[9] = checksum(&xsdt);
        assert!(check_warm_acpi(&rsdp, &xsdt, &apic).is_none());

        // Check a second XSDT child and ensure denied headers are never dereferenced.
        let mut second = [0u8; 44];
        second[..4].copy_from_slice(b"MCFG");
        second[4..8].copy_from_slice(&44u32.to_le_bytes());
        second[9] = checksum(&second);
        let mut xsdt2 = [0u8; 52];
        xsdt2[..4].copy_from_slice(b"XSDT");
        xsdt2[4..8].copy_from_slice(&52u32.to_le_bytes());
        xsdt2[36..44].copy_from_slice(&(apic.as_ptr() as u64).to_le_bytes());
        xsdt2[44..52].copy_from_slice(&(second.as_ptr() as u64).to_le_bytes());
        xsdt2[9] = checksum(&xsdt2);
        let mut rsdp2 = rsdp;
        rsdp2[24..32].copy_from_slice(&(xsdt2.as_ptr() as u64).to_le_bytes());
        rsdp2[32] = 0;
        rsdp2[32] = checksum(&rsdp2);
        let check_two = |second_view: &[u8]| {
            let touched = core::cell::Cell::new(false);
            let reserved = |start: usize, len: usize| {
                [&rsdp2[..], &xsdt2[..], &apic[..], second_view]
                    .iter()
                    .any(|table| start == table.as_ptr() as usize && len <= table.len())
            };
            // SAFETY: stack fixtures back all tables; denied headers abort before reading.
            let ok = unsafe {
                validate_warm_acpi_with(rsdp2.as_ptr() as usize, reserved, |addr| {
                    if addr == second.as_ptr() as usize {
                        touched.set(true);
                    }
                    addr as *mut u8
                })
            };
            (ok.is_some(), touched.get())
        };
        assert_eq!(check_two(&second[..35]), (false, false));
        assert_eq!(check_two(&second[..43]), (false, true));
        assert_eq!(check_two(&second), (true, true));
    }

    #[test]
    fn warm_acpi_validates_fadt_indirect_tables() {
        let mut dsdt = [0u8; 48];
        dsdt[..4].copy_from_slice(b"DSDT");
        dsdt[4..8].copy_from_slice(&48u32.to_le_bytes());
        dsdt[9] = checksum(&dsdt);

        let mut facs = [0u8; 64];
        facs[..4].copy_from_slice(b"FACS");
        facs[4..8].copy_from_slice(&64u32.to_le_bytes());

        let check = |fadt: &[u8], dsdt_view: &[u8], facs_view: &[u8]| {
            let (mut rsdp, mut xsdt) = ([0u8; 36], [0u8; 44]);
            let xsdt_addr = xsdt.as_ptr() as u64;
            init_test_rsdp_xsdt(&mut rsdp, &mut xsdt, xsdt_addr, fadt.as_ptr() as u64);
            let (dsdt_hit, facs_hit) = (core::cell::Cell::new(false), core::cell::Cell::new(false));
            let (dsdt_addr, facs_addr) = (dsdt_view.as_ptr() as usize, facs_view.as_ptr() as usize);
            let reserved = |start: usize, len: usize| {
                [&rsdp[..], &xsdt[..], fadt, dsdt_view, facs_view]
                    .iter()
                    .any(|t| !t.is_empty() && start == t.as_ptr() as usize && len <= t.len())
            };
            // SAFETY: stack fixtures back all permitted slices; denied headers are never read.
            let ok = unsafe {
                validate_warm_acpi_with(rsdp.as_ptr() as usize, reserved, |addr| {
                    if addr == dsdt_addr {
                        dsdt_hit.set(true);
                    }
                    if addr == facs_addr {
                        facs_hit.set(true);
                    }
                    addr as *mut u8
                })
            };
            (ok.is_some(), dsdt_hit.get(), facs_hit.get())
        };

        let (dsdt_u64, facs_u64) = (dsdt.as_ptr() as u64, facs.as_ptr() as u64);
        let mut fadt = [0u8; size_of::<Fadt>()];

        // Nonzero extended pointers override legacy fields on rev >= 2; denied headers are untouched.
        init_test_fadt(&mut fadt, 2, 0xdead_beef, dsdt_u64, 0xbadc_afe0, facs_u64);
        assert_eq!(check(&fadt, &dsdt, &facs), (true, true, true));
        assert_eq!(check(&fadt, &dsdt[..35], &facs), (false, false, false));
        assert_eq!(check(&fadt, &dsdt[..47], &facs), (false, true, false));
        assert_eq!(check(&fadt, &dsdt, &facs[..7]), (false, true, false));
        assert_eq!(check(&fadt, &dsdt, &facs[..63]), (false, true, true));

        // Bad signatures and undersized headers are rejected for both DSDT and FACS.
        let mut bad_dsdt = dsdt;
        bad_dsdt[..4].copy_from_slice(b"XXXX");
        init_test_fadt(&mut fadt, 2, 0, bad_dsdt.as_ptr() as u64, 0, facs_u64);
        assert_eq!(check(&fadt, &bad_dsdt, &facs), (false, true, false));
        bad_dsdt = dsdt;
        bad_dsdt[4..8].copy_from_slice(&35u32.to_le_bytes());
        init_test_fadt(&mut fadt, 2, 0, bad_dsdt.as_ptr() as u64, 0, facs_u64);
        assert_eq!(check(&fadt, &bad_dsdt, &facs), (false, true, false));

        let mut bad_facs = facs;
        bad_facs[..4].copy_from_slice(b"XXXX");
        init_test_fadt(&mut fadt, 2, 0, dsdt_u64, 0, bad_facs.as_ptr() as u64);
        assert_eq!(check(&fadt, &dsdt, &bad_facs), (false, true, true));
        bad_facs = facs;
        bad_facs[4..8].copy_from_slice(&63u32.to_le_bytes());
        init_test_fadt(&mut fadt, 2, 0, dsdt_u64, 0, bad_facs.as_ptr() as u64);
        assert_eq!(check(&fadt, &dsdt, &bad_facs), (false, true, true));

        // Revision 1 ignores extended pointers even when the FADT buffer is full-sized.
        init_test_fadt(&mut fadt, 1, 0xdead_beef, dsdt_u64, 0xbadc_afe0, facs_u64);
        assert_eq!(check(&fadt, &dsdt, &facs), (false, false, false));

        // Absent FACS is allowed; absent DSDT is rejected without touching memory.
        init_test_fadt(&mut fadt, 2, 0, dsdt_u64, 0, 0);
        assert_eq!(check(&fadt, &dsdt, &[]), (true, true, false));
        init_test_fadt(&mut fadt, 2, 0, 0, 0, facs_u64);
        assert_eq!(check(&fadt, &dsdt, &facs), (false, false, false));

        // A revision-2 FADT truncated before the 64-bit extended fields is rejected.
        let mut short_fadt = [0u8; 116];
        init_test_fadt(&mut short_fadt, 2, 0x1000_0000, 0, 0x2000_0000, 0);
        assert_eq!(check(&short_fadt, &dsdt, &facs), (false, false, false));

        // Zero extended pointers, revision 1, and short rev-1 FADT fall back to legacy 32-bit fields.
        const LEGACY_DSDT: u32 = 0x1000_0000;
        const LEGACY_FACS: u32 = 0x2000_0000;
        for (is_short, rev, ext_d, ext_f) in [
            (false, 2, 0, 0),
            (false, 1, 0xdead_beef_u64, 0xbadc_afe0_u64),
            (true, 1, 0, 0),
        ] {
            let buf = if is_short {
                &mut short_fadt[..]
            } else {
                &mut fadt[..]
            };
            init_test_fadt(buf, rev, LEGACY_DSDT, ext_d, LEGACY_FACS, ext_f);
            let (mut rsdp, mut xsdt) = ([0u8; 36], [0u8; 44]);
            let xsdt_addr = xsdt.as_ptr() as u64;
            init_test_rsdp_xsdt(&mut rsdp, &mut xsdt, xsdt_addr, buf.as_ptr() as u64);
            for (facs_len, expected) in [(facs.len(), true), (facs.len() - 1, false)] {
                let facs_hit = core::cell::Cell::new(false);
                let reserved = |start: usize, len: usize| {
                    (start == rsdp.as_ptr() as usize && len <= rsdp.len())
                        || (start == xsdt.as_ptr() as usize && len <= xsdt.len())
                        || (start == buf.as_ptr() as usize && len <= buf.len())
                        || (start == LEGACY_DSDT as usize && len <= dsdt.len())
                        || (start == LEGACY_FACS as usize && len <= facs_len)
                };
                // SAFETY: synthetic 32-bit addresses resolve to live stack fixtures.
                let ok = unsafe {
                    validate_warm_acpi_with(rsdp.as_ptr() as usize, reserved, |addr| match addr {
                        a if a == LEGACY_DSDT as usize => dsdt.as_ptr().cast_mut(),
                        a if a == LEGACY_FACS as usize => {
                            facs_hit.set(true);
                            facs.as_ptr().cast_mut()
                        }
                        _ => addr as *mut u8,
                    })
                };
                assert_eq!((ok.is_some(), facs_hit.get()), (expected, true));
            }
        }
    }
}
