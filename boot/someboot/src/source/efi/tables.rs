//! Publication of firmware FDT and ACPI pointers to the kernel.

use core::ffi::c_void;

use efi_boot::FirmwareTables;

use crate::acpi::set_rsdp;

pub(crate) fn find_fdt(firmware: &FirmwareTables<'_>) {
    firmware.with_config_table(|config_table| {
        if let Some(addr) = efi_boot::tables::find_fdt_address(config_table) {
            let fdt_addr =
                <crate::arch::Arch as crate::ArchTrait>::canonicalize_paddr(addr as usize);
            if crate::fdt::set_fdt_addr_phys_if_valid(fdt_addr) {
                println!("Found FDT at address: {:p}", addr);
            } else {
                println!("Ignoring invalid FDT at address: {:p}", addr);
            }
        } else {
            println!("No FDT found in UEFI config tables.");
        }
    })
}

pub(crate) fn find_acpi_rsdp(firmware: &FirmwareTables<'_>) {
    firmware.with_config_table(|config_table| {
        if let Some((version, addr)) = efi_boot::tables::find_acpi_address(config_table) {
            println!("Using ACPI {} RSDP at address: {:p}", version, addr);
            let rsdp = <crate::arch::Arch as crate::ArchTrait>::canonicalize_paddr(addr as usize)
                as *const c_void;
            set_rsdp(rsdp);
        } else {
            println!("No ACPI RSDP found in UEFI config tables.");
        }
    })
}

#[cfg(test)]
mod tests {
    use uefi::table::cfg::ConfigTableEntry;

    use super::*;

    #[test]
    fn finds_fdt_table_address_by_uefi_guid() {
        let fdt_addr = 0x1234_0000usize as *const c_void;
        let acpi_addr = 0x5678_0000usize as *const c_void;
        let tables = [
            ConfigTableEntry {
                guid: ConfigTableEntry::ACPI2_GUID,
                address: acpi_addr,
            },
            ConfigTableEntry {
                guid: uefi::guid!("b1b621d5-f19c-41a5-830b-d9152c69aae0"),
                address: fdt_addr,
            },
        ];

        assert_eq!(efi_boot::tables::find_fdt_address(&tables), Some(fdt_addr));
    }
}
