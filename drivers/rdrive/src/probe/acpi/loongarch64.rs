//! LoongArch ACPI interrupt resources and PCI configuration layout.

use alloc::format;
use core::mem::size_of;

use acpi::{
    AcpiTables,
    sdt::{SdtHeader, madt::Madt},
};

use super::{
    AcpiGsiController, AcpiGsiRoute, AcpiGsiSource, AcpiHandler, AcpiIrqPolarity, AcpiIrqTrigger,
    AcpiRouting, DriverError,
};

const LOONGARCH_PCH_PIC_GSI_COUNT: u16 = 256;
// Linux 7.1's LoongArch ACPI boundary assigns GSI 16..48 to LIO's 32 inputs.
const LOONGARCH_LIO_GSI_BASE: u32 = 16;
const LOONGARCH_LIO_INPUTS: u32 = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// LoongArch PCH-PIC interrupt controller described by a MADT BIO_PIC entry.
pub struct AcpiPchPic {
    /// Firmware-assigned PCH-PIC identifier.
    pub id: u16,
    /// Physical MMIO base address of the controller registers.
    pub address: u64,
    /// Size in bytes of the controller's MMIO register window.
    pub mmio_size: u16,
    /// Number of Global System Interrupts handled by this controller.
    pub gsi_count: u16,
    /// First Global System Interrupt assigned to this controller.
    pub gsi_base: u32,
}

impl AcpiPchPic {
    pub(super) fn gsi_source(self) -> AcpiGsiSource {
        AcpiGsiSource {
            controller: AcpiGsiController::PchPic,
            controller_id: self.id,
            controller_address: self.address,
            gsi_base: self.gsi_base,
            gsi_count: self.gsi_count,
        }
    }
}

/// Firmware LIOPIC wiring. Only version 1 and one instance are supported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcpiLioPic {
    /// LIOPIC hardware interface version; only version 1 is supported.
    pub version: u8,
    /// Physical MMIO base address of the controller registers.
    pub address: u64,
    /// Size in bytes of the controller's MMIO register window.
    pub mmio_size: u16,
    /// CPU interrupt cascade lines for the two wired parent inputs.
    pub cascade: [u8; 2],
    /// Input bitmaps for the corresponding CPU cascade lines.
    pub cascade_map: [u32; 2],
}

impl AcpiLioPic {
    pub(super) fn route(self, gsi: u32) -> Option<AcpiGsiRoute> {
        let input = gsi.checked_sub(LOONGARCH_LIO_GSI_BASE)?;
        if input >= LOONGARCH_LIO_INPUTS {
            return None;
        }
        let Some(parent) = self
            .cascade_map
            .iter()
            .position(|map| map & (1u32 << input) != 0)
        else {
            warn!(
                "ACPI LIOPIC at {:#x} does not route GSI {gsi} (input {input}, cascade maps {:?})",
                self.address, self.cascade_map
            );
            return None;
        };
        Some(AcpiGsiRoute {
            gsi,
            vector: usize::from(self.cascade[parent]),
            controller: AcpiGsiController::LioPic,
            controller_id: 0,
            controller_address: self.address,
            controller_input: input as u8,
            trigger: AcpiIrqTrigger::Level,
            polarity: AcpiIrqPolarity::ActiveHigh,
        })
    }
}

/// Firmware EIOPIC metadata, retained for CPU cascade conflict checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcpiEioPic {
    /// EIOPIC hardware interface version.
    pub version: u8,
    /// CPU interrupt cascade line used by the controller.
    pub cascade: u8,
    /// NUMA node associated with this EIOPIC.
    pub node: u8,
    /// Bitmap of NUMA nodes wired to this EIOPIC.
    pub node_map: u64,
}

impl AcpiRouting {
    /// Adds a PCH-PIC to the LoongArch GSI routing model.
    pub fn add_pch_pic(&mut self, pch_pic: AcpiPchPic) {
        self.pch_pics.push(pch_pic);
    }

    /// Returns all registered PCH-PIC controllers.
    pub fn pch_pics(&self) -> &[AcpiPchPic] {
        &self.pch_pics
    }

    /// Returns all registered LIOPIC controllers.
    pub fn lio_pics(&self) -> &[AcpiLioPic] {
        &self.lio_pics
    }

    /// Returns all registered EIOPIC controllers.
    pub fn eio_pics(&self) -> &[AcpiEioPic] {
        &self.eio_pics
    }

    pub(super) fn lio_pic_for_gsi(&self, gsi: u32) -> Option<&AcpiLioPic> {
        self.lio_pics.first().filter(|_| {
            (LOONGARCH_LIO_GSI_BASE..LOONGARCH_LIO_GSI_BASE + LOONGARCH_LIO_INPUTS).contains(&gsi)
        })
    }
}

pub(super) fn uses_loongson_pci_layout(header: &SdtHeader, segment: u16) -> bool {
    header.oem_id == *b"LOONGS"
        && (header.oem_table_id == *b"LOONGSON" || header.oem_table_id == [0; 8])
        && header.oem_revision == 1
        && segment < 8
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct RawMadtEntryHeader {
    entry_type: u8,
    length: u8,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct RawMadtBioPic {
    header: RawMadtEntryHeader,
    version: u8,
    address: u64,
    size: u16,
    id: u16,
    gsi_base: u16,
}

// ACPI 6.5 MADT layouts, also defined in Linux 7.1 include/acpi/actbl2.h.
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct RawMadtLioPic {
    header: RawMadtEntryHeader,
    version: u8,
    address: u64,
    size: u16,
    cascade: [u8; 2],
    cascade_map: [u32; 2],
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct RawMadtEioPic {
    header: RawMadtEntryHeader,
    version: u8,
    cascade: u8,
    node: u8,
    node_map: u64,
}

const ACPI_MADT_TYPE_LIO_PIC: u8 = 18;
const ACPI_MADT_TYPE_EIO_PIC: u8 = 20;
const ACPI_MADT_TYPE_BIO_PIC: u8 = 22;
const RAW_MADT_HEADER_LEN: usize = size_of::<SdtHeader>() + 8;

pub(super) fn read_interrupt_routing(
    tables: &AcpiTables<AcpiHandler>,
    routing: &mut AcpiRouting,
) -> Result<(), DriverError> {
    let Some(madt) = tables.find_table::<Madt>() else {
        return Ok(());
    };

    // SAFETY: The MADT mapping owns its firmware backing for this entire scan.
    let base = unsafe { madt.as_ptr().cast::<u8>() };
    let length = madt.raw().region_length();
    if length > isize::MAX as usize || (base as usize).checked_add(length).is_none() {
        return Err(DriverError::Unsupported("invalid MADT mapping range"));
    }
    // SAFETY: The ACPI table mapping retains initialized firmware bytes for
    // `region_length`. The extent fits a slice and is borrowed only while the
    // immutable mapping remains live. Byte alignment is sufficient.
    let bytes = unsafe { core::slice::from_raw_parts(base, length) };
    parse_interrupt_routing(bytes, routing)
}

fn parse_interrupt_routing(bytes: &[u8], routing: &mut AcpiRouting) -> Result<(), DriverError> {
    if bytes.len() < RAW_MADT_HEADER_LEN {
        return Err(DriverError::Unsupported("short MADT header"));
    }
    let mut offset = RAW_MADT_HEADER_LEN;
    while offset < bytes.len() {
        let remaining = &bytes[offset..];
        if remaining.len() < size_of::<RawMadtEntryHeader>() {
            return Err(DriverError::Unknown(format!(
                "truncated MADT entry header at offset {offset:#x}"
            )));
        }
        let entry_type = remaining[0];
        let entry_len = usize::from(remaining[1]);
        if entry_len < size_of::<RawMadtEntryHeader>() || entry_len > remaining.len() {
            return Err(DriverError::Unknown(format!(
                "invalid MADT entry type {entry_type} length {entry_len} at offset {offset:#x}"
            )));
        }
        let entry = &remaining[..entry_len];
        match entry_type {
            ACPI_MADT_TYPE_BIO_PIC => read_bio_pic_entry(entry, routing),
            ACPI_MADT_TYPE_LIO_PIC => read_lio_pic_entry(entry, routing)?,
            ACPI_MADT_TYPE_EIO_PIC => read_eio_pic_entry(entry, routing)?,
            _ => {}
        }
        offset += entry_len;
    }
    Ok(())
}

fn read_bio_pic_entry(bytes: &[u8], routing: &mut AcpiRouting) {
    if bytes.len() < size_of::<RawMadtBioPic>() {
        warn!(
            "ignore short LoongArch BIO_PIC MADT entry: {} bytes",
            bytes.len()
        );
        return;
    }
    // SAFETY: The slice contains the complete packed wire layout. All fields
    // are integers, so every initialized bit pattern is valid; no borrow escapes.
    let entry = unsafe { bytes.as_ptr().cast::<RawMadtBioPic>().read_unaligned() };
    routing.add_pch_pic(AcpiPchPic {
        id: u16::from_le(entry.id),
        address: u64::from_le(entry.address),
        mmio_size: u16::from_le(entry.size),
        gsi_count: LOONGARCH_PCH_PIC_GSI_COUNT,
        gsi_base: u32::from(u16::from_le(entry.gsi_base)),
    });
}

fn read_lio_pic_entry(bytes: &[u8], routing: &mut AcpiRouting) -> Result<(), DriverError> {
    if bytes.len() < size_of::<RawMadtLioPic>() {
        return Err(DriverError::Unsupported(
            "short LoongArch LIOPIC MADT entry",
        ));
    }
    // SAFETY: The length check covers the packed layout of integer-only
    // fields. read_unaligned copies it without creating misaligned references.
    let entry = unsafe { bytes.as_ptr().cast::<RawMadtLioPic>().read_unaligned() };
    let lio = AcpiLioPic {
        version: entry.version,
        address: u64::from_le(entry.address),
        mmio_size: u16::from_le(entry.size),
        cascade: entry.cascade,
        cascade_map: entry.cascade_map.map(u32::from_le),
    };
    if lio.version != 1 {
        return Err(DriverError::Unsupported("LoongArch LIOPIC version"));
    }
    if !routing.lio_pics.is_empty() {
        return Err(DriverError::Unsupported(
            "multiple LoongArch LIOPIC instances",
        ));
    }
    // Core registers occupy the first 0x40 bytes; core 0's ISR is a u32 at 0x40.
    if lio.address == 0
        || lio.mmio_size < 0x44
        || lio.address.checked_add(u64::from(lio.mmio_size)).is_none()
    {
        return Err(DriverError::Unknown(format!(
            "invalid LIOPIC register range: {lio:?}"
        )));
    }
    let [first, second] = lio.cascade_map;
    if first | second == 0 {
        return Err(DriverError::Unknown(format!(
            "invalid LIOPIC cascade maps: {lio:?}"
        )));
    }
    for (index, map) in lio.cascade_map.iter().enumerate() {
        if *map != 0 && !(2..=5).contains(&lio.cascade[index]) {
            return Err(DriverError::Unknown(format!(
                "invalid LIOPIC CPU cascade: {lio:?}"
            )));
        }
    }
    if first != 0 && second != 0 && lio.cascade[0] == lio.cascade[1] {
        return Err(DriverError::Unknown(format!(
            "duplicate LIOPIC CPU cascade: {lio:?}"
        )));
    }
    routing.lio_pics.push(lio);
    Ok(())
}

fn read_eio_pic_entry(bytes: &[u8], routing: &mut AcpiRouting) -> Result<(), DriverError> {
    if bytes.len() < size_of::<RawMadtEioPic>() {
        return Err(DriverError::Unsupported(
            "short LoongArch EIOPIC MADT entry",
        ));
    }
    // SAFETY: The checked slice covers the packed integer-only wire layout.
    // The copied value does not retain pointers or borrows into the slice.
    let entry = unsafe { bytes.as_ptr().cast::<RawMadtEioPic>().read_unaligned() };
    routing.eio_pics.push(AcpiEioPic {
        version: entry.version,
        cascade: entry.cascade,
        node: entry.node,
        node_map: u64::from_le(entry.node_map),
    });
    Ok(())
}

#[cfg(test)]
pub(super) fn add_test_routing(routing: &mut AcpiRouting) {
    parse_interrupt_routing(&tests::loongarch_madt(), routing).unwrap();
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::{
        AcpiEioPic, AcpiGsiController, AcpiGsiRoute, AcpiIrqPolarity, AcpiIrqTrigger, AcpiRouting,
        RAW_MADT_HEADER_LEN, parse_interrupt_routing,
    };
    use crate::probe::acpi::PCI_INTX_VECTOR_BASE;

    pub(super) fn loongarch_madt() -> Vec<u8> {
        // Minimal synthetic MADT: LIO + EIO + BIO. Addresses are arbitrary.
        let mut bytes = vec![0; RAW_MADT_HEADER_LEN];
        bytes.extend_from_slice(&[18, 23, 1]);
        bytes.extend_from_slice(&0x2000u64.to_le_bytes());
        bytes.extend_from_slice(&0x80u16.to_le_bytes());
        bytes.extend_from_slice(&[2, 0]);
        bytes.extend_from_slice(&(1u32 << 10).to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&[20, 13, 1, 3, 0]);
        bytes.extend_from_slice(&3u64.to_le_bytes());
        bytes.extend_from_slice(&[22, 17, 1]);
        bytes.extend_from_slice(&0x3000u64.to_le_bytes());
        bytes.extend_from_slice(&0x1000u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&64u16.to_le_bytes());
        bytes[..4].copy_from_slice(b"APIC");
        let length = bytes.len() as u32;
        bytes[4..8].copy_from_slice(&length.to_le_bytes());
        bytes[8] = 5;
        bytes[9] = 0u8.wrapping_sub(bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)));
        bytes
    }

    #[test]
    fn loongarch_madt_routes_only_explicit_lio_inputs_and_preserves_pch() {
        let mut routing = AcpiRouting::new();
        let mut bytes = loongarch_madt();
        parse_interrupt_routing(&bytes, &mut routing).unwrap();
        assert_eq!(
            routing.resolve_gsi(26),
            Some(AcpiGsiRoute {
                gsi: 26,
                vector: 2,
                controller: AcpiGsiController::LioPic,
                controller_id: 0,
                controller_address: 0x2000,
                controller_input: 10,
                trigger: AcpiIrqTrigger::Level,
                polarity: AcpiIrqPolarity::ActiveHigh,
            })
        );
        for gsi in [16, 25, 27, 47, 48, 63] {
            assert!(routing.resolve_gsi(gsi).is_none(), "unwired GSI {gsi}");
        }
        assert!(routing.resolve_vector(2).is_none());
        assert!(routing.resolve_vector(PCI_INTX_VECTOR_BASE + 26).is_none());

        let route = routing
            .resolve_gsi(82)
            .expect("GSI 82 should be covered by the PCH-PIC");
        assert_eq!(route.controller, AcpiGsiController::PchPic);
        assert_eq!(route.controller_id, 1);
        assert_eq!(route.controller_address, 0x3000);
        assert_eq!(route.controller_input, 18);
        assert_eq!(route.vector, 0x30 + 82);
        assert_eq!(routing.resolve_vector(route.vector), Some(route));
        assert!(routing.resolve_gsi(320).is_none());
        assert_eq!(
            routing.eio_pics(),
            &[AcpiEioPic {
                version: 1,
                cascade: 3,
                node: 0,
                node_map: 3,
            }]
        );

        // A second active cascade routes the last real input, not GSI 63.
        let lio = RAW_MADT_HEADER_LEN;
        bytes[lio + 14] = 4;
        bytes[lio + 19..lio + 23].copy_from_slice(&(1u32 << 31).to_le_bytes());
        let mut routing = AcpiRouting::new();
        parse_interrupt_routing(&bytes, &mut routing).unwrap();
        let route = routing.resolve_gsi(47).unwrap();
        assert_eq!(route.controller_input, 31);
        assert_eq!(route.vector, 4);
        assert!(routing.resolve_gsi(48).is_none());
        assert!(routing.resolve_gsi(63).is_none());

        // Firmware may list an input in both maps. The first parent owns it;
        // the second parent still routes its remaining, disjoint inputs.
        bytes[lio + 19..lio + 23].copy_from_slice(&((1u32 << 10) | (1u32 << 31)).to_le_bytes());
        let mut routing = AcpiRouting::new();
        parse_interrupt_routing(&bytes, &mut routing).unwrap();
        assert_eq!(routing.resolve_gsi(26).unwrap().vector, 2);
        assert_eq!(routing.resolve_gsi(47).unwrap().vector, 4);
    }

    #[test]
    fn loongarch_madt_rejects_invalid_lio_wiring() {
        let original = loongarch_madt();
        let lio = RAW_MADT_HEADER_LEN;
        // Mutate complete wire entries, then enter the same bounded scanner.
        for (offset, replacement) in [
            (2, &[2][..]),                          // unsupported version
            (3, &[0; 8][..]),                       // zero address
            (3, &[0xff; 8][..]),                    // address overflow
            (11, &[0x43, 0][..]),                   // core 0 ISR is outside MMIO
            (13, &[1][..]),                         // active parent is not HW0..HW3
            (15, &[0; 8][..]),                      // no input wired
            (19, &[0, 8, 0, 0][..]),                // active second map has no parent
            (14, &[2, 0, 4, 0, 0, 0, 8, 0, 0][..]), // duplicate active parent
        ] {
            let mut bytes = original.clone();
            bytes[lio + offset..lio + offset + replacement.len()].copy_from_slice(replacement);
            assert!(
                parse_interrupt_routing(&bytes, &mut AcpiRouting::new()).is_err(),
                "accepted invalid LIO field at offset {offset}"
            );
        }
        let mut duplicate = original.clone();
        duplicate.extend_from_slice(&original[lio..lio + 23]);
        assert!(parse_interrupt_routing(&duplicate, &mut AcpiRouting::new()).is_err());

        let mut short = original[..lio + 22].to_vec();
        short[lio + 1] = 22;
        assert!(parse_interrupt_routing(&short, &mut AcpiRouting::new()).is_err());
        let truncated = &original[..lio + 22];
        assert!(parse_interrupt_routing(truncated, &mut AcpiRouting::new()).is_err());
    }
}
