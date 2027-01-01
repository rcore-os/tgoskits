//! Minimal positive and negative tests for ACPI DMAR/IORT validation and matching.

use alloc::{vec, vec::Vec};
use core::mem::size_of_val;

use super::{
    AcpiDmaRoute,
    dmar::{DmarMatchScope, parse_dmar},
    iort::{IortSmmuKind, parse_iort},
    normalize_acpi_path, parse_tables,
};
use crate::probe::{
    OnProbeError,
    acpi::{AcpiRoot, System},
    pci::PciAddress,
};

#[test]
fn missing_remapping_tables_allow_pci_and_device_requesters() {
    let fixture = AcpiFixture::new(&[]);
    let system = fixture.system();

    assert!(system.check_pci_dma_route(PciAddress::new(0, 0, 1, 0), &[]).is_ok());
    assert!(system.check_device_dma_route(r"\_SB.DEV0").is_ok());
}

#[test]
fn corrupt_dmar_checksum_fails_closed_for_requesters() {
    let mut table = sdt(b"DMAR", &dmar_body(39, 0, &[]));
    table[9] ^= 0xff;
    let fixture = AcpiFixture::new(&[&table]);
    let system = fixture.system();

    let err = system
        .check_pci_dma_route(PciAddress::new(0, 0, 1, 0), &[])
        .expect_err("corrupt DMAR must never downgrade to Ok(())");
    assert!(matches!(err, OnProbeError::Other(_)));
}

#[test]
fn unsupported_ivrs_table_blocks_untranslated_ok() {
    let ivrs = sdt(b"IVRS", &[0u8; 12]);
    let fixture = AcpiFixture::new(&[&ivrs]);
    let system = fixture.system();

    let err = system
        .check_pci_dma_route(PciAddress::new(0, 0, 1, 0), &[])
        .expect_err("present IVRS must not report untranslated Ok(())");
    assert!(matches!(err, OnProbeError::Unsupported(_)));
}

#[test]
fn iort_matches_only_mapped_pci_rids_and_ignores_its_only_routes() {
    let its = iort_its_group(&[0]);
    let smmu_v3 = iort_smmu_v3(0x0905_0000, 0, 0);
    let its_offset = 48u32;
    let smmu_offset = its_offset + its.len() as u32;
    let rc_map_its = iort_id_mapping(0x0000, 0x00ff, 0x1000, its_offset, 0);
    let rc_map_smmu = iort_id_mapping(0x0100, 0x00ff, 0x2000, smmu_offset, 0);
    let rc = iort_root_complex(0, 40, &[rc_map_its, rc_map_smmu]);

    let iort = sdt(b"IORT", &iort_body(&[&its, &smmu_v3, &rc]));
    let fixture = AcpiFixture::new(&[&iort]);
    let system = fixture.system();

    // ITS-only RID requires no DMA translation.
    assert!(system.check_pci_dma_route(PciAddress::new(0, 0, 1, 0), &[]).is_ok());
    // Unlisted segment requires no DMA translation.
    assert!(system.check_pci_dma_route(PciAddress::new(1, 1, 0, 0), &[]).is_ok());

    // RID 0x0108 falls in the SMMUv3 mapping and yields output StreamID 0x2008.
    let route = system
        .resolve_pci_dma_route(PciAddress::new(0, 1, 1, 0), &[])
        .expect("route facts should resolve");
    match route {
        AcpiDmaRoute::Iort(matched) => {
            assert_eq!(matched.smmu_kind, IortSmmuKind::SmmuV3);
            assert_eq!(matched.base_address, 0x0905_0000);
            assert_eq!(matched.output_id, 0x2008);
            assert_eq!(matched.memory_address_limit, 40);
        }
        other => panic!("unexpected route: {other:?}"),
    }
    let err = system
        .check_pci_dma_route(PciAddress::new(0, 1, 1, 0), &[])
        .expect_err("SMMUv3-mapped PCI requester must fail closed while backend is DT-only");
    assert!(matches!(err, OnProbeError::Unsupported(_)));
}

#[test]
fn iort_named_component_normalizes_acpi_path_and_handles_single_mapping() {
    let smmu_v3 = iort_smmu_v3(0x0906_0000, 0, 0);
    let smmu_offset = 48u32;
    let map = iort_id_mapping(0, 0, 0x77, smmu_offset, 1);
    let nc = iort_named_component(r"\_SB.ETH0", 36, &[map]);
    let iort = sdt(b"IORT", &iort_body(&[&smmu_v3, &nc]));
    let parsed = parse_iort(&iort).expect("valid IORT");

    let norm_match = normalize_acpi_path(r"\_SB_.ETH0").unwrap();
    let matched = parsed
        .match_device(&norm_match)
        .unwrap()
        .expect("named component should match");
    assert_eq!(matched.output_id, 0x77);
    assert!(matched.single_mapping);
    assert_eq!(matched.memory_address_limit, 36);

    let norm_other = normalize_acpi_path(r"\_SB.OTH0").unwrap();
    assert!(parsed.match_device(&norm_other).unwrap().is_none());
}

#[test]
fn iort_rejects_dangling_reference_and_range_overflow() {
    let bad_ref = iort_root_complex(0, 40, &[iort_id_mapping(0, 0, 0, 0xdead_0000, 0)]);
    let table_ref = sdt(b"IORT", &iort_body(&[&bad_ref]));
    assert!(parse_iort(&table_ref).is_err());

    let its = iort_its_group(&[0]);
    let bad_range = iort_root_complex(0, 40, &[iort_id_mapping(0xffff_fff0, 0x20, 0, 48, 0)]);
    let table_overflow = sdt(b"IORT", &iort_body(&[&its, &bad_range]));
    assert!(parse_iort(&table_overflow).is_err());
}

#[test]
fn dmar_matches_endpoint_bridge_include_all_and_andd_namespace_scopes() {
    let ep_scope = dmar_scope(1, 0, 0, &[(0x1c, 0), (0, 0)]);
    let br_scope = dmar_scope(2, 0, 0, &[(0x1d, 0)]);
    let ns_scope = dmar_scope(5, 7, 0, &[(0, 0)]);
    let drhd_explicit = dmar_drhd(0, 0, 0xfed9_0000, &[&ep_scope, &br_scope, &ns_scope]);
    let drhd_all = dmar_drhd(1, 1, 0xfed9_1000, &[]);
    let andd = dmar_andd(7, r"\_SB.I2C0");
    let dmar = sdt(
        b"DMAR",
        &dmar_body(39, 0, &[&drhd_explicit, &drhd_all, &andd]),
    );
    let parsed = parse_dmar(&dmar).expect("valid DMAR");

    // Exact endpoint behind bridge [00:1c.0] -> 01:00.0 matches.
    let ep_match = parsed
        .match_pci(
            PciAddress::new(0, 1, 0, 0),
            &[PciAddress::new(0, 0, 0x1c, 0), PciAddress::new(0, 1, 0, 0)],
            &[0],
        )
        .unwrap()
        .expect("endpoint should match");
    assert_eq!(ep_match.scope, DmarMatchScope::PciEndpoint);

    // Sibling function 01:00.1 does not match.
    assert!(
        parsed
            .match_pci(
                PciAddress::new(0, 1, 0, 1),
                &[PciAddress::new(0, 0, 0x1c, 0), PciAddress::new(0, 1, 0, 1)],
                &[0],
            )
            .unwrap()
            .is_none()
    );

    // Sub-hierarchy bridge [00:1d.0] covers 02:00.0 behind it.
    let br_match = parsed
        .match_pci(
            PciAddress::new(0, 2, 0, 0),
            &[PciAddress::new(0, 0, 0x1d, 0), PciAddress::new(0, 2, 0, 0)],
            &[0],
        )
        .unwrap()
        .expect("sub-hierarchy should match");
    assert_eq!(br_match.scope, DmarMatchScope::PciBridgeSubHierarchy);

    // Omitting bridges for bus 2 without a known root bus must error, not return Ok(None).
    assert!(
        parsed
            .match_pci(PciAddress::new(0, 2, 0, 0), &[PciAddress::new(0, 2, 0, 0)], &[0])
            .is_err()
    );

    // INCLUDE_PCI_ALL applies only to segment 1.
    let seg1 = parsed
        .match_pci(PciAddress::new(1, 0, 3, 0), &[PciAddress::new(1, 0, 3, 0)], &[0])
        .unwrap()
        .expect("segment 1 INCLUDE_PCI_ALL should match");
    assert!(seg1.include_all);

    // ANDD namespace scope matches normalized path.
    let ns_match = parsed
        .match_device(&normalize_acpi_path(r"\_SB_.I2C0").unwrap())
        .unwrap()
        .expect("namespace device should match");
    assert_eq!(
        ns_match.scope,
        DmarMatchScope::AcpiNamespaceDevice { device_number: 7 }
    );
}

#[test]
fn dmar_rejects_unknown_subtable_and_dangling_andd_ref() {
    let unknown = [7u16.to_le_bytes(), 4u16.to_le_bytes()].concat();
    let bad_sub = sdt(b"DMAR", &dmar_body(39, 0, &[&unknown]));
    assert!(parse_dmar(&bad_sub).is_err());

    let ns_scope = dmar_scope(5, 9, 0, &[(0, 0)]);
    let drhd = dmar_drhd(0, 0, 0xfed9_0000, &[&ns_scope]);
    let bad_andd = sdt(b"DMAR", &dmar_body(39, 0, &[&drhd]));
    assert!(parse_dmar(&bad_andd).is_err());
}

#[test]
fn parse_tables_accepts_empty_and_rejects_duplicate_iort() {
    let iort = sdt(b"IORT", &iort_body(&[]));
    let fixture = AcpiFixture::new(&[&iort, &iort]);
    let tables = unsafe {
        acpi::AcpiTables::from_rsdp(fixture.root().handler(), fixture.root().rsdp)
    }
    .unwrap();
    assert!(parse_tables(&tables, &fixture.root().handler()).is_err());
}

struct AcpiFixture {
    _backing: Vec<Vec<u64>>,
    rsdp_addr: usize,
}

impl AcpiFixture {
    fn new(extra_tables: &[&[u8]]) -> Self {
        let mut backing = Vec::new();
        let mcfg = aligned_bytes(&sdt(b"MCFG", &mcfg_body()));
        let madt = aligned_bytes(&sdt(b"APIC", &[0u8; 8]));
        let mut addrs = vec![bytes_addr(&mcfg), bytes_addr(&madt)];
        backing.push(mcfg);
        backing.push(madt);
        for table in extra_tables {
            let owned = aligned_bytes(table);
            addrs.push(bytes_addr(&owned));
            backing.push(owned);
        }
        let mut xsdt_body = Vec::with_capacity(addrs.len() * 8);
        for addr in addrs {
            xsdt_body.extend_from_slice(&(addr as u64).to_le_bytes());
        }
        let xsdt = aligned_bytes(&sdt(b"XSDT", &xsdt_body));
        let xsdt_addr = bytes_addr(&xsdt) as u64;
        backing.push(xsdt);

        let mut rsdp = [0u8; 36];
        rsdp[..8].copy_from_slice(b"RSD PTR ");
        rsdp[9..15].copy_from_slice(b"TEST  ");
        rsdp[15] = 2;
        rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
        rsdp[24..32].copy_from_slice(&xsdt_addr.to_le_bytes());
        checksum(&mut rsdp[..20], 8);
        checksum(&mut rsdp, 32);
        let rsdp_owned = aligned_bytes(&rsdp);
        let rsdp_addr = bytes_addr(&rsdp_owned);
        backing.push(rsdp_owned);

        Self {
            _backing: backing,
            rsdp_addr,
        }
    }

    fn root(&self) -> AcpiRoot {
        AcpiRoot::identity(self.rsdp_addr)
    }

    fn system(&self) -> System {
        System::new_without_aml(self.root()).expect("fixture ACPI system should initialize")
    }
}

fn aligned_bytes(data: &[u8]) -> Vec<u64> {
    let mut words = vec![0u64; data.len().div_ceil(8)];
    let dst = unsafe {
        core::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), size_of_val(&words[..]))
    };
    dst[..data.len()].copy_from_slice(data);
    words
}

fn bytes_addr(words: &[u64]) -> usize {
    words.as_ptr() as usize
}

fn checksum(bytes: &mut [u8], at: usize) {
    bytes[at] = 0;
    bytes[at] = bytes
        .iter()
        .fold(0u8, |sum, byte| sum.wrapping_add(*byte))
        .wrapping_neg();
}

fn sdt(signature: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let length = 36 + body.len();
    let mut out = vec![0u8; length];
    out[..4].copy_from_slice(signature);
    out[4..8].copy_from_slice(&(length as u32).to_le_bytes());
    out[8] = 1;
    out[10..16].copy_from_slice(b"TEST  ");
    out[16..24].copy_from_slice(b"DMAREMAP");
    out[24..28].copy_from_slice(&1u32.to_le_bytes());
    out[28..32].copy_from_slice(b"TEST");
    out[36..].copy_from_slice(body);
    checksum(&mut out, 9);
    out
}

fn mcfg_body() -> Vec<u8> {
    let mut body = vec![0u8; 8 + 16];
    body[8..16].copy_from_slice(&0x1000_0000u64.to_le_bytes());
    body[16..18].copy_from_slice(&0u16.to_le_bytes());
    body[18] = 0;
    body[19] = 3;
    body
}

fn dmar_body(haw: u8, flags: u8, subtables: &[&[u8]]) -> Vec<u8> {
    let mut body = vec![0u8; 12];
    body[0] = haw;
    body[1] = flags;
    for subtable in subtables {
        body.extend_from_slice(subtable);
    }
    body
}

fn dmar_drhd(flags: u8, segment: u16, base: u64, scopes: &[&[u8]]) -> Vec<u8> {
    let scope_len: usize = scopes.iter().map(|s| s.len()).sum();
    let len = 16 + scope_len;
    let mut out = vec![0u8; 16];
    out[0..2].copy_from_slice(&0u16.to_le_bytes());
    out[2..4].copy_from_slice(&(len as u16).to_le_bytes());
    out[4] = flags;
    out[6..8].copy_from_slice(&segment.to_le_bytes());
    out[8..16].copy_from_slice(&base.to_le_bytes());
    for scope in scopes {
        out.extend_from_slice(scope);
    }
    out
}

fn dmar_andd(device_number: u8, name: &str) -> Vec<u8> {
    let mut out = vec![0u8; 8];
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    let len = out.len();
    out[0..2].copy_from_slice(&4u16.to_le_bytes());
    out[2..4].copy_from_slice(&(len as u16).to_le_bytes());
    out[7] = device_number;
    out
}

fn dmar_scope(scope_type: u8, enum_id: u8, bus: u8, path: &[(u8, u8)]) -> Vec<u8> {
    let len = 6 + path.len() * 2;
    let mut out = vec![0u8; 6];
    out[0] = scope_type;
    out[1] = len as u8;
    out[4] = enum_id;
    out[5] = bus;
    for &(device, function) in path {
        out.push(device);
        out.push(function);
    }
    out
}

fn iort_body(nodes: &[&[u8]]) -> Vec<u8> {
    let mut body = vec![0u8; 12];
    body[0..4].copy_from_slice(&(nodes.len() as u32).to_le_bytes());
    body[4..8].copy_from_slice(&48u32.to_le_bytes());
    for node in nodes {
        body.extend_from_slice(node);
    }
    body
}

fn iort_its_group(ids: &[u32]) -> Vec<u8> {
    let len = 20 + ids.len() * 4;
    let mut out = vec![0u8; 20];
    out[0] = 0;
    out[1..3].copy_from_slice(&(len as u16).to_le_bytes());
    out[16..20].copy_from_slice(&(ids.len() as u32).to_le_bytes());
    for &id in ids {
        out.extend_from_slice(&id.to_le_bytes());
    }
    out
}

fn iort_smmu_v3(base: u64, flags: u32, model: u32) -> Vec<u8> {
    let mut out = vec![0u8; 68];
    out[0] = 4;
    out[1..3].copy_from_slice(&68u16.to_le_bytes());
    out[3] = 2;
    out[16..24].copy_from_slice(&base.to_le_bytes());
    out[24..28].copy_from_slice(&flags.to_le_bytes());
    out[40..44].copy_from_slice(&model.to_le_bytes());
    out
}

fn iort_root_complex(segment: u32, addr_limit: u8, mappings: &[[u8; 20]]) -> Vec<u8> {
    let len = 36 + mappings.len() * 20;
    let mut out = vec![0u8; 36];
    out[0] = 2;
    out[1..3].copy_from_slice(&(len as u16).to_le_bytes());
    out[3] = 1;
    out[8..12].copy_from_slice(&(mappings.len() as u32).to_le_bytes());
    if !mappings.is_empty() {
        out[12..16].copy_from_slice(&36u32.to_le_bytes());
    }
    out[28..32].copy_from_slice(&segment.to_le_bytes());
    out[32] = addr_limit;
    for map in mappings {
        out.extend_from_slice(map);
    }
    out
}

fn iort_named_component(name: &str, addr_limit: u8, mappings: &[[u8; 20]]) -> Vec<u8> {
    let mut out = vec![0u8; 29];
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    while out.len() % 4 != 0 {
        out.push(0);
    }
    let map_offset = out.len();
    for map in mappings {
        out.extend_from_slice(map);
    }
    let len = out.len();
    out[0] = 1;
    out[1..3].copy_from_slice(&(len as u16).to_le_bytes());
    out[3] = 1;
    out[8..12].copy_from_slice(&(mappings.len() as u32).to_le_bytes());
    if !mappings.is_empty() {
        out[12..16].copy_from_slice(&(map_offset as u32).to_le_bytes());
    }
    out[28] = addr_limit;
    out
}

fn iort_id_mapping(
    input_base: u32,
    id_count: u32,
    output_base: u32,
    output_ref: u32,
    flags: u32,
) -> [u8; 20] {
    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&input_base.to_le_bytes());
    out[4..8].copy_from_slice(&id_count.to_le_bytes());
    out[8..12].copy_from_slice(&output_base.to_le_bytes());
    out[12..16].copy_from_slice(&output_ref.to_le_bytes());
    out[16..20].copy_from_slice(&flags.to_le_bytes());
    out
}
