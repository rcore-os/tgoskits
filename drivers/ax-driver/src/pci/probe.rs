use pcie::{CommandRegister, Endpoint};
use rdrive::probe::OnProbeError;

const BAR0: u16 = 0x10;
const COMMAND: u16 = 0x04;

/// Selects INTx with PCI delivery masked until the driver is ready.
pub(crate) fn select_intx(endpoint: &mut Endpoint) -> Result<(), OnProbeError> {
    let command =
        endpoint.command() | CommandRegister::INTERRUPT_DISABLE | CommandRegister::MEMORY_ENABLE;
    endpoint.write(COMMAND, command.bits().into());
    let active = endpoint.command();
    if !active.contains(CommandRegister::INTERRUPT_DISABLE | CommandRegister::MEMORY_ENABLE)
        || active.contains(CommandRegister::BUS_MASTER_ENABLE)
    {
        return Err(OnProbeError::other(
            "PCI function could not enable memory decoding with INTx masked",
        ));
    }
    let mut next = endpoint.capabilities_pointer();
    let mut visited = 0u64;
    while next != 0 {
        if !(0x40..=0xfc).contains(&next)
            || !next.is_multiple_of(4)
            || visited & (1 << (next / 4)) != 0
        {
            return Err(OnProbeError::other("Invalid PCI capability chain"));
        }
        visited |= 1 << (next / 4);
        let header = endpoint.read(next);
        let enable = match header as u8 {
            0x05 => 1 << 16, // MSI Enable.
            0x11 => 1 << 31, // MSI-X Enable.
            _ => 0,
        };
        if header & enable != 0 {
            endpoint.write(next, header & !enable);
            if endpoint.read(next) & enable != 0 {
                return Err(OnProbeError::other(
                    "PCI message-signaled delivery stayed enabled",
                ));
            }
        }
        next = u16::from((header >> 8) as u8);
    }
    Ok(())
}

/// Sizes memory BARs before handing the function to a driver. The caller owns
/// the endpoint under the PCI enumeration lock and firmware has released it.
/// The original decode settings are restored while DMA and INTx stay disabled.
pub(crate) fn probe_memory_bars(
    endpoint: &mut Endpoint,
) -> Result<[Option<(u64, u64)>; 6], OnProbeError> {
    let original = endpoint.command();
    let decoding = CommandRegister::IO_ENABLE
        | CommandRegister::MEMORY_ENABLE
        | CommandRegister::BUS_MASTER_ENABLE;
    let disabled = (original - decoding) | CommandRegister::INTERRUPT_DISABLE;
    // The upper half of this DWORD is PCI Status, which includes W1C bits.
    endpoint.write(COMMAND, disabled.bits().into());
    let result = if endpoint.command().intersects(decoding) {
        Err(OnProbeError::other(
            "PCI function could not disable decoding and DMA",
        ))
    } else {
        read_memory_bars(endpoint)
    };
    let disabled =
        (original - CommandRegister::BUS_MASTER_ENABLE) | CommandRegister::INTERRUPT_DISABLE;
    endpoint.write(COMMAND, disabled.bits().into());
    result
}

#[cfg(any(
    feature = "intel-hda",
    feature = "realtek-rtl8125",
    feature = "virtio-net"
))]
pub(crate) fn set_bus_master(endpoint: &mut Endpoint, enabled: bool) -> bool {
    let mut command = endpoint.command();
    command.set(CommandRegister::BUS_MASTER_ENABLE, enabled);
    endpoint.write(COMMAND, command.bits().into());
    endpoint
        .command()
        .contains(CommandRegister::BUS_MASTER_ENABLE)
        == enabled
}

#[cfg(feature = "intel-hda")]
pub(crate) fn unmask_intx(endpoint: &mut Endpoint) {
    let command = endpoint.command() - CommandRegister::INTERRUPT_DISABLE;
    endpoint.write(COMMAND, command.bits().into());
}

fn read_memory_bars(endpoint: &Endpoint) -> Result<[Option<(u64, u64)>; 6], OnProbeError> {
    let mut bars = [None; 6];
    let mut slots = bars.iter_mut().enumerate();
    while let Some((index, bar)) = slots.next() {
        let offset = BAR0 + 4 * index as u16;
        let low = endpoint.read(offset);
        if low & 1 != 0 {
            continue;
        }
        let upper = match low & 0b110 {
            0 => None,
            4 if slots.next().is_some() => Some(endpoint.read(offset + 4)),
            _ => return Err(OnProbeError::other("Invalid PCI memory BAR layout")),
        };
        endpoint.write(offset, u32::MAX);
        if upper.is_some() {
            endpoint.write(offset + 4, u32::MAX);
        }
        let low_mask = endpoint.read(offset);
        let high_mask = upper.map_or(u32::MAX, |_| endpoint.read(offset + 4));
        endpoint.write(offset, low);
        if let Some(high) = upper {
            endpoint.write(offset + 4, high);
        }
        if upper.is_none() && low_mask == 0 {
            continue;
        }
        let address = (u64::from(upper.unwrap_or(0)) << 32) | u64::from(low & !0xf);
        let mask = (u64::from(high_mask) << 32) | u64::from(low_mask & !0xf);
        let size = (!mask).wrapping_add(1);
        if !size.is_power_of_two()
            || !address.is_multiple_of(size)
            || address.checked_add(size).is_none()
        {
            return Err(OnProbeError::other(
                "Invalid PCI memory BAR size or address",
            ));
        }
        if address != 0 {
            *bar = Some((address, size));
        }
    }
    Ok(bars)
}
