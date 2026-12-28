mod capacity;
pub(crate) use capacity::{CPU_CAPACITY_SCALE, CpuCapacities};
mod display;
mod earlycon;
pub(crate) use display::visit_framebuffers;
mod memory;
mod resource;
pub(crate) use earlycon::confirms_uart;
#[cfg(not(any(target_arch = "riscv32", target_arch = "riscv64")))]
pub(crate) use earlycon::stdout_registers as stdout_console;
#[cfg(efi)]
pub(crate) use memory::initramfs_from_fdt;
pub(crate) use memory::{
    append_fdt_ram, checked_memory_tree, console_overlaps_ram, console_shares_reserved_page,
    direct_boot_initramfs, no_map_regions, reserve_fdt_initramfs, reserve_static_memory,
};

use crate::mem::phys_to_virt;

pub(crate) static mut FDT_ADDR: usize = 0;

const MAX_FDT_SIZE: usize = 16 * 1024 * 1024;

/// Returns a virtual pointer to the retained flattened device tree, if one was
/// recorded by the platform.
pub fn fdt_addr() -> Option<*mut u8> {
    let fdt_addr = unsafe { FDT_ADDR };
    if fdt_addr == 0 {
        return None;
    }
    Some(phys_to_virt(fdt_addr))
}

/// Returns the physical address of the retained flattened device tree, if one
/// was recorded by the platform.
pub fn fdt_addr_phys() -> Option<usize> {
    let fdt_addr = unsafe { FDT_ADDR };
    if fdt_addr == 0 {
        return None;
    }
    Some(fdt_addr)
}

#[cfg(any(efi, target_arch = "loongarch64", test))]
pub(crate) fn set_fdt_addr_phys_if_valid(fdt_addr: usize) -> bool {
    if fdt_addr == 0 {
        return false;
    }

    let ptr = phys_to_virt(fdt_addr);
    // SAFETY: the candidate physical address is converted through the current
    // early mapping and is only borrowed for validation here.
    if unsafe { validated_fdt_slice(ptr) }.is_none() {
        return false;
    }

    unsafe {
        FDT_ADDR = fdt_addr;
    }
    true
}

pub(crate) fn fdt_base() -> Option<fdt_raw::Fdt<'static>> {
    let fdt = fdt_raw::Fdt::from_bytes(fdt_bytes()?).ok()?;
    let header = fdt.header();
    // The raw iterator assumes both block extents are in bounds. Full token
    // validation happens before the boot memory planner consumes reservations.
    [
        (header.off_dt_struct, header.size_dt_struct),
        (header.off_dt_strings, header.size_dt_strings),
    ]
    .into_iter()
    .all(|(offset, size)| {
        offset
            .checked_add(size)
            .is_some_and(|end| end <= header.totalsize)
    })
    .then_some(fdt)
}

pub(crate) fn fdt_bytes() -> Option<&'static [u8]> {
    let fdt_addr = fdt_addr()?;
    // SAFETY: the global FDT address points to firmware memory or the saved
    // early RAM copy, both of which stay valid for the boot lifetime.
    unsafe { validated_fdt_slice(fdt_addr) }
}

/// Returns the translated `reg` range of the first enabled node matching any
/// listed compatible string.
pub fn fdt_compatible_reg(compatibles: &[&str]) -> Option<core::ops::Range<usize>> {
    let fdt = fdt_base()?;
    resource::find_enabled_node(&fdt, |node, buses| {
        if !node.compatibles().any(|c| compatibles.contains(&c)) {
            return None;
        }
        let reg = node.reg()?.next()?;
        let size = usize::try_from(reg.size?).ok()?;
        let start =
            usize::try_from(resource::translate_resource(buses, reg.address, size)?).ok()?;
        Some(start..start.checked_add(size)?)
    })
}
/// Returns the translated `reg` range named `reg_name` on the first enabled
/// node matching any listed compatible string.
pub fn fdt_compatible_named_reg(
    compatibles: &[&str],
    reg_name: &str,
) -> Option<core::ops::Range<usize>> {
    let fdt = fdt_base()?;
    resource::find_enabled_node(&fdt, |node, buses| {
        if !node.compatibles().any(|c| compatibles.contains(&c)) {
            return None;
        }
        let index = node
            .find_property("reg-names")?
            .as_str_iter()
            .position(|name| name == reg_name)?;
        let reg = node.reg()?.nth(index)?;
        let size = usize::try_from(reg.size?).ok()?;
        let start =
            usize::try_from(resource::translate_resource(buses, reg.address, size)?).ok()?;
        Some(start..start.checked_add(size)?)
    })
}

/// Selects the firmware-provided FDT or falls back to an embedded blob.
///
/// Call after relocation: the embedded slice pointer has already been adjusted
/// to the runtime load address, so it is returned without a second translation.
#[cfg(any(test, target_arch = "riscv32", target_arch = "riscv64"))]
pub(crate) fn select_boot_fdt(fdt_addr: usize, embedded: &[u8]) -> usize {
    if fdt_addr != 0 {
        return fdt_addr;
    }
    if embedded.is_empty() {
        return 0;
    }
    embedded.as_ptr() as usize
}

pub(crate) fn boot_entropy() -> Option<[u8; 32]> {
    boot_entropy_from_fdt(fdt_base()?)
}

fn boot_entropy_from_fdt(fdt: fdt_raw::Fdt<'_>) -> Option<[u8; 32]> {
    let property = fdt.chosen()?.find_property("rng-seed")?;
    property.as_slice().try_into().ok()
}

pub fn set_cmdline() -> Option<()> {
    if crate::cmdline::has_handoff_cmdline() {
        return Some(());
    }
    let fdt = fdt_base()?;
    let chosen = fdt.chosen()?;
    let cmdline = chosen.bootargs()?;
    crate::cmdline::set_cmdline(cmdline);
    Some(())
}

pub(crate) fn save_fdt(destination: Option<core::ops::Range<usize>>) {
    let Some(destination) = destination else {
        return;
    };
    let src = fdt_addr().expect("preflight selected an FDT copy");
    // SAFETY: the source remains retained and the committed plan owns
    // the destination. Firmware may use a no-map source before handoff.
    let slice = unsafe { validated_fdt_slice(src) }.expect("FDT changed after preflight");
    assert_eq!(
        slice.len(),
        destination.len(),
        "FDT length changed after preflight"
    );
    // SAFETY: the writable destination belongs to the boot CPU. The
    // retained source and destination may overlap.
    unsafe {
        core::ptr::copy(
            slice.as_ptr(),
            phys_to_virt(destination.start),
            destination.len(),
        );
        FDT_ADDR = destination.start;
    }
}

/// # Safety
///
/// `ptr` must reference a readable FDT blob that remains valid for the returned
/// slice lifetime.
unsafe fn validated_fdt_slice<'a>(ptr: *mut u8) -> Option<&'a [u8]> {
    if ptr.is_null() {
        return None;
    }

    // SAFETY: callers pass a firmware-provided candidate that is already
    // reachable through the current early address mapping. `Header::from_ptr`
    // only reads the fixed-size header and validates its FDT magic.
    let header = unsafe { fdt_raw::Header::from_ptr(ptr).ok()? };
    let total_size = header.totalsize as usize;
    if !(core::mem::size_of::<fdt_raw::Header>()..=MAX_FDT_SIZE).contains(&total_size) {
        return None;
    }

    // SAFETY: the caller supplies readable storage and the header totalsize
    // was checked against the boot size limit before constructing the slice.
    let slice = unsafe { core::slice::from_raw_parts(ptr.cast_const(), total_size) };
    fdt_raw::Fdt::from_bytes(slice).ok()?;
    Some(slice)
}

fn cpu_nodes_from_fdt<'a>(fdt: fdt_raw::Fdt<'a>) -> impl Iterator<Item = fdt_raw::Node<'a>> + 'a {
    fdt.find_children_by_path("/cpus")
        .filter(|node| is_cpu_node_available(node))
}

fn cpu_id_list_from_fdt<'a>(fdt: fdt_raw::Fdt<'a>) -> impl Iterator<Item = usize> + 'a {
    cpu_nodes_from_fdt(fdt).filter_map(|node| {
        node.reg()
            .and_then(|mut regs| regs.next())
            .map(|reg| reg.address as usize)
    })
}

pub fn cpu_id_list() -> Option<impl Iterator<Item = usize>> {
    Some(cpu_id_list_from_fdt(fdt_base()?))
}

/// Returns the platform model name from the FDT root node.
///
/// The `model` property is preferred; if it is absent, the first `compatible`
/// string is returned.
pub fn platform_name() -> Option<&'static str> {
    platform_name_from_fdt(fdt_base()?)
}

fn platform_name_from_fdt<'a>(fdt: fdt_raw::Fdt<'a>) -> Option<&'a str> {
    let root = fdt.find_by_path("/")?;
    root.find_property_str("model")
        .or_else(|| root.compatibles().next())
}

fn is_cpu_node_available(node: &fdt_raw::Node<'_>) -> bool {
    node.name().starts_with("cpu@")
        && matches!(node.find_property_str("device_type"), None | Some("cpu"))
        && matches!(
            node.find_property_str("status"),
            None | Some("okay") | Some("ok")
        )
}

#[cfg(test)]
mod tests {
    extern crate std;

    use alloc::{format, vec::Vec};
    use std::sync::{Mutex, MutexGuard};

    use fdt_edit::{Fdt, Node, NodeId, Property};

    use super::*;

    fn fdt_addr_test_lock() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn set_fdt_addr_phys_rejects_zero() {
        assert!(!set_fdt_addr_phys_if_valid(0));
    }

    #[test]
    fn validated_fdt_slice_accepts_valid_tree() {
        let fdt = minimal_cpu_fdt();
        let fdt_data = fdt.encode();

        let slice = unsafe { validated_fdt_slice(fdt_data.as_ref().as_ptr().cast_mut()) }
            .expect("validate test fdt");

        assert_eq!(slice, fdt_data.as_ref());
    }

    #[test]
    fn validated_fdt_slice_rejects_bad_magic() {
        let fdt = minimal_cpu_fdt();
        let mut fdt_data = fdt.encode().as_ref().to_vec();
        fdt_data[0] ^= 0xff;

        assert!(unsafe { validated_fdt_slice(fdt_data.as_mut_ptr()) }.is_none());
    }

    #[test]
    fn validated_fdt_slice_rejects_oversized_total_size() {
        let fdt = minimal_cpu_fdt();
        let mut fdt_data = fdt.encode().as_ref().to_vec();
        let oversized = (MAX_FDT_SIZE as u32 + 1).to_be_bytes();
        fdt_data[4..8].copy_from_slice(&oversized);

        assert!(unsafe { validated_fdt_slice(fdt_data.as_mut_ptr()) }.is_none());
    }

    #[test]
    fn save_fdt_copies_validated_slice_length() {
        let _guard = fdt_addr_test_lock();
        let fdt = minimal_cpu_fdt();
        let mut fdt_data = fdt.encode().as_ref().to_vec();
        let fdt_size = fdt_data.len();
        fdt_data.extend_from_slice(&[0xcc; 16]);

        let sentinel = 0xa5;
        let mut saved_memory = Vec::new();
        saved_memory.resize(fdt_size + 64, sentinel);
        let saved_start = saved_memory.as_mut_ptr() as usize;

        assert!(set_fdt_addr_phys_if_valid(fdt_data.as_mut_ptr() as usize));
        save_fdt(Some(saved_start..saved_start + fdt_size));

        let saved_ptr = fdt_addr().expect("saved fdt address");
        let saved_slice = unsafe { core::slice::from_raw_parts(saved_ptr.cast_const(), fdt_size) };
        assert_eq!(saved_slice, &fdt_data[..fdt_size]);
        assert_eq!(unsafe { saved_ptr.add(fdt_size).read() }, sentinel);

        unsafe {
            FDT_ADDR = 0;
        }
    }

    #[test]
    fn cpu_id_list_skips_disabled_cpu_nodes() {
        let fdt = minimal_cpu_fdt();
        let fdt_data = fdt.encode();
        let raw = fdt_raw::Fdt::from_bytes(fdt_data.as_ref()).expect("parse test fdt");

        let cpu_ids: Vec<_> = cpu_id_list_from_fdt(raw).collect();

        assert_eq!(cpu_ids.as_slice(), &[1, 2, 3, 4]);
    }

    #[test]
    fn platform_name_prefers_root_model() {
        let mut fdt = minimal_cpu_fdt();
        let root = fdt.root_id();
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_str("model", "QEMU Arm Virtual Machine"));
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_strs("compatible", &["linux,dummy-virt"]));
        let fdt_data = fdt.encode();
        let raw = fdt_raw::Fdt::from_bytes(fdt_data.as_ref()).expect("parse test fdt");

        assert_eq!(
            platform_name_from_fdt(raw),
            Some("QEMU Arm Virtual Machine")
        );
    }

    #[test]
    fn platform_name_falls_back_to_root_compatible() {
        let mut fdt = minimal_cpu_fdt();
        let root = fdt.root_id();
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_strs("compatible", &["qemu,virt", "linux,dummy-virt"]));
        let fdt_data = fdt.encode();
        let raw = fdt_raw::Fdt::from_bytes(fdt_data.as_ref()).expect("parse test fdt");

        assert_eq!(platform_name_from_fdt(raw), Some("qemu,virt"));
    }

    #[test]
    fn compatible_reg_skips_disabled_nodes_and_translates() {
        let _guard = fdt_addr_test_lock();
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_u32s("#address-cells", &[1]));
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_u32s("#size-cells", &[1]));

        let bus = fdt.add_node(root, Node::new("testbus@0"));
        fdt.node_mut(bus)
            .unwrap()
            .set_property(prop_u32s("#address-cells", &[1]));
        fdt.node_mut(bus)
            .unwrap()
            .set_property(prop_u32s("#size-cells", &[1]));
        fdt.node_mut(bus)
            .unwrap()
            .set_property(prop_u32s("ranges", &[0x0, 0x2000, 0x1000]));

        let disabled = fdt.add_node(bus, Node::new("device@0"));
        fdt.node_mut(disabled)
            .unwrap()
            .set_property(prop_strs("compatible", &["test,device"]));
        fdt.node_mut(disabled)
            .unwrap()
            .set_property(prop_str("status", "disabled"));
        fdt.node_mut(disabled)
            .unwrap()
            .set_property(prop_u32s("reg", &[0x300, 0x10]));

        let enabled = fdt.add_node(bus, Node::new("device@100"));
        fdt.node_mut(enabled)
            .unwrap()
            .set_property(prop_strs("compatible", &["test,device"]));
        fdt.node_mut(enabled)
            .unwrap()
            .set_property(prop_u32s("reg", &[0x100, 0x10]));

        let fdt_data = fdt.encode();
        assert!(set_fdt_addr_phys_if_valid(
            fdt_data.as_ref().as_ptr() as usize
        ));

        assert_eq!(fdt_compatible_reg(&["test,device"]), Some(0x2100..0x2110));
        assert_eq!(fdt_compatible_reg(&["test,missing"]), None);

        unsafe {
            FDT_ADDR = 0;
        }
    }

    #[test]
    fn compatible_named_reg_selects_by_name_and_translates() {
        let _guard = fdt_addr_test_lock();
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_u32s("#address-cells", &[1]));
        fdt.node_mut(root)
            .unwrap()
            .set_property(prop_u32s("#size-cells", &[1]));

        let device = fdt.add_node(root, Node::new("interrupt-controller@1000"));
        fdt.node_mut(device)
            .unwrap()
            .set_property(prop_strs("compatible", &["test,device"]));
        fdt.node_mut(device)
            .unwrap()
            .set_property(prop_u32s("reg", &[0x1000, 0x200, 0x2000, 0x100]));
        fdt.node_mut(device)
            .unwrap()
            .set_property(prop_strs("reg-names", &["clic", "intmatrix"]));

        let fdt_data = fdt.encode();
        assert!(set_fdt_addr_phys_if_valid(
            fdt_data.as_ref().as_ptr() as usize
        ));

        assert_eq!(
            fdt_compatible_named_reg(&["test,device"], "clic"),
            Some(0x1000..0x1200)
        );
        assert_eq!(
            fdt_compatible_named_reg(&["test,device"], "intmatrix"),
            Some(0x2000..0x2100)
        );
        assert_eq!(fdt_compatible_named_reg(&["test,device"], "missing"), None);

        unsafe {
            FDT_ADDR = 0;
        }
    }

    #[test]
    fn boot_fdt_selection_returns_relocated_pointer_without_retranslation() {
        let embedded = [0u8; 16];
        let relocated = embedded.as_ptr() as usize;

        assert_eq!(select_boot_fdt(0x8800_0000, &embedded), 0x8800_0000);
        assert_eq!(select_boot_fdt(0, &embedded), relocated);
        assert_eq!(select_boot_fdt(0, &[]), 0);
        if crate::consts::VM_LOAD_ADDRESS != crate::consts::KERNEL_LOAD_ADDRESS {
            assert_ne!(
                relocated,
                relocated
                    .wrapping_sub(crate::consts::VM_LOAD_ADDRESS)
                    .wrapping_add(crate::consts::KERNEL_LOAD_ADDRESS)
            );
        }
    }

    #[test]
    fn boot_entropy_accepts_exactly_one_32_byte_rng_seed() {
        let expected = *b"0123456789abcdef0123456789abcdef";
        let mut fdt = minimal_cpu_fdt();
        let chosen = fdt.add_node(fdt.root_id(), Node::new("chosen"));
        fdt.node_mut(chosen)
            .unwrap()
            .set_property(Property::new("rng-seed", expected.to_vec()));
        let fdt_data = fdt.encode();
        let raw = fdt_raw::Fdt::from_bytes(fdt_data.as_ref()).expect("parse test fdt");

        assert_eq!(boot_entropy_from_fdt(raw), Some(expected));
    }

    #[test]
    fn boot_entropy_rejects_missing_or_malformed_rng_seed() {
        let fdt = minimal_cpu_fdt();
        let fdt_data = fdt.encode();
        let raw = fdt_raw::Fdt::from_bytes(fdt_data.as_ref()).expect("parse test fdt");
        assert_eq!(boot_entropy_from_fdt(raw), None);

        let mut fdt = minimal_cpu_fdt();
        let chosen = fdt.add_node(fdt.root_id(), Node::new("chosen"));
        fdt.node_mut(chosen)
            .unwrap()
            .set_property(Property::new("rng-seed", vec![0x5a; 31]));
        let fdt_data = fdt.encode();
        let raw = fdt_raw::Fdt::from_bytes(fdt_data.as_ref()).expect("parse test fdt");
        assert_eq!(boot_entropy_from_fdt(raw), None);
    }

    fn minimal_cpu_fdt() -> Fdt {
        let mut fdt = Fdt::new();
        let root = fdt.root_id();
        let cpus = fdt.add_node(root, Node::new("cpus"));
        fdt.node_mut(cpus)
            .unwrap()
            .set_property(prop_u32s("#address-cells", &[1]));
        fdt.node_mut(cpus)
            .unwrap()
            .set_property(prop_u32s("#size-cells", &[0]));

        add_cpu(&mut fdt, cpus, 0, Some("disabled"), true);
        add_cpu(&mut fdt, cpus, 1, None, true);
        add_cpu(&mut fdt, cpus, 2, Some("okay"), true);
        add_cpu(&mut fdt, cpus, 3, Some("ok"), true);
        add_cpu(&mut fdt, cpus, 4, None, true);
        add_cpu(&mut fdt, cpus, 5, None, false);
        fdt
    }

    fn add_cpu(fdt: &mut Fdt, parent: NodeId, hart_id: u32, status: Option<&str>, with_reg: bool) {
        let cpu = fdt.add_node(parent, Node::new(&format!("cpu@{hart_id}")));
        fdt.node_mut(cpu)
            .unwrap()
            .set_property(prop_str("device_type", "cpu"));
        fdt.node_mut(cpu)
            .unwrap()
            .set_property(prop_strs("compatible", &["riscv"]));
        if with_reg {
            fdt.node_mut(cpu)
                .unwrap()
                .set_property(prop_u32s("reg", &[hart_id]));
        }
        if let Some(status) = status {
            fdt.node_mut(cpu)
                .unwrap()
                .set_property(prop_str("status", status));
        }
    }

    fn prop_u32s(name: &str, values: &[u32]) -> Property {
        let mut data = Vec::new();
        for value in values {
            data.extend_from_slice(&value.to_be_bytes());
        }
        Property::new(name, data)
    }

    fn prop_str(name: &str, value: &str) -> Property {
        prop_strs(name, &[value])
    }

    fn prop_strs(name: &str, values: &[&str]) -> Property {
        let mut data = Vec::new();
        for value in values {
            data.extend_from_slice(value.as_bytes());
            data.push(0);
        }
        Property::new(name, data)
    }
}
