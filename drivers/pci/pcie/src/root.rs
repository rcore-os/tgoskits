use alloc::vec::Vec;
use core::hint::spin_loop;

use crate::{
    Endpoint, PciAddress, PciConfigSpace, PciHeaderBase, PciPciBridge, chip::PcieController,
};

const MAX_DEVICE: u8 = 31;
const MAX_FUNCTION: u8 = 7;

/// Enumerates endpoints on the requested bus range.
///
/// When `range` is `None`, buses `0..0x100` are scanned. Bridge secondary and
/// subordinate numbers may be reprogrammed and BARs may be allocated through
/// the controller allocator. The returned iterator mutably borrows `controller`
/// until it is dropped.
pub fn enumerate_by_controller<'a>(
    controller: &'a mut PcieController,
    range: Option<core::ops::Range<usize>>,
) -> impl Iterator<Item = Endpoint> + 'a {
    enumerate_by_controller_with_info(controller, range).map(|item| item.endpoint)
}

/// Enumerates endpoints and returns each endpoint's swizzled legacy INTx route.
///
/// Uses the same range, bridge reprogramming, BAR allocation, and borrow
/// semantics as [`enumerate_by_controller`].
pub fn enumerate_by_controller_with_info<'a>(
    controller: &'a mut PcieController,
    range: Option<core::ops::Range<usize>>,
) -> impl Iterator<Item = EnumeratedEndpoint> + 'a {
    enumerate_by_controller_skipping(controller, range, |_| false)
}

/// Enumerates endpoints while leaving claimed functions' BARs intact.
/// Bridge traversal and multifunction discovery still use all headers.
pub fn enumerate_by_controller_skipping<'a>(
    controller: &'a mut PcieController,
    range: Option<core::ops::Range<usize>>,
    skip_endpoint: impl FnMut(PciAddress) -> bool + 'a,
) -> impl Iterator<Item = EnumeratedEndpoint> + 'a {
    enumerate_observing_functions(controller, range, skip_endpoint, |_| {})
}

/// Identity of a present PCI function, before any driver match or BAR allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciFunction {
    /// Segment and bus/device/function address.
    pub address: PciAddress,
    /// Vendor and device IDs from the common header.
    pub id: (u16, u16),
    /// Base class, subclass and programming interface.
    pub class: [u8; 3],
    /// Whether this function has a type-zero (endpoint) header.
    pub endpoint: bool,
}

/// Like [`enumerate_by_controller_skipping`], but reports every present header,
/// including bridges, unsupported header types and already claimed functions.
/// The inventory is complete only after exhausting the iterator.
pub fn enumerate_observing_functions<'a>(
    controller: &'a mut PcieController,
    range: Option<core::ops::Range<usize>>,
    skip_endpoint: impl FnMut(PciAddress) -> bool + 'a,
    observe: impl FnMut(PciFunction) + 'a,
) -> impl Iterator<Item = EnumeratedEndpoint> + 'a {
    let (bus_start, bus_max) = match range {
        Some(range) => {
            assert!(!range.is_empty(), "PCI bus enumeration range is empty");
            (
                u8::try_from(range.start).expect("PCI bus start exceeds u8"),
                u8::try_from(range.end - 1).expect("PCI bus end exceeds u8"),
            )
        }
        None => controller.bus_range(),
    };
    let segment = controller.segment();

    PciIterator {
        root: controller,
        skip_endpoint,
        observe,
        segment,
        bus_max,
        next_bus: usize::from(bus_start) + 1,
        function: 0,
        is_mulitple_function: false,
        is_finish: false,
        stack: alloc::vec![Bridge::root(bus_start)],
    }
}

/// One enumerated endpoint, with its optional root-bus legacy INTx route and the
/// bridge path the walk took to reach it.
#[derive(Debug)]
pub struct EnumeratedEndpoint {
    /// Decoded endpoint configuration space and BAR resources.
    pub endpoint: Endpoint,
    /// Legacy INTx route at the root bus, or `None` when no valid pin exists.
    pub intx_route: Option<PciIntxRoute>,
    /// Number of PCI-to-PCI bridges between the root bus and this endpoint.
    ///
    /// Zero reports a function on the root bus itself, which is the only depth
    /// whose bus address space is the one the root bus defines.
    pub bridge_depth: u8,
    /// Traversed PCI-to-PCI bridge addresses from the root side to the
    /// endpoint's immediate parent bridge, excluding the endpoint itself.
    pub bridges: Vec<PciAddress>,
}

/// Legacy INTx interrupt route after PCI bridge pin swizzling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PciIntxRoute {
    /// Device number of the top-level function on the root bus.
    pub root_device: u8,
    /// Function number of the top-level function on the root bus.
    pub root_function: u8,
    /// Swizzled interrupt pin in `1..=4` (`INTA` through `INTD`).
    pub root_pin: u8,
}

struct PciIterator<'a, F, O> {
    root: &'a mut PcieController,
    skip_endpoint: F,
    observe: O,
    segment: u16,
    stack: Vec<Bridge>,
    bus_max: u8,
    next_bus: usize,
    function: u8,
    is_mulitple_function: bool,
    is_finish: bool,
}

impl<F: FnMut(PciAddress) -> bool, O: FnMut(PciFunction)> Iterator for PciIterator<'_, F, O> {
    type Item = EnumeratedEndpoint;

    fn next(&mut self) -> Option<Self::Item> {
        while !self.is_finish {
            if let Some(value) = self.get_current_valid() {
                match value {
                    PciConfigSpace::PciPciBridge(pci_pci_bridge) => {
                        self.next(Some(pci_pci_bridge));
                    }
                    PciConfigSpace::Endpoint(ep) => {
                        let intx_route = self.intx_route_for_endpoint(&ep);
                        let bridges = self
                            .stack
                            .iter()
                            .skip(1)
                            .map(|bridge| bridge.bridge.address())
                            .collect();
                        let item = EnumeratedEndpoint {
                            endpoint: ep,
                            intx_route,
                            // The stack starts with the root bridge, so every
                            // further entry is an intermediate bridge.
                            bridge_depth: (self.stack.len() - 1) as u8,
                            bridges,
                        };
                        self.next(None);
                        return Some(item);
                    }
                    PciConfigSpace::CardBusBridge(_) | PciConfigSpace::Unknown(_) => {
                        // Not handled for iteration; skip
                        self.next(None);
                    }
                }
            } else {
                self.next(None);
            }
        }
        None
    }
}

impl<F: FnMut(PciAddress) -> bool, O: FnMut(PciFunction)> PciIterator<'_, F, O> {
    fn get_current_valid(&mut self) -> Option<PciConfigSpace> {
        let address = self.address();
        let header_base = PciHeaderBase::new(self.root, address)?;
        // Only function zero describes the slot. A later function must not
        // hide its remaining siblings by advertising a single-function header.
        if self.function == 0 {
            self.is_mulitple_function = header_base.has_multiple_functions();
        }

        let kind = header_base.header_type();
        let class = header_base.revision_and_class();
        (self.observe)(PciFunction {
            address,
            id: (header_base.vendor_id(), header_base.device_id()),
            class: [class.base_class, class.sub_class, class.interface],
            endpoint: matches!(kind, pci_types::HeaderType::Endpoint),
        });
        match kind {
            pci_types::HeaderType::Endpoint => {
                if (self.skip_endpoint)(address) {
                    return None;
                }
                let bl = self.root.bar_allocator.as_mut();
                let ep = Endpoint::new(header_base, bl);
                Some(PciConfigSpace::Endpoint(ep))
            }
            pci_types::HeaderType::PciPciBridge => {
                let mut bridge = PciPciBridge::new(header_base);
                let primary_bus = address.bus();
                if self.next_bus > usize::from(self.bus_max) {
                    return None;
                }
                let secondary_bus = self.next_bus as u8;
                self.next_bus += 1;
                let subordinate_bus = secondary_bus;
                bridge.update_bus_number(|mut bus| {
                    bus.primary = primary_bus;
                    bus.secondary = secondary_bus;
                    bus.subordinate = subordinate_bus;
                    bus
                });

                Some(PciConfigSpace::PciPciBridge(bridge))
            }
            // Other headers have no supported resource allocator. They remain
            // visible to the discovery owner, but never become endpoints.
            _ => None,
        }
    }

    fn address(&self) -> PciAddress {
        let parent = self.stack.last().unwrap();
        let bus = parent.bridge.secondary_bus_number();
        let device = parent.device;

        PciAddress::new(self.segment, bus, device, self.function)
    }

    fn intx_route_for_endpoint(&self, endpoint: &Endpoint) -> Option<PciIntxRoute> {
        root_intx_route(
            endpoint.address(),
            endpoint.interrupt_pin(),
            self.stack.iter().skip(1).map(|bridge| BridgeAddress {
                device: bridge.parent_device,
                function: bridge.parent_function,
            }),
        )
    }

    /// 若进位返回true
    fn is_next_function_max(&mut self) -> bool {
        if self.is_mulitple_function {
            if self.function == MAX_FUNCTION {
                self.function = 0;
                true
            } else {
                self.function += 1;
                false
            }
        } else {
            self.function = 0;
            true
        }
    }

    /// 若进位返回true
    fn next_device_not_ok(&mut self) -> bool {
        if let Some(parent) = self.stack.last_mut() {
            if parent.device == MAX_DEVICE {
                if let Some(parent) = self.stack.pop() {
                    self.is_finish = parent.bridge.subordinate_bus_number() == self.bus_max;

                    // parent.header.sync_bus_number(&self.root);
                    self.function = 0;
                    return true;
                } else {
                    self.is_finish = true;
                }
            } else {
                parent.device += 1;
            }
        } else {
            self.is_finish = true;
        }

        false
    }

    fn next(&mut self, current_bridge: Option<PciPciBridge>) {
        if let Some(bridge) = current_bridge {
            for parent in &mut self.stack {
                // parent.header.subordinate_bus += 1;

                parent.bridge.update_bus_number(|mut bus| {
                    bus.subordinate += 1;
                    bus
                });
            }

            let address = bridge.address();
            self.stack.push(Bridge {
                bridge,
                device: 0,
                parent_device: address.device(),
                parent_function: address.function(),
            });

            self.function = 0;
            return;
        }

        if self.is_next_function_max() {
            while self.next_device_not_ok() {
                spin_loop();
            }
        }
    }
}

struct Bridge {
    bridge: PciPciBridge,
    device: u8,
    parent_device: u8,
    parent_function: u8,
}

impl Bridge {
    fn root(bus_start: u8) -> Self {
        Self {
            bridge: PciPciBridge::root(bus_start),
            device: 0,
            parent_device: 0,
            parent_function: 0,
        }
    }
}

const fn swizzle_interrupt_pin(interrupt_pin: u8, device: u8) -> Option<u8> {
    if interrupt_pin == 0 || interrupt_pin > 4 {
        return None;
    }
    Some(((interrupt_pin - 1 + (device & 0x3)) % 4) + 1)
}

#[derive(Clone, Copy)]
struct BridgeAddress {
    device: u8,
    function: u8,
}

fn root_intx_route(
    endpoint: PciAddress,
    interrupt_pin: u8,
    bridges_from_root: impl DoubleEndedIterator<Item = BridgeAddress>,
) -> Option<PciIntxRoute> {
    let mut pin = interrupt_pin;
    if !(1..=4).contains(&pin) {
        return None;
    }

    let mut device = endpoint.device();
    let mut function = endpoint.function();
    for bridge in bridges_from_root.rev() {
        pin = swizzle_interrupt_pin(pin, device)?;
        device = bridge.device;
        function = bridge.function;
    }

    Some(PciIntxRoute {
        root_device: device,
        root_function: function,
        root_pin: pin,
    })
}

#[cfg(test)]
mod tests {
    use super::{BridgeAddress, PciIntxRoute, root_intx_route, swizzle_interrupt_pin};
    use crate::PciAddress;

    #[test]
    fn intx_swizzle_uses_linux_slot_rotation() {
        assert_eq!(swizzle_interrupt_pin(1, 0), Some(1));
        assert_eq!(swizzle_interrupt_pin(1, 1), Some(2));
        assert_eq!(swizzle_interrupt_pin(1, 2), Some(3));
        assert_eq!(swizzle_interrupt_pin(1, 3), Some(4));
        assert_eq!(swizzle_interrupt_pin(4, 1), Some(1));
    }

    #[test]
    fn intx_swizzle_rejects_absent_or_invalid_pins() {
        assert_eq!(swizzle_interrupt_pin(0, 1), None);
        assert_eq!(swizzle_interrupt_pin(5, 1), None);
    }

    #[test]
    fn root_endpoint_uses_its_own_device_function_and_pin() {
        let route = root_intx_route(PciAddress::new(0, 0, 5, 2), 3, [].into_iter());

        assert_eq!(
            route,
            Some(PciIntxRoute {
                root_device: 5,
                root_function: 2,
                root_pin: 3,
            })
        );
    }

    #[test]
    fn bridge_endpoint_uses_parent_bridge_slot_and_swizzled_pin() {
        let route = root_intx_route(
            PciAddress::new(0, 1, 3, 0),
            1,
            [BridgeAddress {
                device: 2,
                function: 0,
            }]
            .into_iter(),
        );

        assert_eq!(
            route,
            Some(PciIntxRoute {
                root_device: 2,
                root_function: 0,
                root_pin: 4,
            })
        );
    }

    #[test]
    fn nested_bridge_endpoint_swizzles_at_each_level() {
        let route = root_intx_route(
            PciAddress::new(0, 2, 1, 0),
            2,
            [
                BridgeAddress {
                    device: 4,
                    function: 1,
                },
                BridgeAddress {
                    device: 3,
                    function: 0,
                },
            ]
            .into_iter(),
        );

        assert_eq!(
            route,
            Some(PciIntxRoute {
                root_device: 4,
                root_function: 1,
                root_pin: 2,
            })
        );
    }
}
