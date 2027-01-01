//! Minimal positive and negative tests for ACPI DMAR/IORT routing.

use alloc::{format, vec, vec::Vec};
use core::mem::size_of_val;

use super::{
    AcpiSmmuV3Route,
    dmar::{DmarMatchScope, parse_dmar},
    iort::parse_iort,
    normalize_acpi_path, parse_tables,
};
use crate::probe::{
    OnProbeError,
    acpi::{AcpiRoot, System},
    pci::PciAddress,
};

#[test]
fn missing_tables_allow_requesters_and_return_none_for_smmuv3() {
    let fixture = AcpiFixture::new(&[]);
    let system = fixture.system();
    let dev = PciAddress::new(0, 0, 1, 0);

    assert!(system.check_pci_dma_route(dev, &[]).is_ok());
    assert!(system.check_device_dma_route(r"\_SB.DEV0").is_ok());
    assert_eq!(system.pci_smmuv3_route(dev, &[]).unwrap(), None);
    assert_eq!(system.dma_platform_oem(), None);
}

#[test]
fn platform_default_requires_agreeing_firmware_identities() {
    let mut fadt = sdt(b"FACP", &[0; 240]);
    let same = AcpiFixture::new(&[&fadt]).system();
    assert_eq!(same.dma_platform_oem(), Some((*b"TEST  ", *b"DMAREMAP")));
    fadt[10..16].copy_from_slice(b"OTHER ");
    checksum(&mut fadt, 9);
    let other = AcpiFixture::new(&[&fadt]).system();
    assert_eq!(other.dma_platform_oem(), None);
}

#[test]
fn corrupt_dmar_and_present_ivrs_fail_closed() {
    let mut bad_dmar = sdt(b"DMAR", &dmar_body(&[]));
    bad_dmar[9] ^= 0xff;
    let sys_bad = AcpiFixture::new(&[&bad_dmar]).system();
    assert!(matches!(
        sys_bad.check_pci_dma_route(PciAddress::new(0, 0, 1, 0), &[]),
        Err(OnProbeError::Other(_))
    ));

    let ivrs = sdt(b"IVRS", &[0u8; 12]);
    let sys_ivrs = AcpiFixture::new(&[&ivrs]).system();
    assert!(matches!(
        sys_ivrs.pci_smmuv3_route(PciAddress::new(0, 0, 1, 0), &[]),
        Err(OnProbeError::Unsupported(_))
    ));
}

#[test]
fn iort_smmuv3_route_distinguishes_its_generic_model_and_redacts_debug() {
    let its = iort_its_group(&[0]);
    let smmu = iort_smmu_v3(0x0905_0000, 1, 0, 2);
    let smmu_off = 48u32 + its.len() as u32;
    let rc = iort_rc(
        1,
        0,
        1,
        40,
        &[
            iort_map(0x0000, 0x00ff, 0x1000, 48, 0),
            iort_map(0x0100, 0x00ff, 0x2000, smmu_off, 0),
        ],
    );
    let iort = sdt(b"IORT", &iort_body(&[&its, &smmu, &rc]));
    let system = AcpiFixture::new(&[&iort]).system();

    assert_eq!(system.pci_smmuv3_controller().unwrap(), Some(0x0905_0000));
    // A second user outside PCI may still require firmware-owned mappings.
    let nc = iort_nc("\\_SB.DEV0", 40, &[iort_map(0, 0, 7, smmu_off, 1)]);
    let shared = sdt(b"IORT", &iort_body(&[&its, &smmu, &rc, &nc]));
    let shared = AcpiFixture::new(&[&shared]).system();
    assert!(matches!(
        shared.pci_smmuv3_controller(),
        Err(OnProbeError::Unsupported(_))
    ));

    // ITS-only RID and unlisted segment require no translation.
    assert_eq!(
        system
            .pci_smmuv3_route(PciAddress::new(0, 0, 1, 0), &[])
            .unwrap(),
        None
    );
    assert_eq!(
        system
            .pci_smmuv3_route(PciAddress::new(1, 0, 1, 0), &[])
            .unwrap(),
        None
    );

    let route = system
        .pci_smmuv3_route(PciAddress::new(0, 1, 1, 0), &[])
        .unwrap()
        .expect("SMMUv3 route expected");
    assert_eq!(
        route,
        AcpiSmmuV3Route {
            base_address: 0x0905_0000,
            stream_id: 0x2008,
            coherent_walk: true,
            coherent_dma: true,
            address_bits: 40,
        }
    );
    assert_eq!(
        system.pci_root_dma(0, None).unwrap(),
        (Some(true), Some((1 << 40) - 1))
    );
    assert!(system.pci_root_dma(0, Some(false)).is_err());
    assert_eq!(system.pci_root_dma(1, None).unwrap(), (None, None));
    let resolve = || crate::probe::pci::acpi_iommu_route(&system, PciAddress::new(0, 1, 1, 0), &[]);
    assert!(
        resolve().is_err(),
        "a table alone is not a registered provider"
    );
    let id = crate::DeviceId::new();
    system.note_populated_resource(
        id,
        crate::probe::acpi::AcpiResourceAddress::memory(route.base_address),
    );
    let (bound, coherent) = resolve().unwrap().expect("must bind to SMMUv3");
    assert_eq!(bound.provider, id);
    assert_eq!(bound.stream_id.0, 0x2008);
    assert_eq!(bound.dma_mask, (1 << 40) - 1);
    assert!(coherent);
    let dbg = format!("{route:?}");
    assert!(!dbg.contains("9050000"));
    assert!(matches!(
        system.check_pci_dma_route(PciAddress::new(0, 1, 1, 0), &[]),
        Err(OnProbeError::Unsupported(_))
    ));
}

#[test]
fn iort_rejects_special_model_missing_addr_limit_and_bad_refs() {
    // Non-generic SMMUv3 model is rejected.
    let smmu_hi = iort_smmu_v3(0x0905_0000, 1, 1, 2);
    let rc_hi = iort_rc(1, 0, 1, 40, &[iort_map(0, 0xff, 0, 48, 0)]);
    let sys_hi = AcpiFixture::new(&[&sdt(b"IORT", &iort_body(&[&smmu_hi, &rc_hi]))]).system();
    assert!(sys_hi.pci_smmuv3_controller().is_err());
    assert!(matches!(
        sys_hi.pci_smmuv3_route(PciAddress::new(0, 0, 1, 0), &[]),
        Err(OnProbeError::Unsupported(_))
    ));

    // Revision 0 RC omits MemoryAddressLimit and is rejected as ambiguous.
    let smmu_ok = iort_smmu_v3(0x0905_0000, 0, 0, 2);
    let rc_rev0 = iort_rc(0, 0, 0, 0, &[iort_map(0, 0xff, 0, 48, 0)]);
    let sys_r0 = AcpiFixture::new(&[&sdt(b"IORT", &iort_body(&[&smmu_ok, &rc_rev0]))]).system();
    assert!(matches!(
        sys_r0.pci_smmuv3_route(PciAddress::new(0, 0, 1, 0), &[]),
        Err(OnProbeError::Other(_))
    ));

    // Invalid flags, dangling reference, and range overflow fail parse.
    assert!(
        parse_iort(&sdt(
            b"IORT",
            &iort_body(&[&iort_smmu_v3(0x905_0000, 0x6, 0, 2)])
        ))
        .is_err()
    );
    let bad_ref = iort_rc(1, 0, 1, 40, &[iort_map(0, 0, 0, 0x9000, 0)]);
    assert!(parse_iort(&sdt(b"IORT", &iort_body(&[&bad_ref]))).is_err());
    let its = iort_its_group(&[0]);
    let bad_rng = iort_rc(1, 0, 1, 40, &[iort_map(0xffff_fff0, 0x20, 0, 48, 0)]);
    assert!(parse_iort(&sdt(b"IORT", &iort_body(&[&its, &bad_rng]))).is_err());
}

#[test]
fn iort_named_component_and_dmar_scopes_match_selectively() {
    let smmu = iort_smmu_v3(0x0906_0000, 1, 0, 2);
    let nc = iort_nc(r"\_SB.ETH0", 36, &[iort_map(0, 0, 0x77, 48, 1)]);
    let parsed_iort = parse_iort(&sdt(b"IORT", &iort_body(&[&smmu, &nc]))).unwrap();
    assert!(
        parsed_iort
            .match_device(&normalize_acpi_path(r"\_SB_.ETH0").unwrap())
            .unwrap()
            .is_some()
    );
    assert!(
        parsed_iort
            .match_device(&normalize_acpi_path(r"\_SB.OTH0").unwrap())
            .unwrap()
            .is_none()
    );

    let drhd = dmar_drhd(
        0,
        0,
        0xfed9_0000,
        &[
            &dmar_scope(1, 0, 0, &[(0x1c, 0), (0, 0)]),
            &dmar_scope(2, 0, 0, &[(0x1d, 0)]),
            &dmar_scope(5, 7, 0, &[(0, 0)]),
        ],
    );
    let drhd_all = dmar_drhd(1, 1, 0xfed9_1000, &[]);
    let andd = dmar_andd(7, r"\_SB.I2C0");
    let parsed_dmar = parse_dmar(&sdt(b"DMAR", &dmar_body(&[&drhd, &drhd_all, &andd]))).unwrap();
    let ep = parsed_dmar
        .match_pci(
            PciAddress::new(0, 1, 0, 0),
            &[PciAddress::new(0, 0, 0x1c, 0), PciAddress::new(0, 1, 0, 0)],
            &[0],
        )
        .unwrap()
        .unwrap();
    assert_eq!(ep.scope, DmarMatchScope::PciEndpoint);
    assert!(
        parsed_dmar
            .match_pci(
                PciAddress::new(0, 1, 0, 1),
                &[PciAddress::new(0, 0, 0x1c, 0), PciAddress::new(0, 1, 0, 1)],
                &[0],
            )
            .unwrap()
            .is_none()
    );
    assert!(
        parsed_dmar
            .match_pci(
                PciAddress::new(0, 2, 0, 0),
                &[PciAddress::new(0, 2, 0, 0)],
                &[0]
            )
            .is_err()
    );
    assert!(
        parsed_dmar
            .match_pci(
                PciAddress::new(1, 0, 3, 0),
                &[PciAddress::new(1, 0, 3, 0)],
                &[0]
            )
            .unwrap()
            .is_some()
    );
    assert!(
        parsed_dmar
            .match_device(&normalize_acpi_path(r"\_SB_.I2C0").unwrap())
            .unwrap()
            .is_some()
    );

    // Duplicate IORT and dangling ANDD must be rejected.
    let iort = sdt(b"IORT", &iort_body(&[]));
    let dup = AcpiFixture::new(&[&iort, &iort]);
    let tables =
        unsafe { acpi::AcpiTables::from_rsdp(dup.root().handler(), dup.root().rsdp) }.unwrap();
    assert!(parse_tables(&tables, &dup.root().handler()).is_err());
    assert!(parse_dmar(&sdt(b"DMAR", &dmar_body(&[&drhd]))).is_err());
}

struct AcpiFixture {
    _backing: Vec<Vec<u64>>,
    rsdp_addr: usize,
}

impl AcpiFixture {
    fn new(extra: &[&[u8]]) -> Self {
        let mut backing = Vec::new();
        let mcfg = aligned(&sdt(b"MCFG", &mcfg_body()));
        let madt = aligned(&sdt(b"APIC", &[0u8; 8]));
        let mut addrs = vec![mcfg.as_ptr() as u64, madt.as_ptr() as u64];
        backing.push(mcfg);
        backing.push(madt);
        for table in extra {
            let owned = aligned(table);
            addrs.push(owned.as_ptr() as u64);
            backing.push(owned);
        }
        let mut xsdt_body = Vec::with_capacity(addrs.len() * 8);
        for addr in addrs {
            xsdt_body.extend_from_slice(&addr.to_le_bytes());
        }
        let xsdt = aligned(&sdt(b"XSDT", &xsdt_body));
        let mut rsdp = [0u8; 36];
        rsdp[..8].copy_from_slice(b"RSD PTR ");
        rsdp[9..15].copy_from_slice(b"TEST  ");
        rsdp[15] = 2;
        rsdp[20..24].copy_from_slice(&36u32.to_le_bytes());
        rsdp[24..32].copy_from_slice(&(xsdt.as_ptr() as u64).to_le_bytes());
        checksum(&mut rsdp[..20], 8);
        checksum(&mut rsdp, 32);
        let rsdp_owned = aligned(&rsdp);
        let rsdp_addr = rsdp_owned.as_ptr() as usize;
        backing.push(xsdt);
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

fn aligned(data: &[u8]) -> Vec<u64> {
    let mut words = vec![0u64; data.len().div_ceil(8)];
    let dst = unsafe {
        core::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), size_of_val(&words[..]))
    };
    dst[..data.len()].copy_from_slice(data);
    words
}

fn checksum(bytes: &mut [u8], at: usize) {
    bytes[at] = 0;
    bytes[at] = bytes
        .iter()
        .fold(0u8, |s, b| s.wrapping_add(*b))
        .wrapping_neg();
}

fn sdt(sig: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let len = 36 + body.len();
    let mut out = vec![0u8; len];
    out[..4].copy_from_slice(sig);
    out[4..8].copy_from_slice(&(len as u32).to_le_bytes());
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
    let mut body = vec![0u8; 24];
    body[8..16].copy_from_slice(&0x1000_0000u64.to_le_bytes());
    body[19] = 3;
    body
}

fn dmar_body(subtables: &[&[u8]]) -> Vec<u8> {
    let mut out = vec![0u8; 12];
    out[0] = 39;
    for s in subtables {
        out.extend_from_slice(s);
    }
    out
}

fn dmar_drhd(flags: u8, segment: u16, base: u64, scopes: &[&[u8]]) -> Vec<u8> {
    let len = 16 + scopes.iter().map(|s| s.len()).sum::<usize>();
    let mut out = vec![0u8; 16];
    out[2..4].copy_from_slice(&(len as u16).to_le_bytes());
    out[4] = flags;
    out[6..8].copy_from_slice(&segment.to_le_bytes());
    out[8..16].copy_from_slice(&base.to_le_bytes());
    for s in scopes {
        out.extend_from_slice(s);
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

fn dmar_scope(kind: u8, enum_id: u8, bus: u8, path: &[(u8, u8)]) -> Vec<u8> {
    let mut out = vec![kind, (6 + path.len() * 2) as u8, 0, 0, enum_id, bus];
    for &(d, f) in path {
        out.extend_from_slice(&[d, f]);
    }
    out
}

fn iort_body(nodes: &[&[u8]]) -> Vec<u8> {
    let mut out = vec![0u8; 12];
    out[0..4].copy_from_slice(&(nodes.len() as u32).to_le_bytes());
    out[4..8].copy_from_slice(&48u32.to_le_bytes());
    for n in nodes {
        out.extend_from_slice(n);
    }
    out
}

fn iort_its_group(ids: &[u32]) -> Vec<u8> {
    let mut out = vec![0u8; 20];
    out[1..3].copy_from_slice(&((20 + ids.len() * 4) as u16).to_le_bytes());
    out[16..20].copy_from_slice(&(ids.len() as u32).to_le_bytes());
    for &id in ids {
        out.extend_from_slice(&id.to_le_bytes());
    }
    out
}

fn iort_smmu_v3(base: u64, flags: u32, model: u32, rev: u8) -> Vec<u8> {
    let mut out = vec![0u8; 68];
    out[0] = 4;
    out[1..3].copy_from_slice(&68u16.to_le_bytes());
    out[3] = rev;
    out[16..24].copy_from_slice(&base.to_le_bytes());
    out[24..28].copy_from_slice(&flags.to_le_bytes());
    out[40..44].copy_from_slice(&model.to_le_bytes());
    out
}

fn iort_rc(rev: u8, segment: u32, coherency: u32, addr_limit: u8, maps: &[[u8; 20]]) -> Vec<u8> {
    let fixed = if rev == 0 { 32 } else { 36 };
    let mut out = vec![0u8; fixed];
    out[0] = 2;
    out[1..3].copy_from_slice(&((fixed + maps.len() * 20) as u16).to_le_bytes());
    out[3] = rev;
    out[8..12].copy_from_slice(&(maps.len() as u32).to_le_bytes());
    if !maps.is_empty() {
        out[12..16].copy_from_slice(&(fixed as u32).to_le_bytes());
    }
    out[16..20].copy_from_slice(&coherency.to_le_bytes());
    out[28..32].copy_from_slice(&segment.to_le_bytes());
    if rev >= 1 {
        out[32] = addr_limit;
    }
    for m in maps {
        out.extend_from_slice(m);
    }
    out
}

fn iort_nc(name: &str, addr_limit: u8, maps: &[[u8; 20]]) -> Vec<u8> {
    let mut out = vec![0u8; 29];
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    while out.len() % 4 != 0 {
        out.push(0);
    }
    let map_off = out.len();
    for m in maps {
        out.extend_from_slice(m);
    }
    let len = out.len();
    out[0] = 1;
    out[1..3].copy_from_slice(&(len as u16).to_le_bytes());
    out[3] = 1;
    out[8..12].copy_from_slice(&(maps.len() as u32).to_le_bytes());
    if !maps.is_empty() {
        out[12..16].copy_from_slice(&(map_off as u32).to_le_bytes());
    }
    out[28] = addr_limit;
    out
}

fn iort_map(in_base: u32, count: u32, out_base: u32, out_ref: u32, flags: u32) -> [u8; 20] {
    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&in_base.to_le_bytes());
    out[4..8].copy_from_slice(&count.to_le_bytes());
    out[8..12].copy_from_slice(&out_base.to_le_bytes());
    out[12..16].copy_from_slice(&out_ref.to_le_bytes());
    out[16..20].copy_from_slice(&flags.to_le_bytes());
    out
}
