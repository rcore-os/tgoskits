use alloc::{
    collections::{BTreeMap, BTreeSet},
    string::String,
    vec,
    vec::Vec,
};
use core::str::FromStr;

use acpi::aml::{
    Interpreter,
    namespace::{AmlName, NamespaceLevelKind},
    object::Object,
};
use ax_sync::RawSpinLock;

use super::{
    super::{
        AcpiDmaConfig, AcpiDmaRange, AcpiHandler, AcpiInfo, AcpiPciEcam, AcpiRoot, AcpiRouting,
        ConfigSpaceLayout, System, read_pci_namespace,
    },
    test_fixed_registers,
};
use crate::probe::pci::PciAddress;

fn append_addr_space(
    buf: &mut Vec<u8>,
    tag: u8,
    width: usize,
    resource_type: u8,
    general_flags: u8,
    type_flags: u8,
    granularity: u64,
    min: u64,
    max: u64,
    tra: u64,
    len: u64,
) {
    let payload_len = 3 + 5 * width;
    buf.push(0x80 | tag);
    buf.extend_from_slice(&(payload_len as u16).to_le_bytes());
    buf.push(resource_type);
    buf.push(general_flags);
    buf.push(type_flags);
    for value in [granularity, min, max, tra, len] {
        buf.extend_from_slice(&value.to_le_bytes()[..width]);
    }
}

fn append_ext_addr_space(
    buf: &mut Vec<u8>,
    resource_type: u8,
    general_flags: u8,
    type_flags: u8,
    granularity: u64,
    min: u64,
    max: u64,
    tra: u64,
    len: u64,
    att: u64,
) {
    buf.push(0x8b);
    buf.extend_from_slice(&53u16.to_le_bytes());
    buf.push(resource_type);
    buf.push(general_flags);
    buf.push(type_flags);
    buf.push(1);
    buf.push(0);
    for value in [granularity, min, max, tra, len, att] {
        buf.extend_from_slice(&value.to_le_bytes());
    }
}

fn finish_template(buf: &mut Vec<u8>, with_checksum: bool) {
    buf.push(0x79);
    if with_checksum {
        let sum = buf.iter().fold(0u8, |acc, byte| acc.wrapping_add(*byte));
        buf.push(sum.wrapping_neg());
    } else {
        buf.push(0x00);
    }
}

fn empty_crs() -> Vec<u8> {
    vec![0x79, 0x00]
}

fn bus_range_crs(start: u8, end: u8) -> Vec<u8> {
    let mut buf = Vec::new();
    append_addr_space(
        &mut buf,
        0x08,
        2,
        2,
        0x0c,
        0,
        0,
        u64::from(start),
        u64::from(end),
        0,
        u64::from(end - start) + 1,
    );
    finish_template(&mut buf, true);
    buf
}

fn qword_dma_buffer(dma_start: u64, tra: u64, len: u64) -> Vec<u8> {
    let mut buf = Vec::new();
    append_addr_space(
        &mut buf,
        0x0a,
        8,
        0,
        0x0c,
        0,
        0,
        dma_start,
        dma_start + len - 1,
        tra,
        len,
    );
    finish_template(&mut buf, true);
    buf
}

fn add_device(interpreter: &Interpreter<AcpiHandler>, path: &str) -> AmlName {
    let name = AmlName::from_str(path).unwrap();
    interpreter
        .namespace
        .lock()
        .add_level(name.clone(), NamespaceLevelKind::Device)
        .unwrap();
    name
}

fn set_obj(interpreter: &Interpreter<AcpiHandler>, parent: &AmlName, child: &str, obj: Object) {
    let full = AmlName::from_str(child).unwrap().resolve(parent).unwrap();
    interpreter
        .namespace
        .lock()
        .insert(full, obj.wrap())
        .unwrap();
}

fn new_interpreter() -> (AcpiHandler, Interpreter<AcpiHandler>) {
    let handler = AcpiHandler::new(AcpiRoot::identity(0x1000), Vec::new());
    let interpreter = Interpreter::new(handler.clone(), 2, test_fixed_registers(&handler), None);
    (handler, interpreter)
}

fn system_from_interpreter(handler: AcpiHandler, interpreter: Interpreter<AcpiHandler>) -> System {
    let pci = read_pci_namespace(&interpreter).unwrap();
    System {
        ecam_regions: Vec::new(),
        routing: AcpiRouting::new(),
        interpreter: Some(interpreter),
        handler,
        pci: Some(pci),
        pci_error: None,
        dma_remap: Ok(Default::default()),
        probed_names: RawSpinLock::new_initialized(BTreeSet::new()),
        populated_paths: RawSpinLock::new_initialized(BTreeMap::new()),
        populated_resources: RawSpinLock::new_initialized(BTreeMap::new()),
    }
}

fn info_for<'a>(system: &'a System, path: &'a str) -> AcpiInfo<'a> {
    AcpiInfo {
        root: system,
        path,
        irq_route: None,
        device: None,
    }
}

#[test]
fn disabled_aml_reports_unloaded_without_using_mcfg() {
    let handler = AcpiHandler::new(AcpiRoot::identity(0x1000), Vec::new());
    let system = System {
        ecam_regions: vec![AcpiPciEcam {
            segment_group: 0,
            bus_start: 0,
            bus_end: 0xff,
            base_address: 0x3000_0000,
            layout: ConfigSpaceLayout::Ecam,
            dma_coherent: Some(true),
        }],
        routing: AcpiRouting::new(),
        interpreter: None,
        handler,
        pci: None,
        pci_error: None,
        dma_remap: Ok(Default::default()),
        probed_names: RawSpinLock::new_initialized(BTreeSet::new()),
        populated_paths: RawSpinLock::new_initialized(BTreeMap::new()),
        populated_resources: RawSpinLock::new_initialized(BTreeMap::new()),
    };

    let expected = AcpiDmaConfig {
        ranges: None,
        coherent: None,
        aml_loaded: false,
    };
    assert_eq!(
        info_for(&system, "\\_SB.DEV0").dma_config().unwrap(),
        expected
    );
    assert_eq!(
        system
            .pci_dma_config(PciAddress::new(0, 0, 1, 0), &[])
            .unwrap(),
        expected
    );
}

#[test]
fn dma_walks_ancestors_requires_crs_on_same_object_and_inherits_cca() {
    let (handler, interpreter) = new_interpreter();
    let parent = add_device(&interpreter, "\\_SB.DEV0");
    let child = add_device(&interpreter, "\\_SB.DEV0.CHLD");
    set_obj(&interpreter, &parent, "_CCA", Object::Integer(0));
    set_obj(&interpreter, &child, "_CCA", Object::Integer(1));
    set_obj(
        &interpreter,
        &parent,
        "_DMA",
        Object::Buffer(qword_dma_buffer(0x0000_0000, 0x1_0000_0000, 0x4000_0000)),
    );
    set_obj(&interpreter, &parent, "_CRS", Object::Buffer(empty_crs()));

    let system = system_from_interpreter(handler, interpreter);
    let config = info_for(&system, "\\_SB.DEV0.CHLD").dma_config().unwrap();
    assert!(config.aml_loaded);
    assert_eq!(config.coherent, Some(false));
    assert_eq!(
        config.ranges,
        Some(vec![AcpiDmaRange {
            cpu_start: 0x1_0000_0000,
            dma_start: 0x0000_0000,
            length: 0x4000_0000,
        }])
    );

    // Child declaring _DMA without _CRS must fail even though parent has both.
    let interpreter = system.interpreter.as_ref().unwrap();
    set_obj(
        interpreter,
        &child,
        "_DMA",
        Object::Buffer(qword_dma_buffer(0x2000_0000, 0, 0x1000)),
    );
    assert!(info_for(&system, "\\_SB.DEV0.CHLD").dma_config().is_err());
}

#[test]
fn dma_decodes_word_dword_qword_and_extended_address_spaces() {
    let (handler, interpreter) = new_interpreter();
    let dev = add_device(&interpreter, "\\_SB.DMA0");
    let mut dma = Vec::new();
    append_addr_space(
        &mut dma, 0x08, 2, 0, 0x0c, 0, 0, 0x1000, 0x1fff, 0x0100, 0x1000,
    );
    append_addr_space(
        &mut dma,
        0x07,
        4,
        0,
        0x0c,
        0,
        0xfff,
        0x2000_0000,
        0x200f_ffff,
        0x1000_0000,
        0x0010_0000,
    );
    append_addr_space(
        &mut dma,
        0x0a,
        8,
        0,
        0x0c,
        0,
        0,
        0x8000_0000,
        0x8fff_ffff,
        0x2_0000_0000,
        0x1000_0000,
    );
    append_ext_addr_space(
        &mut dma,
        0,
        0x0c,
        0,
        0,
        0x4_0000_0000,
        0x4_0000_ffff,
        0x8_0000_0000,
        0x1_0000,
        0,
    );
    // Non-memory bus number range is ignored for DMA windows.
    append_addr_space(&mut dma, 0x08, 2, 2, 0x0c, 0, 0, 0, 1, 0, 2);
    finish_template(&mut dma, true);

    set_obj(&interpreter, &dev, "_DMA", Object::Buffer(dma));
    set_obj(&interpreter, &dev, "_CRS", Object::Buffer(empty_crs()));
    let system = system_from_interpreter(handler, interpreter);

    let config = info_for(&system, "\\_SB.DMA0").dma_config().unwrap();
    assert_eq!(
        config.ranges,
        Some(vec![
            AcpiDmaRange {
                cpu_start: 0x1100,
                dma_start: 0x1000,
                length: 0x1000,
            },
            AcpiDmaRange {
                cpu_start: 0x3000_0000,
                dma_start: 0x2000_0000,
                length: 0x0010_0000,
            },
            AcpiDmaRange {
                cpu_start: 0x2_8000_0000,
                dma_start: 0x8000_0000,
                length: 0x1000_0000,
            },
            AcpiDmaRange {
                cpu_start: 0xc_0000_0000,
                dma_start: 0x4_0000_0000,
                length: 0x1_0000,
            },
        ])
    );
}

#[test]
fn dma_rejects_malformed_flags_overflows_corrupt_buffers_and_bad_cca() {
    let mut consumer = Vec::new();
    append_addr_space(
        &mut consumer,
        0x0a,
        8,
        0,
        0x0d,
        0,
        0,
        0x1000,
        0x1fff,
        0,
        0x1000,
    );
    finish_template(&mut consumer, false);

    let mut type_translated = Vec::new();
    append_addr_space(
        &mut type_translated,
        0x0a,
        8,
        0,
        0x0c,
        0x20,
        0,
        0x1000,
        0x1fff,
        0,
        0x1000,
    );
    finish_template(&mut type_translated, false);

    let mut non_fixed = Vec::new();
    append_addr_space(
        &mut non_fixed,
        0x0a,
        8,
        0,
        0x04,
        0,
        0,
        0x1000,
        0x1fff,
        0,
        0x1000,
    );
    finish_template(&mut non_fixed, false);

    let mut reserved_type = Vec::new();
    append_addr_space(
        &mut reserved_type,
        0x0a,
        8,
        3,
        0x0c,
        0,
        0,
        0x1000,
        0x1fff,
        0,
        0x1000,
    );
    finish_template(&mut reserved_type, false);

    let mut zero_len = Vec::new();
    append_addr_space(&mut zero_len, 0x0a, 8, 0, 0x0c, 0, 0, 0x1000, 0x1000, 0, 0);
    finish_template(&mut zero_len, false);

    let mut bad_len = Vec::new();
    append_addr_space(
        &mut bad_len,
        0x0a,
        8,
        0,
        0x0c,
        0,
        0,
        0x1000,
        0x1fff,
        0,
        0x2000,
    );
    finish_template(&mut bad_len, false);

    let mut tra_overflow = Vec::new();
    append_addr_space(
        &mut tra_overflow,
        0x0a,
        8,
        0,
        0x0c,
        0,
        0,
        u64::MAX - 0x10,
        u64::MAX,
        0x20,
        0x11,
    );
    finish_template(&mut tra_overflow, false);

    let mut cpu_end_overflow = Vec::new();
    append_addr_space(
        &mut cpu_end_overflow,
        0x0a,
        8,
        0,
        0x0c,
        0,
        0,
        0x1000,
        0x1fff,
        u64::MAX - 0x1000,
        0x1000,
    );
    finish_template(&mut cpu_end_overflow, false);

    let mut bad_checksum = qword_dma_buffer(0x1000, 0, 0x1000);
    *bad_checksum.last_mut().unwrap() ^= 0xff;

    let mut trailing = qword_dma_buffer(0x1000, 0, 0x1000);
    trailing.push(0x00);

    let truncated = vec![0x8a, 0x2b, 0x00, 0x00, 0x0c];
    let missing_end = {
        let mut buf = Vec::new();
        append_addr_space(&mut buf, 0x0a, 8, 0, 0x0c, 0, 0, 0x1000, 0x1fff, 0, 0x1000);
        buf
    };

    for (name, bytes) in [
        ("consumer", consumer),
        ("type_translated", type_translated),
        ("non_fixed", non_fixed),
        ("reserved_type", reserved_type),
        ("zero_len", zero_len),
        ("bad_len", bad_len),
        ("tra_overflow", tra_overflow),
        ("cpu_end_overflow", cpu_end_overflow),
        ("bad_checksum", bad_checksum),
        ("trailing", trailing),
        ("truncated", truncated),
        ("missing_end", missing_end),
        ("empty_template", empty_crs()),
    ] {
        let (handler, interpreter) = new_interpreter();
        let dev = add_device(&interpreter, "\\_SB.BAD0");
        set_obj(&interpreter, &dev, "_DMA", Object::Buffer(bytes));
        set_obj(&interpreter, &dev, "_CRS", Object::Buffer(empty_crs()));
        let system = system_from_interpreter(handler, interpreter);
        assert!(
            info_for(&system, "\\_SB.BAD0").dma_config().is_err(),
            "expected _DMA case '{name}' to be rejected"
        );
    }

    let (handler, interpreter) = new_interpreter();
    let dev = add_device(&interpreter, "\\_SB.BAD1");
    set_obj(&interpreter, &dev, "_CCA", Object::Integer(2));
    let system = system_from_interpreter(handler, interpreter);
    assert!(info_for(&system, "\\_SB.BAD1").dma_config().is_err());

    let (handler, interpreter) = new_interpreter();
    let dev = add_device(&interpreter, "\\_SB.BAD2");
    set_obj(
        &interpreter,
        &dev,
        "_CCA",
        Object::String(String::from("yes")),
    );
    let system = system_from_interpreter(handler, interpreter);
    assert!(info_for(&system, "\\_SB.BAD2").dma_config().is_err());
}

#[test]
fn pci_dma_config_matches_segment_root_bus_and_bridge_path() {
    let (handler, interpreter) = new_interpreter();

    let pci0 = add_device(&interpreter, "\\_SB.PCI0");
    set_obj(
        &interpreter,
        &pci0,
        "_HID",
        Object::String(String::from("PNP0A08")),
    );
    set_obj(&interpreter, &pci0, "_SEG", Object::Integer(0));
    set_obj(&interpreter, &pci0, "_BBN", Object::Integer(0));
    set_obj(&interpreter, &pci0, "_CCA", Object::Integer(1));
    set_obj(
        &interpreter,
        &pci0,
        "_CRS",
        Object::Buffer(bus_range_crs(0, 0x7f)),
    );
    set_obj(
        &interpreter,
        &pci0,
        "_DMA",
        Object::Buffer(qword_dma_buffer(0, 0, 0x8000_0000)),
    );

    let rp01 = add_device(&interpreter, "\\_SB.PCI0.RP01");
    set_obj(&interpreter, &rp01, "_ADR", Object::Integer(0x0001_0000));
    set_obj(&interpreter, &rp01, "_CRS", Object::Buffer(empty_crs()));
    set_obj(
        &interpreter,
        &rp01,
        "_DMA",
        Object::Buffer(qword_dma_buffer(0, 0x2000_0000, 0x1000_0000)),
    );

    let wild = add_device(&interpreter, "\\_SB.PCI0.WLD2");
    set_obj(&interpreter, &wild, "_ADR", Object::Integer(0x0002_ffff));
    set_obj(&interpreter, &wild, "_CRS", Object::Buffer(empty_crs()));
    set_obj(
        &interpreter,
        &wild,
        "_DMA",
        Object::Buffer(qword_dma_buffer(0, 0x3000_0000, 0x1000_0000)),
    );

    let pci1 = add_device(&interpreter, "\\_SB.PCI1");
    set_obj(
        &interpreter,
        &pci1,
        "_HID",
        Object::String(String::from("PNP0A08")),
    );
    set_obj(&interpreter, &pci1, "_SEG", Object::Integer(0));
    set_obj(&interpreter, &pci1, "_BBN", Object::Integer(0x80));
    set_obj(&interpreter, &pci1, "_CCA", Object::Integer(0));
    set_obj(
        &interpreter,
        &pci1,
        "_CRS",
        Object::Buffer(bus_range_crs(0x80, 0xff)),
    );
    set_obj(
        &interpreter,
        &pci1,
        "_DMA",
        Object::Buffer(qword_dma_buffer(0, 0x4000_0000, 0x1000_0000)),
    );

    let pci2 = add_device(&interpreter, "\\_SB.PCI2");
    set_obj(
        &interpreter,
        &pci2,
        "_HID",
        Object::String(String::from("PNP0A08")),
    );
    set_obj(&interpreter, &pci2, "_SEG", Object::Integer(1));
    set_obj(&interpreter, &pci2, "_BBN", Object::Integer(0));
    set_obj(
        &interpreter,
        &pci2,
        "_CRS",
        Object::Buffer(bus_range_crs(0, 0x0f)),
    );
    set_obj(
        &interpreter,
        &pci2,
        "_DMA",
        Object::Buffer(qword_dma_buffer(0, 0x5000_0000, 0x1000_0000)),
    );

    let mut system = system_from_interpreter(handler, interpreter);

    // Endpoint with no ACPI node behind RP01 inherits RP01._DMA and PCI0._CCA.
    let cfg = system
        .pci_dma_config(PciAddress::new(0, 1, 0, 0), &[PciAddress::new(0, 0, 1, 0)])
        .unwrap();
    assert_eq!(cfg.coherent, Some(true));
    assert_eq!(
        cfg.ranges,
        Some(vec![AcpiDmaRange {
            cpu_start: 0x2000_0000,
            dma_start: 0,
            length: 0x1000_0000,
        }])
    );

    // Wildcard function _ADR matches 0000:00:02.3.
    let cfg = system
        .pci_dma_config(PciAddress::new(0, 0, 2, 3), &[])
        .unwrap();
    assert_eq!(cfg.ranges.unwrap()[0].cpu_start, 0x3000_0000);

    // Secondary root bus in same segment matches PCI1.
    let cfg = system
        .pci_dma_config(
            PciAddress::new(0, 0x81, 0, 0),
            &[PciAddress::new(0, 0x80, 1, 0)],
        )
        .unwrap();
    assert_eq!(cfg.coherent, Some(false));
    assert_eq!(cfg.ranges.unwrap()[0].cpu_start, 0x4000_0000);

    // Segment 1 matches PCI2.
    let cfg = system
        .pci_dma_config(PciAddress::new(1, 0, 0, 0), &[])
        .unwrap();
    assert_eq!(cfg.coherent, None);
    assert_eq!(cfg.ranges.unwrap()[0].cpu_start, 0x5000_0000);

    // Reject mismatched segment, endpoint included in bridges, and unknown segment.
    assert!(
        system
            .pci_dma_config(PciAddress::new(1, 1, 0, 0), &[PciAddress::new(0, 0, 1, 0)])
            .is_err()
    );
    assert!(
        system
            .pci_dma_config(
                PciAddress::new(0, 1, 0, 0),
                &[PciAddress::new(0, 0, 1, 0), PciAddress::new(0, 1, 0, 0)]
            )
            .is_err()
    );
    assert!(
        system
            .pci_dma_config(PciAddress::new(2, 0, 0, 0), &[])
            .is_err()
    );

    // Corrupt _ADR must propagate instead of silently falling back to parent.
    let bad_child = add_device(system.interpreter.as_ref().unwrap(), "\\_SB.PCI0.BAD3");
    set_obj(
        system.interpreter.as_ref().unwrap(),
        &bad_child,
        "_ADR",
        Object::String(String::from("bad")),
    );
    assert!(
        system
            .pci_dma_config(PciAddress::new(0, 0, 3, 0), &[])
            .is_err()
    );

    // Recorded PCI namespace discovery failure must not be swallowed.
    system.pci = None;
    system.pci_error = Some(String::from("corrupt _SEG"));
    assert!(
        system
            .pci_dma_config(PciAddress::new(0, 0, 0, 0), &[])
            .is_err()
    );
}
