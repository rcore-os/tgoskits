use pcie::{
    Controller, PciAddress, PciMem32, PcieController, enumerate_by_controller_skipping,
    enumerate_observing_functions,
};
use rdif_pcie::DriverGeneric;

/// Configuration-space model with two root ports and one endpoint per port.
/// Downstream reads follow the bus numbers programmed into the bridges.
#[derive(Default)]
struct TwoRootPorts {
    buses: [u32; 2],
    bar_writes: Arc<[AtomicUsize; 2]>,
}

impl DriverGeneric for TwoRootPorts {
    fn name(&self) -> &str {
        "two-root-port configuration model"
    }
}

impl Controller for TwoRootPorts {
    fn read(&mut self, address: PciAddress, offset: u16) -> u32 {
        if address.function() != 0 {
            return u32::MAX;
        }
        if address.bus() == 0 && (1..=2).contains(&address.device()) {
            return match offset {
                0 => 0x0001_1234,
                8 => 0x0604_0000,
                0x0c => 1 << 16,
                0x18 => self.buses[usize::from(address.device() - 1)],
                _ => 0,
            };
        }
        if address.bus() != 0
            && address.device() == 0
            && let Some(port) = self
                .buses
                .iter()
                .position(|buses| ((buses >> 8) & 0xff) == u32::from(address.bus()))
        {
            return match offset {
                0 => ((0x1000 + port as u32) << 16) | 0x1234,
                8 => 0x0200_0000,
                _ => 0,
            };
        }
        u32::MAX
    }

    fn write(&mut self, address: PciAddress, offset: u16, value: u32) {
        if address.bus() == 0
            && (1..=2).contains(&address.device())
            && address.function() == 0
            && offset == 0x18
        {
            self.buses[usize::from(address.device() - 1)] = value;
        }
        if address.bus() != 0
            && address.device() == 0
            && address.function() == 0
            && (0x10..=0x24).contains(&offset)
            && let Some(port) = self
                .buses
                .iter()
                .position(|buses| ((buses >> 8) & 0xff) == u32::from(address.bus()))
        {
            self.bar_writes[port].fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[test]
fn enumeration_reaches_each_root_ports_own_endpoint() {
    let model = TwoRootPorts::default();
    let writes = Arc::clone(&model.bar_writes);
    let mut controller = PcieController::new(model);
    let mut functions = Vec::new();
    let endpoints: Vec<_> = enumerate_observing_functions(
        &mut controller,
        None,
        |_| false,
        |function| functions.push(function),
    )
    .map(|entry| (entry.endpoint.address().bus(), entry.endpoint.device_id()))
    .collect();
    assert_eq!(
        functions
            .iter()
            .filter(|function| !function.endpoint)
            .count(),
        2
    );
    assert_eq!(endpoints, [(1, 0x1000), (2, 0x1001)]);

    controller.set_mem32(
        PciMem32 {
            address: 0x8000_0000,
            size: 0x1_0000,
        },
        false,
    );
    let remaining: alloc::vec::Vec<_> =
        enumerate_by_controller_skipping(&mut controller, None, |address| address.bus() == 1)
            .map(|entry| entry.endpoint.device_id())
            .collect();
    assert_eq!(remaining, [0x1001]);
    assert_eq!(
        writes[0].load(Ordering::Relaxed),
        0,
        "claimed BARs must not be sized again"
    );
    assert!(writes[1].load(Ordering::Relaxed) > 0);
}
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use fdt_edit::NodeId;

use super::{PcieEnumterator, ProbePci};
use crate::{
    Descriptor, DeviceOwner, FdtNodeIdentity,
    probe::OnProbeError,
    register::{DriverRegister, ProbeKind, ProbeLevel, ProbePriority},
};

/// The fixture owns both endpoints, so it is the root of each probed endpoint.
fn enumerator_for(descriptor: Descriptor) -> (DeviceOwner, PcieEnumterator) {
    let owner = DeviceOwner::new(descriptor, PcieController::new(TwoRootPorts::default()));
    let ctrl = owner.weak::<PcieController>().unwrap();
    let enumerator = PcieEnumterator {
        ctrl,
        probed: BTreeMap::new(),
        direct: None,
    };
    (owner, enumerator)
}

// This hierarchy always exposes a host bridge and an NVMe controller. An
// optional third function has no matching driver, including when it is a
// bridge with no downstream devices or an unsupported header type.
struct FlatRoot {
    extra_header: Option<u8>,
    buses: u32,
}

impl DriverGeneric for FlatRoot {
    fn name(&self) -> &str {
        "fixed PCI test bus"
    }
}

impl Controller for FlatRoot {
    fn read(&mut self, address: PciAddress, offset: u16) -> u32 {
        if address.bus() != 0 || address.function() != 0 {
            return u32::MAX;
        }
        let (class, header) = match (address.device(), self.extra_header) {
            (0, _) => (0x0600_0000, 0),
            (1, _) => (0x0108_0200, 0),
            (31, Some(header)) => (0x0200_0000, header),
            _ => return u32::MAX,
        };
        match offset {
            0 => 0x1000_1234,
            8 => class,
            12 => u32::from(header) << 16,
            0x18 if header == 1 => self.buses,
            _ => 0,
        }
    }

    fn write(&mut self, address: PciAddress, offset: u16, value: u32) {
        assert_eq!(address, PciAddress::new(0, 0, 31, 0));
        assert_eq!(offset, 0x18);
        self.buses = value;
    }
}

#[test]
fn only_a_bound_direct_endpoint_survives_the_full_function_walk() {
    let disk = DriverRegister {
        name: "disk",
        level: ProbeLevel::PostKernel,
        priority: ProbePriority::DEFAULT,
        probe_kinds: &[ProbeKind::Pci {
            on_probe: |probe| {
                if probe.info().address.device() != 1 {
                    return Err(OnProbeError::NotMatch);
                }
                Ok(())
            },
        }],
    };
    for extra_header in [None, Some(0), Some(1), Some(2), Some(0x7f)] {
        let owner = DeviceOwner::new(
            Descriptor::new(),
            PcieController::new(FlatRoot {
                extra_header,
                buses: 0,
            }),
        );
        let mut enumerator = PcieEnumterator {
            ctrl: owner.weak().unwrap(),
            probed: BTreeMap::new(),
            direct: None,
        };
        enumerator.probe(&[], true).unwrap();
        assert!(enumerator.direct.is_none(), "unbound disk");
        enumerator
            .probe(core::slice::from_ref(&disk), true)
            .unwrap();
        let address = PciAddress::new(0, 0, 1, 0);
        assert_eq!(
            enumerator.direct.map(|binding| binding.endpoint.address),
            extra_header.is_none().then_some(address),
        );
    }
}

const FDT_ROOT_PATH: &str = "/soc/pci@8000000";
const FDT_ROOT_NODE_ID: NodeId = 7;

static FDT_ROOT_DEVICE: AtomicU64 = AtomicU64::new(0);
static FDT_ROOT_PROBES: AtomicUsize = AtomicUsize::new(0);

fn probe_fdt_root(probe: ProbePci<'_>) -> Result<(), OnProbeError> {
    let root = probe.root();
    assert_eq!(
        u64::from(root.device_id()),
        FDT_ROOT_DEVICE.load(Ordering::Relaxed),
        "an endpoint must report the controller that enumerated it"
    );
    let node = root
        .fdt_node()
        .expect("an FDT root must report the node identity it was registered with");
    assert_eq!(node.node_id(), FDT_ROOT_NODE_ID);
    assert_eq!(node.path(), FDT_ROOT_PATH);
    // The route is the only shape that carries the enumerating controller and the
    // distance the enumeration walked, and it repeats that same root identity.
    let route = probe.route();
    assert_eq!(
        route.root().fdt_node().map(|node| node.node_id()),
        Some(FDT_ROOT_NODE_ID)
    );
    assert_eq!(
        route.bridge_depth(),
        1,
        "the fixture keeps each endpoint behind one root port"
    );
    let port = probe.info().address.bus();
    assert_eq!(
        route.bridges(),
        &[PciAddress::new(0, 0, port, 0)],
        "the route must name the root port without the endpoint itself"
    );
    FDT_ROOT_PROBES.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

static FDT_ROOT_REGISTERS: [DriverRegister; 1] = [DriverRegister {
    name: "probe-fdt-root",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci {
        on_probe: probe_fdt_root,
    }],
}];

#[test]
fn probe_reports_the_enumerating_root_identity() {
    let mut descriptor = Descriptor::new();
    descriptor.name = "test-pci-fdt-root";
    descriptor.fdt_node = Some(FdtNodeIdentity::new(FDT_ROOT_NODE_ID, FDT_ROOT_PATH.into()));
    FDT_ROOT_DEVICE.store(u64::from(descriptor.device_id()), Ordering::Relaxed);

    let (_owner, mut enumerator) = enumerator_for(descriptor);
    let mut guard = enumerator.ctrl.lock().unwrap();
    let endpoints: Vec<_> = enumerate_observing_functions(
        &mut guard,
        None,
        |_| false,
        |_| {},
    )
    .collect();
    assert_eq!(
        endpoints.len(),
        2,
        "the fixture exposes one endpoint per port"
    );

    // Probing each endpoint separately proves the reported root identity stays
    // the same controller identity across probe attempts.
    for endpoint in endpoints {
        enumerator
            .probe_one(endpoint, &FDT_ROOT_REGISTERS, true, false, None)
            .unwrap();
    }
    assert_eq!(FDT_ROOT_PROBES.load(Ordering::Relaxed), 2);
}

static NON_FDT_ROOT_DEVICE: AtomicU64 = AtomicU64::new(0);
static NON_FDT_ROOT_PROBES: AtomicUsize = AtomicUsize::new(0);

fn probe_non_fdt_root(probe: ProbePci<'_>) -> Result<(), OnProbeError> {
    let root = probe.root();
    assert_eq!(
        u64::from(root.device_id()),
        NON_FDT_ROOT_DEVICE.load(Ordering::Relaxed)
    );
    assert!(
        root.fdt_node().is_none(),
        "a root without an FDT node must not report a synthesized identity"
    );
    let route = probe.route();
    assert!(
        route.root().fdt_node().is_none(),
        "an ACPI root must not synthesize a node identity in the route either"
    );
    assert_eq!(route.bridge_depth(), 1);
    assert_eq!(
        route.bridges(),
        &[PciAddress::new(0, 0, probe.info().address.bus(), 0)]
    );
    NON_FDT_ROOT_PROBES.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

static NON_FDT_ROOT_REGISTERS: [DriverRegister; 1] = [DriverRegister {
    name: "probe-non-fdt-root",
    level: ProbeLevel::PostKernel,
    priority: ProbePriority::DEFAULT,
    probe_kinds: &[ProbeKind::Pci {
        on_probe: probe_non_fdt_root,
    }],
}];

#[test]
fn probe_reports_no_fdt_identity_for_non_fdt_root() {
    let descriptor = Descriptor::new();
    NON_FDT_ROOT_DEVICE.store(u64::from(descriptor.device_id()), Ordering::Relaxed);

    let (_owner, mut enumerator) = enumerator_for(descriptor);
    let mut guard = enumerator.ctrl.lock().unwrap();
    let endpoint = enumerate_observing_functions(
        &mut guard,
        None,
        |_| false,
        |_| {},
    )
    .next()
    .expect("the fixture exposes at least one endpoint");

    enumerator
        .probe_one(endpoint, &NON_FDT_ROOT_REGISTERS, true, false, None)
        .unwrap();
    assert_eq!(NON_FDT_ROOT_PROBES.load(Ordering::Relaxed), 1);
}

/// Bus 0 has an empty root port at 00:01.0 and a populated root port at 00:02.0.
/// The populated port leads to a downstream bridge (0) and a sibling endpoint (1);
/// the downstream bridge leads to one deeper endpoint.
#[derive(Default)]
struct NestedBridges {
    buses: [u32; 3],
}

impl DriverGeneric for NestedBridges {
    fn name(&self) -> &str {
        "nested-bridge configuration model"
    }
}

impl Controller for NestedBridges {
    fn read(&mut self, address: PciAddress, offset: u16) -> u32 {
        if address.function() != 0 {
            return u32::MAX;
        }
        let bus_index = match (address.bus(), address.device()) {
            (0, 1) => Some(0),
            (0, 2) => Some(1),
            (bus, 0) if bus != 0 && bus == ((self.buses[1] >> 8) & 0xff) as u8 => Some(2),
            _ => None,
        };
        if let Some(index) = bus_index {
            return match offset {
                0 => 0x0002_1234,
                8 => 0x0604_0000,
                0x0c => 1 << 16,
                0x18 => self.buses[index],
                _ => 0,
            };
        }
        let bus2 = ((self.buses[1] >> 8) & 0xff) as u8;
        let bus3 = ((self.buses[2] >> 8) & 0xff) as u8;
        if (bus2 != 0 && address.bus() == bus2 && address.device() == 1)
            || (bus3 != 0 && address.bus() == bus3 && address.device() == 0)
        {
            return match offset {
                0 => 0x2000_1234,
                8 => 0x0108_0200,
                _ => 0,
            };
        }
        u32::MAX
    }

    fn write(&mut self, address: PciAddress, offset: u16, value: u32) {
        if address.function() != 0 || offset != 0x18 {
            return;
        }
        match (address.bus(), address.device()) {
            (0, 1) => self.buses[0] = value,
            (0, 2) => self.buses[1] = value,
            (bus, 0) if bus != 0 && bus == ((self.buses[1] >> 8) & 0xff) as u8 => {
                self.buses[2] = value;
            }
            _ => {}
        }
    }
}

#[test]
fn bridge_path_tracks_multi_hop_and_skips_empty_sibling() {
    let owner = DeviceOwner::new(Descriptor::new(), PcieController::new(NestedBridges::default()));
    let mut enumerator = PcieEnumterator {
        ctrl: owner.weak().unwrap(),
        probed: BTreeMap::new(),
        direct: None,
    };
    let mut guard = enumerator.ctrl.lock().unwrap();
    let endpoints: Vec<_> = enumerate_observing_functions(
        &mut guard,
        None,
        |_| false,
        |_| {},
    )
    .collect();
    assert_eq!(endpoints.len(), 2);
    let deep = &endpoints[0];
    let sibling = &endpoints[1];
    assert_eq!(deep.endpoint.address(), PciAddress::new(0, 3, 0, 0));
    assert_eq!(
        deep.bridges,
        [PciAddress::new(0, 0, 2, 0), PciAddress::new(0, 2, 0, 0)]
    );
    assert_eq!(sibling.endpoint.address(), PciAddress::new(0, 2, 1, 0));
    assert_eq!(
        sibling.bridges,
        [PciAddress::new(0, 0, 2, 0)]
    );
    let mut bad = endpoints.into_iter().next().unwrap();
    bad.bridges.pop();
    assert!(
        enumerator
            .probe_one(bad, &[], true, false, None)
            .is_err(),
        "mismatched bridge depth and path length must be refused"
    );
}

struct NonZeroRoot {
    segment: u16,
    root_bus: u8,
    buses: u32,
}

impl DriverGeneric for NonZeroRoot {
    fn name(&self) -> &str {
        "non-zero segment and root-bus configuration model"
    }
}

impl Controller for NonZeroRoot {
    fn read(&mut self, address: PciAddress, offset: u16) -> u32 {
        if address.segment() != self.segment || address.function() != 0 {
            return u32::MAX;
        }
        if address.bus() == self.root_bus && address.device() == 1 {
            return match offset {
                0 => 0x0003_1234,
                8 => 0x0604_0000,
                0x0c => 1 << 16,
                0x18 => self.buses,
                _ => 0,
            };
        }
        let secondary = ((self.buses >> 8) & 0xff) as u8;
        if secondary != 0 && address.bus() == secondary && address.device() == 0 {
            return match offset {
                0 => 0x3000_1234,
                8 => 0x0108_0200,
                _ => 0,
            };
        }
        u32::MAX
    }

    fn write(&mut self, address: PciAddress, offset: u16, value: u32) {
        if address.segment() == self.segment
            && address.bus() == self.root_bus
            && address.device() == 1
            && address.function() == 0
            && offset == 0x18
        {
            self.buses = value;
        }
    }
}

#[test]
fn enumeration_preserves_segment_and_root_bus() {
    let mut controller = PcieController::new(NonZeroRoot {
        segment: 3,
        root_bus: 0x10,
        buses: 0,
    });
    controller.set_segment(3);
    controller.set_bus_range(0x10, 0x1f);
    let endpoints: Vec<_> = enumerate_observing_functions(&mut controller, None, |_| false, |_| {})
        .collect();
    assert_eq!(endpoints.len(), 1);
    assert_eq!(endpoints[0].endpoint.address(), PciAddress::new(3, 0x11, 0, 0));
    assert_eq!(endpoints[0].bridge_depth, 1);
    assert_eq!(endpoints[0].bridges, [PciAddress::new(3, 0x10, 1, 0)]);
}
