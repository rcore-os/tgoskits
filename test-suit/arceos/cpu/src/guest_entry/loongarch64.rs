use std::boxed::Box;

use ax_cpu::{
    VirtAddr, interrupt,
    registers::{self, FpuState},
    virtualization::{EntryAddresses, ExitKind, PerCpu, Vcpu, entry_addresses},
};
use ax_hal::paging::{MapConfig, MappingFlags, PageTable, PagingAllocator};

core::arch::global_asm!(
    ".section .text.cpu_test_guest, \"ax\"",
    ".balign 4096",
    ".global cpu_test_lvz_guest",
    "cpu_test_lvz_guest:",
    "movfr2gr.d $a1, $f0",
    "li.d $a0, 0x123",
    "movgr2fr.d $f0, $a0",
    "hvcl 0",
    "movfr2gr.d $a1, $f0",
    "li.d $a0, 0x456",
    "movgr2fr.d $f0, $a0",
    "hvcl 0",
    "ld.d $a0, $a2, 0",
    "hvcl 0",
    ".global cpu_test_lvz_busy_guest",
    "cpu_test_lvz_busy_guest:",
    "rdtime.d $a0, $zero",
    "add.d $a1, $a0, $a1",
    "2:",
    "rdtime.d $a0, $zero",
    "bltu $a0, $a1, 2b",
    "hvcl 0",
    ".global cpu_test_lvz_timer_guest",
    "cpu_test_lvz_timer_guest:",
    "csrwr $a0, 0x41",
    "hvcl 0",
    "hvcl 0",
    ".global cpu_test_lvz_timer_ack_guest",
    "cpu_test_lvz_timer_ack_guest:",
    "li.d $a0, 1",
    "csrwr $a0, 0x44",
    "hvcl 0",
);

unsafe extern "C" {
    fn cpu_test_lvz_guest();
    fn cpu_test_lvz_busy_guest();
    fn cpu_test_lvz_timer_guest();
    fn cpu_test_lvz_timer_ack_guest();
}

fn direct_alias(address: VirtAddr) -> VirtAddr {
    VirtAddr::from_usize(0x9000_0000_0000_0000 | ax_hal::mem::virt_to_phys(address).as_usize())
}

#[repr(C, align(4096))]
struct DataPage([u64; 512]);

fn timer_irq_enabled() -> bool {
    let ecfg: usize;
    // SAFETY: ECFG is a CPU-local control/status register. This read has no
    // memory or ownership preconditions and does not modify interrupt state.
    unsafe {
        core::arch::asm!("csrrd {}, 0x4", out(reg) ecfg, options(nomem, nostack));
    }
    ecfg & (1 << 11) != 0
}

pub fn run() {
    assert!(ax_cpu::capability::has_hypervisor_extension());
    let guest_address = VirtAddr::from_usize(0x10000);
    let code = ax_hal::mem::virt_to_phys(VirtAddr::from_usize(
        cpu_test_lvz_guest as *const () as usize,
    ));
    let mut table = PageTable::new(PagingAllocator).unwrap();
    table
        .map(&MapConfig {
            vaddr: guest_address,
            paddr: code,
            size: 4096,
            pte: MappingFlags::READ | MappingFlags::EXECUTE,
            allow_huge: false,
            flush: false,
        })
        .unwrap();
    let first = Box::new(DataPage([0x1234; 512]));
    let second = Box::new(DataPage([0x5678; 512]));
    let data_address = VirtAddr::from_usize(0x20000);
    let mut state = Box::new(Vcpu::default());
    state.set_root(table.root_paddr()).unwrap();
    state.context.sepc = guest_address.as_usize();
    state.context.gcsr_era = guest_address.as_usize();
    state.context.gcsr_crmd = 1 << 3;
    state.context.gcsr_euen = 1;
    state.context.x[21] = 0xfeed;
    let entries = entry_addresses();
    let refill_phys = ax_hal::mem::virt_to_phys(entries[1]);
    let entries = entries.map(direct_alias);
    let state_address = direct_alias(VirtAddr::from_usize((&raw mut *state) as usize));
    let irq = interrupt::irqs_enabled();
    let timer_irq = timer_irq_enabled();
    interrupt::disable_irqs();
    let anchor = registers::read_cpu_anchor();
    let tp = registers::read_tp();
    let mut original_fp = FpuState::default();
    original_fp.save();
    let mut host_fp = original_fp;
    host_fp.fp[0] = 0xabc;
    host_fp.restore();
    let mut cpu = PerCpu::new();
    // SAFETY: one CPU, no concurrent guests, IRQs masked. The boxed context,
    // page tables and trusted straight-line guest text outlive the binding;
    // only its code page is mapped into the nested translation.
    unsafe {
        cpu.enable().unwrap();
        // Pin the clockevent line enabled before binding so the host ECFG
        // snapshot taken by bind() carries LIE[11]. Masking it afterwards then
        // proves whether a full guest roundtrip respects a host mask applied
        // after the binding was established.
        interrupt::set_timer_irq_enabled(true);
        state
            .bind(EntryAddresses::new(entries, refill_phys).unwrap())
            .unwrap();
        // Root-mode interrupts are enabled while the guest runs. Mask the
        // host timer line until the test reaches the explicit IRQ phase so
        // the synchronous entry checks cannot consume a valid clock event.
        interrupt::set_timer_irq_enabled(false);
        ax_cpu::virtualization::set_hwi_pending(1);
        ax_cpu::virtualization::GuestInterrupt::new(3)
            .unwrap()
            .pulse();
        assert_eq!(
            (registers::read_guest_csr::<5>() >> 2) & 0xff,
            3,
            "pulsing one HWI must preserve another pending HWI"
        );
        assert!(ax_cpu::virtualization::GuestInterrupt::new(13).is_none());
        ax_cpu::virtualization::set_hwi_pending(0);
        for (value, previous) in [(0x123usize, 0usize), (0x456, 0x123)] {
            let exit = state.run(1, state_address).unwrap();
            assert_eq!(exit.kind, ExitKind::Synchronous);
            assert_eq!((exit.status >> 16) & 0x3f, 0x17, "guest must exit by HVCL");
            assert_eq!(state.context.get_a0(), value);
            assert_eq!(
                state.context.get_a1(),
                previous,
                "guest FP state must be isolated"
            );
            assert_eq!(registers::read_cpu_anchor(), anchor);
            assert_eq!(registers::read_tp(), tp);
            assert!(!interrupt::irqs_enabled());
            // Entering and leaving the guest must not roll the host interrupt
            // mask back to the bind-time snapshot: doing so re-arms a line the
            // host deliberately masked after bind and lets the next clockevent
            // preempt a synchronous check.
            assert!(
                !timer_irq_enabled(),
                "guest exit must not restore a stale host ECFG that re-enables the masked \
                 clockevent line"
            );
            let mut restored = FpuState::default();
            restored.save();
            assert_eq!(restored.fp[0], 0xabc, "guest exit must restore host FP");
            state.context.advance_guest_pc();
        }
        let load_pc = state.context.gcsr_era;
        // With four 9-bit levels and 4 KiB pages, 1 GiB selects a different
        // intermediate directory from the only mapped page at 0x10000.
        let refill_address = VirtAddr::from_usize(0x4000_0000);
        assert!(table.query(refill_address).is_err());
        state.context.sepc = load_pc;
        state.context.gcsr_era = load_pc;
        state.context.x[6] = refill_address.as_usize();
        let host_crmd = registers::read_csr::<0>();
        let host_lie = registers::read_csr::<4>() & 0x1fff;
        let host_timer_pending = registers::read_csr::<5>() & (1 << 11) != 0;
        // PLV, IE, DA, PG, DATF, DATM and WE are the supported return fields.
        assert_eq!(host_crmd & 0x3ff, 0xb0);
        let exit = state.run(1, state_address).unwrap();
        assert_eq!(exit.kind, ExitKind::Synchronous);
        assert_eq!(
            exit.pc, load_pc,
            "refill exit must retain the faulting load"
        );
        assert_eq!(
            (exit.status >> 16) & 0x3f,
            1,
            "missing backing must report a load page-invalid exception"
        );
        assert_eq!(
            exit.instruction, 0x28c0_00c4,
            "page-invalid exit must capture the faulting LD.D, not stale HVCL"
        );
        assert_eq!(
            state.context.host_tlbrera & 1,
            0,
            "the refill must finish before the page-invalid exit"
        );
        assert_eq!(
            state.context.host_badv,
            refill_address.as_usize(),
            "page-invalid exit must retain the fault address"
        );
        assert_eq!(
            registers::read_csr::<0x8a>() & 1,
            0,
            "refill exit must clear live IsTLBR before returning"
        );
        assert_eq!(
            registers::read_csr::<0>() & 0x3ff,
            host_crmd & 0x3ff,
            "refill exit must restore the supported host CRMD fields"
        );
        assert_eq!(
            registers::read_csr::<4>() & 0x1fff,
            host_lie,
            "refill exit must preserve live host LIE"
        );
        if host_timer_pending {
            assert_ne!(
                registers::read_csr::<5>() & (1 << 11),
                0,
                "refill exit must preserve an already pending host timer"
            );
        }
        assert_eq!(registers::read_cpu_anchor(), anchor);
        assert_eq!(registers::read_tp(), tp);
        assert!(!interrupt::irqs_enabled());
        let mut restored = FpuState::default();
        restored.save();
        assert_eq!(restored.fp[0], 0xabc, "refill exit must restore host FP");
        table
            .map(&MapConfig {
                vaddr: refill_address,
                paddr: ax_hal::mem::virt_to_phys(VirtAddr::from_usize(
                    (&raw const *first) as usize,
                )),
                size: 4096,
                pte: MappingFlags::READ,
                allow_huge: false,
                flush: false,
            })
            .unwrap();
        state.context.sepc = load_pc;
        state.context.gcsr_era = load_pc;
        let exit = state.run(1, state_address).unwrap();
        assert_eq!(exit.kind, ExitKind::Synchronous);
        assert_eq!(
            (exit.status >> 16) & 0x3f,
            0x17,
            "guest must reach HVCL after the missing directory is mapped"
        );
        assert_eq!(
            state.context.get_a0(),
            first.0[0] as usize,
            "guest must read the backing added after the refill exit"
        );
        for (index, page) in [&first, &second].into_iter().enumerate() {
            if index != 0 {
                table.unmap(data_address, 4096).unwrap();
            }
            table
                .map(&MapConfig {
                    vaddr: data_address,
                    paddr: ax_hal::mem::virt_to_phys(VirtAddr::from_usize(
                        (&raw const **page) as usize,
                    )),
                    size: 4096,
                    pte: MappingFlags::READ,
                    allow_huge: false,
                    flush: false,
                })
                .unwrap();
            state.context.gcsr_era = load_pc;
            state.context.sepc = load_pc;
            state.context.x[6] = data_address.as_usize();
            let exit = state.run(1, state_address).unwrap();
            assert_eq!((exit.status >> 16) & 0x3f, 0x17, "guest must exit by HVCL");
            assert_eq!(
                state.context.get_a0(),
                page.0[0] as usize,
                "guest reused a retired nested mapping"
            );
        }
        // A guest timer must keep its deadline across frequent world switches,
        // including time spent in the host. Guest IE stays masked so the test
        // can inspect the pending latch without installing a guest IRQ handler.
        let timer_offset = cpu_test_lvz_timer_guest as *const () as usize
            - cpu_test_lvz_guest as *const () as usize;
        let period = (ax_cpu::timer::counter_frequency() / 100) & !3;
        for periodic in [false, true] {
            state.context.sepc = guest_address.as_usize() + timer_offset;
            state.context.gcsr_era = state.context.sepc;
            state
                .context
                .set_a0(period as usize | 1 | (usize::from(periodic) << 1));
            let exit = state.run(1, state_address).unwrap();
            assert_eq!((exit.status >> 16) & 0x3f, 0x17);
            state.context.advance_guest_pc();
            let sample_pc = state.context.sepc;
            let started = ax_cpu::timer::read_counter();
            let mut next_entry = started;
            while ax_cpu::timer::read_counter().wrapping_sub(started) < period * 2 {
                while ax_cpu::timer::read_counter().wrapping_sub(next_entry) < period / 8 {
                    core::hint::spin_loop();
                }
                next_entry = ax_cpu::timer::read_counter();
                state.context.sepc = sample_pc;
                state.context.gcsr_era = sample_pc;
                let exit = state.run(1, state_address).unwrap();
                assert_eq!((exit.status >> 16) & 0x3f, 0x17);
            }
            assert_ne!(
                state.context.gcsr_estat & (1 << 11),
                0,
                "guest timer deadline must survive repeated entries; periodic={periodic}"
            );
            if !periodic {
                let ack_offset = cpu_test_lvz_timer_ack_guest as *const () as usize
                    - cpu_test_lvz_guest as *const () as usize;
                state.context.sepc = guest_address.as_usize() + ack_offset;
                state.context.gcsr_era = state.context.sepc;
                state.run(1, state_address).unwrap();
                state.context.sepc = state.context.host_era;
                state.context.gcsr_era = state.context.sepc;
                state.run(1, state_address).unwrap();
                assert_eq!(
                    state.context.gcsr_estat & (1 << 11),
                    0,
                    "an acknowledged one-shot must not fire again on re-entry"
                );
            }
            registers::write_guest_csr::<0x41>(0);
            registers::write_guest_csr::<0x44>(1);
            state.context.gcsr_tcfg = 0;
            state.context.gcsr_tval = 0;
            state.context.gcsr_estat &= !(1 << 11);
        }
        // A stopped LVZ counter can wrap if the virtual deadline elapses
        // before the emulator posts TI. An IDLE waiter needs a pending TI.
        let timer_bits = ((registers::read_csr::<0x21>() >> 4) & 0xff) + 1;
        if timer_bits < usize::BITS as usize {
            let mut sample = ax_cpu::virtualization::GuestContext {
                gcsr_tcfg: 100 | 1,
                gcsr_tval: 1 << timer_bits,
                ..Default::default()
            };
            sample.update_timer();
            assert_ne!(sample.gcsr_estat & (1 << 11), 0, "lost timer at IDLE");
            sample.gcsr_estat &= !(1 << 11);
            sample.update_timer();
            assert_eq!(sample.gcsr_estat & (1 << 11), 0, "duplicate one-shot TI");

            for expired in [(1 << timer_bits) - 1, usize::MAX] {
                sample.gcsr_tcfg = 100 | 1;
                sample.gcsr_tval = expired;
                sample.update_timer();
                assert_eq!(
                    sample.gcsr_estat & (1 << 11),
                    0,
                    "acknowledged timer fired again"
                );
            }

            sample.gcsr_tcfg = 100 | 3;
            sample.gcsr_tval = 1 << timer_bits;
            sample.update_timer();
            assert_ne!(sample.gcsr_estat & (1 << 11), 0, "lost periodic TI");
            assert_eq!(sample.gcsr_tcfg & 3, 3);
            assert!((1..=100).contains(&sample.gcsr_tval));
        }
        // A guest with interrupts masked must still be preemptible by the
        // host clockevent. The finite loop exits by HVCL on a broken entry,
        // so failure is an exit-kind assertion rather than a harness timeout.
        let busy_offset = cpu_test_lvz_busy_guest as *const () as usize
            - cpu_test_lvz_guest as *const () as usize;
        state.context.sepc = guest_address.as_usize() + busy_offset;
        state.context.gcsr_era = state.context.sepc;
        state
            .context
            .set_a1((ax_cpu::timer::counter_frequency() / 20) as usize);
        interrupt::set_timer_irq_enabled(true);
        ax_hal::time::set_oneshot_timer(ax_hal::time::monotonic_time_nanos() + 1_000_000);
        let exit = state.run(1, state_address).unwrap();
        assert_eq!(
            exit.kind,
            ExitKind::Irq,
            "host timer must interrupt a busy guest; exit={exit:x?}"
        );
        assert_ne!(exit.status & (1 << 11), 0, "host timer must remain pending");
        assert_eq!((exit.status >> 16) & 0x3f, 0, "timer exit must be an IRQ");
        assert_ne!(
            registers::read_csr::<5>() & (1 << 11),
            0,
            "guest exit must leave the live host timer pending"
        );
        assert!(!interrupt::irqs_enabled());

        // Keep TI pending, but mask its host line so the finite guest reaches
        // HVCL. A pending IRQ must not override this synchronous exit's ECODE.
        interrupt::set_timer_irq_enabled(false);
        state.context.sepc = guest_address.as_usize();
        state.context.gcsr_era = guest_address.as_usize();
        let exit = state.run(1, state_address).unwrap();
        assert_eq!(
            exit.kind,
            ExitKind::Synchronous,
            "guest re-entry after the host timer must reach HVCL"
        );
        assert_eq!((exit.status >> 16) & 0x3f, 0x17, "guest must exit by HVCL");
        assert_ne!(
            exit.status & (1 << 11),
            0,
            "HVCL must preserve the saved pending host timer"
        );
        assert_ne!(
            registers::read_csr::<5>() & (1 << 11),
            0,
            "HVCL must leave the live host timer pending until its owner cancels it"
        );
        assert!(!interrupt::irqs_enabled());
        assert!(
            !timer_irq_enabled(),
            "HVCL exit must preserve the masked host clockevent line"
        );
        ax_hal::time::cancel_oneshot_timer();
        // The host owns ECFG.LIE. Its mask applied after bind must survive
        // unbind as well as exit; the binding returns only the borrowed VS.
        state.unbind().unwrap();
        assert!(
            !timer_irq_enabled(),
            "unbind must not restore a stale host ECFG that re-enables the masked clockevent line"
        );
        cpu.disable().unwrap();
    }
    interrupt::set_timer_irq_enabled(timer_irq);
    original_fp.restore();
    if irq {
        interrupt::enable_irqs();
    }
    std::println!("CPU_GUEST_ENTRY_OK");
}
