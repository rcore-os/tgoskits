#![cfg(feature = "serial")]

mod common;

use core::ptr::NonNull;

use fdt_edit::{Fdt, Node, Property};
use rdrive::{Platform, register::DriverRegister};

const TEST_UART_PADDR: usize = 0x1000;
const TEST_UART_MMIO_SIZE: usize = 0x100;
const TEST_UART_OFFSET: u32 = 0x20;
const UART_LCR_INDEX: usize = 0x0c / 4;
const UART_DLF_INDEX: usize = 0xc0 / 4;

unsafe extern "Rust" {
    #[link_name = "__DRIVER_NS16550_SERIAL"]
    static NS16550_DRIVER: DriverRegister;
}

#[test]
fn rk3588_dw_apb_probe_reports_the_firmware_baud_hint() {
    let regs = Box::leak(Box::new([0u32; TEST_UART_MMIO_SIZE / 4]));
    regs[0] = 13;
    regs[UART_LCR_INDEX] = 0x03;
    regs[UART_DLF_INDEX] = 0;
    common::register_mmio_mapping(
        TEST_UART_PADDR,
        TEST_UART_MMIO_SIZE,
        regs.as_mut_ptr() as usize,
    );
    let before = *regs;

    let fdt_data = Box::leak(Box::new(rk3588_uart_fdt().encode()));
    let fdt_addr = NonNull::new(fdt_data.as_ref().as_ptr() as *mut u8).unwrap();
    rdrive::init(Platform::Fdt { addr: fdt_addr }).unwrap();
    rdrive::register_add(unsafe { NS16550_DRIVER.clone() });
    rdrive::probe_all(false).unwrap();

    let devices = ax_driver::serial::take_serial_devices();
    assert_eq!(devices.len(), 1);
    assert_eq!(*regs, before);
    assert_eq!(devices[0].info.initial_baudrate, 1_500_000);
    assert_eq!(
        devices[0].info.address,
        rdif_serial::SerialAddress::Mmio(TEST_UART_PADDR)
    );
}

fn rk3588_uart_fdt() -> Fdt {
    let mut fdt = Fdt::new();
    let root = fdt.root_id();
    fdt.node_mut(root)
        .unwrap()
        .set_property(prop_u32s("#address-cells", &[1]));
    fdt.node_mut(root)
        .unwrap()
        .set_property(prop_u32s("#size-cells", &[1]));

    let uart = fdt.add_node(root, Node::new("serial@1000"));
    fdt.node_mut(uart).unwrap().set_property(prop_strs(
        "compatible",
        &["rockchip,rk3588-uart", "snps,dw-apb-uart"],
    ));
    fdt.node_mut(uart)
        .unwrap()
        .set_property(prop_u32s("current-speed", &[1_500_000]));
    fdt.node_mut(uart).unwrap().set_property(prop_u32s(
        "reg",
        &[
            TEST_UART_PADDR as u32 - TEST_UART_OFFSET,
            TEST_UART_MMIO_SIZE as u32 + TEST_UART_OFFSET,
        ],
    ));

    fdt.node_mut(uart)
        .unwrap()
        .set_property(prop_u32s("reg-offset", &[TEST_UART_OFFSET]));
    fdt.node_mut(uart)
        .unwrap()
        .set_property(prop_u32s("reg-shift", &[2]));
    fdt.node_mut(uart)
        .unwrap()
        .set_property(prop_u32s("reg-io-width", &[4]));

    for (index, (shift, width)) in [(0, 4), (2, 1), (2, 3)].into_iter().enumerate() {
        // Use the same available test window so mapping cannot hide a
        // missing layout check.
        let name = format!("serial-{index}@{TEST_UART_PADDR:x}");
        let node = fdt.add_node(root, Node::new(&name));
        let node = fdt.node_mut(node).unwrap();
        node.set_property(prop_strs("compatible", &["snps,dw-apb-uart"]));
        node.set_property(prop_u32s(
            "reg",
            &[TEST_UART_PADDR as u32, TEST_UART_MMIO_SIZE as u32],
        ));
        node.set_property(prop_u32s("reg-shift", &[shift]));
        node.set_property(prop_u32s("reg-io-width", &[width]));
    }
    fdt
}

fn prop_u32s(name: &str, values: &[u32]) -> Property {
    let mut data = Vec::new();
    for value in values {
        data.extend_from_slice(&value.to_be_bytes());
    }
    Property::new(name, data)
}

fn prop_strs(name: &str, values: &[&str]) -> Property {
    let mut data = Vec::new();
    for value in values {
        data.extend_from_slice(value.as_bytes());
        data.push(0);
    }
    Property::new(name, data)
}
