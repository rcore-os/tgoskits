//! Exercise the real AxVM binding twice on the same hart and VS file.
use core::arch::{asm, global_asm};

use ax_std::os::arceos::guard::PreemptIrqSaveGuard;
use axvm_types::VmArchVcpuOps;

use crate::{
    VmManager,
    arch::riscv64::{
        AxvmRiscvVcpu,
        policy::{GprIndex, RiscvVcpuCreateConfig},
    },
    host::arceos::current_cpu_id,
    vcpu::AxVCpu,
};

type Owner = AxVCpu<AxvmRiscvVcpu>;

// a6 selects the RV64 bank offset. a4 programs EIE, a5 the threshold. When a4 is zero,
// return the live control state and claim one interrupt in VS mode.
// This trusted Bare guest accesses no data memory and exits by ecall.
global_asm!(
    ".pushsection .text",
    ".balign 4",
    ".global axvm_test_vs_file",
    "axvm_test_vs_file:",
    "beqz a4, 2f",
    "addi t0, a6, 0xc0",
    "csrw 0x150, t0",
    "csrw 0x151, a4",
    "li t0, 0x72",
    "csrw 0x150, t0",
    "csrw 0x151, a5",
    "li t0, 0x70",
    "csrw 0x150, t0",
    "csrwi 0x151, 1",
    "ecall",
    "2:",
    "li t0, 0x70",
    "csrw 0x150, t0",
    "csrr a0, 0x151",
    "li t0, 0x72",
    "csrw 0x150, t0",
    "csrr a1, 0x151",
    "addi t0, a6, 0xc0",
    "csrw 0x150, t0",
    "csrr a2, 0x151",
    "addi t0, a6, 0x80",
    "csrw 0x150, t0",
    "csrr a3, 0x151",
    "csrrw a4, 0x15c, zero",
    "csrr a5, 0x15c",
    "ecall",
    ".popsection",
);

unsafe extern "C" {
    fn axvm_test_vs_file();
}

fn owner(vm: usize, cpu: usize) -> Owner {
    let config = RiscvVcpuCreateConfig {
        imsic: Some(
            crate::arch::current::validate_imsic_host(
                cpu,
                crate::boot::fdt::core::try_get_host_fdt().unwrap(),
            )
            .unwrap(),
        ),
        ..Default::default()
    };
    let mut vcpu = Owner::new(vm, 0, Some(1 << cpu), config).unwrap();
    vcpu.with_backend(|backend| backend.setup(()).unwrap());
    vcpu
}

fn visit(vcpu: &mut Owner, bank: usize, enable: usize, threshold: usize) -> [usize; 6] {
    let entry = ax_plat::mem::virt_to_phys((axvm_test_vs_file as *const () as usize).into());
    vcpu.with_backend_bound_current_cpu(|owner| {
        owner.with_backend(|arch| {
            arch.set_entry(entry.as_usize().into()).unwrap();
            let backend = &mut arch.backend;
            backend.set_gpr_from_gpr_index(GprIndex::A4, enable);
            backend.set_gpr_from_gpr_index(GprIndex::A5, threshold);
            backend.set_gpr_from_gpr_index(GprIndex::A6, 2 * bank);
            if enable != 0 {
                let mut words = [0; 4];
                words[bank] = enable;
                backend.post_msi(words).unwrap();
            }
            let saved: usize;
            // SAFETY: the outer guard pins the hart with IRQs disabled.
            // Mask HS timer exits only for this bounded VS sequence.
            unsafe { asm!("csrrw {}, sie, zero",out(reg) saved,options(nostack)) };
            let exit = backend.run_machine();
            // SAFETY: restore the same hart before inspecting the exit.
            unsafe { asm!("csrw sie, {}",in(reg) saved,options(nostack)) };
            assert_eq!(exit.unwrap().scause, 10);
            [
                GprIndex::A0,
                GprIndex::A1,
                GprIndex::A2,
                GprIndex::A3,
                GprIndex::A4,
                GprIndex::A5,
            ]
            .map(|reg| backend.get_gpr(reg))
        })
    })
    .unwrap()
}

#[axtest::axtest]
fn same_hart_imsic_file_follows_the_bound_vcpu() {
    let _manager = VmManager::new().unwrap();
    let _guard = PreemptIrqSaveGuard::new();
    let cpu = current_cpu_id();
    // Use different bits in the same bank to detect partial swaps.
    for (bank, first_id, second_id) in [(0, 12, 19), (1, 64, 71), (2, 129, 135), (3, 248, 255)] {
        let mut first = owner(96, cpu);
        let mut second = owner(97, cpu);
        let mask = |id: usize| 1usize << (id % 64);
        let first_threshold = first_id + 1;
        // Zero admits even the highest implemented identity.
        for round in 0..2 {
            visit(&mut first, bank, mask(first_id), first_threshold);
            let expected = if round == 0 {
                [0; 6]
            } else {
                [1, 0, mask(second_id), 0, 0, 0]
            };
            assert_eq!(visit(&mut second, bank, 0, 0), expected, "bank {bank}");
            visit(&mut second, bank, mask(second_id), 0);
            for (vcpu, id, threshold) in [
                (&mut first, first_id, first_threshold),
                (&mut second, second_id, 0),
            ] {
                let state = visit(vcpu, bank, 0, 0);
                assert_eq!(&state[..4], &[1, threshold, mask(id), mask(id)]);
                assert_eq!(state[4] >> 16, id);
                assert_eq!(state[5], 0);
            }
        }
    }
}

#[axtest::axtest]
fn saved_imsic_state_decides_suspend_without_hgeip() {
    let mut file = super::File {
        banks: 4,
        delivery: 1,
        threshold: 65,
        enabled: [0, 1, 0, 0],
        pending: [0, 1, 0, 0],
        ..Default::default()
    };
    assert!(file.ready());
    file.threshold = 64;
    assert!(!file.ready());
    file.threshold = 0;
    assert!(file.ready());
    file.delivery = 0;
    assert!(!file.ready());
    file.delivery = 1;
    file.enabled[1] = 0;
    assert!(!file.ready());
}
