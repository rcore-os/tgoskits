//! QEMU virt, one hart, seven VS files. Bare translation is restricted to
//! these trusted instructions, which neither load nor store guest memory.

use core::arch::{asm, global_asm};

use ax_cpu::virtualization::{GuestBinding, PerCpu, Vcpu, enter_guest};
use axdevice_base::{
    AccessWidth, BusKind, Device, DeviceAccess, DeviceId, DeviceVcpuId, NoopDeviceContext,
};
use riscv_vaplic::{AplicDevice, GuestFiles};

global_asm!(
    ".section .text",
    ".balign 4",
    ".global cpu_test_imsic",
    "cpu_test_imsic:",
    // Program EIDELIVERY and enable identity 12 in EIE0.
    "li t0, 0x70",
    "csrw 0x150, t0",
    "csrwi 0x151, 1",
    "li t0, 0xc0",
    "csrw 0x150, t0",
    "li t0, 1 << 12",
    "csrw 0x151, t0",
    "ecall",
    "csrr a4, 0x150",
    "csrr a0, sip",
    "csrr a1, 0x15c",
    // Trap through the VS vector. CSR writes that change SIE or SEIE
    // trigger interrupt evaluation before the following instruction.
    "lla t0, 2f",
    "csrw stvec, t0",
    "li t0, 1 << 9",
    "csrw sie, t0",
    "csrsi sstatus, 2",
    "csrci sstatus, 2",
    "csrw sie, zero",
    "csrr a3, 0x15c",
    // Leave enabled and pending state behind for the host to retire.
    "li t0, 0x86",
    "csrw 0x150, t0",
    "li t0, -1",
    "csrw 0x151, t0",
    "ecall",
    ".balign 4",
    "2:",
    "csrr a5, scause",
    "csrrw a2, 0x15c, zero",
    "csrw sie, zero",
    "sret",
    ".global cpu_test_imsic_reuse",
    "cpu_test_imsic_reuse:",
    "li t0, 0x70",
    "csrw 0x150, t0",
    "csrr a0, 0x151",
    "li t0, 0xc0",
    "csrw 0x150, t0",
    "csrr a1, 0x151",
    "li t0, 0x86",
    "csrw 0x150, t0",
    "csrr a2, 0x151",
    "ecall",
);

unsafe extern "C" {
    fn cpu_test_imsic();
    fn cpu_test_imsic_reuse();
}

fn run(state: &mut Vcpu, expected_mask: usize) {
    // SAFETY: check owns the pinned HS hart and the selected file. Each
    // entry runs one of the two bounded instruction sequences above.
    unsafe {
        let binding = GuestBinding::load(state).unwrap();
        let notifications: usize;
        asm!("csrr {}, hgeie", out(reg) notifications, options(nostack));
        assert_eq!(notifications, expected_mask);
        enter_guest(state);
        binding.unload(state);
    }
    assert_eq!(state.trap_csrs.scause, 10);
    state.guest_regs.sepc += 4;
}

pub(super) fn check(cpu: &PerCpu) {
    // SAFETY: the SSTC batch runs alone on QEMU's single H hart with
    // interrupts off. No device or other VM owns any of its VS files.
    let mask = unsafe { cpu.guest_file_mask().unwrap() };
    assert_eq!(mask, 0xfe);
    // SAFETY: the hart is still exclusively owned before file allocation.
    unsafe {
        assert_eq!(cpu.probe_guest_file(1), 4);
        assert_eq!(cpu.probe_guest_file(8), 0);
    }
    let files = GuestFiles::new(0, 0x2800_0000, 0x2800_8000, 3, mask as u64, 255).unwrap();
    let leases = [files.acquire(63).unwrap(), files.acquire(63).unwrap()];
    let mut states = [Vcpu::default(), Vcpu::default()];
    let saved: usize;
    let selector: usize;
    // SAFETY: HS owns the idle notification and VS selector banks.
    unsafe {
        asm!("csrr {}, hgeie", out(reg) saved, options(nostack));
        assert_eq!(saved, 0);
        // This test polls notifications synchronously with all IRQs masked.
        assert!(!cpu.set_guest_notification(2, true).unwrap());
        asm!("csrr {}, 0x250", out(reg) selector, options(nostack));
    }
    for (index, state) in states.iter_mut().enumerate() {
        state.initialize_supervisor();
        state.guest_regs.hstatus |= (leases[index].index_on(0).unwrap() as usize) << 12;
        state.guest_regs.sepc = ax_plat::mem::virt_to_phys(ax_cpu::VirtAddr::from_usize(
            cpu_test_imsic as *const () as usize,
        ))
        .as_usize();
        run(state, 1 << 2);
        assert_eq!(state.vs_csrs.vsiselect, 0xc0);
    }

    // Source 5 targets EIID 12 on guest hart 0, bound to physical file 2.
    let page = ax_mm::iomap((leases[1].page() as usize).into(), 4096).unwrap();
    {
        const BASE: u64 = 0xd00_0000;
        let device = AplicDevice::new(BASE, 32, 1, 63, |msi| {
            assert_eq!(msi.hart, 0);
            assert!(leases[1].accepts(msi.identity));
            // SAFETY: the sole target is the pre-mapped file 2. This
            // aligned SETEIPNUM_LE store completes before the next entry.
            unsafe {
                (page.as_usize() as *mut u32).write_volatile(msi.identity.get());
                asm!("fence iorw, iorw", options(nostack));
            }
        })
        .unwrap();
        let mut context = NoopDeviceContext::new(DeviceId::new(1));
        let access = |offset, width| {
            DeviceAccess::new(DeviceVcpuId::new(0), BusKind::Mmio, BASE + offset, width)
        };
        assert!(
            device
                .write(&access(0, AccessWidth::Byte), 0x104, &mut context)
                .is_err()
        );
        assert!(
            device
                .read(&access(0x4000, AccessWidth::Dword), &mut context)
                .is_err()
        );
        for (offset, value) in [(5 * 4, 6), (0x3000 + 5 * 4, 12), (0x1edc, 5), (0, 0x104)] {
            device
                .write(&access(offset, AccessWidth::Dword), value, &mut context)
                .unwrap();
        }
        assert!(device.set_input(5, true));
        assert_eq!(
            device
                .read(&access(0x1c00, AccessWidth::Dword), &mut context)
                .unwrap(),
            0
        );
    }

    // SAFETY: the test owns both files and serves as the synchronous
    // handler. A late arm must observe pending without consuming the MSI.
    unsafe {
        assert!(!cpu.set_guest_notification(1, true).unwrap());
        assert_eq!(cpu.take_guest_notifications().unwrap(), 1 << 2);
        assert_eq!(cpu.take_guest_notifications().unwrap(), 0);
        assert!(cpu.set_guest_notification(2, true).unwrap());
    }
    for (index, state) in states.iter_mut().enumerate() {
        let pending: usize;
        // SAFETY: the host has H and both files are still leased. The
        // first entry must leave the second file pending for its owner.
        unsafe { asm!("csrr {}, hgeip", out(reg) pending, options(nostack)) };
        assert_eq!(pending & 0x6, 1 << 2);
        run(state, 1 << 1);
        let regs = &state.guest_regs.gprs;
        assert_eq!(regs.a4, 0xc0);
        assert_eq!(regs.a0 & (1 << 9), index << 9);
        assert_eq!(regs.a1 >> 16, index * 12);
        assert_eq!(regs.a2, regs.a1);
        assert_eq!(regs.a3, 0);
        assert_eq!(regs.a5, index * ((1usize << 63) | 9));
    }
    let restored: usize;
    let pending: usize;
    // SAFETY: both guest bindings have retired. Restore the HS mask.
    unsafe {
        asm!("csrr {}, hgeip", out(reg) pending, options(nostack));
        assert!(!cpu.set_guest_notification(1, false).unwrap());
        asm!("csrr {}, 0x250", out(reg) restored, options(nostack));
    }
    assert_eq!(restored, selector);
    assert_eq!(pending & 0x6, 0);
    for lease in leases {
        // SAFETY: the only producer was the fenced host store. No guest
        // page was mapped and QEMU virt implements 255 identities per file.
        unsafe {
            cpu.clear_guest_file(lease.index_on(0).unwrap() as usize, 255)
                .unwrap();
            lease.release();
        }
    }
    let reused = files.acquire(255).unwrap();
    assert_eq!(reused.index_on(0), Some(1));
    let mut fresh = Vcpu::default();
    fresh.initialize_supervisor();
    fresh.guest_regs.hstatus |= 1 << 12;
    fresh.guest_regs.sepc = ax_plat::mem::virt_to_phys(ax_cpu::VirtAddr::from_usize(
        cpu_test_imsic_reuse as *const () as usize,
    ))
    .as_usize();
    run(&mut fresh, saved);
    let regs = &fresh.guest_regs.gprs;
    assert_eq!((regs.a0, regs.a1, regs.a2), (0, 0, 0));
    std::println!("CPU_GUEST_IMSIC_OK");
}
