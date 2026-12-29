//! AArch64 interrupt-controller and architectural timer resources from ACPI.

use acpi::{
    PhysicalMapping,
    sdt::{SdtHeader, Signature},
};

use super::{AcpiIrqTrigger, DriverError, System, acpi_error};

const HEADER_LEN: usize = core::mem::size_of::<SdtHeader>();

/// GICv2 register banks described by the MADT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GicV2Resources {
    /// Physical base of GICD.
    pub distributor: u64,
    /// Physical base of the banked GICC.
    pub cpu_interface: u64,
    /// Physical bases of GICH and GICV, in that order.
    pub virtualization: Option<(u64, u64)>,
}

/// A non-secure architectural timer interrupt described by the GTDT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArmGenericTimerIrq {
    /// Global System Interrupt number for the timer PPI (16 through 31).
    pub gsi: u32,
    /// Trigger mode encoded by the GTDT flags for this timer.
    pub trigger: AcpiIrqTrigger,
}

/// Architectural timer register bank used by the kernel.
pub enum ArmGenericTimerKind {
    /// Non-secure EL1 physical timer.
    El1Physical,
    /// EL1 virtual timer.
    El1Virtual,
    /// EL2 physical timer.
    El2Physical,
}

impl System {
    /// Reads the single GICv2 distributor and its banked CPU interface.
    pub fn gic_v2_resources(&self) -> Result<Option<GicV2Resources>, DriverError> {
        self.read_arm_table(Signature::MADT, parse_gic_v2)
            .map(Option::flatten)
    }

    /// Reads the PPI for the selected non-secure timer register bank.
    pub fn arm_generic_timer_irq(
        &self,
        kind: ArmGenericTimerKind,
    ) -> Result<Option<ArmGenericTimerIrq>, DriverError> {
        self.read_arm_table(Signature::GTDT, |bytes| parse_timer_irq(bytes, kind))
    }

    fn read_arm_table<T>(
        &self,
        signature: Signature,
        parse: impl FnOnce(&[u8]) -> Result<T, DriverError>,
    ) -> Result<Option<T>, DriverError> {
        let tables = self.handler.root.tables().map_err(acpi_error)?;
        let Some((address, header)) = tables
            .table_headers()
            .find(|(_, h)| h.signature == signature)
        else {
            return Ok(None);
        };
        let length = header.length() as usize;
        if address == 0
            || length < HEADER_LEN
            || length > isize::MAX as usize
            || address.checked_add(length).is_none()
        {
            return Err(DriverError::Unsupported("invalid ACPI table range"));
        }
        // SAFETY: the firmware-owned SDT provides initialized bytes for the checked extent.
        let mapping = unsafe { PhysicalMapping::<_, u8>::new(address, length, &self.handler) };
        // SAFETY: the immutable table remains mapped for the duration of parsing.
        let bytes = unsafe { core::slice::from_raw_parts(mapping.as_ptr(), length) };
        if bytes.iter().copied().fold(0u8, u8::wrapping_add) != 0 {
            return Err(DriverError::Unsupported("invalid ACPI table checksum"));
        }
        parse(bytes).map(Some)
    }
}

fn parse_gic_v2(bytes: &[u8]) -> Result<Option<GicV2Resources>, DriverError> {
    const GICC: u8 = 0x0b;
    const GICD: u8 = 0x0c;
    const GICR: u8 = 0x0e;
    // ACPI 5.1 GICC entries have no fields after the MPIDR.
    const GICC_MIN_LEN: usize = 76;
    const GICD_MIN_LEN: usize = 24;
    const ENABLED: u32 = 1;

    let invalid = || DriverError::Unsupported("invalid MADT GIC entry");
    let mut entries = bytes.get(HEADER_LEN + 8..).ok_or_else(invalid)?;
    let mut distributor = None;
    let mut cpu = None;
    let mut interfaces_differ = false;
    let mut has_redistributor = false;
    while !entries.is_empty() {
        let length = usize::from(*entries.get(1).ok_or_else(invalid)?);
        let (entry, rest) = entries.split_at_checked(length).ok_or_else(invalid)?;
        if entry.len() < 2 {
            return Err(invalid());
        }
        match entry[0] {
            GICD if length < GICD_MIN_LEN => return Err(invalid()),
            GICD => {
                let version = *entry.get(20).ok_or_else(invalid)?;
                let address = read_u64(entry, 8).ok_or_else(invalid)?;
                // The system vector base is reserved and must be zero.
                if read_u32(entry, 16) != Some(0)
                    || distributor.replace((version, address)).is_some()
                {
                    return Err(invalid());
                }
            }
            GICC if length < GICC_MIN_LEN => return Err(invalid()),
            GICC if read_u32(entry, 12).ok_or_else(invalid)? & ENABLED != 0 => {
                let gicc = read_u64(entry, 32).ok_or_else(invalid)?;
                let gicv = read_u64(entry, 40).ok_or_else(invalid)?;
                let gich = read_u64(entry, 48).ok_or_else(invalid)?;
                has_redistributor |= read_u64(entry, 60).ok_or_else(invalid)? != 0;
                let interface = (gicc, gich, gicv);
                interfaces_differ |= cpu.is_some_and(|previous| previous != interface);
                cpu = Some(interface);
            }
            GICR => has_redistributor = true,
            _ => {}
        }
        entries = rest;
    }

    let Some((version, distributor)) = distributor else {
        return Ok(None);
    };
    // ACPI 5.1 left this byte reserved. An unspecified version with
    // redistributor resources belongs to a newer GIC, not the banked interface.
    match version {
        2 => {}
        0 if !has_redistributor => {}
        _ => return Ok(None),
    }
    if interfaces_differ {
        return Err(DriverError::Unsupported(
            "GICv2 requires shared banked MMIO addresses",
        ));
    }
    let (cpu_interface, gich, gicv) = cpu.ok_or_else(invalid)?;
    let virtualization = match (gich, gicv) {
        (0, 0) => None,
        (0, _) | (_, 0) => return Err(invalid()),
        (gich, gicv) => Some((gich, gicv)),
    };
    if distributor == 0 || cpu_interface == 0 {
        return Err(invalid());
    }
    Ok(Some(GicV2Resources {
        distributor,
        cpu_interface,
        virtualization,
    }))
}

fn parse_timer_irq(
    bytes: &[u8],
    kind: ArmGenericTimerKind,
) -> Result<ArmGenericTimerIrq, DriverError> {
    const EDGE_TRIGGERED: u32 = 1;
    // The secure EL1 pair follows the counter base and reserved word.
    let offset = HEADER_LEN
        + 20
        + match kind {
            ArmGenericTimerKind::El1Physical => 0,
            ArmGenericTimerKind::El1Virtual => 8,
            ArmGenericTimerKind::El2Physical => 16,
        };
    let invalid = || DriverError::Unsupported("invalid GTDT timer PPI");
    let gsi = read_u32(bytes, offset).ok_or_else(invalid)?;
    let flags = read_u32(bytes, offset + 4).ok_or_else(invalid)?;
    if !(16..32).contains(&gsi) {
        return Err(invalid());
    }
    // GIC PPIs have fixed polarity. The controller programs the trigger mode.
    let trigger = if flags & EDGE_TRIGGERED == 0 {
        AcpiIrqTrigger::Level
    } else {
        AcpiIrqTrigger::Edge
    };
    Ok(ArmGenericTimerIrq { gsi, trigger })
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::{
        AcpiIrqTrigger, ArmGenericTimerIrq, ArmGenericTimerKind, DriverError, GicV2Resources,
        parse_gic_v2, parse_timer_irq,
    };

    const GICD_BASE: u64 = 0x0800_0000;
    const GICC_BASE: u64 = 0x0801_0000;
    const GICH_BASE: u64 = 0x0803_0000;
    const GICV_BASE: u64 = 0x0804_0000;

    fn madt(entries: &[&[u8]]) -> Vec<u8> {
        let mut table = vec![0; 44];
        for entry in entries {
            table.extend_from_slice(entry);
        }
        table
    }

    fn gicd(version: u8) -> [u8; 24] {
        let mut entry = [0; 24];
        entry[..2].copy_from_slice(&[0x0c, 24]);
        entry[8..16].copy_from_slice(&GICD_BASE.to_le_bytes());
        entry[20] = version;
        entry
    }

    fn gicc(cpu: u32, enabled: bool, base: u64, virtual_bases: (u64, u64)) -> [u8; 80] {
        let mut entry = [0; 80];
        entry[..2].copy_from_slice(&[0x0b, 80]);
        entry[4..8].copy_from_slice(&cpu.to_le_bytes());
        entry[8..12].copy_from_slice(&cpu.to_le_bytes());
        entry[12..16].copy_from_slice(&u32::from(enabled).to_le_bytes());
        entry[32..40].copy_from_slice(&base.to_le_bytes());
        entry[40..48].copy_from_slice(&virtual_bases.1.to_le_bytes());
        entry[48..56].copy_from_slice(&virtual_bases.0.to_le_bytes());
        entry[68..76].copy_from_slice(&u64::from(cpu).to_le_bytes());
        entry
    }

    #[test]
    fn madt_gicv2_requires_enabled_cpus_to_share_banked_addresses() {
        let mut first_cpu = gicc(0, true, GICC_BASE, (0, 0));
        // ACPI 5.1 had a 76-byte GICC, before later extensions.
        first_cpu[1] = 76;
        let first_cpu = &first_cpu[..76];
        let second_cpu = gicc(1, true, GICC_BASE, (0, 0));
        let disabled_cpu = gicc(2, false, GICC_BASE + 0x1000, (0, 0));
        let distributor = gicd(2);
        let table = madt(&[first_cpu, &distributor, &second_cpu, &disabled_cpu]);
        assert_eq!(
            parse_gic_v2(&table).unwrap(),
            Some(GicV2Resources {
                distributor: GICD_BASE,
                cpu_interface: GICC_BASE,
                virtualization: None,
            })
        );

        let different_cpu = gicc(2, true, GICC_BASE + 0x1000, (0, 0));
        let table = madt(&[&distributor, first_cpu, &different_cpu]);
        assert!(matches!(
            parse_gic_v2(&table),
            Err(DriverError::Unsupported(
                "GICv2 requires shared banked MMIO addresses"
            ))
        ));
        assert!(parse_gic_v2(&madt(&[&distributor, &disabled_cpu])).is_err());
    }

    #[test]
    fn madt_requires_a_single_distributor_and_only_matches_gicv2() {
        let cpu = gicc(0, true, GICC_BASE, (0, 0));
        let distributor = gicd(2);
        assert!(parse_gic_v2(&madt(&[&cpu, &distributor, &distributor])).is_err());

        let gicv3_cpu = gicc(0, true, 0, (0, 0));
        assert_eq!(parse_gic_v2(&madt(&[&gicv3_cpu, &gicd(3)])).unwrap(), None);

        let unspecified = gicd(0);
        assert_eq!(
            parse_gic_v2(&madt(&[&cpu, &unspecified])).unwrap(),
            parse_gic_v2(&madt(&[&cpu, &distributor])).unwrap()
        );
        let mut redistributor = [0; 16];
        redistributor[..2].copy_from_slice(&[0x0e, 16]);
        assert_eq!(
            parse_gic_v2(&madt(&[&cpu, &unspecified, &redistributor])).unwrap(),
            None
        );
        let mut cpu_with_redistributor = cpu;
        cpu_with_redistributor[60..68].copy_from_slice(&0x080a_0000u64.to_le_bytes());
        assert_eq!(
            parse_gic_v2(&madt(&[&cpu_with_redistributor, &unspecified])).unwrap(),
            None
        );
    }

    #[test]
    fn madt_rejects_truncated_or_headerless_entries() {
        let distributor = gicd(2);
        for entry in [&[0x7f][..], &[0x7f, 0], &[0x7f, 1], &distributor[..23]] {
            assert!(parse_gic_v2(&madt(&[entry])).is_err(), "entry {entry:?}");
        }
    }

    #[test]
    fn madt_rejects_undersized_gic_distributor() {
        let mut distributor = gicd(2);
        distributor[1] = 23;
        let cpu = gicc(0, true, GICC_BASE, (0, 0));
        assert!(parse_gic_v2(&madt(&[&distributor[..23], &cpu])).is_err());
    }

    #[test]
    fn madt_rejects_undersized_gic_cpu_interfaces() {
        let distributor = gicd(2);
        let cpu = gicc(0, true, GICC_BASE, (0, 0));
        let mut short_cpu = gicc(1, true, GICC_BASE, (0, 0));
        short_cpu[1] = 56;
        let mut short_disabled_cpu = gicc(1, false, GICC_BASE, (0, 0));
        short_disabled_cpu[1] = 16;
        let rejected = [&short_cpu[..56], &short_disabled_cpu[..16]]
            .map(|entry| parse_gic_v2(&madt(&[&distributor, &cpu, entry])).is_err());
        assert_eq!(rejected, [true, true]);
    }

    #[test]
    fn madt_gicv2_requires_gich_and_gicv_as_a_pair() {
        let distributor = gicd(2);
        let cpu = gicc(0, true, GICC_BASE, (GICH_BASE, GICV_BASE));
        let resources = parse_gic_v2(&madt(&[&distributor, &cpu])).unwrap().unwrap();
        assert_eq!(resources.virtualization, Some((GICH_BASE, GICV_BASE)));

        for bases in [(GICH_BASE, 0), (0, GICV_BASE)] {
            let cpu = gicc(0, true, GICC_BASE, bases);
            assert!(parse_gic_v2(&madt(&[&distributor, &cpu])).is_err());
        }
    }

    fn gtdt(timers: [(u32, u32); 4]) -> [u8; 104] {
        let mut table = [0; 104];
        // The secure EL1 timer occupies the first pair.
        let (slots, _) = table[48..80].as_chunks_mut::<8>();
        for (slot, (gsi, flags)) in slots.iter_mut().zip(timers) {
            slot[..4].copy_from_slice(&gsi.to_le_bytes());
            slot[4..].copy_from_slice(&flags.to_le_bytes());
        }
        table
    }

    #[test]
    fn gtdt_selects_the_ppi_and_trigger_for_each_timer_mode() {
        use AcpiIrqTrigger::{Edge, Level};
        use ArmGenericTimerKind::{El1Physical, El1Virtual, El2Physical};

        let table = gtdt([(29, 0), (16, 0b10), (27, 0b01), (31, 0b11)]);
        for (kind, gsi, trigger) in [
            (El1Physical, 16, Level),
            (El1Virtual, 27, Edge),
            (El2Physical, 31, Edge),
        ] {
            assert_eq!(
                parse_timer_irq(&table, kind).unwrap(),
                ArmGenericTimerIrq { gsi, trigger }
            );
        }
    }

    #[test]
    fn gtdt_rejects_interrupt_ids_outside_the_ppi_range() {
        for gsi in [15, 32] {
            let table = gtdt([(29, 0), (gsi, 0), (27, 0), (26, 0)]);
            assert!(parse_timer_irq(&table, ArmGenericTimerKind::El1Physical).is_err());
        }
    }
}
