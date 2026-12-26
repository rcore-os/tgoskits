use core::mem::{offset_of, size_of};

use acpi::{
    AcpiError, AcpiTables,
    address::{AddressSpace, GenericAddress, RawGenericAddress},
    sdt::{
        Signature,
        spcr::{Spcr, SpcrInterfaceType},
    },
};
use some_serial::ns16550::{MmioLayout, UartVariant};

use crate::{
    acpi::AcpiHandle,
    console::{ConsoleSpec, EarlyUartInitError, MmioUart, UartKind},
};

const BASE_OFFSET: usize = offset_of!(Spcr, base_address);
const BASE_END: usize = BASE_OFFSET + size_of::<RawGenericAddress>();
const CLOCK_OFFSET: usize = offset_of!(Spcr, uart_clock_freq);
const CLOCK_END: usize = CLOCK_OFFSET + size_of::<u32>();

pub(crate) fn discover() -> Option<Result<ConsoleSpec, EarlyUartInitError>> {
    discover_spcr(crate::acpi::tables()).transpose()
}

fn discover_spcr(
    tables: Result<AcpiTables<AcpiHandle>, AcpiError>,
) -> Result<Option<ConsoleSpec>, EarlyUartInitError> {
    // An unavailable ACPI root has not identified a UART. Let other sources
    // supply one. Errors in a discovered SPCR still propagate to the caller.
    let Ok(tables) = tables else {
        return Ok(None);
    };
    let Some((paddr, header)) = tables
        .table_headers()
        .find(|(_, h)| h.signature == Signature::SPCR)
    else {
        return Ok(None);
    };

    // Older revisions lack the clock field. Map only the fields we consume.
    let revision = header.revision();
    let len = if revision > 2 { CLOCK_END } else { BASE_END };
    let base = crate::mem::phys_to_virt(paddr);
    if paddr == 0 || base.is_null() || (header.length() as usize) < len {
        return Err(EarlyUartInitError::InvalidSpcrTable);
    }
    // SAFETY: the retained firmware table advertises at least this prefix.
    // No reference to the larger, newer Spcr struct is created.
    let bytes = unsafe { core::slice::from_raw_parts(base, len) };
    parse_spcr(bytes, revision)
}

fn parse_spcr(bytes: &[u8], revision: u8) -> Result<Option<ConsoleSpec>, EarlyUartInitError> {
    let raw = bytes
        .get(BASE_OFFSET..BASE_END)
        .ok_or(EarlyUartInitError::TruncatedSpcrAddress)?;
    let base_address = u64::from_le_bytes(raw[4..].try_into().unwrap());
    if base_address == 0 {
        // SPCR disables redirection when the base address is zero.
        return Ok(None);
    }
    let address = GenericAddress::from_raw(RawGenericAddress {
        address_space: raw[0],
        bit_width: raw[1],
        bit_offset: raw[2],
        access_size: raw[3],
        address: base_address,
    })
    .map_err(|_| EarlyUartInitError::InvalidSpcrRegister)?;
    if address.bit_offset != 0 {
        return Err(EarlyUartInitError::InvalidSpcrRegister);
    }
    let clock = if revision > 2 {
        let bytes = bytes
            .get(CLOCK_OFFSET..CLOCK_END)
            .ok_or(EarlyUartInitError::TruncatedSpcrClock)?;
        u32::from_le_bytes(bytes.try_into().unwrap())
    } else {
        0
    };
    let interface = SpcrInterfaceType::from(bytes[offset_of!(Spcr, interface_type)]);
    let spec = match (interface, address.address_space) {
        (
            SpcrInterfaceType::Full16550 | SpcrInterfaceType::Generic16550,
            AddressSpace::SystemMemory,
        ) => {
            // GAS access_size encodes 0 (unspecified), then 1/2/4/8 bytes.
            let width = match address.access_size {
                0 | 1 => 1,
                2 => 2,
                3 => 4,
                _ => return Err(EarlyUartInitError::UnsupportedSpcrAccessSize),
            };
            let layout = MmioLayout::new(width, width)
                .map_err(|_| EarlyUartInitError::InvalidSpcrUartLayout)?;
            mmio_spec(
                address,
                clock,
                UartKind::Ns16550 {
                    layout,
                    variant: UartVariant::Standard,
                },
            )?
        }
        (SpcrInterfaceType::ArmPL011, AddressSpace::SystemMemory)
            if matches!(address.access_size, 0 | 3) =>
        {
            mmio_spec(address, clock, UartKind::Pl011)?
        }
        #[cfg(target_arch = "x86_64")]
        (
            SpcrInterfaceType::Full16550 | SpcrInterfaceType::Generic16550,
            AddressSpace::SystemIo,
        ) if address.access_size <= 1 => {
            let base = u16::try_from(address.address)
                .ok()
                .filter(|base| *base <= u16::MAX - 7)
                .ok_or(EarlyUartInitError::InvalidSpcrIoPort)?;
            ConsoleSpec::Port { base, clock }
        }
        _ => return Err(EarlyUartInitError::UnsupportedSpcrUart),
    };
    Ok(Some(spec))
}

fn mmio_spec(
    address: GenericAddress,
    clock: u32,
    kind: UartKind,
) -> Result<ConsoleSpec, EarlyUartInitError> {
    let base =
        usize::try_from(address.address).map_err(|_| EarlyUartInitError::InvalidSpcrMmioAddress)?;
    let paddr = <crate::arch::Arch as crate::ArchTrait>::canonicalize_paddr(base);
    kind.validate_window(paddr, kind.register_len())?;
    Ok(ConsoleSpec::Mmio(MmioUart { paddr, clock, kind }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_acpi_root_does_not_identify_a_console() {
        assert!(matches!(
            discover_spcr(Err(AcpiError::RsdpIncorrectSignature)),
            Ok(None)
        ));
    }

    #[test]
    fn spcr_distinguishes_disabled_redirection_from_invalid_registers() {
        let mut bytes = [0; BASE_END];
        assert!(matches!(parse_spcr(&bytes, 2), Ok(None)));
        bytes[BASE_OFFSET..BASE_OFFSET + 4].copy_from_slice(&[1, 8, 0, 1]);
        assert!(matches!(parse_spcr(&bytes, 2), Ok(None)));

        bytes[BASE_OFFSET + 4..BASE_END].copy_from_slice(&0x1000u64.to_le_bytes());
        bytes[BASE_OFFSET] = 0x0b;
        assert!(parse_spcr(&bytes, 2).is_err());
        bytes[BASE_OFFSET] = 0;
        assert!(
            matches!(parse_spcr(&bytes, 2), Ok(Some(ConsoleSpec::Mmio(uart))) if uart.paddr == 0x1000)
        );
    }
}
